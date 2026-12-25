use super::settings::{self, Outcome};
use crate::audio::{capture, input, output};
use crate::config::{AppMode, Config};
use crate::engine::{Engine, Health, Summary};
use crate::platform::startup;
use eframe::egui::{self, Color32, RichText, ViewportCommand};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const FULL_WIDTH: f32 = 340.0;

/// Shared with the tray, which must be able to stop the stream while the window sleeps.
type SharedEngine = Arc<Mutex<Option<Engine>>>;
/// Settings changed but not saved yet, for the tray too.
type Unsaved = Arc<Mutex<Option<Config>>>;

pub struct App {
    config: Config,
    mode: AppMode,
    engine: SharedEngine,
    /// Why starting failed.
    error: Option<String>,
    /// Why the login item could not be changed.
    login_error: Option<String>,
    capture_devices: DeviceList,
    output_devices: DeviceList,
    microphones: DeviceList,
    /// Edited copy while the settings window is open.
    settings: Option<Config>,
    rate: PacketRate,
    level: f32,
    microphone_level: f32,
    #[cfg(windows)]
    tray: Option<crate::platform::tray::Tray>,
    start_minimized: bool,
    unsaved_since: Option<Instant>,
    unsaved: Unsaved,
    store: fn(&Config) -> anyhow::Result<()>,
    set_login_item: fn(bool) -> anyhow::Result<()>,
}

impl App {
    /// `store` saves the settings.
    pub fn new(
        ctx: &egui::Context,
        mut config: Config,
        start_minimized: bool,
        store: fn(&Config) -> anyhow::Result<()>,
    ) -> Self {
        ctx.set_visuals(egui::Visuals::dark());
        let capture_devices = DeviceList::new(|| capture::system().devices());
        let migrated = config.migrate_device_index(&capture_devices.names);
        let mode = config.mode();
        let mut app = Self {
            mode,
            engine: SharedEngine::default(),
            error: None,
            login_error: None,
            capture_devices,
            output_devices: DeviceList::new(|| output::system().devices()),
            microphones: DeviceList::new(|| input::system().devices()),
            settings: None,
            rate: PacketRate::default(),
            level: 0.0,
            microphone_level: 0.0,
            #[cfg(windows)]
            tray: None,
            start_minimized,
            unsaved_since: migrated.then(Instant::now),
            unsaved: Unsaved::default(),
            set_login_item: startup::set_enabled,
            config,
            store,
        };
        let auto_start = match mode {
            AppMode::Server => app.config.auto_start_server,
            AppMode::Client => app.config.auto_start_client,
        };
        if auto_start {
            app.start();
        }
        app
    }

    #[cfg(windows)]
    pub fn add_tray(&mut self, ctx: &egui::Context) {
        let ctx = ctx.clone();
        let on_show = move || {
            ctx.send_viewport_cmd(ViewportCommand::Visible(true));
            ctx.request_repaint();
        };
        let quit = self.quitter();
        let on_quit = move || {
            // The window may be unable to close while hidden, so `on_exit` would not run.
            quit();
            std::process::exit(0);
        };
        match crate::platform::tray::Tray::new(super::TITLE, on_show, on_quit) {
            Ok(tray) => self.tray = Some(tray),
            Err(e) => log::warn!("No tray icon: {e}"),
        }
    }

    /// Saves what is not saved yet and stops, as tray Quit does before it ends the process.
    pub fn quitter(&self) -> impl Fn() + Send + Sync + 'static {
        let (engine, unsaved, store) = (self.engine.clone(), self.unsaved.clone(), self.store);
        move || {
            if let Some(config) = lock(&unsaved).take() {
                if let Err(e) = store(&config) {
                    log::error!("Cannot save the settings: {e:#}");
                }
            }
            // Says goodbye to the other side.
            drop(lock(&engine).take());
        }
    }

    /// Replaces the function that adds or removes the login item.
    pub fn set_login_item(&mut self, set: fn(bool) -> anyhow::Result<()>) {
        self.set_login_item = set;
    }

    fn is_running(&self) -> bool {
        lock(&self.engine).is_some()
    }

    fn start(&mut self) {
        self.save();
        self.rate = PacketRate::default();
        match Engine::start(self.mode, &self.config) {
            Ok(engine) => {
                *lock(&self.engine) = Some(engine);
                self.error = None;
            }
            Err(e) => self.error = Some(format!("{e:#}")),
        }
    }

    fn stop(&mut self) {
        // Starting again is a new session; do not carry microphone consent over.
        if self.config.send_microphone {
            self.config.send_microphone = false;
            self.changed();
        }
        let engine = lock(&self.engine).take();
        // Closing a Bluetooth device can take a moment.
        std::thread::spawn(move || drop(engine));
        self.error = None;
    }

    /// Applies a changed setting at once and saves it shortly after.
    fn changed(&mut self) {
        if let Some(engine) = &*lock(&self.engine) {
            engine.update(&self.config);
        }
        self.unsaved_since.get_or_insert_with(Instant::now);
        *lock(&self.unsaved) = Some(self.config.clone());
    }

    fn save(&mut self) {
        self.unsaved_since = None;
        *lock(&self.unsaved) = None;
        if let Err(e) = (self.store)(&self.config) {
            log::error!("Cannot save the settings: {e:#}");
        }
    }

    /// Out of the way: into the tray where there is one, otherwise into the task bar or Dock.
    fn hide(&self, ctx: &egui::Context) {
        #[cfg(windows)]
        if self.tray.is_some() {
            ctx.send_viewport_cmd(ViewportCommand::Visible(false));
            return;
        }
        ctx.send_viewport_cmd(ViewportCommand::Minimized(true));
    }
}

