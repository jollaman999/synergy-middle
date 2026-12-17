//! The info window: the program's version and what the running relay is
//! doing, read from `status.json` (see `status_file`) every `READ_EVERY`.
//!
//! Like the settings window it is a process of its own, one at a time
//! (`LOCK` in the state folder), drawn with egui in the language the tray
//! shows. No paths are shown: they belong in the log.
//!
//! While a relay runs, the latest release it knows of is shown with buttons
//! to check again and to install a newer one; they ask the relay through
//! `update::REQUEST_FILE` beside `status.json`.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant, SystemTime};

use eframe::egui;

use crate::adapt::ShownSignal;
use crate::clipboard::ClipState;
use crate::config::{self, Mode};
use crate::i18n::{self, Key, Lang, fill};
use crate::i18n_font;
use crate::instance::{self, Hold};
use crate::settings_ui;
use crate::status_file::{self, Found, Snapshot};
use crate::tray::{APP_NAME, State, icon};
use crate::update::{self, Phase, Request};
use crate::window_fit::Fit;

/// The command line option that opens the window.
pub const FLAG: &str = "--info";

/// The application name eframe runs the window under. The title bar shows
/// `Key::InfoWindowTitle` in the window's language.
pub const TITLE: &str = "synergy-middle info";

/// Held by the open info window, in the state folder.
pub const LOCK: &str = instance::INFO;

/// How often `status.json` is read.
pub const READ_EVERY: Duration = Duration::from_millis(500);

/// The window's inner size when it opens. It then takes the height its
/// content needs, from `MIN_HEIGHT` up to `MAX_HEIGHT` (and the screen);
/// what does not fit there scrolls.
pub const WINDOW_SIZE: [f32; 2] = [520.0, 580.0];
const MIN_HEIGHT: f32 = 240.0;
const MAX_HEIGHT: f32 = 760.0;

pub const REPOSITORY: &str = "https://github.com/jollaman999/synergy-middle";

/// The git commit the program was built from, "unknown" without git.
pub const COMMIT: &str = env!("SYNERGY_MIDDLE_COMMIT");

/// The version and commit the window shows: the running relay's, or this
/// program's when no relay runs or the relay does not say.
pub fn shown_build(found: &Found) -> (String, String) {
    match found {
        Found::Running(s) => (
            s.version.clone(),
            s.commit.clone().unwrap_or_else(|| COMMIT.to_string()),
        ),
        _ => (env!("CARGO_PKG_VERSION").to_string(), COMMIT.to_string()),
    }
}

/// Width of the column of names, the same in both sections.
const LABEL_WIDTH: f32 = 150.0;
const COLUMN_GAP: f32 = 14.0;

pub struct InfoApp {
    /// None in unit tests, which set what is found themselves.
    status_path: Option<PathBuf>,
    /// Where requests to the relay go; beside `status_path`.
    request_path: Option<PathBuf>,
    /// The request the buttons made last, for tests.
    requested: Option<Request>,
    found: Found,
    next_read: Instant,
    /// The language while no relay runs: the config file's, or the system's.
    fallback: Lang,
    /// The language the window is drawn in: the relay's, or English when no
    /// font for it was found.
    lang: Lang,
    /// The language the fonts were last set up for.
    fonts_for: Option<Lang>,
    styled: bool,
    /// Height the content left free in its view in the last frame; below 0
    /// it scrolls.
    spare: f32,
    /// The height the window takes.
    fit: Fit,
}

impl InfoApp {
    /// A window reading `status_path`, in `fallback` while no relay runs.
    pub fn new(status_path: Option<PathBuf>, fallback: Lang) -> Self {
        let request_path = status_path
            .as_deref()
            .and_then(Path::parent)
            .map(|d| d.join(update::REQUEST_FILE));
        let mut app = InfoApp {
            status_path,
            request_path,
            requested: None,
            found: Found::NotRunning,
            next_read: Instant::now(),
            fallback,
            lang: Lang::En,
            fonts_for: None,
            styled: false,
            spare: 0.0,
            fit: Fit::new(MIN_HEIGHT, MAX_HEIGHT),
        };
        app.poll(Instant::now());
        app
    }

    /// A window showing `found` and reading nothing.
    pub fn showing(found: Found, fallback: Lang) -> Self {
        let mut app = InfoApp::new(None, fallback);
        app.found = found;
        app
    }

    /// The language the window is drawn in.
    pub fn lang(&self) -> Lang {
        self.lang
    }

    pub fn found(&self) -> &Found {
        &self.found
    }

    /// Reads `status.json` again when it is time.
    pub fn poll(&mut self, now: Instant) {
        if now < self.next_read {
            return;
        }
        self.next_read = now + READ_EVERY;
        if let Some(p) = &self.status_path {
            self.found = status_file::read(p, status_file::alive);
        }
    }

    fn wanted_lang(&self) -> Lang {
        match &self.found {
            Found::Running(s) => s.lang,
            Found::NotRunning | Found::Unreadable(_) => self.fallback,
        }
    }

