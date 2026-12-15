//! The settings window: edits the config file with egui.
//!
//! The form state and its conversion to `Settings` do not need a window, so
//! they are kept apart from the drawing code and tested on their own.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use eframe::egui;

use crate::config::{self, Mode, RATES_HZ, RawConfig, Settings};
use crate::log_view;
use crate::tray::icon;

pub const TITLE: &str = "synergy-middle settings";

pub const UPSTREAM_HELP: &str =
    "Your Synergy server (the computer the mouse is plugged into), as HOST:PORT.";
pub const LISTEN_HELP: &str =
    "Where the local Synergy client connects, as IP:PORT. Point the client's server address here.";
pub const POLLING_RATE_HELP: &str = "Most cursor moves per second passed to the client. \
     Of the moves in between only the newest is sent.";
/// Describes adaptive mode with the numbers `adapt` actually uses.
pub fn adaptive_help() -> String {
    use crate::adapt::{MAX_DROP, MIN_DROP, RAISE, TICK, VERDICT_EVERY};
    format!(
        "Finds the Synergy client and the desktop it feeds by itself (Linux). Measures the \
         backlog every {} ms and decides after every {} s of cursor motion: a backlog lowers the \
         rate by {}-{}%, none raises it by {}%. Any whole Hz between min and max can be used.",
        TICK.as_millis(),
        VERDICT_EVERY.as_secs_f64(),
        (MIN_DROP * 100.0).round(),
        (MAX_DROP * 100.0).round(),
        (RAISE * 100.0).round()
    )
}
pub const FIXED_HELP: &str = "Always uses polling_rate.";
pub const RANGE_HELP: &str = "The range adaptive mode moves within, in whole Hz.";
pub const SMOOTHING_LABEL: &str = "Smooth out network jitter";
pub const SMOOTHING_HELP: &str = "Spreads moves the network delivers bunched up evenly over the \
     ticks instead of sending only the newest. Only while moves come bunched is the cursor held \
     back, by up to two ticks (2 ms at 1000 Hz); while they come evenly there is no delay.";
pub const CLIPBOARD_LABEL: &str = "Share the clipboard";
pub const CLIPBOARD_HELP: &str = "Text, HTML and images, both ways, through the desktop portal; \
     the server's size limit applies. The desktop asks once for permission. Files are not shared.";
pub const SAVED: &str = "Saved - applied by the running relay within a second";
pub const CHANGED_ON_DISK: &str = "The config file changed on disk while you were editing. \
     Reload takes its values and drops your edits; Overwrite saves yours over it.";
pub const RELOAD_LABEL: &str = "Reload";
pub const OVERWRITE_LABEL: &str = "Overwrite";
/// How often the config file is looked at for changes made elsewhere.
pub const DISK_CHECK_EVERY: Duration = Duration::from_millis(500);
pub const UPSTREAM_REQUIRED: &str = "upstream is required: the Synergy server as HOST:PORT";
pub const QUIT_RELAY_LABEL: &str = "Quit synergy-middle";
/// Set by the relay on the settings window it starts; the window then
/// offers `QUIT_RELAY_LABEL`.
pub const FROM_RELAY_ENV: &str = "SYNERGY_MIDDLE_FROM_RELAY";
/// The settings window exits with this when `QUIT_RELAY_LABEL` was used,
/// and the relay that started it stops.
pub const QUIT_RELAY_EXIT: u8 = 3;

/// Modes this build can run.
pub fn modes() -> &'static [Mode] {
    if cfg!(windows) {
        &[Mode::Fixed]
    } else {
        &[Mode::Adaptive, Mode::Fixed]
    }
}

fn default_mode() -> Mode {
    modes()[0]
}

/// What the window edits. `min_polling_rate` and `max_polling_rate` keep
/// their values while the mode is fixed so switching back restores them,
/// but they are not part of the saved settings then.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Form {
    pub upstream: String,
    pub listen: String,
    pub mode: Mode,
    pub polling_rate: u32,
    pub min_polling_rate: u32,
    pub max_polling_rate: u32,
    pub smoothing: bool,
    pub clipboard: bool,
}

impl Default for Form {
    fn default() -> Self {
        Form {
            upstream: String::new(),
            listen: config::DEFAULT_LISTEN.to_string(),
            mode: default_mode(),
            polling_rate: config::DEFAULT_POLLING_RATE,
            min_polling_rate: config::DEFAULT_MIN_POLLING_RATE,
            max_polling_rate: config::DEFAULT_MAX_POLLING_RATE,
            smoothing: config::DEFAULT_SMOOTHING,
            clipboard: config::DEFAULT_CLIPBOARD,
        }
    }
}

impl Form {
    pub fn from_settings(s: &Settings) -> Self {
        Form {
            upstream: s.upstream.clone(),
            listen: s.listen.to_string(),
            mode: s.mode,
            polling_rate: s.polling_rate,
            min_polling_rate: s.min_polling_rate,
            max_polling_rate: s.max_polling_rate,
            smoothing: s.smoothing,
            clipboard: s.clipboard,
        }
    }

