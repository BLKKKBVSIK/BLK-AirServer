use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText, Vec2};

use crate::airplay::AirPlayServer;
use crate::android::{self, AndroidOptions, AndroidSession};
use crate::audio::AudioEngine;
use crate::config::{self, ConnectionPolicy, SecurityMode, Settings};
use crate::recorder::RecorderHub;
use crate::state::{log_event, set_repaint_context, SharedState, SourceId, VideoFrame};

const ACCENT: Color32 = Color32::from_rgb(64, 156, 255);
const OK_GREEN: Color32 = Color32::from_rgb(52, 199, 89);
const WARN: Color32 = Color32::from_rgb(255, 159, 10);

#[derive(PartialEq, Eq, Clone, Copy)]
enum Panel {
    None,
    Settings,
    Android,
    Log,
}

pub struct App {
    settings: Arc<Mutex<Settings>>,
    draft: Settings,
    shared: SharedState,
    audio: Option<AudioEngine>,
    recorder: RecorderHub,
    airplay: Option<AirPlayServer>,
    android_sessions: HashMap<String, AndroidSession>,
    textures: HashMap<SourceId, (egui::TextureHandle, u64)>,
    cover_texture: Option<(egui::TextureHandle, u64)>,
    panel: Panel,
    fullscreen: bool,
    focused: Option<SourceId>,
    wifi_address: String,
    toast: Option<(String, Instant)>,
    hw_addr: [u8; 6],
    was_streaming: bool,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>, settings: Arc<Mutex<Settings>>, shared: SharedState) -> Self {
        set_repaint_context(cc.egui_ctx.clone());
        style(&cc.egui_ctx);
        let draft = settings.lock().unwrap().clone();
        let audio = match AudioEngine::start(draft.master_volume) {
            Ok(a) => Some(a),
            Err(err) => {
                log_event(&shared, format!("Audio output unavailable: {}", err));
                None
            }
        };
        let mut app = Self {
            settings,
            draft,
            shared,
            audio,
            recorder: RecorderHub::default(),
            airplay: None,
            android_sessions: HashMap::new(),
            textures: HashMap::new(),
            cover_texture: None,
            panel: Panel::None,
            fullscreen: false,
            focused: None,
            wifi_address: String::new(),
            toast: None,
            hw_addr: config::hardware_address(),
            was_streaming: false,
        };
        app.start_airplay();
        spawn_adb_watcher(Arc::clone(&app.shared));
        spawn_firewall_watcher(Arc::clone(&app.shared));
        app
    }

    fn start_airplay(&mut self) {
        if self.airplay.is_some() || !self.settings.lock().unwrap().airplay_enabled {
            return;
        }
        match AirPlayServer::start(
            Arc::clone(&self.settings),
            Arc::clone(&self.shared),
            self.audio.clone(),
            self.recorder.clone(),
            self.hw_addr,
        ) {
            Ok(server) => self.airplay = Some(server),
            Err(err) => {
                let msg = err.to_string();
                log_event(&self.shared, format!("AirPlay could not start: {}", msg));
                if let Ok(mut s) = self.shared.lock() {
                    s.airplay.error = Some(msg);
                }
            }
        }
    }

    fn stop_airplay(&mut self) {
        self.airplay = None;
    }

    fn apply_settings(&mut self) {
        let restart = {
            let current = self.settings.lock().unwrap();
            current.name != self.draft.name
                || current.width != self.draft.width
                || current.height != self.draft.height
                || current.fps != self.draft.fps
                || current.security != self.draft.security
                || current.password != self.draft.password
                || current.airplay_video_enabled != self.draft.airplay_video_enabled
                || current.airplay_enabled != self.draft.airplay_enabled
        };
        {
            let mut s = self.settings.lock().unwrap();
            *s = self.draft.clone();
            if let Err(err) = s.save() {
                log_event(&self.shared, format!("Could not save settings: {}", err));
            }
        }
        if let Some(a) = &self.audio {
            a.set_master_volume(self.draft.master_volume);
        }
        if restart {
            self.stop_airplay();
            self.start_airplay();
        }
        self.show_toast("Settings saved");
    }

    fn show_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
    }

    fn connect_android(&mut self, serial: String, model: String) {
        if self.android_sessions.contains_key(&serial) {
            return;
        }
        let options = {
            let s = self.settings.lock().unwrap();
            AndroidOptions {
                audio: s.android_audio,
                max_size: s.android_max_size,
                bit_rate_mbps: s.android_bit_rate_mbps,
            }
        };
        match AndroidSession::start(
            &serial,
            &model,
            options,
            Arc::clone(&self.shared),
            self.audio.clone(),
            self.recorder.clone(),
        ) {
            Ok(session) => {
                self.android_sessions.insert(serial, session);
            }
            Err(err) => {
                let msg = format!("{:#}", err);
                log_event(&self.shared, format!("Android: {}", msg));
                if let Ok(mut s) = self.shared.lock() {
                    s.android.error = Some(msg);
                }
            }
        }
    }

    fn toggle_recording(&mut self, source: Option<SourceId>, title: &str) {
        if let Some(path) = self.recorder.stop() {
            self.show_toast(format!("Recording saved to {}", path.display()));
            log_event(&self.shared, format!("Recording saved to {}", path.display()));
            return;
        }
        let Some(source) = source else {
            self.show_toast("Nothing to record yet");
            return;
        };
        let dir = self.settings.lock().unwrap().recordings_dir.clone();
        match self.recorder.start(source, &dir, title) {
            Ok(path) => {
                log_event(&self.shared, format!("Recording to {}", path.display()));
                self.show_toast("Recording started (it begins at the next keyframe)");
            }
            Err(err) => self.show_toast(format!("Could not record: {:#}", err)),
        }
    }

    fn screenshot(&mut self, source: Option<SourceId>, title: &str) {
        let frame = source.and_then(|s| crate::video::shared_frame(&self.shared, &s));
        let Some(frame) = frame else {
            self.show_toast("Nothing on screen to capture");
            return;
        };
        let dir = self.settings.lock().unwrap().screenshots_dir.clone();
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let safe: String = title
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let path = dir.join(format!("{}-{}.png", safe, stamp));
        let bytes: Vec<u8> = frame.image.pixels.iter().flat_map(|c| c.to_array()).collect();
        let result = image::RgbaImage::from_raw(frame.width as u32, frame.height as u32, bytes)
            .ok_or_else(|| anyhow::anyhow!("bad frame"))
            .and_then(|img| {
                std::fs::create_dir_all(&dir)?;
                img.save(&path)?;
                Ok(())
            });
        match result {
            Ok(()) => self.show_toast(format!("Screenshot saved to {}", path.display())),
            Err(err) => self.show_toast(format!("Screenshot failed: {}", err)),
        }
    }

    fn texture_for(&mut self, ctx: &egui::Context, source: &SourceId, frame: &VideoFrame) -> egui::TextureHandle {
        let needs_update = self
            .textures
            .get(source)
            .map(|(_, v)| *v != frame.version)
            .unwrap_or(true);
        if needs_update {
            let image = egui::ImageData::Color(Arc::clone(&frame.image));
            match self.textures.get_mut(source) {
                Some((tex, v)) => {
                    tex.set(image, egui::TextureOptions::LINEAR);
                    *v = frame.version;
                }
                None => {
                    let tex = ctx.load_texture(source.key(), image, egui::TextureOptions::LINEAR);
                    self.textures.insert(source.clone(), (tex, frame.version));
                }
            }
        }
        self.textures[source].0.clone()
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.recorder.stop();
        self.android_sessions.clear();
        self.airplay = None;
    }
}

