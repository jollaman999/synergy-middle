//! The install and uninstall window (`--setup`): shows what will be
//! written or removed and where, then does it with `setup::run`.
//!
//! Like the other windows it is a process of its own, one at a time
//! (`LOCK` in the state folder). It installs when the program is not
//! installed and uninstalls when it is. When a folder cannot be written in,
//! it offers to run the same action as administrator.
//!
//! The relay that opens it passes its process id in `RELAY_PID_ENV`; the
//! window leaves that process running on uninstall and tells it through its
//! exit status what to do next: `INSTALLED_EXIT` starts the installed
//! program in its place, `UNINSTALLED_EXIT` quits.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

use eframe::egui;

use crate::config;
use crate::i18n::{Key, Lang, fill};
use crate::i18n_font;
use crate::info_ui;
use crate::instance::{self, Hold};
use crate::settings_ui;
use crate::setup::{self, Action, Elevated, Layout, Outcome, Row};

/// The command line option that opens the window.
pub const FLAG: &str = "--setup";

/// The application name eframe runs the window under. The title bar shows
/// the install or uninstall title in the window's language.
pub const TITLE: &str = "synergy-middle setup";

/// Held by the open window, in the state folder.
pub const LOCK: &str = instance::SETUP;

/// The window's inner size when it opens. It then takes the height its
/// content needs, from `MIN_HEIGHT` up to `MAX_HEIGHT` (and the screen);
/// what does not fit there scrolls.
pub const WINDOW_SIZE: [f32; 2] = [640.0, 320.0];
const MIN_HEIGHT: f32 = 200.0;
const MAX_HEIGHT: f32 = 760.0;
/// Room left between the window and the edges of the screen.
const SCREEN_MARGIN: f32 = 80.0;

/// Set by the relay on the window it opens, to its own process id.
pub const RELAY_PID_ENV: &str = "SYNERGY_MIDDLE_RELAY_PID";

/// The exit status after an install: the relay that opened the window
/// starts the installed program in its place (when it is not that one).
pub const INSTALLED_EXIT: u8 = 4;
/// The exit status after an uninstall: the relay that opened the window
/// quits.
pub const UNINSTALLED_EXIT: u8 = 5;

/// How often the window looks whether the work is done.
const POLL_EVERY: Duration = Duration::from_millis(100);

/// The relay that opened this window, from `RELAY_PID_ENV`.
pub fn relay_pid() -> Option<u32> {
    std::env::var(RELAY_PID_ENV).ok()?.parse().ok()
}

/// `text` with the home folder `home` written as `~` where a path starts
/// with it, as shells write it, so the paths of the window fit on a line.
pub fn shorten_home(text: &str, home: Option<&Path>) -> String {
    let home = home.and_then(Path::to_str).map(|h| h.trim_end_matches('/'));
    let Some(home) = home.filter(|h| !h.is_empty()) else {
        return text.to_string();
    };
    let prefix = format!("{home}/");
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for (i, _) in text.match_indices(&prefix) {
        let starts = text[..i]
            .chars()
            .next_back()
            .is_none_or(|c| c.is_whitespace() || c == '(' || c == ',');
        if starts && i >= last {
            out.push_str(&text[last..i]);
            out.push_str("~/");
            last = i + prefix.len();
        }
    }
    out.push_str(&text[last..]);
    out
}

/// The home folder the window writes as `~`: `HOME`, but not on Windows,
/// where `~` is not how paths are written.
fn home_folder() -> Option<PathBuf> {
    if cfg!(windows) {
        return None;
    }
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// How an action ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finished {
    Ran(Outcome),
    /// Run again as administrator.
    Elevated(Result<Elevated, String>),
}

impl Finished {
    pub fn ok(&self) -> bool {
        match self {
            Finished::Ran(o) => o.ok(),
            Finished::Elevated(Ok(e)) => e.code == Some(0),
            Finished::Elevated(Err(_)) => false,
        }
    }
}

enum Phase {
    Ready,
    Working(Receiver<Finished>),
    Done(Finished),
}