fn lock<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(|e| e.into_inner())
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.draw(ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.save();
        drop(lock(&self.engine).take());
    }
}

impl App {
    pub fn draw(&mut self, ctx: &egui::Context) {
        if std::mem::take(&mut self.start_minimized) {
            self.hide(ctx);
        }
        if self.unsaved_since.is_some_and(|t| t.elapsed() > Duration::from_secs(1)) {
            self.save();
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.heading("🔊 AudioSender");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(format!("v{}", env!("CARGO_PKG_VERSION")));
                });
            });
            ui.add_space(10.0);
            section(ui, |ui| self.mode_row(ui));
            ui.add_space(10.0);
            section(ui, |ui| self.device_rows(ui));
            ui.add_space(10.0);
            section(ui, |ui| self.status_rows(ui));
            ui.add_space(15.0);
            self.buttons(ui);
            ui.add_space(15.0);
            help(ui);
        });
        self.settings_window(ctx);

        ctx.request_repaint_after(self.repaint_interval(ctx));
    }

    /// Drawing costs processor time that a game could use, so do it only as often as it helps.
    fn repaint_interval(&self, ctx: &egui::Context) -> Duration {
        let (focused, minimized) =
            ctx.input(|i| (i.focused, i.viewport().minimized.unwrap_or(false)));
        Duration::from_millis(match (self.is_running(), focused, minimized) {
            (_, _, true) => 2000,
            (true, true, _) => 50,
            (true, false, _) => 250,
            (false, ..) => 1000,
        })
    }

    fn mode_row(&mut self, ui: &mut egui::Ui) {
        let idle = !self.is_running();
        ui.horizontal(|ui| {
            ui.label("Mode:");
            ui.add_space(10.0);
            let before = self.mode;
            ui.add_enabled_ui(idle && capture::SUPPORTED, |ui| {
                ui.radio_value(&mut self.mode, AppMode::Server, "📡 Server")
                    .on_disabled_hover_text(if capture::SUPPORTED {
                        "Stop first to change the mode"
                    } else {
                        "Sending is only possible from Windows so far"
                    });
            });
            ui.add_space(5.0);
            ui.add_enabled_ui(idle, |ui| {
                ui.radio_value(&mut self.mode, AppMode::Client, "🎧 Client");
            });
            if self.mode != before {
                self.config.send_microphone = false;
                self.config.last_mode = self.mode;
                self.changed();
            }
        });
    }

    fn device_rows(&mut self, ui: &mut egui::Ui) {
        let mut changed = false;
        match self.mode {
            AppMode::Server => {
                ui.label("Audio Device:");
                changed |= self.capture_devices.combo(
                    ui,
                    "capture",
                    SYSTEM_DEFAULT,
                    &mut self.config.capture_device,
                );
            }
            AppMode::Client => {
                let idle = !self.is_running();
                ui.horizontal(|ui| {
                    ui.label("Server IP:");
                    let field = egui::TextEdit::singleline(&mut self.config.last_server_ip)
                        .desired_width(200.0)
                        .hint_text("Auto-discover or enter IP");
                    if ui.add_enabled(idle, field).changed() {
                        self.config.send_microphone = false;
                        changed = true;
                    }
                });
                ui.add_space(8.0);
                ui.label("Output Device:");
                changed |= self.output_devices.combo(
                    ui,
                    "output",
                    SYSTEM_DEFAULT,
                    &mut self.config.output_device,
                );
                ui.add_space(8.0);
                changed |= ui
                    .checkbox(&mut self.config.send_microphone, "🎤 Send microphone")
                    .on_hover_text(
                        "For voice chat on the other computer. It arrives there as the \
                         microphone \"CABLE Output\" (VB-CABLE). You must turn it on again \
                         after a reconnect.",
                    )
                    .changed();
                changed |= self.microphones.combo(
                    ui,
                    "microphone",
                    "Automatic (built-in if there is one)",
                    &mut self.config.microphone_device,
                );
            }
        }
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.label("Volume:");
            let volume = match self.mode {
                AppMode::Server => &mut self.config.send_volume,
                AppMode::Client => &mut self.config.last_volume,
            };
            changed |= ui.add(egui::Slider::new(volume, 0.0..=1.0).show_value(false)).changed();
            ui.label(format!("{:.0}%", *volume * 100.0));
        });
        if changed {
            self.changed();
        }
    }

    fn status_rows(&mut self, ui: &mut egui::Ui) {
        let (summary, peak, microphone_peak) = match &*lock(&self.engine) {
            Some(e) => (Some(e.summary()), e.take_peak(), e.take_microphone_peak()),
            None => (None, 0.0, 0.0),
        };
        // Falls gradually, so that short sounds remain visible.
        self.level = peak.max(self.level * 0.8);
        self.microphone_level = microphone_peak.max(self.microphone_level * 0.8);
        ui.horizontal(|ui| {
            ui.label("Level:");
            level_meter(ui, self.level);
        });
        if self.mode == AppMode::Client && self.config.send_microphone {
            ui.horizontal(|ui| {
                ui.label("Mic:");
                ui.add_space(9.0);
                level_meter(ui, self.microphone_level);
            });
        }
        ui.add_space(8.0);

        let error = self.error.as_ref().or(self.login_error.as_ref());
        let (color, text) = match (error, &summary) {
            (Some(e), _) => (Color32::RED, e.as_str()),
            (None, None) => (Color32::GRAY, "Ready"),
            (None, Some(s)) => (
                match s.health {
                    Health::Good => Color32::GREEN,
                    Health::Waiting => Color32::YELLOW,
                    Health::Problem => Color32::RED,
                },
                s.status.as_str(),
            ),
        };
        ui.horizontal_wrapped(|ui| {
            // Painted, because the font has no such character.
            let (dot, _) = ui.allocate_exact_size(egui::vec2(12.0, 16.0), egui::Sense::hover());
            ui.painter().circle_filled(dot.center(), 5.0, color);
            ui.label(RichText::new(text).size(13.0));
        });
        if let Some(summary) = summary {
            self.statistics(ui, &summary);
        }
    }

    fn statistics(&mut self, ui: &mut egui::Ui, summary: &Summary) {
        ui.add_space(4.0);
        let rate = self.rate.update(summary.packets);
        ui.horizontal(|ui| {
            ui.label(format!("📦 {rate:.0}/s"));
            ui.separator();
            let arrow = if self.mode == AppMode::Server { "📤" } else { "📥" };
            ui.label(format!("{arrow} {:.1} MB", summary.bytes as f64 / 1_048_576.0));
        });
        for line in &summary.details {
            ui.add(egui::Label::new(RichText::new(line).size(12.0)).truncate());
        }
    }

    fn buttons(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let running = self.is_running();
            let (text, color) = match running {
                true => ("⏹ STOP", Color32::from_rgb(200, 50, 50)),
                false => ("▶ START", Color32::from_rgb(50, 150, 50)),
            };
            let button = egui::Button::new(RichText::new(text).size(16.0).strong()).fill(color);
            if ui.add_sized([100.0, 40.0], button).clicked() {
                match running {
                    true => self.stop(),
                    false => self.start(),
                }
            }
            ui.add_space(8.0);
            let button = egui::Button::new(RichText::new("⚙ Settings").size(14.0));
            if ui.add_sized([90.0, 40.0], button).clicked() {
                self.settings = Some(self.config.clone());
            }
            if cfg!(windows) {
                ui.add_space(8.0);
                let button = egui::Button::new(RichText::new("🗕 Hide").size(14.0));
                if ui.add_sized([100.0, 40.0], button).clicked() {
                    self.hide(ui.ctx());
                }
            }
        });
    }

    fn settings_window(&mut self, ctx: &egui::Context) {
        let Some(edited) = &mut self.settings else { return };
        match settings::show(ctx, edited, self.mode, &mut self.output_devices) {
            Outcome::Open => {}
            Outcome::Cancel => self.settings = None,
            Outcome::Save => {
                let login_changed = edited.start_with_windows != self.config.start_with_windows;
                // The main window stays usable meanwhile; its own controls win.
                let edited = Config {
                    last_mode: self.config.last_mode,
                    capture_device: self.config.capture_device.take(),
                    output_device: self.config.output_device.take(),
                    send_microphone: self.config.send_microphone,
                    microphone_device: self.config.microphone_device.take(),
                    last_server_ip: std::mem::take(&mut self.config.last_server_ip),
                    send_volume: self.config.send_volume,
                    last_volume: self.config.last_volume,
                    ..edited.clone()
                };
                // As loading would make them, so that what is shown is what applies.
                self.config = edited.limited();
                self.settings = None;
                if login_changed {
                    self.login_error = (self.set_login_item)(self.config.start_with_windows)
                        .err()
                        .map(|e| format!("Cannot change the login item: {e:#}"));
                    if self.login_error.is_some() {
                        self.config.start_with_windows ^= true;
                    }
                }
                self.changed();
                self.save();
            }
        }
    }
}