    /// Takes every value of a file that did not pass `config::resolve`
    /// that can be shown, and the default for the rest.
    pub fn from_raw(raw: &RawConfig) -> Self {
        let d = Form::default();
        let mode = match raw.mode.as_deref() {
            Some("adaptive") if modes().contains(&Mode::Adaptive) => Mode::Adaptive,
            Some("fixed") => Mode::Fixed,
            _ => d.mode,
        };
        Form {
            upstream: raw.upstream.clone().unwrap_or(d.upstream),
            listen: raw.listen.clone().unwrap_or(d.listen),
            mode,
            polling_rate: raw.polling_rate.unwrap_or(d.polling_rate),
            min_polling_rate: raw.min_polling_rate.unwrap_or(d.min_polling_rate),
            max_polling_rate: raw.max_polling_rate.unwrap_or(d.max_polling_rate),
            smoothing: raw.smoothing.unwrap_or(d.smoothing),
            clipboard: raw.clipboard.unwrap_or(d.clipboard),
        }
    }

    /// The values as the config file would hold them, before checking.
    pub fn to_raw(&self) -> RawConfig {
        let adaptive = self.mode == Mode::Adaptive;
        let upstream = self.upstream.trim();
        RawConfig {
            listen: Some(self.listen.trim().to_string()),
            upstream: (!upstream.is_empty()).then(|| upstream.to_string()),
            mode: Some(self.mode.as_str().to_string()),
            polling_rate: Some(self.polling_rate),
            min_polling_rate: adaptive.then_some(self.min_polling_rate),
            max_polling_rate: adaptive.then_some(self.max_polling_rate),
            smoothing: Some(self.smoothing),
            clipboard: Some(self.clipboard),
        }
    }

    /// Runs the same checks as loading the file. In fixed mode the range
    /// comes back as the defaults, which is what `config::save` expects.
    pub fn to_settings(&self) -> Result<Settings, String> {
        if self.upstream.trim().is_empty() {
            return Err(UPSTREAM_REQUIRED.to_string());
        }
        config::resolve(self.to_raw(), RawConfig::default())
    }
}

/// What the config file held when last read: its bytes, None when it is
/// missing, or why it could not be read.
pub type Disk = Result<Option<Vec<u8>>, String>;

/// Reads the bytes of `path` as `Disk`.
pub fn read_disk(path: &Path) -> Disk {
    match std::fs::read(path) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

/// Turns what was read from `path` into a form, as `load_form` does.
pub fn form_from_disk(path: &Path, disk: &Disk) -> (Form, Option<String>) {
    let bytes = match disk {
        Ok(None) => return (Form::default(), None),
        Ok(Some(b)) => b,
        Err(e) => return (Form::default(), Some(e.clone())),
    };
    let raw = match std::str::from_utf8(bytes) {
        Ok(text) => config::parse(text).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    };
    let raw = match raw {
        Ok(raw) => raw,
        Err(e) => return (Form::default(), Some(e)),
    };
    match config::resolve(RawConfig::default(), raw.clone()) {
        Ok(s) => (Form::from_settings(&s), None),
        Err(e) => (
            Form::from_raw(&raw),
            Some(format!("{}: {e}", path.display())),
        ),
    }
}

/// Reads `path` into a form. A missing file gives the defaults and no
/// error. A file with errors gives the error and whatever values could be
/// read, with defaults for the rest.
pub fn load_form(path: &Path) -> (Form, Option<String>) {
    form_from_disk(path, &read_disk(path))
}

/// True when `a` and `b` would be saved as the same file. The range of a
/// fixed form is kept for switching back but not saved, so it does not count.
pub fn same_values(a: &Form, b: &Form) -> bool {
    a.to_raw() == b.to_raw()
}

/// Checks `form` and writes it to `path`. Nothing is written on error.
pub fn save_form(path: &Path, form: &Form) -> Result<Settings, String> {
    let s = form.to_settings()?;
    config::save(path, &s)?;
    Ok(s)
}

/// Live relay state for the status area. Nothing is shown while every
/// field is `None`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Status {
    pub connection: Option<String>,
    pub current_rate: Option<u32>,
}

fn status_ui(ui: &mut egui::Ui, status: &Status) {
    if *status == Status::default() {
        return;
    }
    ui.separator();
    if let Some(c) = &status.connection {
        ui.label(format!("Connection: {c}"));
    }
    if let Some(hz) = status.current_rate {
        ui.label(format!("Current polling rate: {hz} Hz"));
    }
}

pub struct SettingsApp {
    path: PathBuf,
    form: Form,
    error: Option<String>,
    /// The form as last saved, while it has not been edited since.
    saved: Option<Form>,
    /// The file as last read or written.
    disk: Disk,
    /// The form as `disk` holds it; the form counts as edited when it
    /// differs from this.
    loaded: Form,
    /// The file changed on disk while the form was edited: the new values
    /// and their error, until the user picks Reload or Overwrite.
    conflict: Option<(Form, Option<String>)>,
    next_check: Instant,
    pub status: Status,
    quit_button: bool,
    quit_relay: Arc<AtomicBool>,
}