fn style(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = Color32::from_rgb(22, 24, 29);
    visuals.window_fill = Color32::from_rgb(30, 33, 40);
    visuals.extreme_bg_color = Color32::from_rgb(12, 13, 16);
    visuals.selection.bg_fill = ACCENT;
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(50, 56, 68);
    ctx.set_visuals(visuals);
    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(10.0, 5.0);
    ctx.set_style(style);
}

fn spawn_adb_watcher(shared: SharedState) {
    std::thread::Builder::new()
        .name("adb-watcher".into())
        .spawn(move || loop {
            let adb = android::adb_path();
            let server = android::find_scrcpy_server();
            let devices = adb
                .as_deref()
                .map(|a| android::list_devices(a).unwrap_or_default())
                .unwrap_or_default();
            if let Ok(mut s) = shared.lock() {
                s.android.adb_path = adb;
                s.android.server_path = server.as_ref().map(|s| s.path.to_string_lossy().into_owned());
                s.android.server_version = server.map(|s| s.version);
                if s.android.devices != devices {
                    s.android.devices = devices;
                    crate::state::request_repaint();
                }
            }
            std::thread::sleep(Duration::from_secs(3));
        })
        .expect("spawn adb watcher");
}

/// Checks every few seconds whether a firewall blocks phones, so the warning
/// appears at startup and goes away once the firewall is fixed.
fn spawn_firewall_watcher(shared: SharedState) {
    std::thread::Builder::new()
        .name("firewall-watcher".into())
        .spawn(move || loop {
            let warning = crate::firewall::check();
            let changed = shared
                .lock()
                .map(|mut s| {
                    let changed = s.firewall != warning;
                    s.firewall = warning.clone();
                    changed
                })
                .unwrap_or(false);
            if changed {
                match &warning {
                    Some(w) => log_event(&shared, format!("{}. To fix it, run: {}", w.message(), w.command)),
                    None => log_event(&shared, "The firewall now lets devices on your network connect"),
                }
            }
            std::thread::sleep(Duration::from_secs(10));
        })
        .expect("spawn firewall watcher");
}