pub struct SetupApp {
    layout: Layout,
    uninstall: bool,
    purge: bool,
    /// The relay that opened the window.
    relay: Option<u32>,
    /// The relay restarts from the installed program after an install.
    restarts: bool,
    rows: Vec<Row>,
    /// Folders the action cannot write in without administrator rights.
    blocked: Vec<PathBuf>,
    phase: Phase,
    /// The language when no font for another is found: the config file's,
    /// or the system's.
    wanted: Lang,
    lang: Lang,
    fonts_for: Option<Lang>,
    styled: bool,
    /// What the window exits with, set once the action is done.
    exit: Arc<AtomicU8>,
    /// Written as `~` at the start of the paths shown.
    home: Option<PathBuf>,
    /// Height the content left free in its view in the last frame; below 0
    /// it scrolls.
    spare: f32,
    /// The height of the content and of what surrounds its view the window
    /// was last sized for.
    fitted_for: (f32, f32),
    /// The height the window asked for and has not got yet.
    asked_height: Option<f32>,
}

impl SetupApp {
    /// A window for `layout`, in `lang`, opened by the relay `relay`. It
    /// uninstalls when the program is installed, else installs.
    pub fn new(layout: Layout, lang: Lang, relay: Option<u32>) -> Self {
        let uninstall = layout.is_installed();
        let restarts = relay.is_some()
            && !uninstall
            && std::env::current_exe().is_ok_and(|e| !setup::same_file(&e, &layout.program));
        let mut app = SetupApp {
            layout,
            uninstall,
            purge: false,
            relay,
            restarts,
            rows: Vec::new(),
            blocked: Vec::new(),
            phase: Phase::Ready,
            wanted: lang,
            lang: Lang::En,
            fonts_for: None,
            styled: false,
            exit: Arc::new(AtomicU8::new(0)),
            home: home_folder(),
            spare: 0.0,
            fitted_for: (0.0, 0.0),
            asked_height: None,
        };
        app.refresh();
        app
    }

    pub fn action(&self) -> Action {
        if self.uninstall {
            Action::Uninstall { purge: self.purge }
        } else {
            Action::Install
        }
    }

    /// What will be done and whether it needs an administrator, again.
    fn refresh(&mut self) {
        self.rows = setup::plan(&self.layout, self.action());
        self.blocked = setup::unwritable(&self.layout, self.action());
    }

    pub fn set_purge(&mut self, purge: bool) {
        self.purge = purge;
        self.refresh();
    }

    pub fn lang(&self) -> Lang {
        self.lang
    }

    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    pub fn blocked(&self) -> &[PathBuf] {
        &self.blocked
    }

    /// Takes the end of the action: the window shows it and exits so that
    /// the relay follows.
    pub fn finish(&mut self, finished: Finished) {
        let code = match (&self.relay, finished.ok(), self.uninstall) {
            (Some(_), true, false) => INSTALLED_EXIT,
            (Some(_), true, true) => UNINSTALLED_EXIT,
            _ => 0,
        };
        self.exit.store(code, Ordering::Relaxed);
        self.phase = Phase::Done(finished);
    }

    /// The exit status the window has now.
    pub fn exit_status(&self) -> u8 {
        self.exit.load(Ordering::Relaxed)
    }

    /// Runs the action in a thread of its own; `elevated` runs it as
    /// administrator.
    fn start(&mut self, elevated: bool) {
        let (tx, rx) = mpsc::channel();
        let layout = self.layout.clone();
        let action = self.action();
        let keep = self.relay;
        std::thread::spawn(move || {
            let finished = if elevated {
                Finished::Elevated(setup::elevate(action))
            } else {
                Finished::Ran(setup::run(&layout, action, keep))
            };
            let _ = tx.send(finished);
        });
        self.phase = Phase::Working(rx);
    }

    fn poll(&mut self) {
        let Phase::Working(rx) = &self.phase else {
            return;
        };
        match rx.try_recv() {
            Ok(f) => self.finish(f),
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => self.finish(Finished::Ran(Outcome {
                done: Vec::new(),
                error: Some("the work ended without a result".into()),
            })),
        }
    }

    fn title(&self) -> Key {
        if self.uninstall {
            Key::SetupUninstallTitle
        } else {
            Key::SetupInstallTitle
        }
    }

