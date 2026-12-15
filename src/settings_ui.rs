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
pub const UPSTREAM_SUMMARY: &str = "The Synergy server, as HOST:PORT.";
pub const LISTEN_SUMMARY: &str = "Point the Synergy client here.";
pub const ADAPTIVE_SUMMARY: &str = "Follows the client's backlog.";
pub const FIXED_SUMMARY: &str = "Always the same rate.";
pub const POLLING_RATE_SUMMARY: &str = "Most cursor moves sent per second.";
pub const MIN_SUMMARY: &str = "The lowest rate adaptive mode picks.";
pub const MAX_SUMMARY: &str = "The highest rate adaptive mode picks.";
pub const SMOOTHING_SUMMARY: &str = "Evens out bursts, up to two ticks late.";
pub const CLIPBOARD_SUMMARY: &str = "Text, HTML and images, via the portal.";
pub const CONNECTION_SECTION: &str = "Connection";
pub const CURSOR_SECTION: &str = "Cursor";
pub const CLIPBOARD_SECTION: &str = "Clipboard";
pub const SAVE_LABEL: &str = "Save";
pub const CLOSE_LABEL: &str = "Close";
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

/// A row of the form an error can be shown at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Upstream,
    Listen,
    Mode,
    PollingRate,
    Range,
    Smoothing,
    Clipboard,
}

impl Field {
    /// The row an error from checking the form is about, from the key its
    /// message starts with. Errors of the file carry its path first and
    /// belong to no row.
    pub fn of_error(e: &str) -> Option<Field> {
        Some(match e.split_whitespace().next()? {
            "upstream" => Field::Upstream,
            "listen" => Field::Listen,
            "mode" => Field::Mode,
            "polling_rate" => Field::PollingRate,
            "min_polling_rate" | "max_polling_rate" => Field::Range,
            "smoothing" => Field::Smoothing,
            "clipboard" => Field::Clipboard,
            _ => return None,
        })
    }

    /// True when `form` has this row on screen.
    pub fn is_shown(self, form: &Form) -> bool {
        match self {
            Field::Range => form.mode == Mode::Adaptive,
            Field::Clipboard => cfg!(target_os = "linux"),
            _ => true,
        }
    }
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
    styled: bool,
    theme_followed: bool,
    /// A text field of the form has the keyboard.
    typing: bool,
    /// Esc went to a list or a text field in the last frame.
    esc_taken: bool,
    /// Height the form left free in its view in the last frame; below 0
    /// it scrolls.
    form_spare: f32,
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
            styled: false,
            theme_followed: false,
            typing: false,
            esc_taken: false,
            form_spare: 0.0,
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

    /// True when Save does something: the form holds edits, or the file
    /// has an error that saving the form would replace. Not while the file
    /// changed on disk under the edits.
    pub fn can_save(&self) -> bool {
        self.conflict.is_none() && (self.is_edited() || self.error.is_some())
    }