impl SettingsApp {
    pub fn new(path: &Path) -> Self {
        let disk = read_disk(path);
        let (form, error) = form_from_disk(path, &disk);
        SettingsApp {
            path: path.to_path_buf(),
            loaded: form.clone(),
            form,
            error,
            saved: None,
            disk,
            conflict: None,
            next_check: Instant::now() + DISK_CHECK_EVERY,
            status: Status::default(),
            quit_button: false,
            quit_relay: Arc::default(),
        }
    }

    /// Adds `QUIT_RELAY_LABEL`, for a window started by the relay.
    pub fn with_quit_button(mut self) -> Self {
        self.quit_button = true;
        self
    }

    /// Asks the relay that started this window to stop.
    pub fn quit_relay(&mut self) {
        self.quit_relay.store(true, Ordering::Relaxed);
    }

    /// True once `quit_relay` was called.
    pub fn quits_relay(&self) -> bool {
        self.quit_relay.load(Ordering::Relaxed)
    }

    pub fn form(&self) -> &Form {
        &self.form
    }

    pub fn form_mut(&mut self) -> &mut Form {
        &mut self.form
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// True when the form was saved and not edited since.
    pub fn is_saved(&self) -> bool {
        self.saved.as_ref() == Some(&self.form)
    }

    /// True when the form holds values the file does not.
    pub fn is_edited(&self) -> bool {
        !same_values(&self.form, &self.loaded)
    }

    /// True while the file changed on disk under edits not saved yet.
    pub fn has_conflict(&self) -> bool {
        self.conflict.is_some()
    }

    /// Looks at the file again once `DISK_CHECK_EVERY` has passed since the
    /// last look.
    pub fn poll(&mut self, now: Instant) {
        if now < self.next_check {
            return;
        }
        self.next_check = now + DISK_CHECK_EVERY;
        self.check_disk();
    }

    /// Takes in a change of the file made by someone else (the tray, an
    /// editor, another settings window). A form not edited, or edited to
    /// the same values, takes the new values. Edits that differ are kept
    /// and the change waits in `conflict` for Reload or Overwrite.
    pub fn check_disk(&mut self) {
        let disk = read_disk(&self.path);
        if disk == self.disk {
            return;
        }
        self.disk = disk;
        let (form, error) = form_from_disk(&self.path, &self.disk);
        if !self.is_edited() || same_values(&self.form, &form) {
            self.take(form, error);
        } else if same_values(&form, &self.loaded) {
            self.conflict = None;
        } else {
            self.conflict = Some((form, error));
        }
    }

    fn take(&mut self, form: Form, error: Option<String>) {
        if !same_values(&self.form, &form) {
            self.form = form.clone();
            self.saved = None;
        }
        self.loaded = form;
        self.error = error;
        self.conflict = None;
    }

    /// Drops the edits and takes the values the file holds now.
    pub fn reload(&mut self) {
        let (form, error) = match self.conflict.take() {
            Some(c) => c,
            None => {
                self.disk = read_disk(&self.path);
                form_from_disk(&self.path, &self.disk)
            }
        };
        self.take(form, error);
    }

    /// Writes the form over a file that changed on disk.
    pub fn overwrite(&mut self) -> bool {
        self.conflict = None;
        self.write()
    }

    /// Writes the form. Refused while the file changed on disk under the
    /// edits, also when that is only noticed now.
    pub fn save(&mut self) -> bool {
        self.check_disk();
        if self.conflict.is_some() {
            return false;
        }
        self.write()
    }

    fn write(&mut self) -> bool {
        match save_form(&self.path, &self.form) {
            Ok(s) => {
                self.disk = Ok(Some(config::render(&s).into_bytes()));
                self.loaded = self.form.clone();
                self.error = None;
                self.saved = Some(self.form.clone());
                true
            }
            Err(e) => {
                self.error = Some(e);
                self.saved = None;
                false
            }
        }
    }

    /// The buttons and what saving did, kept in view below the form.
    pub fn draw_actions(&mut self, ui: &mut egui::Ui) {
        let green = egui::Color32::from_rgb(40, 160, 70);
        let amber = egui::Color32::from_rgb(200, 120, 0);
        ui.add_space(4.0);
        if self.conflict.is_some() {
            ui.colored_label(amber, CHANGED_ON_DISK);
            ui.horizontal(|ui| {
                if ui.button(RELOAD_LABEL).clicked() {
                    self.reload();
                }
                if ui.button(OVERWRITE_LABEL).clicked() {
                    self.overwrite();
                }
            });
            ui.add_space(4.0);
        }
        ui.horizontal(|ui| {
            if ui
                .add_enabled(self.conflict.is_none(), egui::Button::new("Save"))
                .clicked()
            {
                self.save();
            }
            if ui.button("Close").clicked() {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            }
            if self.quit_button && ui.button(QUIT_RELAY_LABEL).clicked() {
                self.quit_relay();
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            }
        });
        if self.is_saved() {
            ui.colored_label(green, SAVED);
        }
        ui.add_space(4.0);
    }

    /// The settings, the error and the relay status.
    pub fn draw_form(&mut self, ui: &mut egui::Ui) {
        let red = egui::Color32::from_rgb(220, 50, 50);

        ui.heading(TITLE);
        ui.weak(format!("Config file: {}", self.path.display()));
        if let Some(e) = &self.error {
            ui.colored_label(red, e);
        }
        ui.separator();

        let form = &mut self.form;
        ui.strong("upstream");
        ui.add(egui::TextEdit::singleline(&mut form.upstream).hint_text("HOST:PORT"));
        ui.weak(UPSTREAM_HELP);
        ui.add_space(6.0);

        ui.strong("listen");
        ui.add(egui::TextEdit::singleline(&mut form.listen).hint_text("IP:PORT"));
        ui.weak(LISTEN_HELP);
        ui.add_space(6.0);

        ui.strong("mode");
        egui::ComboBox::from_id_salt("mode")
            .selected_text(form.mode.as_str())
            .show_ui(ui, |ui| {
                for &m in modes() {
                    ui.selectable_value(&mut form.mode, m, m.as_str());
                }
            });
        match form.mode {
            Mode::Adaptive => ui.weak(adaptive_help()),
            Mode::Fixed => ui.weak(FIXED_HELP),
        };
        ui.add_space(6.0);

        ui.strong("polling_rate");
        rate_combo(ui, "polling_rate", &mut form.polling_rate);
        ui.weak(POLLING_RATE_HELP);
        ui.add_space(6.0);

        if form.mode == Mode::Adaptive {
            ui.horizontal(|ui| {
                ui.strong("min_polling_rate");
                rate_combo(ui, "min_polling_rate", &mut form.min_polling_rate);
                ui.add_space(12.0);
                ui.strong("max_polling_rate");
                rate_combo(ui, "max_polling_rate", &mut form.max_polling_rate);
            });
            ui.weak(RANGE_HELP);
            ui.add_space(6.0);
        }

        ui.checkbox(&mut form.smoothing, SMOOTHING_LABEL);
        ui.weak(SMOOTHING_HELP);
        if cfg!(target_os = "linux") {
            ui.add_space(6.0);
            ui.checkbox(&mut form.clipboard, CLIPBOARD_LABEL);
            ui.weak(CLIPBOARD_HELP);
        }

        status_ui(ui, &self.status);
    }
}

fn rate_combo(ui: &mut egui::Ui, id: &str, value: &mut u32) {
    egui::ComboBox::from_id_salt(id)
        .selected_text(format!("{value} Hz"))
        .show_ui(ui, |ui| {
            for hz in RATES_HZ {
                ui.selectable_value(value, hz, format!("{hz} Hz"));
            }
        });
}

/// Lays out the whole window in `ui`: the relay log along the bottom, the
/// buttons above it, both always in view, and the form on top, scrolling
/// only if it does not fit.
pub fn layout(app: &mut SettingsApp, ui: &mut egui::Ui) {
    egui::Panel::bottom("log")
        .resizable(true)
        .min_size(log_view::MIN_HEIGHT)
        .default_size(LOG_HEIGHT)
        .show(ui, log_view::show);
    egui::Panel::bottom("actions").show(ui, |ui| app.draw_actions(ui));
    egui::CentralPanel::default().show(ui, |ui| {
        egui::ScrollArea::vertical().show(ui, |ui| app.draw_form(ui));
    });
}

impl eframe::App for SettingsApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.poll(Instant::now());
        ui.ctx().request_repaint_after(DISK_CHECK_EVERY);
        layout(self, ui);
    }
}

