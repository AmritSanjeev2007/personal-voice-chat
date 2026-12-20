//! Microphone capture and playback through WASAPI (cpal).

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc::Sender,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use cpal::{
    Device, DeviceId, ErrorKind, Stream,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};

use crate::state::{FRAME, RATE, Shared, lock};

/// Streaming linear-interpolation resampler.
struct Resampler {
    step: f64,
    pos: f64,
    prev: f32,
    cur: f32,
}

impl Resampler {
    fn new(from: u32, to: u32) -> Self {
        Self { step: from as f64 / to as f64, pos: 0.0, prev: 0.0, cur: 0.0 }
    }

    fn value(&self) -> f32 {
        self.prev + (self.cur - self.prev) * self.pos as f32
    }

    /// Feed one input sample, emitting zero or more output samples.
    fn push(&mut self, sample: f32, mut emit: impl FnMut(f32)) {
        self.prev = std::mem::replace(&mut self.cur, sample);
        while self.pos < 1.0 {
            emit(self.value());
            self.pos += self.step;
        }
        self.pos -= 1.0;
    }

    /// Produce one output sample, taking as many input samples as needed.
    fn pull(&mut self, mut next: impl FnMut() -> f32) -> f32 {
        while self.pos >= 1.0 {
            self.prev = std::mem::replace(&mut self.cur, next());
            self.pos -= 1.0;
        }
        let out = self.value();
        self.pos += self.step;
        out
    }
}

