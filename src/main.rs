// No console window in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod net;
mod state;

use std::sync::{Arc, atomic::Ordering::Relaxed, mpsc::channel};

use audio::{Audio, DeviceList};
use cpal::DeviceId;
use dear_app::{
    AppConfig, Application, FrameContext, GpuContext, InitializedContext, RedrawMode, RunError,
    Theme, WgpuConfig, WgpuPreset,
    imgui::{Condition, NumericFormat, StyleColor, Ui, WindowFlags},
};
use net::{Client, DEFAULT_PORT, Server};
use state::{Link, Shared, lock};
use winit::{
    platform::windows::{IconExtWindows, WindowExtWindows},
    window::Icon,
};

const GREEN: [f32; 4] = [0.35, 0.85, 0.45, 1.0];
const RED: [f32; 4] = [0.95, 0.45, 0.40, 1.0];
const GREY: [f32; 4] = [0.70, 0.70, 0.70, 1.0];

/// Fields drop in order: say goodbye to the server before stopping it.
struct Call {
    shared: Arc<Shared>,
    _client: Client,
    _audio: Audio,
    server: Option<Server>,
    share: Vec<String>,
}

struct App {
    name: String,
    address: String,
    error: String,
    call: Option<Call>,
    inputs: DeviceList,
    outputs: DeviceList,
}

impl App {
    fn new() -> Self {
        Self {
            name: std::env::var("USERNAME").unwrap_or_default(),
            address: String::new(),
            error: String::new(),
            call: None,
            inputs: Vec::new(),
            outputs: Vec::new(),
        }
    }

    fn start(&mut self, host: bool) -> Result<(), String> {
        let server = if host {
            Some(Server::start(DEFAULT_PORT).map_err(|e| {
                format!("Cannot host on UDP port {DEFAULT_PORT} (already hosting?): {e}")
            })?)
        } else {
            None
        };
        let address = if host { "127.0.0.1" } else { &self.address };
        let shared = Arc::new(Shared::default());
        let (tx, rx) = channel();
        let client = Client::connect(address, &self.name, shared.clone(), rx)?;
        let audio = Audio::start(shared.clone(), tx);
        let share = if host {
            net::local_ips().iter().map(|ip| ip.to_string()).collect()
        } else {
            Vec::new()
        };
        (self.inputs, self.outputs) = audio::list_devices();
        self.call = Some(Call { shared, _client: client, _audio: audio, server, share });
        Ok(())
    }

    fn draw(&mut self, ui: &Ui) {
        let size = ui.main_viewport().size();
        ui.window("Voice Chat")
            .position([0.0, 0.0], Condition::Always)
            .size(size, Condition::Always)
            .flags(
                WindowFlags::NO_TITLE_BAR
                    | WindowFlags::NO_RESIZE
                    | WindowFlags::NO_MOVE
                    | WindowFlags::NO_SAVED_SETTINGS,
            )
            .build(|| match self.call {
                Some(_) => self.draw_call(ui),
                None => self.draw_lobby(ui),
            });
    }

    fn draw_lobby(&mut self, ui: &Ui) {
        ui.text("Your name");
        ui.set_next_item_width(-1.0);
        ui.input_text("##name", &mut self.name).build();
        ui.spacing();
        ui.separator();
        ui.spacing();

        let mut action = None;
        if ui.button_with_size("Host a room", [-1.0, 32.0]) {
            action = Some(true);
        }
        ui.spacing();
        ui.text("or join one by entering the host's IP address");
        ui.set_next_item_width(-1.0);
        let enter = ui
            .input_text("##address", &mut self.address)
            .hint("192.168.1.20")
            .enter_returns_true(true)
            .build();
        if ui.button_with_size("Join", [-1.0, 32.0]) || enter {
            action = Some(false);
        }
        if let Some(host) = action {
            self.error = self.start(host).err().unwrap_or_default();
        }
        if !self.error.is_empty() {
            ui.spacing();
            wrapped(ui, RED, &self.error);
        }
    }