/// Height the log panel starts with; the user may drag it.
pub const LOG_HEIGHT: f32 = 240.0;

/// The window's inner size: room for the adaptive form, the longest one,
/// without scrolling, and for the log below it.
pub const WINDOW_SIZE: [f32; 2] = [560.0, 600.0 + LOG_HEIGHT];

const WINDOW_ICON_SIZE: u32 = 64;

/// The tray icon in its connected colour, for the title bar and taskbar.
pub fn window_icon() -> egui::IconData {
    let image = icon::render(WINDOW_ICON_SIZE, icon::GREEN);
    egui::IconData {
        rgba: image.rgba_bytes(),
        width: image.size,
        height: image.size,
    }
}

pub fn native_options() -> eframe::NativeOptions {
    eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(TITLE)
            .with_inner_size(WINDOW_SIZE)
            .with_icon(window_icon()),
        ..Default::default()
    }
}

/// The exit status of the window: `QUIT_RELAY_EXIT` when the relay is to
/// stop, else 0.
pub fn exit_status(quit_relay: bool) -> u8 {
    if quit_relay { QUIT_RELAY_EXIT } else { 0 }
}

/// Opens the settings window for `config_path` and returns when it closes.
/// With `quit_button` the window also offers to stop the relay that
/// started it, and exits with `QUIT_RELAY_EXIT` when that is used.
pub fn run(config_path: &Path, quit_button: bool) -> ExitCode {
    // GNOME draws no frame around Wayland windows and this window draws none
    // itself, so there it would open without a title bar. Open it through
    // Xwayland instead, where GNOME frames it like any other window. Only
    // this process changes: it is the settings window alone, started before
    // any other thread.
    let wayland = std::env::var_os("WAYLAND_DISPLAY");
    let x11 = std::env::var_os("DISPLAY").is_some_and(|d| !d.is_empty());
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").ok();
    let via_x11 =
        cfg!(target_os = "linux") && wayland.is_some() && prefer_x11(desktop.as_deref(), x11);
    if via_x11 {
        // SAFETY: no other thread exists yet in this process.
        unsafe { std::env::remove_var("WAYLAND_DISPLAY") };
    }
    let mut result = open(config_path, quit_button);
    if let (Err(e), true) = (&result, via_x11) {
        eprintln!("cannot open the settings window through X11 ({e}), trying Wayland");
        if let Some(w) = &wayland {
            // SAFETY: the failed window left no threads behind that read the environment.
            unsafe { std::env::set_var("WAYLAND_DISPLAY", w) };
        }
        result = open(config_path, quit_button);
    }
    match result {
        Ok(quit) => ExitCode::from(exit_status(quit)),
        Err(e) => {
            eprintln!("cannot open the settings window: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Runs the window until it closes; true if the user asked to quit the relay.
fn open(config_path: &Path, quit_button: bool) -> Result<bool, String> {
    let mut app = SettingsApp::new(config_path);
    if quit_button {
        app = app.with_quit_button();
    }
    let quit = Arc::clone(&app.quit_relay);
    eframe::run_native(TITLE, native_options(), Box::new(|_| Ok(Box::new(app))))
        .map(|()| quit.load(Ordering::Relaxed))
        .map_err(|e| e.to_string())
}

/// Whether to open the window through X11 instead of Wayland: on GNOME,
/// which does not frame Wayland windows, when an X server (Xwayland) is there.
fn prefer_x11(desktop: Option<&str>, x11: bool) -> bool {
    x11 && desktop.is_some_and(|d| d.split(':').any(|p| p.eq_ignore_ascii_case("gnome")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(mode: Mode, rate: u32, min: u32, max: u32) -> Form {
        Form {
            upstream: "192.0.2.10:24800".into(),
            listen: "127.0.0.1:24801".into(),
            mode,
            polling_rate: rate,
            min_polling_rate: min,
            max_polling_rate: max,
            smoothing: true,
            clipboard: config::DEFAULT_CLIPBOARD,
        }
    }

    #[test]
    fn window_icon_is_the_tray_icon() {
        let icon = native_options().viewport.icon.expect("window icon");
        assert_eq!((icon.width, icon.height), (64, 64));
        assert_eq!(icon.rgba.len(), 64 * 64 * 4);
        assert_eq!(&icon.rgba[..4], [0, 0, 0, 0]);
        let left_of_pointer = ((32 * 64 + 12) * 4) as usize;
        assert_eq!(
            &icon.rgba[left_of_pointer..left_of_pointer + 4],
            [0x2e, 0xa0, 0x43, 255]
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn adaptive_form_keeps_its_range() {
        let s = form(Mode::Adaptive, 500, 125, 4000).to_settings().unwrap();
        assert_eq!(s.mode, Mode::Adaptive);
        assert_eq!(s.listen.to_string(), "127.0.0.1:24801");
        assert_eq!(s.upstream, "192.0.2.10:24800");
        assert_eq!(
            (s.polling_rate, s.min_polling_rate, s.max_polling_rate),
            (500, 125, 4000)
        );
    }

    #[test]
    fn fixed_form_sends_the_default_range() {
        let f = form(Mode::Fixed, 8000, 125, 500);
        assert_eq!(f.to_raw().min_polling_rate, None);
        assert_eq!(f.to_raw().max_polling_rate, None);
        let s = f.to_settings().unwrap();
        assert_eq!(s.mode, Mode::Fixed);
        assert_eq!(s.polling_rate, 8000);
        assert_eq!(
            (s.min_polling_rate, s.max_polling_rate),
            (
                config::DEFAULT_MIN_POLLING_RATE,
                config::DEFAULT_MAX_POLLING_RATE
            )
        );
        let mut f = f;
        f.smoothing = false;
        assert_eq!(f.to_raw().smoothing, Some(false));
        assert!(!f.to_settings().unwrap().smoothing);
        f.clipboard = false;
        assert_eq!(f.to_raw().clipboard, Some(false));
        assert!(!f.to_settings().unwrap().clipboard);
    }

    #[test]
    fn switching_to_fixed_and_back_restores_the_range() {
        let mut f = form(Mode::Adaptive, 500, 125, 1000);
        f.mode = Mode::Fixed;
        assert_eq!((f.min_polling_rate, f.max_polling_rate), (125, 1000));
        assert_eq!(f.to_settings().unwrap().mode, Mode::Fixed);
        f.mode = Mode::Adaptive;
        if cfg!(windows) {
            assert_eq!(f.to_settings().unwrap_err(), ADAPTIVE_ON_WINDOWS);
            assert_eq!((f.min_polling_rate, f.max_polling_rate), (125, 1000));
            return;
        }
        let s = f.to_settings().unwrap();
        assert_eq!((s.min_polling_rate, s.max_polling_rate), (125, 1000));
    }

    const ADAPTIVE_ON_WINDOWS: &str = "mode adaptive is not available on Windows, use fixed";

    #[cfg(windows)]
    #[test]
    fn adaptive_is_refused_on_windows() {
        assert_eq!(modes(), [Mode::Fixed]);
        assert_eq!(Form::default().mode, Mode::Fixed);
        let e = form(Mode::Adaptive, 500, 125, 4000)
            .to_settings()
            .unwrap_err();
        assert_eq!(e, ADAPTIVE_ON_WINDOWS);
        let raw = RawConfig {
            mode: Some("adaptive".into()),
            polling_rate: Some(500),
            ..RawConfig::default()
        };
        let f = Form::from_raw(&raw);
        assert_eq!((f.mode, f.polling_rate), (Mode::Fixed, 500));
    }

    #[test]
    fn errors_match_the_file_checks() {
        let e = form(Mode::Adaptive, 4000, 250, 2000)
            .to_settings()
            .unwrap_err();
        if cfg!(windows) {
            assert_eq!(e, ADAPTIVE_ON_WINDOWS);
        } else {
            assert_eq!(
                e,
                "polling_rate 4000 is outside min_polling_rate..max_polling_rate (250..2000)"
            );
        }
        let e = form(Mode::Adaptive, 500, 1000, 250)
            .to_settings()
            .unwrap_err();
        if cfg!(windows) {
            assert_eq!(e, ADAPTIVE_ON_WINDOWS);
        } else {
            assert_eq!(
                e,
                "min_polling_rate 1000 is larger than max_polling_rate 250"
            );
        }

        let mut f = form(Mode::Fixed, 1000, 250, 2000);
        f.upstream = "  ".into();
        assert_eq!(f.to_settings().unwrap_err(), UPSTREAM_REQUIRED);
        f.upstream = "192.0.2.10".into();
        assert_eq!(
            f.to_settings().unwrap_err(),
            "upstream must be HOST:PORT with a port from 1 to 65535 (no port), got 192.0.2.10"
        );
        f.upstream = "192.0.2.10:24800".into();
        f.listen = "localhost".into();
        assert_eq!(
            f.to_settings().unwrap_err(),
            "listen must be IP:PORT, for example 127.0.0.1:24800, got localhost"
        );
        f.listen = "127.0.0.1:24800".into();
        f.upstream = "127.0.0.1:24800".into();
        assert_eq!(
            f.to_settings().unwrap_err(),
            "upstream 127.0.0.1:24800 is this relay's own listen address 127.0.0.1:24800"
        );
    }

    #[test]
    fn surrounding_spaces_are_ignored() {
        let mut f = form(Mode::Fixed, 1000, 250, 2000);
        f.upstream = " 192.0.2.10:24800 ".into();
        f.listen = " 127.0.0.1:24801\t".into();
        let s = f.to_settings().unwrap();
        assert_eq!(s.upstream, "192.0.2.10:24800");
        assert_eq!(s.listen.to_string(), "127.0.0.1:24801");
    }

    /// A directory of the test's own, removed with what is in it even
    /// when the test fails.
    struct TempDir(PathBuf);

    impl std::ops::Deref for TempDir {
        type Target = Path;

        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_dir(name: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!(
            "synergy-middle-settings-ui-{}-{name}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    #[test]
    fn missing_file_gives_defaults_and_empty_upstream() {
        let dir = temp_dir("missing");
        let path = dir.join("config.yaml");
        let (f, e) = load_form(&path);
        assert_eq!(e, None);
        assert_eq!(f, Form::default());
        assert_eq!(f.upstream, "");
        assert_eq!(f.listen, config::DEFAULT_LISTEN);
        std::fs::remove_dir(&*dir).unwrap();
    }

    #[test]
    fn broken_file_keeps_what_could_be_read() {
        let dir = temp_dir("broken");
        let path = dir.join("config.yaml");
        std::fs::write(
            &path,
            "upstream: 192.0.2.10:24800\npolling_rate: 4000\nmax_polling_rate: 2000\n",
        )
        .unwrap();
        let (f, e) = load_form(&path);
        let e = e.unwrap();
        let want = if cfg!(windows) {
            "max_polling_rate is not used in fixed mode"
        } else {
            "polling_rate 4000 is outside"
        };
        assert!(e.contains(want), "{e}");
        assert_eq!(f.upstream, "192.0.2.10:24800");
        assert_eq!(f.polling_rate, 4000);
        assert_eq!(f.min_polling_rate, config::DEFAULT_MIN_POLLING_RATE);
        assert!(f.smoothing);

        std::fs::write(
            &path,
            "upstream: 192.0.2.10:24800\npolling_rate: 4000\nmax_polling_rate: 2000\nsmoothing: false\n",
        )
        .unwrap();
        let (f, e) = load_form(&path);
        assert!(e.is_some());
        assert!(!f.smoothing);

        std::fs::write(&path, "upstream: [1, 2]\npolling_rate: 500\n").unwrap();
        let (f, e) = load_form(&path);
        assert!(e.unwrap().contains("must be a single value"));
        assert_eq!(f, Form::default());
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(&*dir).unwrap();
    }

    #[test]
    fn save_round_trip_and_refusal() {
        let dir = temp_dir("save");
        let path = dir.join("config.yaml");
        let f = form(Mode::Fixed, 500, 125, 4000);
        save_form(&path, &f).unwrap();
        let (back, e) = load_form(&path);
        assert_eq!(e, None);
        assert_eq!(back.mode, Mode::Fixed);
        assert_eq!(back.polling_rate, 500);
        assert_eq!(back.upstream, f.upstream);
        assert_eq!(back.listen, f.listen);

        let before = std::fs::read_to_string(&path).unwrap();
        let bad = form(Mode::Adaptive, 8000, 250, 2000);
        assert!(save_form(&path, &bad).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);

        let mut good = if cfg!(windows) {
            form(
                Mode::Fixed,
                2000,
                config::DEFAULT_MIN_POLLING_RATE,
                config::DEFAULT_MAX_POLLING_RATE,
            )
        } else {
            form(Mode::Adaptive, 500, 125, 4000)
        };
        save_form(&path, &good).unwrap();
        assert_eq!(load_form(&path), (good.clone(), None));
        good.smoothing = false;
        save_form(&path, &good).unwrap();
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("\nsmoothing: false\n")
        );
        assert_eq!(load_form(&path), (good, None));
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(&*dir).unwrap();
    }

    #[test]
    fn quit_relay_gives_its_own_exit_status() {
        let mut app = SettingsApp::new(Path::new("/nonexistent/config.yaml"));
        assert!(!app.quits_relay());
        assert_eq!(exit_status(app.quits_relay()), 0);
        app.quit_relay();
        assert!(app.quits_relay());
        assert_eq!(exit_status(app.quits_relay()), QUIT_RELAY_EXIT);
        assert_ne!(QUIT_RELAY_EXIT, 1, "1 is a failure to open the window");
        assert_ne!(QUIT_RELAY_EXIT, 2, "2 is a usage error");
    }

    #[test]
    fn app_save_reports_and_clears_errors() {
        let dir = temp_dir("app");
        let path = dir.join("config.yaml");
        let mut app = SettingsApp::new(&path);
        assert!(!app.save());
        assert_eq!(app.error(), Some(UPSTREAM_REQUIRED));
        assert!(!path.exists());
        app.form_mut().upstream = "192.0.2.10:24800".into();
        assert!(app.save());
        assert_eq!(app.error(), None);
        assert!(app.is_saved());
        app.form_mut().polling_rate = 250;
        assert!(!app.is_saved());
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(&*dir).unwrap();
    }

    fn write_rate(path: &Path, hz: u32) {
        let mut f = form(Mode::Fixed, hz, 250, 2000);
        f.clipboard = false;
        save_form(path, &f).unwrap();
    }

    #[test]
    fn a_form_not_edited_takes_a_change_on_disk() {
        let dir = temp_dir("reload");
        let path = dir.join("config.yaml");
        write_rate(&path, 250);
        let mut app = SettingsApp::new(&path);
        assert_eq!(app.form().polling_rate, 250);
        assert!(!app.is_edited());

        let now = Instant::now();
        app.poll(now);
        write_rate(&path, 500);
        app.poll(now);
        assert_eq!(app.form().polling_rate, 250, "looked again too soon");
        app.poll(now + DISK_CHECK_EVERY);
        assert_eq!(app.form().polling_rate, 500);
        assert!(!app.is_edited());
        assert!(!app.has_conflict());

        std::fs::write(&path, "upstream: 192.0.2.10:24800\npolling_rate: 300\n").unwrap();
        app.check_disk();
        assert!(app.error().unwrap().contains("polling_rate must be one of"));
        write_rate(&path, 1000);
        app.check_disk();
        assert_eq!((app.form().polling_rate, app.error()), (1000, None));

        assert!(app.save());
        assert!(app.is_saved());
        app.check_disk();
        assert!(app.is_saved(), "its own save is no change");
        write_rate(&path, 2000);
        app.check_disk();
        assert_eq!(app.form().polling_rate, 2000);
        assert!(!app.is_saved());
    }

    #[test]
    fn edits_are_not_saved_over_a_change_on_disk() {
        let dir = temp_dir("conflict");
        let path = dir.join("config.yaml");
        write_rate(&path, 250);
        let mut app = SettingsApp::new(&path);
        app.form_mut().polling_rate = 1000;
        assert!(app.is_edited());

        write_rate(&path, 500);
        assert!(!app.save(), "the change is noticed on Save");
        assert!(app.has_conflict());
        assert_eq!(app.form().polling_rate, 1000);
        assert_eq!(load_form(&path).0.polling_rate, 500);
        assert!(!app.save());
        assert_eq!(load_form(&path).0.polling_rate, 500);

        app.reload();
        assert!(!app.has_conflict());
        assert_eq!(app.form().polling_rate, 500);
        assert!(!app.is_edited());

        app.form_mut().polling_rate = 1000;
        write_rate(&path, 2000);
        app.check_disk();
        assert!(app.has_conflict());
        assert_eq!(app.form().polling_rate, 1000);
        assert!(app.overwrite());
        assert!(!app.has_conflict());
        assert_eq!(load_form(&path).0.polling_rate, 1000);
        assert!(app.is_saved());

        app.form_mut().polling_rate = 125;
        write_rate(&path, 125);
        app.check_disk();
        assert!(!app.has_conflict(), "the file now holds the edits");
        assert!(!app.is_edited());

        app.form_mut().polling_rate = 250;
        write_rate(&path, 4000);
        app.check_disk();
        assert!(app.has_conflict());
        write_rate(&path, 125);
        app.check_disk();
        assert!(!app.has_conflict(), "the change was undone");
        assert!(app.is_edited());
        assert!(app.save());
        assert_eq!(load_form(&path).0.polling_rate, 250);
    }

    #[test]
    fn the_hidden_range_of_a_fixed_form_is_not_an_edit() {
        let dir = temp_dir("hidden");
        let path = dir.join("config.yaml");
        write_rate(&path, 250);
        let mut app = SettingsApp::new(&path);
        app.form_mut().min_polling_rate = 125;
        assert!(!app.is_edited());
        write_rate(&path, 500);
        app.check_disk();
        assert!(!app.has_conflict());
        assert_eq!(app.form().polling_rate, 500);
    }

    #[test]
    fn the_change_on_disk_notice_fits_the_window() {
        let dir = temp_dir("notice");
        let path = dir.join("config.yaml");
        write_rate(&path, 250);
        let mut app = SettingsApp::new(&path);
        app.form_mut().polling_rate = 1000;
        write_rate(&path, 500);
        app.check_disk();
        let shown = texts(&mut app);
        for want in [CHANGED_ON_DISK, RELOAD_LABEL, OVERWRITE_LABEL, "Save"] {
            let want = want.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(
                shown
                    .iter()
                    .any(|(t, ..)| t.split_whitespace().collect::<Vec<_>>().join(" ") == want),
                "{want:?} not drawn"
            );
        }
        for (text, rect, visible) in &shown {
            assert!(
                visible.contains_rect(rect.shrink(0.5)),
                "{text:?} at {rect:?} is cut off by {visible:?}"
            );
        }
    }

    /// Every text the window draws, with where it is and the part of it
    /// that may be seen.
    fn texts(app: &mut SettingsApp) -> Vec<(String, egui::Rect, egui::Rect)> {
        fn walk(
            s: &egui::Shape,
            clip: egui::Rect,
            out: &mut Vec<(String, egui::Rect, egui::Rect)>,
        ) {
            match s {
                egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, clip, out)),
                egui::Shape::Text(t) => out.push((
                    t.galley.text().to_string(),
                    t.galley.rect.translate(t.pos.to_vec2()),
                    clip,
                )),
                _ => {}
            }
        }
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, WINDOW_SIZE.into());
        let mut out = Vec::new();
        // The panels settle on their sizes over the first frames.
        for _ in 0..3 {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            };
            let mut full = ctx.run_ui(input, |ui| layout(app, ui));
            full.textures_delta.clear();
            out.clear();
            for c in &full.shapes {
                walk(&c.shape, c.clip_rect.intersect(screen), &mut out);
            }
        }
        out
    }

    #[test]
    fn the_whole_form_and_the_saved_line_fit_the_window() {
        let dir = temp_dir("fit");
        let mut app = SettingsApp::new(&dir.join("config.yaml"));
        *app.form_mut() = form(modes()[0], 1000, 250, 2000);
        assert!(app.save(), "{:?}", app.error());
        let shown = texts(&mut app);
        for want in ["upstream", SMOOTHING_LABEL, "Save", "Close", SAVED] {
            assert!(shown.iter().any(|(t, ..)| t == want), "{want:?} not drawn");
        }
        for (text, rect, visible) in &shown {
            assert!(
                visible.contains_rect(rect.shrink(0.5)),
                "{text:?} at {rect:?} is cut off by {visible:?}"
            );
        }
    }

    #[test]
    fn gnome_with_xwayland_opens_through_x11() {
        assert!(prefer_x11(Some("GNOME"), true));
        assert!(prefer_x11(Some("ubuntu:GNOME"), true));
        assert!(prefer_x11(Some("GNOME-Classic:GNOME"), true));
        assert!(!prefer_x11(Some("ubuntu:GNOME"), false), "no Xwayland");
        assert!(!prefer_x11(Some("KDE"), true));
        assert!(!prefer_x11(Some("XFCE"), true));
        assert!(!prefer_x11(None, true));
    }
}