    fn follow_language(&mut self, ctx: &egui::Context) {
        if self.fonts_for == Some(self.wanted) {
            return;
        }
        let got = i18n_font::install_fonts(ctx, self.wanted);
        self.fonts_for = Some(self.wanted);
        self.lang = got.shown;
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(
            self.title().text(self.lang).to_string(),
        ));
        ctx.request_repaint();
    }

    /// `text` with the home folder written as `~`.
    fn shown(&self, text: &str) -> String {
        shorten_home(text, self.home.as_deref())
    }

    /// The value of a row: the config file gets a note.
    fn target(&self, row: &Row) -> String {
        let target = self.shown(&row.target);
        if row.what != Key::SetupConfig {
            return target;
        }
        let note = match (self.uninstall, self.purge) {
            (false, _) => Key::SetupCreatedIfMissing,
            (true, false) => Key::SetupKept,
            (true, true) => return target,
        };
        format!("{target} {}", note.text(self.lang))
    }

    fn draw(&mut self, ui: &mut egui::Ui) {
        let lang = self.lang;
        let t = |k: Key| k.text(lang);
        ui.heading(t(self.title()));
        ui.add_space(6.0);
        ui.add(
            egui::Label::new(t(if self.uninstall {
                Key::SetupUninstallIntro
            } else {
                Key::SetupInstallIntro
            }))
            .wrap(),
        );
        ui.add_space(4.0);
        egui::Frame::group(ui.style())
            .inner_margin(egui::Margin::symmetric(12, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                egui::Grid::new("setup-rows")
                    .num_columns(2)
                    .spacing([14.0, 6.0])
                    .show(ui, |ui| {
                        for row in &self.rows {
                            ui.label(t(row.what));
                            ui.add(egui::Label::new(self.target(row)).wrap());
                            ui.end_row();
                        }
                    });
            });
        let ready = matches!(self.phase, Phase::Ready);
        if self.uninstall && (self.layout.config.exists() || self.purge) {
            let mut purge = self.purge;
            if ui
                .add_enabled(ready, egui::Checkbox::new(&mut purge, t(Key::SetupPurge)))
                .changed()
            {
                self.set_purge(purge);
            }
        }
        if let Phase::Done(f) = &self.phase {
            let f = f.clone();
            ui.add_space(8.0);
            self.draw_done(ui, &f);
        }
    }

    /// Gives the window the height its content needs when the height of
    /// the content, shown in a `view` that high, or of the panels around it
    /// changed, so it neither leaves room below nor scrolls. A height the
    /// user gives the window holds until then.
    fn fit(&mut self, ctx: &egui::Context, view: f32, content: f32) {
        let screen = ctx.content_rect();
        let differs = |a: f32, b: f32| (a - b).abs() >= 1.0;
        if self
            .asked_height
            .is_some_and(|a| !differs(a, screen.height()))
        {
            self.asked_height = None;
        }
        let around = screen.height() - view;
        let (was_content, was_around) = self.fitted_for;
        if (content - was_content).abs() < 0.5 && (around - was_around).abs() < 0.5 {
            return;
        }
        self.fitted_for = (content, around);
        let max = ctx
            .input(|i| i.viewport().monitor_size)
            .map_or(MAX_HEIGHT, |m| MAX_HEIGHT.min(m.y - SCREEN_MARGIN))
            .max(MIN_HEIGHT);
        let height = (around + content).ceil().clamp(MIN_HEIGHT, max);
        // A height asked for in an earlier frame may not have come yet.
        let now = self.asked_height.unwrap_or(screen.height());
        if differs(height, now) {
            self.asked_height = Some(height);
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
                screen.width(),
                height,
            )));
        }
    }

    /// What the relay does once the window closes, after the action went
    /// well.
    fn note(&self) -> Option<Key> {
        if self.relay.is_none() {
            None
        } else if self.uninstall {
            Some(Key::SetupQuitNote)
        } else if self.restarts {
            Some(Key::SetupRestartNote)
        } else {
            None
        }
    }

    /// The buttons, kept in view below the rest; before them what stands
    /// in the way.
    fn draw_buttons(&mut self, ui: &mut egui::Ui) {
        let lang = self.lang;
        let t = |k: Key| k.text(lang);
        ui.add_space(6.0);
        let ready = matches!(self.phase, Phase::Ready);
        if ready && !self.blocked.is_empty() {
            let paths: Vec<String> = self
                .blocked
                .iter()
                .map(|p| self.shown(&p.display().to_string()))
                .collect();
            let warn = ui.visuals().warn_fg_color;
            ui.add(
                egui::Label::new(
                    egui::RichText::new(fill(
                        t(Key::SetupNeedsAdmin),
                        &[("paths", &paths.join(", "))],
                    ))
                    .color(warn),
                )
                .wrap(),
            );
            ui.add_space(4.0);
        }
        let mut start = None;
        ui.horizontal(|ui| {
            match &self.phase {
                Phase::Ready => {
                    let (label, elevated) = match (self.blocked.is_empty(), self.uninstall) {
                        (false, _) => (Key::SetupRunAsAdmin, true),
                        (true, false) => (Key::SetupInstallButton, false),
                        (true, true) => (Key::SetupUninstallButton, false),
                    };
                    let fill = if self.uninstall {
                        settings_ui::DANGER_FILL
                    } else {
                        settings_ui::PRIMARY_FILL
                    };
                    let button = settings_ui::filled_button(t(label), fill);
                    if ui.add(button).clicked() {
                        start = Some(elevated);
                    }
                }
                Phase::Working(_) => {
                    ui.spinner();
                    ui.label(t(Key::SetupWorking));
                    return;
                }
                Phase::Done(_) => {}
            }
            if ui.button(t(Key::Close)).on_hover_text("Esc").clicked() {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            }
        });
        ui.add_space(6.0);
        if let Some(elevated) = start {
            self.start(elevated);
        }
    }

    fn draw_done(&mut self, ui: &mut egui::Ui, finished: &Finished) {
        let lang = self.lang;
        let t = |k: Key| k.text(lang);
        let ok_key = if self.uninstall {
            Key::SetupUninstalled
        } else {
            Key::SetupInstalled
        };
        let (lines, error, code): (Vec<String>, Option<String>, Option<String>) = match finished {
            Finished::Ran(o) => (
                o.done.iter().map(|d| self.shown(&d.text(lang))).collect(),
                o.error.as_deref().map(|e| self.shown(e)),
                None,
            ),
            Finished::Elevated(Ok(e)) => (
                e.output.lines().map(|l| self.shown(l)).collect(),
                None,
                Some(e.code.map_or_else(|| "-".to_string(), |c| c.to_string())),
            ),
            Finished::Elevated(Err(e)) => (Vec::new(), Some(e.clone()), None),
        };
        match (&error, finished.ok()) {
            (Some(e), _) => {
                ui.colored_label(
                    ui.visuals().error_fg_color,
                    fill(t(Key::SetupFailed), &[("error", e)]),
                );
            }
            (None, true) => {
                ui.colored_label(settings_ui::ok_color(ui.visuals()), t(ok_key));
                if let Some(k) = self.note() {
                    ui.add(egui::Label::new(t(k)).wrap());
                }
            }
            (None, false) => {}
        }
        if let Some(code) = code {
            ui.label(fill(t(Key::SetupAdminExit), &[("code", &code)]));
        }
        if !lines.is_empty() {
            egui::Frame::group(ui.style())
                .inner_margin(egui::Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    for line in &lines {
                        ui.add(egui::Label::new(egui::RichText::new(line).small()).wrap());
                    }
                });
        }
    }
}