    /// Gives the window the fonts of the relay's language when that
    /// changed, and draws it in that language from then on.
    fn follow_language(&mut self, ctx: &egui::Context) {
        let wanted = self.wanted_lang();
        if self.fonts_for == Some(wanted) {
            return;
        }
        let got = i18n_font::install_fonts(ctx, wanted);
        self.fonts_for = Some(wanted);
        self.lang = got.shown;
        i18n::set(self.lang);
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(
            Key::InfoWindowTitle.text(self.lang).to_string(),
        ));
        ctx.request_repaint();
    }

    /// Asks the relay for `req`.
    fn request(&mut self, req: Request) {
        self.requested = Some(req);
        if let Some(p) = &self.request_path
            && let Err(e) = update::write_request(p, req)
        {
            eprintln!("info: cannot write {}: {e}", p.display());
        }
    }

    /// Draws the window; gives what a button asked for.
    fn draw(&self, ui: &mut egui::Ui, now_unix: u64) -> Option<Request> {
        let lang = self.lang;
        let t = |k: Key| k.text(lang);
        let mut asked = None;
        settings_ui::group(ui, t(Key::SectionProgram), |ui| {
            rows(ui, "program", |ui, w| {
                row(ui, w, t(Key::InfoName), &[APP_NAME.into()]);
                // The running relay's version and commit: this window may
                // have been opened by an older or newer one.
                let (version, commit) = shown_build(&self.found);
                row(ui, w, t(Key::InfoVersion), &[version.into()]);
                if let Found::Running(s) = &self.found {
                    asked = update_row(ui, w, s, lang);
                }
                row(ui, w, t(Key::InfoCommit), &[commit.into()]);
                row(
                    ui,
                    w,
                    t(Key::InfoLicense),
                    &[env!("CARGO_PKG_LICENSE").into()],
                );
                ui.vertical(|ui| ui.label(t(Key::InfoSource)));
                let link = ui.vertical(|ui| ui.link(REPOSITORY)).inner;
                if link.on_hover_text(REPOSITORY).clicked() {
                    open_url(REPOSITORY);
                }
                ui.end_row();
            });
        });
        settings_ui::group(ui, t(Key::SectionRelay), |ui| match &self.found {
            Found::NotRunning => {
                ui.add(egui::Label::new(egui::RichText::new(t(Key::InfoNotRunning)).weak()).wrap());
            }
            Found::Unreadable(why) => {
                ui.add(egui::Label::new(t(Key::InfoUnreadable)).wrap())
                    .on_hover_text(why);
            }
            Found::Running(s) => {
                rows(ui, "relay", |ui, w| relay_rows(ui, w, s, lang, now_unix));
            }
        });
        asked
    }
}

/// What `s` says of updates, in `lang`, and whether it is an error.
pub fn update_text(s: &Snapshot, lang: Lang) -> (String, bool) {
    let version = s.update.as_ref().map(|a| a.latest.as_str());
    let with = |k: Key, name: &str, v: &str| fill(k.text(lang), &[(name, &v)]);
    match (&s.update_state, version) {
        (Phase::Failed(why), _) => (with(Key::InfoUpdateFailed, "why", why), true),
        (Phase::Installing, Some(v)) => (with(Key::InfoUpdateInstalling, "version", v), false),
        (Phase::Checking, _) => (Key::InfoUpdateChecking.text(lang).into(), false),
        (_, Some(v)) => (with(Key::InfoUpdateAvailable, "version", v), false),
        (Phase::UpToDate, None) => (Key::InfoUpdateUpToDate.text(lang).into(), false),
        (Phase::Off, None) => (Key::InfoUpdateOff.text(lang).into(), false),
        (_, None) => (Key::InfoUpdateNotChecked.text(lang).into(), false),
    }
}

/// The latest release the relay knows of, with a button to check again and,
/// while a newer one is known, one to install it.
fn update_row(ui: &mut egui::Ui, w: f32, s: &Snapshot, lang: Lang) -> Option<Request> {
    let busy = matches!(s.update_state, Phase::Checking | Phase::Installing);
    let (text, error) = update_text(s, lang);
    let mut text = egui::RichText::new(text);
    if error {
        text = text.color(ui.visuals().error_fg_color);
    }
    let mut asked = None;
    ui.vertical(|ui| ui.label(Key::InfoUpdate.text(lang)));
    ui.vertical(|ui| {
        ui.set_width(w);
        match &s.update {
            Some(a) if !error && !a.url.is_empty() => {
                if ui.link(text).on_hover_text(&a.url).clicked() {
                    open_url(&a.url);
                }
            }
            _ => {
                ui.add(egui::Label::new(text).wrap());
            }
        }
        ui.horizontal_wrapped(|ui| {
            let check = egui::Button::new(Key::InfoCheckUpdates.text(lang));
            if ui.add_enabled(!busy, check).clicked() {
                asked = Some(Request::Check);
            }
            if let Some(a) = &s.update {
                let label = fill(Key::InfoInstallUpdate.text(lang), &[("version", &a.latest)]);
                if ui.add_enabled(!busy, egui::Button::new(label)).clicked() {
                    asked = Some(Request::Install);
                }
            }
        });
    });
    ui.end_row();
    asked
}

/// Radius of the state dot before the state.
const DOT_RADIUS: f32 = 5.0;