    /// The error when it belongs at `field`, or with None when it belongs
    /// to no row on screen.
    pub fn error_at(&self, field: Option<Field>) -> Option<&str> {
        let e = self.error.as_deref()?;
        let at = Field::of_error(e).filter(|f| f.is_shown(&self.form));
        (at == field).then_some(e)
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

    /// Ctrl+S saves when Save is offered. Esc closes the window, unless in
    /// the frame before a list was open or a text field had the keyboard:
    /// there Esc closes the list or leaves the field.
    fn keys(&mut self, ctx: &egui::Context) {
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::S))
            && self.can_save()
        {
            self.save();
        }
        if !self.esc_taken
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    /// The buttons and what saving did, kept in view below the form.
    pub fn draw_actions(&mut self, ui: &mut egui::Ui) {
        ui.add_space(8.0);
        if self.conflict.is_some() {
            let warn = ui.visuals().warn_fg_color;
            egui::Frame::new()
                .stroke(egui::Stroke::new(1.0, warn))
                .corner_radius(4)
                .inner_margin(egui::Margin::same(8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.colored_label(warn, CHANGED_ON_DISK);
                    ui.horizontal(|ui| {
                        if ui.button(RELOAD_LABEL).clicked() {
                            self.reload();
                        }
                        if ui.button(OVERWRITE_LABEL).clicked() {
                            self.overwrite();
                        }
                    });
                });
            ui.add_space(8.0);
        }
        if let Some(e) = self.error_at(None) {
            ui.colored_label(ui.visuals().error_fg_color, e);
            ui.add_space(4.0);
        }
        ui.horizontal(|ui| {
            let can_save = self.can_save();
            let mut save = egui::Button::new(SAVE_LABEL);
            if can_save {
                save = save.fill(ui.visuals().selection.bg_fill);
            }
            if ui
                .add_enabled(can_save, save)
                .on_hover_text("Ctrl+S")
                .clicked()
            {
                self.save();
            }
            if ui.button(CLOSE_LABEL).on_hover_text("Esc").clicked() {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            }
            if self.is_saved() {
                ui.colored_label(ok_color(ui.visuals()), SAVED);
            }
            if self.quit_button {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button(QUIT_RELAY_LABEL).clicked() {
                        self.quit_relay();
                        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                });
            }
        });
        ui.add_space(8.0);
    }

    /// The config file, the settings in their sections and the relay status.
    pub fn draw_form(&mut self, ui: &mut egui::Ui) {
        let path = self.path.display().to_string();
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Config file").small().weak());
            log_view::elided_label(ui, &path, egui::TextStyle::Small);
        });

        let error = self.error.clone();
        let at = error
            .as_deref()
            .and_then(Field::of_error)
            .filter(|f| f.is_shown(&self.form));
        let error_of = |f: Field| error.as_deref().filter(|_| at == Some(f));
        let form = &mut self.form;
        let mut typing = false;

        section(ui, CONNECTION_SECTION, |ui, w| {
            let e = error_of(Field::Upstream);
            row(
                ui,
                w,
                "upstream",
                UPSTREAM_HELP,
                UPSTREAM_SUMMARY,
                e,
                |ui| {
                    let edit = egui::TextEdit::singleline(&mut form.upstream)
                        .hint_text("HOST:PORT")
                        .desired_width(INPUT_WIDTH);
                    typing |= ui.add(edit).has_focus();
                },
            );
            let e = error_of(Field::Listen);
            row(ui, w, "listen", LISTEN_HELP, LISTEN_SUMMARY, e, |ui| {
                let edit = egui::TextEdit::singleline(&mut form.listen)
                    .hint_text("IP:PORT")
                    .desired_width(INPUT_WIDTH);
                typing |= ui.add(edit).has_focus();
            });
        });

        section(ui, CURSOR_SECTION, |ui, w| {
            let (summary, help) = match form.mode {
                Mode::Adaptive => (ADAPTIVE_SUMMARY, adaptive_help()),
                Mode::Fixed => (FIXED_SUMMARY, FIXED_HELP.to_string()),
            };
            let e = error_of(Field::Mode);
            row(ui, w, "mode", &help, summary, e, |ui| {
                egui::ComboBox::from_id_salt("mode")
                    .width(INPUT_WIDTH)
                    .selected_text(form.mode.as_str())
                    .show_ui(ui, |ui| {
                        for &m in modes() {
                            ui.selectable_value(&mut form.mode, m, m.as_str());
                        }
                    });
            });
            let (help, summary) = (POLLING_RATE_HELP, POLLING_RATE_SUMMARY);
            let e = error_of(Field::PollingRate);
            row(ui, w, "polling_rate", help, summary, e, |ui| {
                rate_combo(ui, "polling_rate", &mut form.polling_rate);
            });
            if form.mode == Mode::Adaptive {
                row(
                    ui,
                    w,
                    "min_polling_rate",
                    RANGE_HELP,
                    MIN_SUMMARY,
                    None,
                    |ui| {
                        rate_combo(ui, "min_polling_rate", &mut form.min_polling_rate);
                    },
                );
                let e = error_of(Field::Range);
                row(
                    ui,
                    w,
                    "max_polling_rate",
                    RANGE_HELP,
                    MAX_SUMMARY,
                    e,
                    |ui| {
                        rate_combo(ui, "max_polling_rate", &mut form.max_polling_rate);
                    },
                );
            }
            let (help, summary) = (SMOOTHING_HELP, SMOOTHING_SUMMARY);
            let e = error_of(Field::Smoothing);
            row(ui, w, "smoothing", help, summary, e, |ui| {
                ui.checkbox(&mut form.smoothing, SMOOTHING_LABEL)
                    .on_hover_text(help);
            });
        });

        if cfg!(target_os = "linux") {
            section(ui, CLIPBOARD_SECTION, |ui, w| {
                let (help, summary) = (CLIPBOARD_HELP, CLIPBOARD_SUMMARY);
                let e = error_of(Field::Clipboard);
                row(ui, w, "clipboard", help, summary, e, |ui| {
                    ui.checkbox(&mut form.clipboard, CLIPBOARD_LABEL)
                        .on_hover_text(help);
                });
            });
        }

        self.typing = typing;
        status_ui(ui, &self.status);
    }
}