/// Lays out the whole window in `ui`, as high as its content. Esc closes
/// it, except while the action runs.
pub fn layout(app: &mut SetupApp, ui: &mut egui::Ui) {
    if !app.styled {
        settings_ui::style(ui.ctx());
        #[cfg(target_os = "linux")]
        settings_ui::system_theme::follow(ui.ctx().clone());
        app.styled = true;
        ui.ctx().request_repaint();
    }
    app.follow_language(ui.ctx());
    app.poll();
    if matches!(app.phase, Phase::Working(_)) {
        ui.ctx().request_repaint_after(POLL_EVERY);
    } else if ui
        .ctx()
        .input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
    {
        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
    }
    egui::Panel::bottom("setup-buttons").show(ui, |ui| app.draw_buttons(ui));
    egui::CentralPanel::default().show(ui, |ui| {
        let view = ui.available_height();
        let out = egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| app.draw(ui));
        app.spare = view - out.content_size.y;
        app.fit(ui.ctx(), view, out.content_size.y);
    });
}

impl eframe::App for SetupApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        layout(self, ui);
    }
}

pub fn native_options() -> eframe::NativeOptions {
    eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(TITLE)
            .with_inner_size(WINDOW_SIZE)
            .with_icon(settings_ui::window_icon()),
        ..Default::default()
    }
}