    fn draw_call(&mut self, ui: &Ui) {
        let Some(call) = &self.call else { return };
        let shared = &call.shared;

        if call.server.is_some() {
            ui.text("Hosting. Others can join at:");
            for ip in &call.share {
                ui.text_colored(GREEN, ip);
            }
            if call.share.is_empty() {
                wrapped(ui, RED, "No network connection found.");
            }
        } else {
            ui.text(format!("Room at {}", self.address.trim()));
        }
        ui.separator();

        let mic_level = shared.mic_level.get();
        match &*lock(&shared.link) {
            Link::Waiting(message) => wrapped(ui, GREY, message),
            Link::Connected { my_id, members } => {
                for m in members {
                    let me = m.id == *my_id;
                    let level = if me {
                        mic_level
                    } else {
                        lock(&shared.speakers).get(&m.id).map_or(0.0, |s| s.level())
                    };
                    let (color, status) = if m.muted {
                        (RED, "muted")
                    } else if level > 0.03 {
                        (GREEN, "speaking")
                    } else {
                        (GREY, "")
                    };
                    let you = if me { " (you)" } else { "" };
                    ui.text_colored(color, format!("{}{you}  {status}", m.name));
                }
            }
        }
        ui.separator();

        let mut muted = shared.muted.load(Relaxed);
        if ui.checkbox("Mute", &mut muted) {
            shared.muted.store(muted, Relaxed);
        }
        ui.same_line();
        let mut deafened = shared.deafened.load(Relaxed);
        if ui.checkbox("Deafen", &mut deafened) {
            shared.deafened.store(deafened, Relaxed);
        }

        ui.progress_bar(mic_level.min(1.0)).size([-1.0, 6.0]).overlay_text("").build();
        let mut refresh = device_combo(ui, "Mic", &self.inputs, &mut lock(&shared.input));
        refresh |= device_combo(ui, "Output", &self.outputs, &mut lock(&shared.output));
        for (label, value) in [("Mic gain", &shared.mic_gain), ("Volume", &shared.volume)] {
            let mut percent = value.get() * 100.0;
            ui.set_next_item_width(-80.0);
            let format = NumericFormat::new("%.0f%%").expect("valid format");
            if ui.slider_config(label, 0.0, 300.0).display_format(format).build(&mut percent) {
                value.set(percent.clamp(0.0, 300.0) / 100.0);
            }
        }
        for error in [&shared.input_error, &shared.output_error] {
            if let Some(e) = &*lock(error) {
                wrapped(ui, RED, e);
            }
        }

        ui.spacing();
        let leave = ui.button_with_size("Leave", [-1.0, 32.0]);
        if refresh {
            (self.inputs, self.outputs) = audio::list_devices();
        }
        if leave {
            self.call = None;
        }
    }
}

impl Application for App {
    fn initialized(
        &mut self,
        context: &mut InitializedContext<'_>,
        _gpu: &mut GpuContext<'_>,
    ) -> Result<(), RunError> {
        // build.rs embeds assets/icon.ico as resource 1.
        let icon = |size: u32| Icon::from_resource(1, Some((size, size).into())).ok();
        let window = context.window();
        window.set_window_icon(icon(32));
        window.set_taskbar_icon(icon(256));
        Ok(())
    }

    fn frame(&mut self, context: &mut FrameContext<'_>) -> Result<(), RunError> {
        self.draw(context.ui());
        Ok(())
    }
}

fn wrapped(ui: &Ui, color: [f32; 4], text: &str) {
    let _color = ui.push_style_color(StyleColor::Text, color);
    ui.text_wrapped(text);
}

/// Returns true when the list was just opened, so the caller can refresh it.
fn device_combo(
    ui: &Ui,
    label: &str,
    devices: &DeviceList,
    selected: &mut Option<DeviceId>,
) -> bool {
    let preview = match selected {
        None => "Windows default",
        Some(id) => devices.iter().find(|(d, _)| d == id).map_or("Disconnected", |(_, n)| n),
    };
    ui.set_next_item_width(-80.0);
    let Some(_combo) = ui.begin_combo(label, preview) else { return false };
    let opened = ui.is_window_appearing();
    if ui.selectable("Windows default") {
        *selected = None;
    }
    for (i, (id, name)) in devices.iter().enumerate() {
        if ui.selectable(format!("{name}##{i}")) {
            *selected = Some(id.clone());
        }
    }
    opened
}

fn main() {
    let config = AppConfig {
        window_title: "Voice Chat".into(),
        window_size: (400.0, 480.0),
        clear_color: [0.06, 0.06, 0.06, 1.0],
        redraw: RedrawMode::WaitUntil { fps: 30.0 },
        theme: Some(Theme::Dark),
        wgpu: WgpuConfig {
            power_preference: dear_app::wgpu::PowerPreference::LowPower,
            // The downlevel default of 2048 is smaller than a 4K window.
            required_limits: dear_app::wgpu::Limits {
                max_texture_dimension_2d: 8192,
                ..dear_app::wgpu::Limits::downlevel_defaults()
            },
            ..WgpuConfig::from_preset(WgpuPreset::DownlevelCompatible)
        },
        ..AppConfig::default()
    };
    if let Err(e) = dear_app::run(config, App::new()) {
        show_fatal(&format!("Voice Chat could not start:\n{e}"));
        std::process::exit(1);
    }
}

/// Release builds have no console, so report startup failures in a message box.
fn show_fatal(text: &str) {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn MessageBoxW(owner: *const (), text: *const u16, title: *const u16, kind: u32) -> i32;
    }
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (text, title) = (wide(text), wide("Voice Chat"));
    // SAFETY: both strings are NUL-terminated and outlive the call.
    unsafe { MessageBoxW(std::ptr::null(), text.as_ptr(), title.as_ptr(), 0x10) };
}
