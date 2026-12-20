//! State shared between the UI, network and audio threads for one call.

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU32, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use cpal::DeviceId;

pub const RATE: u32 = 48_000;
/// Samples per packet (10 ms).
pub const FRAME: usize = 480;

/// Audio held back before playback starts, to absorb network jitter (60 ms).
const TARGET: usize = FRAME * 6;
/// If more than this piles up (200 ms), skip ahead so delay never grows.
const MAX_BUFFER: usize = FRAME * 20;
/// Lost packets are replaced with silence up to this many.
const MAX_GAP: i32 = 5;

pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct AtomicF32(AtomicU32);

impl AtomicF32 {
    pub fn new(v: f32) -> Self {
        Self(AtomicU32::new(v.to_bits()))
    }
    pub fn get(&self) -> f32 {
        f32::from_bits(self.0.load(Relaxed))
    }
    pub fn set(&self, v: f32) {
        self.0.store(v.to_bits(), Relaxed);
    }
}

#[derive(Clone)]
pub struct Member {
    pub id: u8,
    pub name: String,
    pub muted: bool,
}

pub enum Link {
    Waiting(String),
    Connected { my_id: u8, members: Vec<Member> },
}

pub struct Shared {
    pub stop: AtomicBool,
    pub muted: AtomicBool,
    pub deafened: AtomicBool,
    pub mic_gain: AtomicF32,
    pub volume: AtomicF32,
    pub mic_level: AtomicF32,
    pub link: Mutex<Link>,
    pub speakers: Mutex<HashMap<u8, Speaker>>,
    /// Selected microphone and output; `None` means the Windows default.
    pub input: Mutex<Option<DeviceId>>,
    pub output: Mutex<Option<DeviceId>>,
    pub input_error: Mutex<Option<String>>,
    pub output_error: Mutex<Option<String>>,
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            stop: AtomicBool::new(false),
            muted: AtomicBool::new(false),
            deafened: AtomicBool::new(false),
            mic_gain: AtomicF32::new(1.0),
            volume: AtomicF32::new(1.0),
            mic_level: AtomicF32::new(0.0),
            link: Mutex::new(Link::Waiting("Connecting...".into())),
            speakers: Mutex::default(),
            input: Mutex::default(),
            output: Mutex::default(),
            input_error: Mutex::default(),
            output_error: Mutex::default(),
        }
    }
}

/// Jitter buffer for one remote person.
#[derive(Default)]
pub struct Speaker {
    buf: VecDeque<f32>,
    playing: bool,
    next_seq: Option<u32>,
    level: f32,
    heard: Option<Instant>,
}

impl Speaker {
    pub fn push(&mut self, seq: u32, samples: &[f32]) {
        if let Some(next) = self.next_seq {
            let gap = seq.wrapping_sub(next) as i32;
            if (-50..0).contains(&gap) {
                return; // late or duplicate
            }
            if (1..=MAX_GAP).contains(&gap) {
                let fill = gap as usize * FRAME;
                self.buf.extend(std::iter::repeat_n(0.0, fill));
            }
        }
        self.next_seq = Some(seq.wrapping_add(1));
        self.buf.extend(samples);
        if self.buf.len() > MAX_BUFFER {
            self.buf.drain(..self.buf.len() - TARGET);
        }
        let peak = samples.iter().fold(0.0f32, |a, s| a.max(s.abs()));
        self.level = peak.max(self.level * 0.9);
        self.heard = Some(Instant::now());
    }

    pub fn pop(&mut self) -> f32 {
        if !self.playing && self.buf.len() < TARGET {
            return 0.0;
        }
        let sample = self.buf.pop_front();
        self.playing = sample.is_some();
        sample.unwrap_or(0.0)
    }

    pub fn level(&self) -> f32 {
        match self.heard {
            Some(t) if t.elapsed() < Duration::from_millis(200) => self.level,
            _ => 0.0,
        }
    }

    #[cfg(test)]
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jitter_buffer_waits_then_plays_then_rebuffers() {
        let mut s = Speaker::default();
        for seq in 0..5 {
            s.push(seq, &[0.5; FRAME]);
        }
        assert_eq!(s.pop(), 0.0);
        s.push(5, &[0.5; FRAME]);
        assert!((0..TARGET).all(|_| s.pop() == 0.5));
        assert_eq!(s.pop(), 0.0);
        s.push(6, &[0.5; FRAME]);
        assert_eq!(s.pop(), 0.0, "must refill before resuming");
    }

    #[test]
    fn jitter_buffer_handles_loss_duplicates_and_backlog() {
        let mut s = Speaker::default();
        s.push(u32::MAX, &[0.5; FRAME]);
        s.push(1, &[0.5; FRAME]); // packet 0 lost, across wrap-around
        assert_eq!(s.buffered(), 3 * FRAME);
        s.push(1, &[0.5; FRAME]);
        s.push(0, &[0.5; FRAME]);
        assert_eq!(s.buffered(), 3 * FRAME);
        for seq in 2..500 {
            s.push(seq, &[0.5; FRAME]);
            assert!(s.buffered() <= MAX_BUFFER);
        }
    }
}