/// Width of the column of key names, the same in every section.
const LABEL_WIDTH: f32 = 120.0;
/// Width of every text field and list.
const INPUT_WIDTH: f32 = 200.0;
const COLUMN_GAP: f32 = 14.0;

/// A titled group of rows. `add` gets the width left for the third column.
fn section(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui, f32)) {
    ui.add_space(4.0);
    ui.label(egui::RichText::new(title).strong());
    egui::Frame::group(ui.style())
        .inner_margin(egui::Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let width = ui.available_width() - LABEL_WIDTH - INPUT_WIDTH - 2.0 * COLUMN_GAP;
            egui::Grid::new(title)
                .num_columns(3)
                .min_col_width(LABEL_WIDTH)
                .spacing([COLUMN_GAP, 8.0])
                .show(ui, |ui| add(ui, width));
        });
}

/// A row of a section: the key with `help` on hover, its widget, and
/// beside that `summary` with `help` on hover, or in its place the error
/// that is about the row.
fn row(
    ui: &mut egui::Ui,
    width: f32,
    key: &str,
    help: &str,
    summary: &str,
    error: Option<&str>,
    widget: impl FnOnce(&mut egui::Ui),
) {
    ui.label(key).on_hover_text(help);
    ui.horizontal(|ui| {
        ui.set_width(INPUT_WIDTH);
        widget(ui);
    });
    ui.horizontal(|ui| {
        ui.set_width(width);
        let text = match error {
            Some(e) => egui::RichText::new(e).color(ui.visuals().error_fg_color),
            None => egui::RichText::new(summary).weak(),
        };
        ui.add(egui::Label::new(text.small()).wrap())
            .on_hover_text(help);
    });
    ui.end_row();
}

fn rate_combo(ui: &mut egui::Ui, id: &str, value: &mut u32) {
    egui::ComboBox::from_id_salt(id)
        .width(INPUT_WIDTH)
        .selected_text(format!("{value} Hz"))
        .show_ui(ui, |ui| {
            for hz in RATES_HZ {
                ui.selectable_value(value, hz, format!("{hz} Hz"));
            }
        });
}

/// Green that reads on the light and the dark theme.
fn ok_color(v: &egui::Visuals) -> egui::Color32 {
    if v.dark_mode {
        egui::Color32::from_rgb(90, 200, 120)
    } else {
        egui::Color32::from_rgb(20, 130, 50)
    }
}

/// Spacing and text sizes of the window, for both themes.
fn style(ctx: &egui::Context) {
    ctx.all_styles_mut(|s| {
        s.spacing.item_spacing = egui::vec2(8.0, 5.0);
        s.spacing.button_padding = egui::vec2(10.0, 3.0);
        s.spacing.interact_size.y = 22.0;
        if let Some(f) = s.text_styles.get_mut(&egui::TextStyle::Small) {
            f.size = 11.0;
        }
    });
}