/// The colour of the tray's dot for `state`, and the colour the state is
/// written in on `v`, where it is not the usual one: green while
/// connected, amber while the server cannot be reached, red for an error in
/// the config file. The dot's own green and amber are too light to read as
/// text on the light theme.
pub fn state_colors(state: State, v: &egui::Visuals) -> (egui::Color32, Option<egui::Color32>) {
    let icon::Rgb(r, g, b) = icon::dot(state).unwrap_or(icon::GRAY);
    let dot = egui::Color32::from_rgb(r, g, b);
    let text = match state {
        State::Connected => Some(settings_ui::ok_color(v)),
        State::WaitingForClient => None,
        State::UpstreamUnreachable if v.dark_mode => Some(dot),
        State::UpstreamUnreachable => Some(egui::Color32::from_rgb(160, 100, 0)),
        State::ConfigError => Some(v.error_fg_color),
    };
    (dot, text)
}

/// The state row: the tray's dot, then the state.
fn state_row(ui: &mut egui::Ui, w: f32, name: &str, state: State, lang: Lang) {
    let (dot, color) = state_colors(state, ui.visuals());
    let mut text = egui::RichText::new(state.label(lang));
    if let Some(c) = color {
        text = text.color(c);
    }
    ui.vertical(|ui| ui.label(name));
    ui.horizontal_top(|ui| {
        ui.set_width(w);
        let size = egui::vec2(
            2.0 * DOT_RADIUS + 2.0,
            ui.text_style_height(&egui::TextStyle::Body),
        );
        let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
        let edge = egui::Stroke::new(1.0, egui::Color32::from_black_alpha(90));
        ui.painter().circle(rect.center(), DOT_RADIUS, dot, edge);
        ui.add(egui::Label::new(text).wrap());
    });
    ui.end_row();
}

/// The rows about the running relay.
fn relay_rows(ui: &mut egui::Ui, w: f32, s: &Snapshot, lang: Lang, now_unix: u64) {
    let t = |k: Key| k.text(lang);
    state_row(ui, w, t(Key::InfoState), s.state, lang);
    if let Some(e) = &s.error {
        let e = egui::RichText::new(e).color(ui.visuals().error_fg_color);
        row(ui, w, t(Key::InfoError), &[e]);
    }
    row(ui, w, t(Key::InfoRate), &[rate_line(s).into()]);
    row(ui, w, t(Key::InfoListen), &[s.listen.as_str().into()]);
    row(ui, w, t(Key::InfoUpstream), &[s.upstream.as_str().into()]);
    let clients: Vec<egui::RichText> = if s.clients.is_empty() {
        vec![egui::RichText::new(t(Key::InfoNoClients)).weak()]
    } else {
        s.clients
            .iter()
            .map(|c| match &c.process {
                Some(p) => format!("{p}  {}", c.address).into(),
                None => c.address.as_str().into(),
            })
            .collect()
    };
    row(ui, w, t(Key::InfoClients), &clients);
    if let Some(signal) = &s.signal {
        row(
            ui,
            w,
            t(Key::InfoSignal),
            &[signal_text(lang, signal).into()],
        );
    }
    if let Some(clip) = &s.clipboard {
        row(
            ui,
            w,
            t(Key::SectionClipboard),
            &[clipboard_text(lang, clip).into()],
        );
    }
    let priority = s.thread_priority.as_deref().unwrap_or("-");
    row(ui, w, t(Key::InfoThreadPriority), &[priority.into()]);
    if let Some(client) = &s.client_priority {
        row(ui, w, t(Key::InfoClientPriority), &[client.as_str().into()]);
    }
    if !s.started.is_empty() {
        row(ui, w, t(Key::InfoStarted), &[s.started.as_str().into()]);
    }
    let up = status_file::uptime(now_unix.saturating_sub(s.started_unix));
    row(ui, w, t(Key::InfoUptime), &[up.into()]);
}

/// "1000 Hz · adaptive 250-2000 Hz" or "1000 Hz · fixed".
pub fn rate_line(s: &Snapshot) -> String {
    match s.mode {
        Mode::Adaptive => format!(
            "{} Hz · adaptive {}-{} Hz",
            s.polling_rate_hz, s.min_polling_rate, s.max_polling_rate
        ),
        Mode::Fixed => format!("{} Hz · fixed", s.polling_rate_hz),
    }
}

/// What adaptive mode measures, from the relay's `signal`, in `lang`; the
/// reason no display server socket was found stays in English. A text the
/// window cannot read is shown as it is.
pub fn signal_text(lang: Lang, signal: &str) -> String {
    match ShownSignal::parse(signal) {
        Some(ShownSignal::Socket {
            client,
            display,
            channel,
            sockets,
        }) => {
            let sockets = match sockets {
                1 => Key::InfoOneSocket.text(lang).to_string(),
                n => fill(Key::InfoSockets.text(lang), &[("n", &n)]),
            };
            fill(
                Key::InfoSignalSocket.text(lang),
                &[
                    ("client", &client),
                    ("display", &display),
                    ("channel", &channel.as_str()),
                    ("sockets", &sockets),
                ],
            )
        }
        Some(ShownSignal::RoundTrip { why }) => {
            fill(Key::InfoSignalRoundTrip.text(lang), &[("why", &why)])
        }
        None => signal.to_string(),
    }
}

/// The clipboard state in `lang`; reasons stay in English.
pub fn clipboard_text(lang: Lang, clip: &ClipState) -> String {
    let (key, why) = match clip {
        ClipState::Off => (Key::InfoClipOff, None),
        ClipState::Opening => (Key::InfoClipOpening, None),
        ClipState::WaitingForPermission => (Key::InfoClipWaiting, None),
        ClipState::Ready => (Key::InfoClipReady, None),
        ClipState::Reconnecting(why) => (Key::InfoClipReconnecting, Some(why)),
        ClipState::Stopped(why) => (Key::InfoClipStopped, Some(why)),
    };
    match why {
        Some(why) => fill(key.text(lang), &[("why", why)]),
        None => key.text(lang).to_string(),
    }
}