/// Owns the audio streams on a background thread. Streams are rebuilt when the
/// selected device changes or fails, so unplugging a headset doesn't end the call.
pub struct Audio {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Audio {
    pub fn start(shared: Arc<Shared>, frames: Sender<Vec<i16>>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = thread::spawn(move || {
            let mut mic = Slot::default();
            let mut out = Slot::default();
            while !flag.load(Relaxed) {
                mic.update(&shared.input, &shared.input_error, |id, failed| {
                    open_input(id, &shared, frames.clone(), failed)
                });
                out.update(&shared.output, &shared.output_error, |id, failed| {
                    open_output(id, &shared, failed)
                });
                if mic.stream.is_none() {
                    shared.mic_level.set(0.0);
                }
                thread::sleep(Duration::from_millis(50));
            }
        });
        Self { stop, thread: Some(thread) }
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[derive(Default)]
struct Slot {
    stream: Option<Stream>,
    device: Option<DeviceId>,
    failed: Arc<AtomicBool>,
    retry_at: Option<Instant>,
}

impl Slot {
    fn update(
        &mut self,
        wanted: &Mutex<Option<DeviceId>>,
        error: &Mutex<Option<String>>,
        open: impl FnOnce(Option<&DeviceId>, Arc<AtomicBool>) -> Result<Stream, String>,
    ) {
        let wanted = lock(wanted).clone();
        if wanted != self.device || self.failed.load(Relaxed) {
            self.stream = None;
            self.device = wanted;
            self.failed = Arc::default();
            self.retry_at = None;
        }
        if self.stream.is_some() || self.retry_at.is_some_and(|t| Instant::now() < t) {
            return;
        }
        match open(self.device.as_ref(), self.failed.clone()) {
            Ok(stream) => {
                self.stream = Some(stream);
                *lock(error) = None;
            }
            Err(e) => {
                self.retry_at = Some(Instant::now() + Duration::from_secs(2));
                *lock(error) = Some(e);
            }
        }
    }
}

fn on_error(failed: Arc<AtomicBool>) -> impl FnMut(cpal::Error) + Send + 'static {
    move |e| {
        use ErrorKind::*;
        if !matches!(e.kind(), DeviceChanged | Xrun | RealtimeDenied) {
            failed.store(true, Relaxed);
        }
    }
}

fn pick(id: Option<&DeviceId>, default: Option<Device>, what: &str) -> Result<Device, String> {
    match id {
        Some(id) => cpal::default_host().device_by_id(id),
        None => default,
    }
    .ok_or_else(|| format!("No {what} found"))
}

fn open_input(
    id: Option<&DeviceId>,
    shared: &Arc<Shared>,
    frames: Sender<Vec<i16>>,
    failed: Arc<AtomicBool>,
) -> Result<Stream, String> {
    let device = pick(id, cpal::default_host().default_input_device(), "microphone")?;
    let err = |e: cpal::Error| format!("Microphone: {e}");
    let config = device.default_input_config().map_err(err)?.config();
    let channels = config.channels as usize;
    let mut resampler = Resampler::new(config.sample_rate, RATE);
    let mut frame = Vec::with_capacity(FRAME);
    let shared = shared.clone();

    let callback = move |data: &[f32], _: &cpal::InputCallbackInfo| {
        let gain = shared.mic_gain.get();
        for samples in data.chunks_exact(channels) {
            let mono = samples.iter().sum::<f32>() / channels as f32 * gain;
            resampler.push(mono, |s| {
                frame.push((s.clamp(-1.0, 1.0) * 32767.0) as i16);
                if frame.len() == FRAME {
                    let peak = frame.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
                    let level = peak as f32 / 32768.0;
                    shared.mic_level.set(level.max(shared.mic_level.get() * 0.9));
                    let _ = frames.send(std::mem::replace(&mut frame, Vec::with_capacity(FRAME)));
                }
            });
        }
    };
    let stream = device.build_input_stream(config, callback, on_error(failed), None).map_err(err)?;
    stream.play().map_err(err)?;
    Ok(stream)
}

fn open_output(
    id: Option<&DeviceId>,
    shared: &Arc<Shared>,
    failed: Arc<AtomicBool>,
) -> Result<Stream, String> {
    let device = pick(id, cpal::default_host().default_output_device(), "speakers or headphones")?;
    let err = |e: cpal::Error| format!("Output: {e}");
    let config = device.default_output_config().map_err(err)?.config();
    let channels = config.channels as usize;
    let mut resampler = Resampler::new(RATE, config.sample_rate);
    let shared = shared.clone();

    let callback = move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
        let volume = if shared.deafened.load(Relaxed) { 0.0 } else { shared.volume.get() };
        let mut speakers = lock(&shared.speakers);
        for out in data.chunks_mut(channels) {
            let mixed = resampler.pull(|| speakers.values_mut().map(|s| s.pop()).sum());
            let sample = (mixed * volume).clamp(-1.0, 1.0);
            // Front left/right only; leave surround channels silent.
            for (i, o) in out.iter_mut().enumerate() {
                *o = if i < 2 { sample } else { 0.0 };
            }
        }
    };
    let stream =
        device.build_output_stream(config, callback, on_error(failed), None).map_err(err)?;
    stream.play().map_err(err)?;
    Ok(stream)
}

pub type DeviceList = Vec<(DeviceId, String)>;

/// Names of the available (microphones, outputs).
pub fn list_devices() -> (DeviceList, DeviceList) {
    fn collect(devices: impl Iterator<Item = Device>) -> DeviceList {
        devices
            .filter_map(|d| Some((d.id().ok()?, d.description().ok()?.name().to_string())))
            .collect()
    }
    let host = cpal::default_host();
    (
        host.input_devices().map(collect).unwrap_or_default(),
        host.output_devices().map(collect).unwrap_or_default(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(i: u32, rate: u32) -> f32 {
        (i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin()
    }

    fn cycles(v: &[f32]) -> i32 {
        v.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count() as i32
    }

    #[test]
    fn resampler_keeps_rate_and_pitch() {
        for (from, to) in [(48_000, 48_000), (44_100, 48_000), (16_000, 48_000), (96_000, 48_000)] {
            let mut pushed = Vec::new();
            let mut r = Resampler::new(from, to);
            (0..from).for_each(|i| r.push(tone(i, from), |s| pushed.push(s)));
            assert!((pushed.len() as i32 - to as i32).abs() <= 3, "{from}->{to}");
            assert!((cycles(&pushed) - 440).abs() <= 2);

            let mut i = 0;
            let mut r = Resampler::new(from, to);
            let pulled: Vec<f32> = (0..to)
                .map(|_| {
                    r.pull(|| {
                        i += 1;
                        tone(i, from)
                    })
                })
                .collect();
            assert!((i as i32 - from as i32).abs() <= 3);
            assert!((cycles(&pulled) - 440).abs() <= 2);
        }
    }

    /// Opens every real device: `cargo test --release -- --ignored --nocapture`
    #[test]
    #[ignore = "needs audio hardware"]
    fn real_devices() {
        use crate::state::Speaker;
        let (inputs, outputs) = list_devices();
        let default = [(None, "Windows default".to_string())];
        let with_default = |list: DeviceList| {
            default.iter().cloned().chain(list.into_iter().map(|(id, n)| (Some(id), n)))
        };

        for (id, name) in with_default(inputs) {
            let shared = Arc::new(Shared::default());
            *lock(&shared.input) = id;
            let (tx, rx) = std::sync::mpsc::channel();
            let audio = Audio::start(shared.clone(), tx);
            thread::sleep(Duration::from_secs(1));
            drop(audio);
            let frames: Vec<_> = rx.iter().collect();
            let peak = frames.iter().flatten().map(|s| s.unsigned_abs()).max();
            let error = lock(&shared.input_error).clone();
            println!("in  {name}: {} frames, peak {peak:?}, error {error:?}", frames.len());
        }
        for (id, name) in with_default(outputs) {
            let shared = Arc::new(Shared::default());
            *lock(&shared.output) = id;
            let mut silence = Speaker::default();
            (0..20).for_each(|seq| silence.push(seq, &[0.0; FRAME]));
            lock(&shared.speakers).insert(0, silence);
            let audio = Audio::start(shared.clone(), std::sync::mpsc::channel().0);
            thread::sleep(Duration::from_secs(1));
            drop(audio);
            let left = lock(&shared.speakers)[&0].buffered();
            let error = lock(&shared.output_error).clone();
            println!("out {name}: {left} of {} samples unplayed, error {error:?}", 20 * FRAME);
        }
    }
}