/// Opens the window and returns when it closes, with `INSTALLED_EXIT` or
/// `UNINSTALLED_EXIT` when the action was done for the relay that opened
/// it. While another such window is open it exits at once with 0.
pub fn run() -> ExitCode {
    let _instance = match instance::hold_named(LOCK) {
        Hold::Held(f) => Some(f),
        Hold::Taken => {
            eprintln!(
                "the setup window is already open (another one holds {}); exiting",
                instance::shown(LOCK)
            );
            return ExitCode::SUCCESS;
        }
        Hold::Unknown(e) => {
            eprintln!("cannot tell whether the setup window is already open ({e}); opening");
            None
        }
    };
    let Some(layout) = Layout::current() else {
        eprintln!("no home folder: HOME (on Windows LOCALAPPDATA and APPDATA) is not set");
        return ExitCode::FAILURE;
    };
    let lang = info_ui::fallback_language(config::default_path().as_deref());
    let relay = relay_pid();
    // As the other windows do: GNOME draws no frame around Wayland
    // windows, so there the window opens through Xwayland.
    let wayland = std::env::var_os("WAYLAND_DISPLAY");
    let x11 = std::env::var_os("DISPLAY").is_some_and(|d| !d.is_empty());
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").ok();
    let via_x11 = cfg!(target_os = "linux")
        && wayland.is_some()
        && settings_ui::prefer_x11(desktop.as_deref(), x11);
    if via_x11 {
        // SAFETY: no other thread exists yet in this process.
        unsafe { std::env::remove_var("WAYLAND_DISPLAY") };
    }
    let mut result = open(&layout, lang, relay);
    if let (Err(e), true) = (&result, via_x11) {
        eprintln!("cannot open the setup window through X11 ({e}), trying Wayland");
        if let Some(w) = &wayland {
            // SAFETY: the failed window left no threads behind that read the environment.
            unsafe { std::env::set_var("WAYLAND_DISPLAY", w) };
        }
        result = open(&layout, lang, relay);
    }
    match result {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("cannot open the setup window: {e}");
            ExitCode::FAILURE
        }
    }
}