/// A grid of names and values. `add` gets the width left for the values.
fn rows(ui: &mut egui::Ui, id: &str, add: impl FnOnce(&mut egui::Ui, f32)) {
    let width = ui.available_width() - LABEL_WIDTH - COLUMN_GAP;
    egui::Grid::new(id)
        .num_columns(2)
        .min_col_width(LABEL_WIDTH)
        .spacing([COLUMN_GAP, 6.0])
        .show(ui, |ui| add(ui, width));
}

/// A name and its value, one line each in `lines`, wrapped to `width`.
fn row(ui: &mut egui::Ui, width: f32, name: &str, lines: &[egui::RichText]) {
    ui.vertical(|ui| ui.label(name));
    ui.vertical(|ui| {
        ui.set_width(width);
        for line in lines {
            ui.add(egui::Label::new(line.clone()).wrap());
        }
    });
    ui.end_row();
}

/// Opens `url` in the desktop's browser. eframe is built without its own
/// link opener, so egui's links do nothing by themselves.
/// Linux: asks the desktop portal to open `url`. The portal starts the
/// browser with the right to come to the front, which a browser started by
/// this window does not get on GNOME (it opens behind).
#[cfg(target_os = "linux")]
fn open_through_portal(url: &str) -> zbus::Result<()> {
    use std::collections::HashMap;
    use zbus::zvariant::Value;
    let conn = zbus::blocking::Connection::session()?;
    let options: HashMap<&str, Value> = HashMap::new();
    conn.call_method(
        Some("org.freedesktop.portal.Desktop"),
        "/org/freedesktop/portal/desktop",
        Some("org.freedesktop.portal.OpenURI"),
        "OpenURI",
        &("", url, options),
    )?;
    Ok(())
}

fn open_url(url: &str) {
    #[cfg(target_os = "linux")]
    match open_through_portal(url) {
        Ok(()) => return,
        Err(e) => eprintln!("info: the portal cannot open {url} ({e}); trying xdg-open"),
    }
    #[cfg(windows)]
    let mut cmd = {
        let mut c = Command::new(crate::setup::windows_program("rundll32.exe"));
        c.arg("url.dll,FileProtocolHandler");
        c
    };
    #[cfg(target_os = "macos")]
    let mut cmd = Command::new("open");
    #[cfg(not(any(windows, target_os = "macos")))]
    let mut cmd = Command::new("xdg-open");
    match cmd
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
    {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(e) => eprintln!("info: cannot open {url}: {e}"),
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Lays out the whole window in `ui`: the sections, and below them a Close
/// button. Esc closes it too.
pub fn layout(app: &mut InfoApp, ui: &mut egui::Ui) {
    if !app.styled {
        settings_ui::style(ui.ctx());
        #[cfg(target_os = "linux")]
        settings_ui::system_theme::follow(ui.ctx().clone());
        app.styled = true;
        ui.ctx().request_repaint();
    }
    app.follow_language(ui.ctx());
    if ui
        .ctx()
        .input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
    {
        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
    }
    let now = unix_now();
    let close = Key::Close.text(app.lang);
    egui::Panel::bottom("info-buttons").show(ui, |ui| {
        ui.add_space(6.0);
        if ui.button(close).on_hover_text("Esc").clicked() {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
        }
        ui.add_space(6.0);
    });
    egui::CentralPanel::default().show(ui, |ui| {
        let view = ui.available_height();
        let out = egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| app.draw(ui, now));
        app.spare = view - out.content_size.y;
        app.fit.fit(ui.ctx(), view, out.content_size.y);
        if let Some(req) = out.inner {
            app.request(req);
        }
    });
}

impl eframe::App for InfoApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        instance::raise_when_asked(ctx, LOCK);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.poll(Instant::now());
        ui.ctx().request_repaint_after(READ_EVERY);
        layout(self, ui);
    }
}

pub fn native_options() -> eframe::NativeOptions {
    eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_app_id(settings_ui::APP_ID)
            .with_title(TITLE)
            .with_inner_size(WINDOW_SIZE)
            .with_icon(settings_ui::window_icon()),
        ..Default::default()
    }
}

/// The language while no relay runs: `language` in `config`, else the
/// system's.
pub(crate) fn fallback_language(config: Option<&Path>) -> Lang {
    config
        .filter(|p| p.exists())
        .and_then(|p| config::load(p).ok())
        .and_then(|raw| raw.language)
        .unwrap_or_default()
        .resolve()
}