fn section(ui: &mut egui::Ui, content: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(ui.visuals().extreme_bg_color)
        .corner_radius(8.0)
        .inner_margin(12.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            content(ui);
        });
}

fn level_meter(ui: &mut egui::Ui, level: f32) {
    let size = egui::vec2(300.0, 16.0);
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    ui.painter().rect_filled(rect, 4.0, Color32::from_gray(40));
    let color = match level {
        l if l < 0.7 => Color32::from_rgb(0, 200, 100),
        l if l < 0.9 => Color32::from_rgb(255, 200, 0),
        _ => Color32::from_rgb(255, 50, 50),
    };
    let filled = egui::vec2(size.x * level.clamp(0.0, 1.0), size.y);
    if filled.x > 0.5 {
        ui.painter().rect_filled(egui::Rect::from_min_size(rect.min, filled), 4.0, color);
    }
}

fn help(ui: &mut egui::Ui) {
    ui.collapsing("ℹ Help", |ui| {
        ui.label("• Server: Stream audio FROM this computer");
        ui.label("• Client: Receive audio ON this computer");
        ui.label("• Microphone: the client's arrives on the server as \"CABLE Output\"");
        ui.add_space(4.0);
        if cfg!(windows) {
            ui.label("💡 Use tray icon to restore hidden window");
        }
        if cfg!(target_os = "macos") {
            ui.label(
                "💡 If nothing is found, allow AudioSender in System Settings > \
                 Privacy & Security > Local Network",
            );
            ui.label(
                "💡 If the Mic meter stays empty, allow AudioSender in System Settings > \
                 Privacy & Security > Microphone",
            );
        }
    });
}