/// Lays out the whole window in `ui`: the relay log along the bottom, the
/// buttons above it, both always in view, and the form on top, scrolling
/// only if it does not fit.
pub fn layout(app: &mut SettingsApp, ui: &mut egui::Ui) {
    if !app.styled {
        style(ui.ctx());
        app.styled = true;
        ui.ctx().request_repaint();
    }
    app.keys(ui.ctx());
    egui::Panel::bottom("log")
        .resizable(true)
        .min_size(log_view::MIN_HEIGHT)
        .default_size(LOG_HEIGHT)
        .show(ui, log_view::show);
    egui::Panel::bottom("actions").show(ui, |ui| app.draw_actions(ui));
    egui::CentralPanel::default().show(ui, |ui| {
        let room = ui.available_height();
        let out = egui::ScrollArea::vertical().show(ui, |ui| app.draw_form(ui));
        app.form_spare = room - out.content_size.y;
    });
    app.esc_taken = app.typing || egui::Popup::is_any_open(ui.ctx());
}

impl eframe::App for SettingsApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if !self.theme_followed {
            self.theme_followed = true;
            #[cfg(target_os = "linux")]
            system_theme::follow(ui.ctx().clone());
        }
        self.poll(Instant::now());
        ui.ctx().request_repaint_after(DISK_CHECK_EVERY);
        layout(self, ui);
    }
}

/// Takes the light or dark setting of the desktop from the XDG desktop
/// portal. The window keeps egui's `ThemePreference::System`, which on X11
/// (and so through Xwayland on GNOME) gets no theme from winit and uses
/// the fallback theme; this sets that fallback, now and on every change.
#[cfg(target_os = "linux")]
mod system_theme {
    use eframe::egui;
    use zbus::blocking::{Connection, Proxy, proxy};
    use zbus::proxy::CacheProperties;
    use zbus::zvariant::{OwnedValue, Value};

    const PORTAL: &str = "org.freedesktop.portal.Desktop";
    const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
    const SETTINGS: &str = "org.freedesktop.portal.Settings";
    const APPEARANCE: &str = "org.freedesktop.appearance";
    const COLOR_SCHEME: &str = "color-scheme";

    /// Starts a thread that keeps the fallback theme of `ctx` on the
    /// desktop's setting. Without a portal nothing changes.
    pub fn follow(ctx: egui::Context) {
        let _ = std::thread::Builder::new()
            .name("theme".into())
            .spawn(move || {
                let _ = watch(&ctx);
            });
    }

    fn watch(ctx: &egui::Context) -> zbus::Result<()> {
        let conn = Connection::session()?;
        let portal: Proxy = proxy::Builder::new(&conn)
            .destination(PORTAL)?
            .path(PORTAL_PATH)?
            .interface(SETTINGS)?
            .cache_properties(CacheProperties::No)
            .build()?;
        let changes = portal.receive_signal("SettingChanged")?;
        let now: zbus::Result<OwnedValue> = portal.call("ReadOne", &(APPEARANCE, COLOR_SCHEME));
        let now = match now {
            Ok(v) => v,
            Err(_) => portal.call("Read", &(APPEARANCE, COLOR_SCHEME))?,
        };
        set(ctx, &now);
        for m in changes {
            let Ok((namespace, key, value)) =
                m.body().deserialize::<(String, String, OwnedValue)>()
            else {
                continue;
            };
            if namespace == APPEARANCE && key == COLOR_SCHEME {
                set(ctx, &value);
            }
        }
        Ok(())
    }

    fn set(ctx: &egui::Context, value: &Value<'_>) {
        if let Some(theme) = color_scheme(value).and_then(super::theme_of_color_scheme) {
            ctx.options_mut(|o| o.fallback_theme = theme);
            ctx.request_repaint();
        }
    }

    /// The number in `value`; `Read` wraps it in one more variant.
    fn color_scheme(value: &Value<'_>) -> Option<u32> {
        match value {
            Value::U32(n) => Some(*n),
            Value::Value(inner) => color_scheme(inner),
            _ => None,
        }
    }
}