/// Opens the info window and returns when it closes. While another info
/// window is open it exits at once with 0. `config` gives the language
/// while no relay runs.
pub fn run(config: Option<&Path>) -> ExitCode {
    let _instance = match instance::hold_named(LOCK) {
        Hold::Held(f) => {
            instance::opened(LOCK);
            Some(f)
        }
        Hold::Taken => {
            eprintln!(
                "the info window is already open (another one holds {}); \
                 asking it to come to the front and exiting",
                instance::shown(LOCK)
            );
            instance::request_raise(LOCK);
            return ExitCode::SUCCESS;
        }
        Hold::Unknown(e) => {
            eprintln!("cannot tell whether the info window is already open ({e}); opening");
            None
        }
    };
    let fallback = fallback_language(config);
    // As the settings window does: GNOME draws no frame around Wayland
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
    let mut result = open(fallback);
    if let (Err(e), true) = (&result, via_x11) {
        eprintln!("cannot open the info window through X11 ({e}), trying Wayland");
        if let Some(w) = &wayland {
            // SAFETY: the failed window left no threads behind that read the environment.
            unsafe { std::env::set_var("WAYLAND_DISPLAY", w) };
        }
        result = open(fallback);
    }
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("cannot open the info window: {e}");
            ExitCode::FAILURE
        }
    }
}