fn fmt_time(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    format!("{}:{:02}", s / 60, s % 60)
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.request_repaint_after(Duration::from_millis(500));

        let finished: Vec<String> = self
            .android_sessions
            .iter()
            .filter(|(_, s)| s.is_finished())
            .map(|(k, _)| k.clone())
            .collect();
        for serial in finished {
            self.android_sessions.remove(&serial);
        }

        let (streams, airplay, android_status, logs) = {
            let s = self.shared.lock().unwrap();
            let streams: Vec<(SourceId, String, Option<VideoFrame>, (f32, f32))> = s
                .streams
                .iter()
                .map(|(id, info)| (id.clone(), info.title.clone(), info.frame.clone(), (info.fps, info.decode_ms)))
                .collect();
            (streams, s.airplay.clone(), s.android.clone(), s.logs.iter().cloned().collect::<Vec<_>>())
        };

        self.textures.retain(|k, _| streams.iter().any(|(id, ..)| id == k));
        if let Some(f) = &self.focused {
            if !streams.iter().any(|(id, ..)| id == f) {
                self.focused = None;
            }
        }
        let streaming = streams.iter().any(|(_, _, f, _)| f.is_some());
        if streaming && !self.was_streaming && self.settings.lock().unwrap().fullscreen_on_connect && !self.fullscreen {
            self.fullscreen = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
        }
        self.was_streaming = streaming;

        let primary: Option<(SourceId, String)> = self
            .focused
            .clone()
            .and_then(|f| streams.iter().find(|(id, ..)| *id == f).map(|(id, t, ..)| (id.clone(), t.clone())))
            .or_else(|| streams.first().map(|(id, t, ..)| (id.clone(), t.clone())));

        let mut toggle_fullscreen = ctx.input(|i| i.key_pressed(egui::Key::F) && i.modifiers.command);
        if self.fullscreen && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            toggle_fullscreen = true;
        }

        if !self.fullscreen {
            egui::TopBottomPanel::top("top").show(ctx, |ui| {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let (dot, status) = if airplay.running {
                        (OK_GREEN, "Ready")
                    } else if airplay.error.is_some() {
                        (Color32::LIGHT_RED, "AirPlay error")
                    } else {
                        (Color32::GRAY, "Off")
                    };
                    let (rect, _) = ui.allocate_exact_size(Vec2::splat(14.0), egui::Sense::hover());
                    ui.painter().circle_filled(rect.center(), 5.0, dot);
                    ui.label(RichText::new(&self.settings.lock().unwrap().name).strong().size(16.0));
                    ui.label(RichText::new(status).color(Color32::GRAY));
                    if let Some(name) = &airplay.client_name {
                        ui.separator();
                        ui.label(RichText::new(format!("{} connected", name)).color(ACCENT));
                    }
                    if self.recorder.active().is_some() {
                        ui.separator();
                        ui.label(RichText::new("REC").color(Color32::RED).strong());
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        for (panel, label) in [(Panel::Log, "Log"), (Panel::Settings, "Settings"), (Panel::Android, "Android")] {
                            if ui.selectable_label(self.panel == panel, label).clicked() {
                                self.panel = if self.panel == panel { Panel::None } else { panel };
                            }
                        }
                        ui.separator();
                        if ui.button("Fullscreen").on_hover_text("Cmd+F, Esc to leave").clicked() {
                            toggle_fullscreen = true;
                        }
                        let title = primary.as_ref().map(|p| p.1.clone()).unwrap_or_default();
                        let rec_label = if self.recorder.active().is_some() { "Stop recording" } else { "Record" };
                        if ui.add_enabled(primary.is_some() || self.recorder.active().is_some(), egui::Button::new(rec_label)).clicked() {
                            self.toggle_recording(primary.as_ref().map(|p| p.0.clone()), &title);
                        }
                        if ui.add_enabled(primary.is_some(), egui::Button::new("Screenshot")).clicked() {
                            self.screenshot(primary.as_ref().map(|p| p.0.clone()), &title);
                        }
                        if airplay.connections > 0 {
                            if ui.button("Disconnect").on_hover_text("Disconnect the AirPlay device").clicked() {
                                if let Some(s) = &self.airplay {
                                    s.disconnect_all();
                                }
                            }
                        }
                    });
                });
                ui.add_space(4.0);
            });

            match self.panel {
                Panel::Settings => {
                    egui::SidePanel::right("settings").default_width(340.0).resizable(true).show(ctx, |ui| {
                        egui::ScrollArea::vertical().show(ui, |ui| self.settings_ui(ui));
                    });
                }
                Panel::Android => {
                    egui::SidePanel::right("android").default_width(320.0).resizable(true).show(ctx, |ui| {
                        self.android_ui(ui, &android_status);
                    });
                }
                Panel::Log => {
                    egui::TopBottomPanel::bottom("log").default_height(200.0).resizable(true).show(ctx, |ui| {
                        ui.horizontal(|ui| {
                            ui.strong("Activity log");
                            if ui.small_button("Clear").clicked() {
                                if let Ok(mut s) = self.shared.lock() {
                                    s.logs.clear();
                                }
                            }
                        });
                        egui::ScrollArea::vertical().stick_to_bottom(true).auto_shrink([false, false]).show(ui, |ui| {
                            for line in &logs {
                                ui.label(RichText::new(line).monospace().size(11.5));
                            }
                        });
                    });
                }
                Panel::None => {}
            }
        }

        if toggle_fullscreen {
            self.fullscreen = !self.fullscreen;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
        }

        let frame = egui::Frame::default().fill(Color32::BLACK);
        let overlay_names = self.settings.lock().unwrap().show_device_name_overlay;
        egui::CentralPanel::default().frame(frame).show(ctx, |ui| {
            let visible: Vec<_> = streams.iter().filter(|(_, _, f, _)| f.is_some()).cloned().collect();
            if visible.is_empty() {
                if airplay.now_playing.title.is_some() || airplay.now_playing.cover.is_some() || airplay.audio_format.is_some() {
                    self.now_playing_ui(ctx, ui, &airplay);
                } else {
                    self.idle_ui(ui, &airplay, streams.len());
                }
            } else {
                let tiles: Vec<_> = match &self.focused {
                    Some(f) => visible.iter().filter(|(id, ..)| id == f).cloned().collect(),
                    None => visible.clone(),
                };
                let avail = ui.available_rect_before_wrap();
                let n = tiles.len().max(1);
                let cols = (n as f32).sqrt().ceil() as usize;
                let rows = n.div_ceil(cols);
                let cell = Vec2::new(avail.width() / cols as f32, avail.height() / rows as f32);
                for (i, (id, title, frame, fps)) in tiles.iter().enumerate() {
                    let Some(frame) = frame else { continue };
                    let col = i % cols;
                    let row = i / cols;
                    let cell_rect = egui::Rect::from_min_size(
                        avail.min + Vec2::new(col as f32 * cell.x, row as f32 * cell.y),
                        cell,
                    );
                    let tex = self.texture_for(ctx, id, frame);
                    let size = Vec2::new(frame.width as f32, frame.height as f32);
                    let scale = (cell.x / size.x).min(cell.y / size.y);
                    let draw = egui::Rect::from_center_size(cell_rect.center(), size * scale);
                    let resp = ui.allocate_rect(cell_rect, egui::Sense::click());
                    ui.painter().image(
                        tex.id(),
                        draw,
                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        Color32::WHITE,
                    );
                    if resp.double_clicked() {
                        toggle_fullscreen = true;
                    } else if resp.clicked() && visible.len() > 1 {
                        self.focused = if self.focused.as_ref() == Some(id) { None } else { Some(id.clone()) };
                    }
                    if overlay_names && (resp.hovered() || !self.fullscreen) {
                        let text = format!("{}  ·  {}x{}  ·  {:.0} fps  ·  {:.1} ms", title, frame.width, frame.height, fps.0, fps.1);
                        let pos = draw.left_top() + Vec2::new(10.0, 10.0);
                        let galley = ui.painter().layout_no_wrap(text, egui::FontId::proportional(12.0), Color32::WHITE);
                        let bg = egui::Rect::from_min_size(pos - Vec2::new(6.0, 3.0), galley.size() + Vec2::new(12.0, 6.0));
                        ui.painter().rect_filled(bg, 6.0, Color32::from_black_alpha(150));
                        ui.painter().galley(pos, galley, Color32::WHITE);
                    }
                }
                if toggle_fullscreen {
                    self.fullscreen = !self.fullscreen;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
                }
            }
        });

        if let Some(pin) = &airplay.pin {
            egui::Area::new(egui::Id::new("pin"))
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    egui::Frame::popup(ui.style()).inner_margin(28.0).rounding(16.0).show(ui, |ui| {
                        ui.vertical_centered(|ui| {
                            ui.label(RichText::new("Enter this code on your device").size(18.0));
                            ui.add_space(8.0);
                            ui.label(RichText::new(pin).size(64.0).strong().monospace().color(ACCENT));
                        });
                    });
                });
            if airplay.mirroring || airplay.connections == 0 {
                if let Ok(mut s) = self.shared.lock() {
                    s.airplay.pin = None;
                }
            }
        }

        if let Some(pending) = &airplay.pending_client {
            let mut answer: Option<(bool, bool)> = None;
            egui::Window::new("Allow this device?")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    let name = if pending.name.is_empty() { &pending.model } else { &pending.name };
                    ui.label(format!("\"{}\" ({}) wants to share its screen.", name, pending.model));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Allow once").clicked() {
                            answer = Some((true, false));
                        }
                        if ui.button("Always allow").clicked() {
                            answer = Some((true, true));
                        }
                        if ui.button("Deny").clicked() {
                            answer = Some((false, true));
                        }
                    });
                });
            if let Some((allow, remember)) = answer {
                if remember {
                    let mut s = self.settings.lock().unwrap();
                    s.remember_device(config::KnownDevice {
                        device_id: pending.device_id.clone(),
                        name: pending.name.clone(),
                        model: pending.model.clone(),
                        allowed: allow,
                    });
                    let _ = s.save();
                    self.draft.known_devices = s.known_devices.clone();
                }
                let (lock, cvar) = &*pending.decision;
                *lock.lock().unwrap() = Some(allow);
                cvar.notify_all();
            }
        }

        if let Some((msg, at)) = &self.toast {
            if at.elapsed() < Duration::from_secs(4) {
                egui::Area::new(egui::Id::new("toast"))
                    .anchor(egui::Align2::CENTER_BOTTOM, Vec2::new(0.0, -24.0))
                    .show(ctx, |ui| {
                        egui::Frame::popup(ui.style()).rounding(10.0).show(ui, |ui| {
                            ui.label(msg);
                        });
                    });
            } else {
                self.toast = None;
            }
        }
    }
}