/// The theme for the portal's `color-scheme`: 1 prefers dark; 2 prefers
/// light, and 0 (no preference) is what GNOME sends for its light default.
pub fn theme_of_color_scheme(n: u32) -> Option<egui::Theme> {
    match n {
        1 => Some(egui::Theme::Dark),
        0 | 2 => Some(egui::Theme::Light),
        _ => None,
    }
}

/// Height the log panel starts with; the user may drag it.
pub const LOG_HEIGHT: f32 = 240.0;

/// The window's inner size: room for the adaptive form, the longest one,
/// without scrolling, and for the log below it.
pub const WINDOW_SIZE: [f32; 2] = [720.0, 560.0 + LOG_HEIGHT];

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

    /// A window run without a screen: one context kept over the frames.
    struct Window {
        ctx: egui::Context,
        screen: egui::Rect,
    }

    /// A text drawn, where it is, and the part of the window it may show in.
    type Drawn = Vec<(String, egui::Rect, egui::Rect)>;

    impl Window {
        fn new() -> Self {
            Window {
                ctx: egui::Context::default(),
                screen: egui::Rect::from_min_size(egui::Pos2::ZERO, WINDOW_SIZE.into()),
            }
        }

        /// Runs one frame that gets `events`. Gives every text drawn and
        /// whether the window asked to close.
        fn frame(&self, app: &mut SettingsApp, events: Vec<egui::Event>) -> (Drawn, bool) {
            fn walk(s: &egui::Shape, clip: egui::Rect, out: &mut Drawn) {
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
            let input = egui::RawInput {
                screen_rect: Some(self.screen),
                events,
                ..Default::default()
            };
            let mut full = self.ctx.run_ui(input, |ui| layout(app, ui));
            full.textures_delta.clear();
            let mut out = Vec::new();
            for c in &full.shapes {
                walk(&c.shape, c.clip_rect.intersect(self.screen), &mut out);
            }
            let close = full.viewport_output.values().any(|v| {
                v.commands
                    .iter()
                    .any(|c| matches!(c, egui::ViewportCommand::Close))
            });
            (out, close)
        }

        /// Runs the frames the panels take to settle on their sizes and
        /// gives what the last one drew.
        fn settle(&self, app: &mut SettingsApp) -> Drawn {
            let mut out = Vec::new();
            for _ in 0..3 {
                out = self.frame(app, Vec::new()).0;
            }
            out
        }
    }

    fn texts(app: &mut SettingsApp) -> Drawn {
        Window::new().settle(app)
    }

    fn one_line(t: &str) -> String {
        t.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// Every text of `want` is drawn, nothing drawn is cut off, and the
    /// form does not scroll.
    fn assert_all_in_view(app: &SettingsApp, shown: &Drawn, want: &[&str]) {
        for want in want {
            assert!(
                shown.iter().any(|(t, ..)| one_line(t) == one_line(want)),
                "{want:?} not drawn"
            );
        }
        for (text, rect, visible) in shown {
            assert!(
                visible.contains_rect(rect.shrink(0.5)),
                "{text:?} at {rect:?} is cut off by {visible:?}"
            );
        }
        assert!(
            app.form_spare >= 0.0,
            "the form is {} taller than its view",
            -app.form_spare
        );
    }

    /// The labels of the longest form this build shows.
    fn form_labels() -> Vec<&'static str> {
        let mut want = vec![
            CONNECTION_SECTION,
            "upstream",
            UPSTREAM_SUMMARY,
            "listen",
            CURSOR_SECTION,
            "mode",
            "polling_rate",
            SMOOTHING_LABEL,
            SMOOTHING_SUMMARY,
        ];
        if modes()[0] == Mode::Adaptive {
            want.extend(["min_polling_rate", "max_polling_rate", MAX_SUMMARY]);
        }
        if cfg!(target_os = "linux") {
            want.extend([CLIPBOARD_SECTION, CLIPBOARD_LABEL, CLIPBOARD_SUMMARY]);
        }
        want
    }

    #[test]
    fn the_change_on_disk_notice_fits_the_window() {
        let dir = temp_dir("notice");
        let path = dir.join("config.yaml");
        save_form(&path, &form(modes()[0], 1000, 250, 2000)).unwrap();
        let mut app = SettingsApp::new(&path);
        app.form_mut().polling_rate = 500;
        save_form(&path, &form(modes()[0], 2000, 250, 2000)).unwrap();
        app.check_disk();
        assert!(app.has_conflict());
        let shown = texts(&mut app);
        let mut want = form_labels();
        want.extend([CHANGED_ON_DISK, RELOAD_LABEL, OVERWRITE_LABEL, SAVE_LABEL]);
        assert_all_in_view(&app, &shown, &want);
    }

    #[test]
    fn the_whole_form_and_the_saved_line_fit_the_window() {
        let dir = temp_dir("fit");
        let mut app = SettingsApp::new(&dir.join("config.yaml"));
        *app.form_mut() = form(modes()[0], 1000, 250, 2000);
        assert!(app.save(), "{:?}", app.error());
        let shown = texts(&mut app);
        let mut want = form_labels();
        want.extend([SAVE_LABEL, CLOSE_LABEL, SAVED]);
        assert_all_in_view(&app, &shown, &want);
    }

    #[test]
    fn an_error_is_shown_beside_its_row() {
        let dir = temp_dir("beside");
        let path = dir.join("config.yaml");
        let mut app = SettingsApp::new(&path);
        *app.form_mut() = form(Mode::Fixed, 1000, 250, 2000);
        app.form_mut().upstream = "192.0.2.10".into();
        assert!(!app.save());
        let e = app.error().unwrap().to_string();
        assert!(e.starts_with("upstream must be HOST:PORT"), "{e}");
        assert_eq!(app.error_at(Some(Field::Upstream)), Some(e.as_str()));
        assert_eq!(app.error_at(None), None);

        let shown = texts(&mut app);
        assert_all_in_view(&app, &shown, &[e.as_str()]);
        let at = |want: &str| shown.iter().find(|(t, ..)| t == want).unwrap().1;
        let (error, key) = (at(&e), at("upstream"));
        assert!(
            error.y_range().contains(key.center().y),
            "error at {error:?}, upstream at {key:?}"
        );
        assert!(error.left() > key.right());
        assert!(
            !shown.iter().any(|(t, ..)| t == UPSTREAM_SUMMARY),
            "the error takes the place of the summary"
        );
    }

    #[test]
    fn errors_go_to_their_row_while_it_is_shown() {
        assert_eq!(Field::of_error(UPSTREAM_REQUIRED), Some(Field::Upstream));
        assert_eq!(
            Field::of_error("listen must be IP:PORT, for example 127.0.0.1:24800, got x"),
            Some(Field::Listen)
        );
        assert_eq!(
            Field::of_error("polling_rate 4000 is outside min_polling_rate..max_polling_rate"),
            Some(Field::PollingRate)
        );
        assert_eq!(
            Field::of_error("min_polling_rate 1000 is larger than max_polling_rate 250"),
            Some(Field::Range)
        );
        assert_eq!(Field::of_error(ADAPTIVE_ON_WINDOWS), Some(Field::Mode));
        assert_eq!(
            Field::of_error("/x/config.yaml: polling_rate 4000 is outside"),
            None,
            "an error of the file"
        );
        assert_eq!(Field::of_error("cannot write /x/config.yaml: denied"), None);
        assert_eq!(Field::of_error(""), None);

        let fixed = form(Mode::Fixed, 1000, 250, 2000);
        let adaptive = form(Mode::Adaptive, 1000, 250, 2000);
        assert!(!Field::Range.is_shown(&fixed));
        assert!(Field::Range.is_shown(&adaptive));
        assert!(Field::Upstream.is_shown(&fixed));
        assert_eq!(Field::Clipboard.is_shown(&fixed), cfg!(target_os = "linux"));

        let mut app = SettingsApp::new(Path::new("/nonexistent/config.yaml"));
        app.error = Some("min_polling_rate 1000 is larger than max_polling_rate 250".into());
        *app.form_mut() = adaptive;
        assert!(app.error_at(Some(Field::Range)).is_some());
        assert_eq!(app.error_at(None), None);
        app.form_mut().mode = Mode::Fixed;
        assert_eq!(app.error_at(Some(Field::Range)), None);
        assert!(app.error_at(None).is_some(), "its row is hidden");
    }

    #[test]
    fn save_is_offered_only_for_a_change() {
        let dir = temp_dir("offer");
        let path = dir.join("config.yaml");
        write_rate(&path, 250);
        let mut app = SettingsApp::new(&path);
        assert!(!app.can_save());
        app.form_mut().polling_rate = 500;
        assert!(app.can_save());
        app.form_mut().polling_rate = 250;
        assert!(!app.can_save(), "edited back to what the file holds");

        app.form_mut().polling_rate = 500;
        write_rate(&path, 1000);
        app.check_disk();
        assert!(app.has_conflict());
        assert!(!app.can_save(), "Reload or Overwrite first");
        app.reload();
        assert!(!app.can_save());

        std::fs::write(&path, "upstream: 192.0.2.10:24800\nfoo: 1\n").unwrap();
        app.check_disk();
        assert!(app.error().is_some());
        assert!(!app.is_edited());
        assert!(app.can_save(), "saving writes a file that loads");
    }

    fn key(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    #[test]
    fn ctrl_s_saves_and_esc_closes() {
        let dir = temp_dir("keys");
        let path = dir.join("config.yaml");
        write_rate(&path, 250);
        let before = std::fs::read(&path).unwrap();
        let mut app = SettingsApp::new(&path);
        let w = Window::new();
        w.settle(&mut app);
        let ctrl_s = || vec![key(egui::Key::S, egui::Modifiers::COMMAND)];
        let esc = || vec![key(egui::Key::Escape, egui::Modifiers::NONE)];

        let (_, close) = w.frame(&mut app, ctrl_s());
        assert!(!close);
        assert!(!app.is_saved(), "nothing to save");
        assert_eq!(std::fs::read(&path).unwrap(), before);

        app.form_mut().polling_rate = 500;
        w.frame(&mut app, ctrl_s());
        assert!(app.is_saved());
        assert_eq!(load_form(&path).0.polling_rate, 500);

        let (_, close) = w.frame(&mut app, esc());
        assert!(close);
    }

    #[test]
    fn esc_in_a_text_field_leaves_the_field() {
        let dir = temp_dir("esc");
        let path = dir.join("config.yaml");
        write_rate(&path, 250);
        let mut app = SettingsApp::new(&path);
        let w = Window::new();
        let shown = w.settle(&mut app);
        let field = shown
            .iter()
            .find(|(t, ..)| t == "192.0.2.10:24800")
            .expect("upstream field")
            .1
            .center();
        let button = |pressed| egui::Event::PointerButton {
            pos: field,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        w.frame(
            &mut app,
            vec![egui::Event::PointerMoved(field), button(true)],
        );
        w.frame(&mut app, vec![button(false)]);
        w.frame(&mut app, Vec::new());
        assert!(app.typing, "the click put the keyboard in the field");

        let esc = || vec![key(egui::Key::Escape, egui::Modifiers::NONE)];
        let (_, close) = w.frame(&mut app, esc());
        assert!(!close, "the first Esc leaves the field");
        assert!(!app.typing);
        let (_, close) = w.frame(&mut app, esc());
        assert!(close);
    }

    #[test]
    fn color_scheme_picks_the_theme() {
        assert_eq!(theme_of_color_scheme(1), Some(egui::Theme::Dark));
        assert_eq!(theme_of_color_scheme(2), Some(egui::Theme::Light));
        assert_eq!(theme_of_color_scheme(0), Some(egui::Theme::Light));
        assert_eq!(theme_of_color_scheme(3), None);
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