fn open(layout: &Layout, lang: Lang, relay: Option<u32>) -> Result<u8, String> {
    let app = SetupApp::new(layout.clone(), lang, relay);
    let exit = Arc::clone(&app.exit);
    eframe::run_native(TITLE, native_options(), Box::new(|_| Ok(Box::new(app))))
        .map(|()| exit.load(Ordering::Relaxed))
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setup::{Done, Os};
    use std::path::Path;

    fn temp_home(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "synergy-middle-setup-ui-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn layout_in(home: &Path) -> Layout {
        let home = home.as_os_str().to_owned();
        Layout::of(Os::Linux, move |k| (k == "HOME").then(|| home.clone())).unwrap()
    }

    /// A window for `layout` that writes `home` as `~`, as the window does
    /// with `HOME`, so a long `TMPDIR` does not make its paths wrap.
    fn window(layout: &Layout, home: &Path, lang: Lang, relay: Option<u32>) -> SetupApp {
        let mut app = SetupApp::new(layout.clone(), lang, relay);
        app.home = Some(home.to_path_buf());
        app
    }

    /// The texts the window draws after it settled, without a screen.
    fn texts(app: &mut SetupApp) -> Vec<String> {
        texts_in(app, WINDOW_SIZE[1])
    }

    /// As `texts`, in a window `height` high.
    fn texts_in(app: &mut SetupApp, height: f32) -> Vec<String> {
        fn walk(s: &egui::Shape, out: &mut Vec<String>) {
            match s {
                egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, out)),
                egui::Shape::Text(t) => out.push(t.galley.text().to_string()),
                _ => {}
            }
        }
        let ctx = egui::Context::default();
        let screen =
            egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(WINDOW_SIZE[0], height));
        let mut out = Vec::new();
        for _ in 0..3 {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            };
            let mut full = ctx.run_ui(input, |ui| layout(app, ui));
            full.textures_delta.clear();
            out.clear();
            for c in &full.shapes {
                walk(&c.shape, &mut out);
            }
        }
        out
    }

    /// The colour `want` is drawn in on the light theme, after the window
    /// settled.
    fn color_of(app: &mut SetupApp, want: &str) -> Option<egui::Color32> {
        drawn_colors(app, want).0
    }

    /// The colour `want` is drawn in on the light theme and the fills of
    /// the rectangles, after the window settled, in a window as high as it
    /// may grow: long paths (a long `TMPDIR` on macOS) wrap and push the
    /// last lines below a lower one, where they are not drawn.
    fn drawn_colors(app: &mut SetupApp, want: &str) -> (Option<egui::Color32>, Vec<egui::Color32>) {
        fn walk(
            s: &egui::Shape,
            want: &str,
            out: &mut Option<egui::Color32>,
            fills: &mut Vec<egui::Color32>,
        ) {
            match s {
                egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, want, out, fills)),
                egui::Shape::Text(t) if t.galley.text() == want => {
                    *out = t.galley.job.sections.first().map(|s| s.format.color);
                }
                egui::Shape::Rect(r) => fills.push(r.fill),
                _ => {}
            }
        }
        let ctx = egui::Context::default();
        ctx.set_theme(egui::Theme::Light);
        let screen =
            egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(WINDOW_SIZE[0], MAX_HEIGHT));
        let (mut out, mut fills) = (None, Vec::new());
        for _ in 0..3 {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            };
            let mut full = ctx.run_ui(input, |ui| layout(app, ui));
            full.textures_delta.clear();
            out = None;
            fills.clear();
            for c in &full.shapes {
                walk(&c.shape, want, &mut out, &mut fills);
            }
        }
        (out, fills)
    }

    /// The height `app` asks for in a window of `WINDOW_SIZE`, checked to
    /// leave no room below the content of a window that high.
    fn fitted_height(make: impl Fn() -> SetupApp) -> f32 {
        let mut app = make();
        texts(&mut app);
        let height = app.asked_height.unwrap_or(WINDOW_SIZE[1]);
        let mut app = make();
        texts_in(&mut app, height);
        assert!(
            (0.0..2.0).contains(&app.spare) || height == MAX_HEIGHT,
            "{} px left below the content of a window {height} high",
            app.spare
        );
        assert_eq!(app.asked_height, None, "{height} px fits");
        height
    }

    #[test]
    fn the_window_takes_the_height_of_its_content() {
        let home = temp_home("fit");
        let layout = layout_in(&home);
        for lang in Lang::ALL {
            let install = fitted_height(|| window(&layout, &home, lang, None));
            assert!(install < 460.0 - 100.0, "{lang:?}: {install}");
            let lines = |n: usize| {
                let mut app = window(&layout, &home, lang, None);
                app.finish(Finished::Ran(Outcome {
                    done: (0..n)
                        .map(|i| Done::Created(PathBuf::from(format!("/x/{i}"))))
                        .collect(),
                    error: None,
                }));
                app
            };
            let done = fitted_height(|| lines(5));
            assert!(done > install + 80.0, "{lang:?}: {done} after {install}");
            assert_eq!(fitted_height(|| lines(60)), MAX_HEIGHT, "{lang:?}");
        }
        let mut long = window(&layout, &home, Lang::En, None);
        long.finish(Finished::Ran(Outcome {
            done: (0..60)
                .map(|i| Done::Created(PathBuf::from(format!("/x/{i}"))))
                .collect(),
            error: None,
        }));
        texts_in(&mut long, MAX_HEIGHT);
        assert!(long.spare < 0.0, "the rest scrolls");
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn the_home_folder_is_written_as_a_tilde() {
        let home = Some(Path::new("/home/u"));
        for (text, want) in [
            ("/home/u/.local/bin/x", "~/.local/bin/x"),
            ("/home/u/", "~/"),
            ("installed /home/u/a and /home/u/b", "installed ~/a and ~/b"),
            (
                "Cannot write in /home/u/a, /home/u/b.",
                "Cannot write in ~/a, ~/b.",
            ),
            ("(/home/u/a)", "(~/a)"),
            ("/home/u2/a", "/home/u2/a"),
            ("/home/u", "/home/u"),
            ("/srv/home/u/a", "/srv/home/u/a"),
            ("x/home/u/a", "x/home/u/a"),
            ("", ""),
        ] {
            assert_eq!(shorten_home(text, home), want, "{text:?}");
        }
        assert_eq!(
            shorten_home("/home/u/a", Some(Path::new("/home/u/"))),
            "~/a"
        );
        assert_eq!(shorten_home("/home/u/a", None), "/home/u/a");
        assert_eq!(shorten_home("/a", Some(Path::new("/"))), "/a");
    }

    #[test]
    fn the_window_shows_paths_from_home() {
        let home = temp_home("tilde");
        let layout = layout_in(&home);
        let mut app = window(&layout, &home, Lang::En, None);
        let shown = texts(&mut app);
        assert!(has(&shown, "~/.local/bin/synergy-middle"), "{shown:?}");
        assert!(has(
            &shown,
            "~/.config/synergy-middle/config.yaml (created only if it does not exist)"
        ));
        assert!(
            !shown.iter().any(|t| t.contains(&*home.to_string_lossy())),
            "{shown:?}"
        );
        app.finish(Finished::Ran(Outcome {
            done: vec![Done::Created(layout.program.clone())],
            error: None,
        }));
        let shown = texts(&mut app);
        assert!(
            has(&shown, "created ~/.local/bin/synergy-middle"),
            "{shown:?}"
        );
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn uninstall_is_red_and_install_blue() {
        let home = temp_home("red");
        let layout = layout_in(&home);
        std::fs::create_dir_all(layout.program.parent().unwrap()).unwrap();
        std::fs::write(&layout.program, "x").unwrap();
        let mut app = window(&layout, &home, Lang::En, None);
        let (text, fills) = drawn_colors(&mut app, "Uninstall");
        assert_eq!(text, Some(egui::Color32::WHITE));
        assert!(fills.contains(&settings_ui::DANGER_FILL), "{fills:?}");
        std::fs::remove_file(&layout.program).unwrap();
        let mut app = window(&layout, &home, Lang::En, None);
        let (text, fills) = drawn_colors(&mut app, "Install");
        assert_eq!(text, Some(egui::Color32::WHITE));
        assert!(fills.contains(&settings_ui::PRIMARY_FILL), "{fills:?}");
        assert!(!fills.contains(&settings_ui::DANGER_FILL), "{fills:?}");
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_finished_action_is_told_in_green() {
        let home = temp_home("green");
        let layout = layout_in(&home);
        let mut app = window(&layout, &home, Lang::En, None);
        app.finish(Finished::Ran(Outcome {
            done: Vec::new(),
            error: None,
        }));
        let green = settings_ui::ok_color(&egui::Visuals::light());
        assert_eq!(color_of(&mut app, "Installed."), Some(green));
        std::fs::remove_dir_all(&home).unwrap();
    }

    fn has(texts: &[String], want: &str) -> bool {
        let one = |t: &str| t.split_whitespace().collect::<Vec<_>>().join(" ");
        texts.iter().any(|t| one(t) == one(want))
    }

    #[test]
    fn install_window_lists_where_everything_goes() {
        let home = temp_home("install");
        let layout = layout_in(&home);
        let mut app = window(&layout, &home, Lang::En, None);
        assert_eq!(app.action(), Action::Install);
        assert!(app.blocked().is_empty(), "{:?}", app.blocked());
        let shown = texts(&mut app);
        for want in [
            "Install synergy-middle",
            "Program",
            "Start at login",
            "Menu entry",
            "Icon",
            "Config file",
            "Install",
            "Close",
        ] {
            assert!(has(&shown, want), "{want:?} not in {shown:?}");
        }
        assert!(has(&shown, "~/.local/bin/synergy-middle"), "{shown:?}");
        assert!(has(
            &shown,
            "~/.config/synergy-middle/config.yaml (created only if it does not exist)"
        ));
        assert!(!has(&shown, "Also delete the config file"));
        assert!(!has(&shown, "Run as administrator"));
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn uninstall_window_offers_to_delete_the_config_too() {
        let home = temp_home("uninstall");
        let layout = layout_in(&home);
        std::fs::create_dir_all(layout.program.parent().unwrap()).unwrap();
        std::fs::write(&layout.program, "x").unwrap();
        std::fs::create_dir_all(layout.config.parent().unwrap()).unwrap();
        std::fs::write(&layout.config, "upstream: a:1\n").unwrap();
        let mut app = window(&layout, &home, Lang::En, Some(1));
        assert_eq!(app.action(), Action::Uninstall { purge: false });
        let shown = texts(&mut app);
        for want in [
            "Uninstall synergy-middle",
            "Also delete the config file",
            "Uninstall",
        ] {
            assert!(has(&shown, want), "{want:?} not in {shown:?}");
        }
        let config = "~/.config/synergy-middle/config.yaml";
        assert!(has(&shown, &format!("{config} (kept)")), "{shown:?}");
        app.set_purge(true);
        assert_eq!(app.action(), Action::Uninstall { purge: true });
        assert!(has(&texts(&mut app), config));
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn the_exit_status_tells_the_relay_what_to_do() {
        let home = temp_home("exit");
        let layout = layout_in(&home);
        let ok = || {
            Finished::Ran(Outcome {
                done: vec![Done::Created(PathBuf::from("/x"))],
                error: None,
            })
        };
        let failed = Finished::Ran(Outcome {
            done: Vec::new(),
            error: Some("cannot write /x: denied".into()),
        });

        let mut app = window(&layout, &home, Lang::En, Some(1));
        assert_eq!(app.exit_status(), 0, "nothing done yet");
        app.finish(failed.clone());
        assert_eq!(app.exit_status(), 0);
        let shown = texts_in(&mut app, MAX_HEIGHT);
        assert!(has(&shown, "Failed: cannot write /x: denied"), "{shown:?}");
        app.finish(ok());
        assert_eq!(app.exit_status(), INSTALLED_EXIT);
        let shown = texts_in(&mut app, MAX_HEIGHT);
        assert!(has(&shown, "Installed."), "{shown:?}");
        assert!(has(&shown, "created /x"), "{shown:?}");
        assert!(has(
            &shown,
            "When this window closes, synergy-middle restarts from the installed program."
        ));
        assert!(has(&shown, "Close") && !has(&shown, "Install"));

        let mut alone = window(&layout, &home, Lang::En, None);
        alone.finish(ok());
        assert_eq!(alone.exit_status(), 0, "no relay to tell");

        std::fs::create_dir_all(layout.program.parent().unwrap()).unwrap();
        std::fs::write(&layout.program, "x").unwrap();
        let mut un = window(&layout, &home, Lang::En, Some(1));
        un.finish(Finished::Elevated(Ok(Elevated {
            code: Some(0),
            output: "removed /y\n".into(),
        })));
        assert_eq!(un.exit_status(), UNINSTALLED_EXIT);
        let shown = texts_in(&mut un, MAX_HEIGHT);
        assert!(has(&shown, "removed /y"), "{shown:?}");
        assert!(has(
            &shown,
            "When this window closes, synergy-middle quits."
        ));
        assert!(has(
            &shown,
            "The run as administrator ended with exit code 0."
        ));
        un.finish(Finished::Elevated(Ok(Elevated {
            code: Some(1),
            output: String::new(),
        })));
        assert_eq!(un.exit_status(), 0);
        un.finish(Finished::Elevated(Err("cancelled".into())));
        assert_eq!(un.exit_status(), 0);
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_folder_that_cannot_be_written_asks_for_an_administrator() {
        let home = temp_home("blocked");
        let layout = layout_in(&home);
        let bin = layout.program.parent().unwrap().to_path_buf();
        std::fs::create_dir_all(&bin).unwrap();
        set_mode(&bin, 0o555);
        if std::fs::write(bin.join("probe"), "").is_ok() {
            // Root, or a system without modes: nothing is blocked there.
            set_mode(&bin, 0o755);
            std::fs::remove_dir_all(&home).unwrap();
            return;
        }
        let mut app = window(&layout, &home, Lang::En, None);
        assert_eq!(app.blocked(), [bin.clone()]);
        let shown = texts(&mut app);
        assert!(has(&shown, "Run as administrator"), "{shown:?}");
        let (text, fills) = drawn_colors(&mut app, "Run as administrator");
        assert_eq!(text, Some(egui::Color32::WHITE));
        assert!(fills.contains(&settings_ui::PRIMARY_FILL), "{fills:?}");
        assert!(has(
            &shown,
            "Cannot write in ~/.local/bin. Run it as administrator to go on."
        ));
        set_mode(&bin, 0o755);
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[cfg(unix)]
    fn set_mode(p: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[cfg(not(unix))]
    fn set_mode(_: &Path, _: u32) {}

    #[test]
    fn every_language_draws_the_window() {
        let home = temp_home("langs");
        let layout = layout_in(&home);
        for lang in Lang::ALL {
            let mut app = window(&layout, &home, lang, None);
            let shown = texts(&mut app);
            let want = app.lang();
            assert!(
                has(&shown, Key::SetupInstallTitle.text(want)),
                "{lang:?}: {shown:?}"
            );
        }
        std::fs::remove_dir_all(&home).unwrap();
    }
}