impl App {
    fn idle_ui(&mut self, ui: &mut egui::Ui, airplay: &crate::state::AirPlayStatus, pending_streams: usize) {
        let firewall = self.shared.lock().ok().and_then(|s| s.firewall.clone());
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() * 0.18).max(20.0));
            ui.label(RichText::new("Waiting for a device").size(28.0).strong().color(Color32::WHITE));
            ui.add_space(6.0);
            let name = self.settings.lock().unwrap().name.clone();
            if pending_streams > 0 {
                ui.label(RichText::new("Connecting to the video stream…").color(ACCENT));
            } else if let Some(err) = &airplay.error {
                ui.label(RichText::new(err).color(Color32::LIGHT_RED));
            } else {
                ui.label(RichText::new(format!("This computer appears as \"{}\"", name)).color(Color32::GRAY));
            }
            if let Some(warning) = &firewall {
                ui.add_space(16.0);
                egui::Frame::default()
                    .fill(Color32::from_rgb(60, 45, 10))
                    .rounding(8.0)
                    .inner_margin(12.0)
                    .show(ui, |ui| {
                        ui.set_max_width(560.0);
                        ui.vertical_centered(|ui| {
                            ui.label(RichText::new(warning.message()).color(Color32::from_rgb(255, 200, 90)));
                            ui.add_space(4.0);
                            ui.label("Let your network in by running this in a terminal:");
                            ui.add_space(4.0);
                            ui.label(RichText::new(&warning.command).monospace().color(Color32::WHITE));
                            ui.add_space(6.0);
                            if ui.button("Copy command").clicked() {
                                ui.ctx().copy_text(warning.command.clone());
                                self.show_toast("Command copied");
                            }
                        });
                    });
            }
            ui.add_space(28.0);
            ui.columns(2, |cols| {
                cols[0].vertical_centered(|ui| {
                    ui.label(RichText::new("iPhone · iPad · Mac").strong().size(16.0));
                    ui.add_space(6.0);
                    ui.label("1. Join the same Wi-Fi as this computer");
                    ui.label("2. Open Control Center");
                    ui.label("3. Tap Screen Mirroring");
                    ui.label(format!("4. Choose \"{}\"", name));
                });
                cols[1].vertical_centered(|ui| {
                    ui.label(RichText::new("Android").strong().size(16.0));
                    ui.add_space(6.0);
                    ui.label("1. Turn on USB debugging on the phone");
                    ui.label("2. Plug it in (or connect over Wi-Fi)");
                    ui.label("3. Open the Android panel above");
                    ui.label("4. Click Mirror next to your phone");
                });
            });
        });
    }

    fn now_playing_ui(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, airplay: &crate::state::AirPlayStatus) {
        let np = &airplay.now_playing;
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() * 0.12).max(10.0));
            if let Some(cover) = &np.cover {
                let needs = self.cover_texture.as_ref().map(|(_, v)| *v != cover.version).unwrap_or(true);
                if needs {
                    let img = egui::ImageData::Color(Arc::clone(&cover.image));
                    self.cover_texture = Some((ctx.load_texture("cover", img, egui::TextureOptions::LINEAR), cover.version));
                }
                if let Some((tex, _)) = &self.cover_texture {
                    let side = (ui.available_height() * 0.5).min(360.0);
                    ui.add(egui::Image::new((tex.id(), Vec2::splat(side))).rounding(12.0));
                }
            } else {
                ui.label(RichText::new("AirPlay audio").size(40.0).color(Color32::DARK_GRAY));
            }
            ui.add_space(16.0);
            ui.label(RichText::new(np.title.clone().unwrap_or_else(|| "AirPlay audio".into())).size(24.0).strong().color(Color32::WHITE));
            if let Some(artist) = &np.artist {
                ui.label(RichText::new(artist).size(16.0).color(Color32::LIGHT_GRAY));
            }
            if let Some(album) = &np.album {
                ui.label(RichText::new(album).color(Color32::GRAY));
            }
            if let (Some((elapsed, total)), Some(at)) = (np.progress, np.progress_at) {
                let now = (elapsed + at.elapsed().as_secs_f64()).min(total);
                ui.add_space(10.0);
                ui.add(egui::ProgressBar::new((now / total.max(1.0)) as f32).desired_width(320.0));
                ui.label(RichText::new(format!("{} / {}", fmt_time(now), fmt_time(total))).color(Color32::GRAY));
            }
            if let Some(fmt) = &airplay.audio_format {
                ui.add_space(6.0);
                ui.label(RichText::new(fmt).small().color(Color32::DARK_GRAY));
            }
        });
    }

    fn android_ui(&mut self, ui: &mut egui::Ui, status: &crate::state::AndroidStatus) {
        ui.heading("Android phones");
        ui.add_space(4.0);
        if status.adb_path.is_none() {
            ui.colored_label(WARN, "adb is not installed.");
            ui.label("Install it, then reopen this panel:");
            ui.code("brew install android-platform-tools");
            return;
        }
        match (&status.server_path, &status.server_version) {
            (Some(_), Some(v)) => {
                ui.label(RichText::new(format!("Screen server: scrcpy {}", v)).small().color(Color32::GRAY));
            }
            _ => {
                ui.colored_label(WARN, "The Android screen server (scrcpy) is not installed.");
                ui.label("Install it, then reopen this panel:");
                ui.code("brew install scrcpy");
            }
        }
        ui.separator();
        if status.devices.is_empty() {
            ui.label("No phone found. Plug one in with USB debugging turned on.");
        }
        let mut connect: Option<(String, String)> = None;
        let mut disconnect: Option<String> = None;
        let mut wifi: Option<String> = None;
        for dev in &status.devices {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(RichText::new(&dev.model).strong());
                    ui.label(RichText::new(&dev.serial).small().color(Color32::GRAY));
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    match dev.state.as_str() {
                        "device" => {
                            if self.android_sessions.contains_key(&dev.serial) {
                                if ui.button("Stop").clicked() {
                                    disconnect = Some(dev.serial.clone());
                                }
                            } else {
                                let ready = status.server_path.is_some();
                                if ui.add_enabled(ready, egui::Button::new("Mirror")).clicked() {
                                    connect = Some((dev.serial.clone(), dev.model.clone()));
                                }
                                if !dev.serial.contains(':') && ui.small_button("Wi-Fi").on_hover_text("Switch this phone to wireless debugging").clicked() {
                                    wifi = Some(dev.serial.clone());
                                }
                            }
                        }
                        "unauthorized" => {
                            ui.colored_label(WARN, "Tap Allow on the phone");
                        }
                        other => {
                            ui.label(other);
                        }
                    }
                });
            });
            ui.separator();
        }
        ui.add_space(6.0);
        ui.label("Connect over Wi-Fi (phone IP address):");
        ui.horizontal(|ui| {
            ui.add(egui::TextEdit::singleline(&mut self.wifi_address).hint_text("192.168.1.42:5555").desired_width(170.0));
            if ui.button("Connect").clicked() && !self.wifi_address.trim().is_empty() {
                if let Some(adb) = &status.adb_path {
                    match android::connect_wifi(adb, self.wifi_address.trim()) {
                        Ok(msg) => self.show_toast(msg),
                        Err(err) => self.show_toast(format!("{}", err)),
                    }
                }
            }
        });
        if let Some(err) = &status.error {
            ui.add_space(6.0);
            ui.colored_label(Color32::LIGHT_RED, err);
        }

        if let Some((serial, model)) = connect {
            if let Ok(mut s) = self.shared.lock() {
                s.android.error = None;
            }
            self.connect_android(serial, model);
        }
        if let Some(serial) = disconnect {
            self.android_sessions.remove(&serial);
        }
        if let (Some(serial), Some(adb)) = (wifi, status.adb_path.clone()) {
            match android::enable_wifi_debugging(&adb, &serial) {
                Ok(addr) => {
                    self.wifi_address = addr.clone();
                    self.show_toast(format!("Unplug the phone, then click Connect for {}", addr));
                }
                Err(err) => self.show_toast(format!("{}", err)),
            }
        }
    }

    fn settings_ui(&mut self, ui: &mut egui::Ui) {
        let d = &mut self.draft;
        ui.heading("Receiver");
        ui.label("Name shown on your devices");
        ui.text_edit_singleline(&mut d.name);
        ui.checkbox(&mut d.airplay_enabled, "Accept AirPlay (iPhone, iPad, Mac)");
        ui.checkbox(&mut d.airplay_video_enabled, "Play AirPlay videos from apps (uses ffplay, experimental)");

        ui.add_space(8.0);
        ui.heading("Display");
        ui.horizontal(|ui| {
            ui.label("Quality");
            egui::ComboBox::from_id_salt("res")
                .selected_text(format!("{}x{}", d.width, d.height))
                .show_ui(ui, |ui| {
                    for (w, h, label) in [(1280, 720, "720p"), (1920, 1080, "1080p"), (2560, 1440, "1440p"), (3840, 2160, "4K")] {
                        if ui.selectable_label(d.width == w && d.height == h, format!("{} ({}x{})", label, w, h)).clicked() {
                            d.width = w;
                            d.height = h;
                        }
                    }
                });
        });
        ui.horizontal(|ui| {
            ui.label("Frame rate");
            for fps in [30, 60] {
                ui.selectable_value(&mut d.fps, fps, format!("{} fps", fps));
            }
        });
        ui.checkbox(&mut d.fullscreen_on_connect, "Go fullscreen when a device connects");
        ui.checkbox(&mut d.show_device_name_overlay, "Show device name on the video");

        ui.add_space(8.0);
        ui.heading("Security");
        egui::ComboBox::from_id_salt("security")
            .selected_text(d.security.label())
            .width(260.0)
            .show_ui(ui, |ui| {
                for mode in SecurityMode::ALL {
                    ui.selectable_value(&mut d.security, mode, mode.label());
                }
            });
        if d.security == SecurityMode::Password {
            ui.horizontal(|ui| {
                ui.label("Password");
                ui.add(egui::TextEdit::singleline(&mut d.password).password(true));
            });
        }
        egui::ComboBox::from_id_salt("policy")
            .selected_text(d.connection_policy.label())
            .width(260.0)
            .show_ui(ui, |ui| {
                for p in ConnectionPolicy::ALL {
                    ui.selectable_value(&mut d.connection_policy, p, p.label());
                }
            });
        if !d.known_devices.is_empty() {
            ui.label(RichText::new("Devices that have connected").small().color(Color32::GRAY));
            let mut forget = None;
            for (i, dev) in d.known_devices.iter_mut().enumerate() {
                ui.horizontal(|ui| {
                    let name = if dev.name.is_empty() { dev.model.clone() } else { dev.name.clone() };
                    ui.checkbox(&mut dev.allowed, name).on_hover_text(&dev.device_id);
                    if ui.small_button("Forget").clicked() {
                        forget = Some(i);
                    }
                });
            }
            if let Some(i) = forget {
                d.known_devices.remove(i);
            }
        }

        ui.add_space(8.0);
        ui.heading("Audio");
        ui.checkbox(&mut d.audio_enabled, "Play sound from AirPlay devices");
        ui.checkbox(&mut d.android_audio, "Play sound from Android phones (Android 11+)");
        ui.horizontal(|ui| {
            ui.label("Volume");
            ui.add(egui::Slider::new(&mut d.master_volume, 0.0..=1.5).show_value(false));
        });

        ui.add_space(8.0);
        ui.heading("Android");
        ui.horizontal(|ui| {
            ui.label("Max size");
            ui.add(egui::DragValue::new(&mut d.android_max_size).range(480..=3840).suffix(" px"));
        });
        ui.horizontal(|ui| {
            ui.label("Bit rate");
            ui.add(egui::DragValue::new(&mut d.android_bit_rate_mbps).range(1..=40).suffix(" Mbps"));
        });

        ui.add_space(8.0);
        ui.heading("Files");
        ui.label(RichText::new(format!("Recordings: {}", d.recordings_dir.display())).small());
        ui.label(RichText::new(format!("Screenshots: {}", d.screenshots_dir.display())).small());

        ui.add_space(12.0);
        if ui.add(egui::Button::new(RichText::new("Save settings").strong()).fill(ACCENT)).clicked() {
            self.apply_settings();
        }
        ui.label(RichText::new("Saving restarts the receiver if the name, quality or security changed.").small().color(Color32::GRAY));
    }
}

pub fn run_gui(settings: Arc<Mutex<Settings>>, shared: SharedState) -> anyhow::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1100.0, 720.0])
            .with_min_inner_size([640.0, 420.0])
            .with_title("BLK AirServer"),
        ..Default::default()
    };
    eframe::run_native(
        "BLK AirServer",
        options,
        Box::new(move |cc| Ok(Box::new(App::new(cc, settings, shared)))),
    )
    .map_err(|err| anyhow::anyhow!("GUI error: {}", err))
}