fn open(fallback: Lang) -> Result<(), String> {
    let app = InfoApp::new(status_file::path(), fallback);
    eframe::run_native(TITLE, native_options(), Box::new(|_| Ok(Box::new(app))))
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status_file::Client;

    /// A text drawn, where it is, and the part of the window it may show in.
    type Drawn = Vec<(String, egui::Rect, egui::Rect)>;

    /// Runs the frames the window takes to settle in a window of
    /// `WINDOW_SIZE` without a screen, and gives what the last one drew.
    fn texts(app: &mut InfoApp) -> Drawn {
        texts_in(app, WINDOW_SIZE[1])
    }

    /// As `texts`, in a window `height` high.
    fn texts_in(app: &mut InfoApp, height: f32) -> Drawn {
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
                walk(&c.shape, c.clip_rect.intersect(screen), &mut out);
            }
        }
        out
    }

    fn one_line(t: &str) -> String {
        t.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    fn drawn(shown: &Drawn, want: &str) -> bool {
        shown.iter().any(|(t, ..)| one_line(t) == one_line(want))
    }

    fn snapshot(lang: Lang) -> Snapshot {
        Snapshot {
            pid: 1,
            version: "0.3.0".into(),
            commit: Some("1234abc".into()),
            lang,
            started: "2026-12-16 09:30:05".into(),
            started_unix: unix_now() - 3_725,
            state: State::Connected,
            error: None,
            polling_rate_hz: 1000,
            mode: Mode::Adaptive,
            min_polling_rate: 250,
            max_polling_rate: 2000,
            listen: "127.0.0.1:24800".into(),
            upstream: "192.0.2.10:24800".into(),
            signal: Some("synergyc[12345] -> kwin_wayland[1234] via libei, 1 socket".into()),
            clipboard: Some(ClipState::WaitingForPermission),
            thread_priority: Some("nice -15 (rtkit; realtime refused: not permitted)".into()),
            client_priority: Some("synergy-core[784072] 12 threads nice -15".into()),
            clients: vec![Client {
                address: "127.0.0.1:51234".into(),
                process: Some("synergyc[12345]".into()),
            }],
            update: Some(update::Available {
                latest: "10.20.30".into(),
                url: "https://github.com/jollaman999/synergy-middle/releases/tag/v10.20.30".into(),
            }),
            update_state: Phase::Available,
        }
    }

    /// The window is drawn in `lang` where this machine has a font for it.
    fn assert_drawn_in(app: &InfoApp, lang: Lang) {
        if !lang.needs_cjk_font() || i18n_font::find(lang).is_some() {
            assert_eq!(app.lang(), lang);
        } else {
            assert_eq!(app.lang(), Lang::En, "no font for {lang:?}");
        }
    }

    /// Every text of `want` is drawn and nothing drawn is cut off.
    fn assert_all_in_view(shown: &Drawn, want: &[&str]) {
        for want in want {
            assert!(drawn(shown, want), "{want:?} not drawn");
        }
        for (text, rect, visible) in shown {
            assert!(
                visible.contains_rect(rect.shrink(0.5)),
                "{text:?} at {rect:?} is cut off by {visible:?}"
            );
        }
    }

    /// The texts always drawn, with the version and commit `build` shown.
    fn labels<'a>(lang: Lang, build: (&'a str, &'a str)) -> Vec<&'a str> {
        let t = |k: Key| k.text(lang);
        vec![
            t(Key::SectionProgram),
            t(Key::InfoName),
            APP_NAME,
            t(Key::InfoVersion),
            build.0,
            t(Key::InfoCommit),
            build.1,
            t(Key::InfoLicense),
            "Apache-2.0",
            t(Key::InfoSource),
            REPOSITORY,
            t(Key::SectionRelay),
        ]
    }

    #[test]
    fn a_running_relay_fits_the_window_in_every_language() {
        for lang in Lang::ALL {
            let mut app = InfoApp::showing(Found::Running(snapshot(lang)), Lang::En);
            texts(&mut app);
            assert_drawn_in(&app, lang);
            let lang = app.lang();
            let t = |k: Key| k.text(lang);
            let s = snapshot(lang);
            // The running relay's version and commit, not this program's.
            let mut want = labels(lang, ("0.3.0", "1234abc"));
            let clip = clipboard_text(lang, s.clipboard.as_ref().unwrap());
            let signal = signal_text(lang, s.signal.as_deref().unwrap());
            let found = fill(t(Key::InfoUpdateAvailable), &[("version", &"10.20.30")]);
            let install = fill(t(Key::InfoInstallUpdate), &[("version", &"10.20.30")]);
            want.extend([
                t(Key::InfoUpdate),
                &found,
                t(Key::InfoCheckUpdates),
                &install,
                t(Key::InfoState),
                State::Connected.label(lang),
                t(Key::InfoRate),
                "1000 Hz · adaptive 250-2000 Hz",
                t(Key::InfoListen),
                "127.0.0.1:24800",
                t(Key::InfoUpstream),
                "192.0.2.10:24800",
                t(Key::InfoClients),
                "synergyc[12345] 127.0.0.1:51234",
                t(Key::InfoSignal),
                &signal,
                t(Key::SectionClipboard),
                &clip,
                t(Key::InfoThreadPriority),
                s.thread_priority.as_deref().unwrap(),
                t(Key::InfoStarted),
                "2026-12-16 09:30:05",
                t(Key::InfoUptime),
            ]);
            let height = app.fit.asked().unwrap_or(WINDOW_SIZE[1]);
            let mut app = InfoApp::showing(Found::Running(snapshot(lang)), Lang::En);
            let shown = texts_in(&mut app, height);
            assert_all_in_view(&shown, &want);
            for key in ["listen", "upstream"] {
                assert!(
                    !drawn(&shown, key),
                    "{lang:?}: the config key {key:?} shown"
                );
            }
            assert!(
                (0.0..2.0).contains(&app.spare),
                "{lang:?}: {} px left below the content of a window {height} high",
                app.spare
            );
            assert_eq!(app.fit.asked(), None, "{lang:?}: {height} px fits");
            let up = ["1:02:05", "1:02:06", "1:02:07"];
            assert!(
                up.iter().any(|u| drawn(&shown, u)),
                "{lang:?}: no uptime near 1:02:05"
            );
            assert!(
                !shown
                    .iter()
                    .any(|(t, ..)| t.contains('/') && !t.contains("://")),
                "a path is shown"
            );
        }
    }

    #[test]
    fn the_window_takes_the_height_of_its_content() {
        let mut app = InfoApp::showing(Found::NotRunning, Lang::En);
        let shown = texts(&mut app);
        let height = app.fit.asked().expect("a shorter window");
        assert!(height < WINDOW_SIZE[1] - 100.0, "{height}");
        assert!(height >= MIN_HEIGHT);
        let close = shown
            .iter()
            .find(|(t, ..)| t == "Close")
            .expect("a Close button");
        assert!(close.1.bottom() > WINDOW_SIZE[1] - 30.0, "{:?}", close.1);

        let mut short = InfoApp::showing(Found::NotRunning, Lang::En);
        let shown = texts_in(&mut short, height);
        assert!((0.0..2.0).contains(&short.spare), "{}", short.spare);
        let close = shown.iter().find(|(t, ..)| t == "Close").unwrap();
        assert!(close.1.bottom() <= height, "{:?}", close.1);

        let s = snapshot(Lang::En);
        let mut app = InfoApp::showing(Found::Running(s.clone()), Lang::En);
        texts(&mut app);
        let mut big = InfoApp::showing(Found::Running(s.clone()), Lang::En);
        texts_in(&mut big, 1500.0);
        assert_eq!(
            big.fit.asked(),
            app.fit.asked(),
            "the content alone sets the height"
        );

        let clients = (0..40)
            .map(|i| Client {
                address: format!("127.0.0.1:{}", 51000 + i),
                process: None,
            })
            .collect();
        let s = Snapshot { clients, ..s };
        let mut tall = InfoApp::showing(Found::Running(s), Lang::En);
        texts(&mut tall);
        assert_eq!(
            tall.fit.asked(),
            Some(MAX_HEIGHT),
            "no taller than MAX_HEIGHT"
        );
        assert!(tall.spare < 0.0, "the rest scrolls");
    }

    #[test]
    fn the_state_has_the_trays_dot_and_colour() {
        for v in [egui::Visuals::light(), egui::Visuals::dark()] {
            let text = |s| state_colors(s, &v).1;
            assert_eq!(text(State::Connected), Some(settings_ui::ok_color(&v)));
            assert_eq!(text(State::WaitingForClient), None);
            assert_eq!(text(State::ConfigError), Some(v.error_fg_color));
            let amber = text(State::UpstreamUnreachable).unwrap();
            assert_ne!(amber, v.error_fg_color, "red is for the config file");
            assert!(
                amber.r() > amber.g() && amber.g() > amber.b(),
                "{amber:?} is not amber"
            );
        }
        let light = egui::Visuals::light();
        let (_, amber) = state_colors(State::UpstreamUnreachable, &light);
        let amber = amber.unwrap();
        let lum = |c: egui::Color32| {
            0.2126 * f32::from(c.r()) + 0.7152 * f32::from(c.g()) + 0.0722 * f32::from(c.b())
        };
        assert!(lum(amber) < 110.0, "{amber:?} too light to read");

        for state in [
            State::Connected,
            State::WaitingForClient,
            State::UpstreamUnreachable,
            State::ConfigError,
        ] {
            let icon::Rgb(r, g, b) = icon::dot(state).unwrap();
            let want = egui::Color32::from_rgb(r, g, b);
            let mut app = InfoApp::showing(
                Found::Running(Snapshot {
                    state,
                    ..snapshot(Lang::En)
                }),
                Lang::En,
            );
            let dots = circles(&mut app);
            assert!(
                dots.iter()
                    .any(|c| c.fill == want && c.radius == DOT_RADIUS),
                "{state:?}: no {want:?} dot in {dots:?}"
            );
            let shown = texts(&mut app);
            let top = |want: &str| {
                let found = shown.iter().find(|(t, ..)| t == want);
                found
                    .unwrap_or_else(|| panic!("{want:?} not drawn"))
                    .1
                    .top()
            };
            let (name, value) = (top("State"), top(state.label(Lang::En)));
            assert!(
                (name - value).abs() < 0.5,
                "{state:?}: the state at {value}, its name at {name}"
            );
        }
    }

    /// The circles the window draws after it settled.
    fn circles(app: &mut InfoApp) -> Vec<egui::epaint::CircleShape> {
        fn walk(s: &egui::Shape, out: &mut Vec<egui::epaint::CircleShape>) {
            match s {
                egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, out)),
                egui::Shape::Circle(c) => out.push(*c),
                _ => {}
            }
        }
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, WINDOW_SIZE.into());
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

    #[test]
    fn the_longest_status_still_fits_the_width() {
        for lang in Lang::ALL {
            let s = Snapshot {
                state: State::ConfigError,
                error: Some(
                    "config.yaml: polling_rate must be one of 125, 250, 500, 1000, 2000, 4000, 8000, got 300".into(),
                ),
                clipboard: Some(ClipState::Reconnecting(
                    "the portal session was closed by the desktop".into(),
                )),
                clients: vec![
                    Client {
                        address: "[2001:db8::1234:5678:9abc]:51234".into(),
                        process: None,
                    },
                    Client {
                        address: "127.0.0.1:51235".into(),
                        process: Some("synergy-core[123456]".into()),
                    },
                ],
                ..snapshot(lang)
            };
            let mut app = InfoApp::showing(Found::Running(s), Lang::En);
            let shown = texts(&mut app);
            let right = WINDOW_SIZE[0];
            for (text, rect, _) in &shown {
                assert!(
                    rect.right() <= right,
                    "{lang:?}: {text:?} at {rect:?} runs past the window"
                );
            }
            let lang = app.lang();
            assert!(drawn(&shown, Key::InfoError.text(lang)));
            assert!(drawn(&shown, "[2001:db8::1234:5678:9abc]:51234"));
        }
    }

    #[test]
    fn the_running_relays_build_is_shown() {
        let s = snapshot(Lang::En);
        assert_eq!(
            shown_build(&Found::Running(s.clone())),
            ("0.3.0".to_string(), "1234abc".to_string())
        );
        let old = Snapshot { commit: None, ..s };
        assert_eq!(shown_build(&Found::Running(old)).1, COMMIT);
        assert_eq!(
            shown_build(&Found::NotRunning),
            (env!("CARGO_PKG_VERSION").to_string(), COMMIT.to_string())
        );
    }

    #[test]
    fn without_a_relay_it_says_so() {
        for lang in Lang::ALL {
            let mut app = InfoApp::showing(Found::NotRunning, lang);
            let shown = texts(&mut app);
            assert_drawn_in(&app, lang);
            let lang = app.lang();
            let mut want = labels(lang, (env!("CARGO_PKG_VERSION"), COMMIT));
            want.push(Key::InfoNotRunning.text(lang));
            assert_all_in_view(&shown, &want);
            assert!(!drawn(&shown, Key::InfoState.text(lang)));

            let mut app = InfoApp::showing(Found::Unreadable("x".into()), lang);
            let shown = texts(&mut app);
            assert!(drawn(&shown, Key::InfoUnreadable.text(app.lang())));
        }
    }

    #[test]
    fn the_update_line_says_where_updates_stand() {
        let s = snapshot(Lang::En);
        let with = |update_state: Phase, found: bool| Snapshot {
            update_state,
            update: if found { s.update.clone() } else { None },
            ..s.clone()
        };
        for (snap, want, error) in [
            (with(Phase::Available, true), "v10.20.30 available", false),
            (with(Phase::UpToDate, false), "Up to date", false),
            (with(Phase::Checking, true), "Checking...", false),
            (
                with(Phase::Installing, true),
                "Installing v10.20.30...",
                false,
            ),
            (with(Phase::NotChecked, false), "Not checked yet", false),
            (with(Phase::Off, false), "Automatic checks are off", false),
            (with(Phase::Off, true), "v10.20.30 available", false),
            (
                with(Phase::Failed("checksum mismatch".into()), true),
                "Failed: checksum mismatch",
                true,
            ),
        ] {
            assert_eq!(update_text(&snap, Lang::En), (want.to_string(), error));
        }
        assert_eq!(
            update_text(&with(Phase::UpToDate, false), Lang::Ko).0,
            "최신 상태"
        );
    }

    /// Clicks the button whose text is `label` and gives what was asked.
    fn click(app: &mut InfoApp, label: &str) -> Option<Request> {
        let shown = texts(app);
        let (_, rect, _) = shown
            .iter()
            .find(|(t, ..)| t == label)
            .unwrap_or_else(|| panic!("no {label:?}"));
        let at = rect.center();
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, WINDOW_SIZE.into());
        app.requested = None;
        for events in [
            vec![egui::Event::PointerMoved(at)],
            vec![egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Default::default(),
            }],
            vec![egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            }],
            vec![],
        ] {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            ctx.run_ui(input, |ui| layout(app, ui))
                .textures_delta
                .clear();
        }
        app.requested
    }

    #[test]
    fn the_buttons_ask_the_running_relay() {
        let dir =
            std::env::temp_dir().join(format!("synergy-middle-info-{}-ask", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let status = dir.join(status_file::FILE);
        let mut app = InfoApp::new(Some(status), Lang::En);
        app.found = Found::Running(snapshot(Lang::En));
        app.next_read = Instant::now() + Duration::from_secs(3600);
        assert_eq!(click(&mut app, "Check for updates"), Some(Request::Check));
        let request = dir.join(update::REQUEST_FILE);
        assert_eq!(std::fs::read_to_string(&request).unwrap(), "check\n");
        assert_eq!(click(&mut app, "Install v10.20.30"), Some(Request::Install));
        assert_eq!(std::fs::read_to_string(&request).unwrap(), "install\n");

        app.found = Found::Running(Snapshot {
            update_state: Phase::Installing,
            ..snapshot(Lang::En)
        });
        assert_eq!(click(&mut app, "Check for updates"), None, "busy");
        app.found = Found::NotRunning;
        let shown = texts(&mut app);
        assert!(!drawn(&shown, "Check for updates"), "no relay to ask");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_window_follows_the_relays_language() {
        let mut app = InfoApp::showing(Found::NotRunning, Lang::De);
        texts(&mut app);
        assert_eq!(app.lang(), Lang::De);
        app.found = Found::Running(snapshot(Lang::Fr));
        let shown = texts(&mut app);
        assert_eq!(app.lang(), Lang::Fr);
        assert!(drawn(&shown, "Relais"));
    }

    #[test]
    fn rate_and_clipboard_lines() {
        let s = snapshot(Lang::En);
        assert_eq!(rate_line(&s), "1000 Hz · adaptive 250-2000 Hz");
        let f = Snapshot {
            mode: Mode::Fixed,
            polling_rate_hz: 500,
            ..s
        };
        assert_eq!(rate_line(&f), "500 Hz · fixed");
        assert_eq!(clipboard_text(Lang::En, &ClipState::Ready), "Ready");
        assert_eq!(
            clipboard_text(Lang::Ko, &ClipState::Stopped("portal closed".into())),
            "멈춤: portal closed"
        );
        assert_eq!(
            clipboard_text(Lang::Fr, &ClipState::Reconnecting("x".into())),
            "Reconnexion : x"
        );
    }

    #[test]
    fn the_signal_is_shown_in_the_windows_language() {
        let socket = "synergy-core[5407] -> gnome-shell[2694] via libei, 1 socket";
        assert_eq!(signal_text(Lang::En, socket), socket);
        assert_eq!(
            signal_text(Lang::Ko, socket),
            "synergy-core[5407] -> gnome-shell[2694], libei 경유, 소켓 1개"
        );
        assert_eq!(
            signal_text(Lang::De, "Xwayland[3] -> Xorg[4] via X11, 2 sockets"),
            "Xwayland[3] -> Xorg[4] über X11, 2 Sockets"
        );
        let trip = crate::adapt::round_trip_signal("not supported on this system");
        assert_eq!(signal_text(Lang::En, &trip), trip);
        assert_eq!(
            signal_text(Lang::Ko, &trip),
            "Synergy 클라이언트 왕복 시간 (디스플레이 서버 소켓 없음: not supported on this system)"
        );
        assert_eq!(signal_text(Lang::Ja, "wayland backlog"), "wayland backlog");

        let s = Snapshot {
            signal: Some(socket.into()),
            ..snapshot(Lang::Ko)
        };
        let mut app = InfoApp::showing(Found::Running(s), Lang::En);
        let shown = texts(&mut app);
        let lang = app.lang();
        assert!(drawn(&shown, &signal_text(lang, socket)), "{lang:?}");
        if lang == Lang::Ko {
            assert!(!drawn(&shown, socket), "the English text is shown");
        }
    }

    #[test]
    fn the_status_file_is_read_every_half_second() {
        let dir =
            std::env::temp_dir().join(format!("synergy-middle-info-{}-poll", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join(status_file::FILE);
        let mut app = InfoApp::new(Some(path.clone()), Lang::En);
        assert_eq!(app.found(), &Found::NotRunning);
        let s = Snapshot {
            pid: std::process::id(),
            ..snapshot(Lang::Ko)
        };
        status_file::write_atomic(&path, &s.to_json()).unwrap();
        let t0 = Instant::now();
        app.next_read = t0 + READ_EVERY;
        app.poll(t0 + READ_EVERY / 2);
        assert_eq!(app.found(), &Found::NotRunning, "not yet");
        app.poll(t0 + READ_EVERY);
        assert_eq!(app.found(), &Found::Running(s));
        std::fs::remove_file(&path).unwrap();
        app.poll(t0 + READ_EVERY * 2);
        assert_eq!(app.found(), &Found::NotRunning);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_fallback_language_comes_from_the_config_file() {
        let dir =
            std::env::temp_dir().join(format!("synergy-middle-info-{}-lang", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.yaml");
        std::fs::write(&path, "language: ja\n").unwrap();
        assert_eq!(fallback_language(Some(&path)), Lang::Ja);
        std::fs::write(&path, "language: [\n").unwrap();
        assert_eq!(fallback_language(Some(&path)), i18n::detect());
        assert_eq!(fallback_language(None), i18n::detect());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