// ---- Device lists ----------------------------------------------------------------------------

const SYSTEM_DEFAULT: &str = "System default";

pub(crate) struct DeviceList {
    names: Vec<String>,
    list: fn() -> anyhow::Result<Vec<String>>,
    was_open: bool,
}

impl DeviceList {
    fn new(list: fn() -> anyhow::Result<Vec<String>>) -> Self {
        Self { names: list().unwrap_or_default(), list, was_open: false }
    }

    /// Lets the user pick a device, or `default`. Returns whether the choice changed.
    pub(crate) fn combo(
        &mut self,
        ui: &mut egui::Ui,
        id: &str,
        default: &str,
        choice: &mut Option<String>,
    ) -> bool {
        let before = choice.clone();
        let text = match &*choice {
            None => default.to_owned(),
            Some(name) if self.names.contains(name) => name.clone(),
            Some(name) => format!("{name} (not connected)"),
        };
        let combo = egui::ComboBox::from_id_salt(id)
            .width(FULL_WIDTH)
            .truncate()
            .selected_text(&text)
            .show_ui(ui, |ui| {
                if !self.was_open {
                    // Devices come and go, headphones in particular.
                    self.names = (self.list)().unwrap_or_default();
                }
                ui.selectable_value(choice, None, default);
                for name in &self.names {
                    ui.selectable_value(choice, Some(name.clone()), name);
                }
            });
        let kind = egui::WidgetType::ComboBox;
        combo.response.widget_info(|| egui::WidgetInfo::labeled(kind, true, &text));
        self.was_open = combo.inner.is_some();
        *choice != before
    }
}

// ---- Packets per second ------------------------------------------------------------------------

#[derive(Default)]
struct PacketRate {
    last: Option<(Instant, u64)>,
    rate: f64,
}

impl PacketRate {
    fn update(&mut self, packets: u64) -> f64 {
        let now = Instant::now();
        match self.last {
            Some((then, before)) => {
                let elapsed = now - then;
                if elapsed >= Duration::from_secs(1) {
                    self.rate = packets.saturating_sub(before) as f64 / elapsed.as_secs_f64();
                    self.last = Some((now, packets));
                }
            }
            None => self.last = Some((now, packets)),
        }
        self.rate
    }
}
