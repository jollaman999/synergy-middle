//! The tray icon: shows how the relay is doing and offers the settings
//! window, the info window, the trace, reconnecting the clipboard, a newer
//! release, installing or uninstalling the program, and Quit.
//!
//! Linux tries a StatusNotifierItem first (KDE, GNOME with the AppIndicator
//! extension, XFCE and others with an SNI host), then the older XEmbed
//! system tray when `DISPLAY` is set. Windows uses the notification area,
//! macOS the menu bar (see `with_event_loop`).
//! When no tray can be shown, `spawn` says why on stderr and returns `None`;
//! the relay keeps running without one.
//!
//! Every text comes from `i18n` in the language the status carries, so a
//! new language reaches the tray like any other change of the status.

use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use crate::clipboard::ClipState;
use crate::config::Mode;
use crate::i18n::{Key, Lang, fill};
use crate::update::{self, Phase};

pub mod icon;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "linux")]
mod sni;
#[cfg(windows)]
mod windows;
#[cfg(target_os = "linux")]
pub mod xembed;

pub const APP_NAME: &str = "synergy-middle";

/// Where the relay stands, as far as the tray shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Listening; the local Synergy client has not connected yet.
    WaitingForClient,
    /// The client is connected and relayed to the server.
    Connected,
    /// The client connected but the Synergy server could not be reached.
    UpstreamUnreachable,
    /// The config file has an error; the previous settings stay in use.
    ConfigError,
}

impl State {
    pub fn label(self, lang: Lang) -> &'static str {
        match self {
            State::WaitingForClient => Key::StateWaiting,
            State::Connected => Key::StateConnected,
            State::UpstreamUnreachable => Key::StateUnreachable,
            State::ConfigError => Key::StateConfigError,
        }
        .text(lang)
    }

    /// The label kept short for the status line of the menu.
    pub fn short_label(self, lang: Lang) -> &'static str {
        match self {
            State::WaitingForClient => Key::StateShortWaiting,
            State::Connected => Key::StateShortConnected,
            State::UpstreamUnreachable => Key::StateShortUnreachable,
            State::ConfigError => Key::StateShortConfigError,
        }
        .text(lang)
    }
}

/// A snapshot of what the tray shows. The relay sends a new one with
/// `TrayHandle::update` whenever something in it changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayStatus {
    pub state: State,
    pub polling_rate_hz: u32,
    pub mode: Mode,
    /// What adaptive mode measures, e.g. "wayland backlog of kwin_wayland".
    pub adaptive_signal: Option<String>,
    pub last_error: Option<String>,
    /// The trace file while one is being recorded.
    pub trace: Option<String>,
    /// The desktop clipboard; `None` where the relay has none (Windows).
    pub clipboard: Option<ClipState>,
    /// The language of every text the tray shows.
    pub lang: Lang,
    /// Where updates stand.
    pub update: update::Status,
    /// The program is installed for this user (see `setup`): the menu
    /// offers to uninstall it, else to install it.
    pub installed: bool,
}

/// "Clipboard: ready" and so on in `lang`. Reasons stay in English.
pub fn clipboard_line(lang: Lang, clip: &ClipState) -> String {
    let (key, why) = match clip {
        ClipState::Off => (Key::ClipOff, None),
        ClipState::Opening => (Key::ClipOpening, None),
        ClipState::WaitingForPermission => (Key::ClipWaiting, None),
        ClipState::Ready => (Key::ClipReady, None),
        ClipState::Reconnecting(why) => (Key::ClipReconnecting, Some(why)),
        ClipState::Stopped(why) => (Key::ClipStopped, Some(why)),
    };
    match why {
        Some(why) => fill(key.text(lang), &[("why", why)]),
        None => key.text(lang).to_string(),
    }
}

impl TrayStatus {
    pub fn connected(&self) -> bool {
        self.state == State::Connected
    }

    /// A text of the tray in the status's language.
    pub fn text(&self, key: Key) -> &'static str {
        key.text(self.lang)
    }

    /// "Connected - 1000 Hz adaptive": the tooltip title after the name.
    pub fn summary(&self) -> String {
        format!(
            "{} - {} Hz {}",
            self.state.label(self.lang),
            self.polling_rate_hz,
            self.mode.as_str()
        )
    }

    /// The disabled first line of the menu, kept short: "Connected · 1000 Hz",
    /// or only the state when it is an error. The tooltip has the rest.
    pub fn menu_line(&self) -> String {
        let state = self.state.short_label(self.lang);
        match self.state {
            State::UpstreamUnreachable | State::ConfigError => state.to_string(),
            State::WaitingForClient | State::Connected => {
                format!("{state} · {} Hz", self.polling_rate_hz)
            }
        }
    }

    /// The menu from top to bottom. The status takes one line; the
    /// details stay in the tooltip so the menu stays short.
    pub fn menu(&self) -> Vec<MenuEntry> {
        let mut entries = vec![MenuEntry::Status(self.menu_line())];
        if let Some(a) = &self.update.available
            && self.update.phase != Phase::Installing
        {
            entries.push(MenuEntry::Update(a.latest.clone()));
        }
        entries.extend([
            MenuEntry::Separator,
            MenuEntry::Settings,
            MenuEntry::Info,
            MenuEntry::Trace {
                checked: self.trace.is_some(),
            },
        ]);
        if self.clipboard.as_ref().is_some_and(|c| c.can_reconnect()) {
            entries.push(MenuEntry::ReconnectClipboard);
        }
        entries.push(if self.installed {
            MenuEntry::Uninstall
        } else {
            MenuEntry::Install
        });
        entries.push(MenuEntry::Separator);
        entries.push(MenuEntry::Quit);
        entries
    }

    pub fn clipboard_line(&self) -> Option<String> {
        self.clipboard
            .as_ref()
            .map(|c| clipboard_line(self.lang, c))
    }

    pub fn trace_line(&self) -> Option<String> {
        self.trace
            .as_ref()
            .map(|t| fill(self.text(Key::LineTrace), &[("file", t)]))
    }

    /// A newer release, the one being installed, or why updating failed.
    pub fn update_line(&self) -> Option<String> {
        let version = self.update.available.as_ref().map(|a| a.latest.as_str());
        let (key, value) = match (&self.update.phase, version) {
            (Phase::Failed(why), _) => (Key::LineUpdateFailed, ("why", why.as_str())),
            (Phase::Installing, Some(v)) => (Key::LineUpdateInstalling, ("version", v)),
            (_, Some(v)) => (Key::LineUpdateAvailable, ("version", v)),
            (_, None) => return None,
        };
        Some(fill(self.text(key), &[(value.0, &value.1)]))
    }

    pub fn error_line(&self) -> Option<String> {
        self.last_error
            .as_ref()
            .map(|e| fill(self.text(Key::LineError), &[("error", e)]))
    }

    /// "synergy-middle - Connected - 1000 Hz adaptive"
    pub fn tooltip(&self) -> String {
        format!("{APP_NAME} - {}", self.summary())
    }

    /// Extra lines below the tooltip title.
    pub fn details(&self) -> Vec<String> {
        let signal = self
            .adaptive_signal
            .as_ref()
            .map(|s| crate::info_ui::signal_text(self.lang, s))
            .map(|s| fill(self.text(Key::LineSignal), &[("signal", &s)]));
        [
            signal,
            self.clipboard_line(),
            self.trace_line(),
            self.error_line(),
            self.update_line(),
        ]
        .into_iter()
        .flatten()
        .collect()
    }
}

/// One entry of the tray menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuEntry {
    /// The disabled status line at the top.
    Status(String),
    Separator,
    Settings,
    Info,
    /// "Record trace", checked while a trace is recorded.
    Trace {
        checked: bool,
    },
    /// Only while the clipboard has stopped or is reconnecting.
    ReconnectClipboard,
    /// "Update to v0.4.0", while a newer release is known.
    Update(String),
    /// "Install...", while the program is not installed.
    Install,
    /// "Uninstall...", while it is.
    Uninstall,
    Quit,
}

impl MenuEntry {
    /// The label of `Update`.
    pub fn update_label(lang: Lang, version: &str) -> String {
        fill(Key::MenuUpdate.text(lang), &[("version", &version)])
    }
}

/// What the user asked for from the tray.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    OpenSettings,
    OpenInfo,
    /// Start recording a trace, or stop the one being recorded.
    ToggleTrace,
    /// Open the desktop clipboard again after it stopped.
    ReconnectClipboard,
    /// Download and install the newer release, then start it.
    InstallUpdate,
    /// Open the window that installs or uninstalls the program.
    OpenSetup,
    Quit,
}

/// Keeps the tray alive. Dropping it removes the icon.
pub struct TrayHandle {
    inner: Backend,
}

enum Backend {
    #[cfg(target_os = "linux")]
    Sni(sni::Handle),
    #[cfg(target_os = "linux")]
    Xembed(xembed::Handle),
    #[cfg(windows)]
    Windows(windows::Handle),
    #[cfg(target_os = "macos")]
    Macos(macos::Handle),
}

impl TrayHandle {
    pub fn update(&self, status: TrayStatus) {
        match &self.inner {
            #[cfg(target_os = "linux")]
            Backend::Sni(h) => h.update(status),
            #[cfg(target_os = "linux")]
            Backend::Xembed(h) => h.update(status),
            #[cfg(windows)]
            Backend::Windows(h) => h.update(status),
            #[cfg(target_os = "macos")]
            Backend::Macos(h) => h.update(status),
        }
    }

    /// "StatusNotifierItem", "XEmbed", "Windows" or "macOS".
    pub fn kind(&self) -> &'static str {
        match &self.inner {
            #[cfg(target_os = "linux")]
            Backend::Sni(_) => "StatusNotifierItem",
            #[cfg(target_os = "linux")]
            Backend::Xembed(_) => "XEmbed",
            #[cfg(windows)]
            Backend::Windows(_) => "Windows",
            #[cfg(target_os = "macos")]
            Backend::Macos(_) => "macOS",
        }
    }
}

/// Shows the tray icon. Actions chosen in it arrive on `actions`.
pub fn spawn(initial: TrayStatus, actions: Sender<TrayAction>) -> Option<TrayHandle> {
    match try_spawn(initial, actions) {
        Ok(handle) => Some(handle),
        Err(reason) => {
            eprintln!("tray: not shown: {reason}");
            None
        }
    }
}

/// Like `spawn`, but says why no tray could be shown instead of logging it.
#[cfg(target_os = "linux")]
pub fn try_spawn(initial: TrayStatus, actions: Sender<TrayAction>) -> Result<TrayHandle, String> {
    let display = std::env::var("DISPLAY").ok().filter(|d| !d.is_empty());
    open_linux(initial, actions, display.as_deref())
}

/// The Linux choice with `DISPLAY` passed in, so it can be tried on a test
/// X server.
#[cfg(target_os = "linux")]
pub fn open_linux(
    initial: TrayStatus,
    actions: Sender<TrayAction>,
    display: Option<&str>,
) -> Result<TrayHandle, String> {
    let sni_error = match sni::spawn(initial.clone(), actions.clone()) {
        Ok(h) => {
            return Ok(TrayHandle {
                inner: Backend::Sni(h),
            });
        }
        Err(e) => e,
    };
    let Some(display) = display else {
        return Err(format!(
            "no StatusNotifierItem host ({sni_error}) and DISPLAY is not set for an XEmbed tray"
        ));
    };
    match xembed::spawn(Some(display), initial, actions) {
        Ok(h) => Ok(TrayHandle {
            inner: Backend::Xembed(h),
        }),
        Err(xembed_error) => Err(format!(
            "no StatusNotifierItem host ({sni_error}) and no XEmbed tray ({xembed_error})"
        )),
    }
}

#[cfg(windows)]
pub fn try_spawn(initial: TrayStatus, actions: Sender<TrayAction>) -> Result<TrayHandle, String> {
    windows::spawn(initial, actions).map(|h| TrayHandle {
        inner: Backend::Windows(h),
    })
}

#[cfg(target_os = "macos")]
pub fn try_spawn(initial: TrayStatus, actions: Sender<TrayAction>) -> Result<TrayHandle, String> {
    macos::spawn(initial, actions).map(|h| TrayHandle {
        inner: Backend::Macos(h),
    })
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
pub fn try_spawn(_initial: TrayStatus, _actions: Sender<TrayAction>) -> Result<TrayHandle, String> {
    Err("no tray support on this platform".into())
}

/// Runs `f`, which shows the tray, and returns what it returned. On macOS
/// the menu bar icon needs the main thread to run the application's event
/// loop: call this on the main thread there, and `f` runs on a thread of
/// its own while the main thread runs the loop. Elsewhere `f` simply runs.
#[cfg(target_os = "macos")]
pub fn with_event_loop<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    macos::with_event_loop(f)
}

/// Runs `f`, which shows the tray, and returns what it returned. On macOS
/// the menu bar icon needs the main thread to run the application's event
/// loop: call this on the main thread there, and `f` runs on a thread of
/// its own while the main thread runs the loop. Elsewhere `f` simply runs.
#[cfg(not(target_os = "macos"))]
pub fn with_event_loop<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    f()
}

/// How often to try again while no tray could be shown: often at first,
/// since a relay started at login can come up before the panel does.
pub const RETRY_FAST: Duration = Duration::from_secs(2);
pub const RETRY_FAST_FOR: Duration = Duration::from_secs(60);
pub const RETRY_SLOW: Duration = Duration::from_secs(30);

/// When to try again to show a tray that could not be shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retry {
    first_failure: Instant,
    next: Instant,
}

impl Retry {
    pub fn new(failed_at: Instant) -> Self {
        Retry {
            first_failure: failed_at,
            next: failed_at + RETRY_FAST,
        }
    }

    pub fn due(&self, now: Instant) -> bool {
        now >= self.next
    }

    pub fn next(&self) -> Instant {
        self.next
    }

    /// How long the tray has been missing at `now`.
    pub fn waited(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.first_failure)
    }

    pub fn failed_again(&mut self, now: Instant) {
        let wait = if self.waited(now) < RETRY_FAST_FOR {
            RETRY_FAST
        } else {
            RETRY_SLOW
        };
        self.next = now + wait;
    }
}

/// The tray of the running relay. When no tray can be shown at start it
/// keeps trying, and logs only the first failure and the eventual success.
pub struct Tray {
    handle: Option<TrayHandle>,
    actions: Sender<TrayAction>,
    retry: Option<Retry>,
}

impl Tray {
    pub fn start(status: &TrayStatus, actions: Sender<TrayAction>) -> Tray {
        let mut tray = Tray {
            handle: None,
            actions,
            retry: None,
        };
        match try_spawn(status.clone(), tray.actions.clone()) {
            Ok(h) => {
                eprintln!("tray: {}", h.kind());
                tray.handle = Some(h);
            }
            Err(reason) => {
                eprintln!("tray: not shown: {reason}; trying again in the background");
                tray.retry = Some(Retry::new(Instant::now()));
            }
        }
        tray
    }

    /// Tries again to show the tray, with `status`, when it is time.
    pub fn retry(&mut self, status: &TrayStatus, now: Instant) {
        let Some(retry) = &mut self.retry else {
            return;
        };
        if !retry.due(now) {
            return;
        }
        match try_spawn(status.clone(), self.actions.clone()) {
            Ok(h) => {
                eprintln!(
                    "tray: {} (shown after {} s)",
                    h.kind(),
                    retry.waited(now).as_secs()
                );
                self.handle = Some(h);
                self.retry = None;
            }
            Err(_) => retry.failed_again(now),
        }
    }

    pub fn update(&self, status: TrayStatus) {
        if let Some(h) = &self.handle {
            h.update(status);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status() -> TrayStatus {
        TrayStatus {
            state: State::Connected,
            polling_rate_hz: 1000,
            mode: Mode::Adaptive,
            adaptive_signal: None,
            last_error: None,
            trace: None,
            clipboard: None,
            lang: Lang::En,
            update: update::Status::default(),
            installed: false,
        }
    }

    fn found(phase: Phase) -> update::Status {
        update::Status {
            phase,
            available: Some(update::Available {
                latest: "0.4.0".into(),
                url: "https://example.invalid/r".into(),
            }),
        }
    }

    #[test]
    fn a_newer_release_has_a_menu_entry_and_a_tooltip_line() {
        use MenuEntry::*;
        let s = TrayStatus {
            update: found(Phase::Available),
            ..status()
        };
        assert_eq!(
            s.menu(),
            [
                Status("Connected · 1000 Hz".into()),
                Update("0.4.0".into()),
                Separator,
                Settings,
                Info,
                Trace { checked: false },
                Install,
                Separator,
                Quit
            ]
        );
        assert_eq!(s.details(), ["Update available: v0.4.0"]);
        assert_eq!(
            MenuEntry::update_label(Lang::En, "0.4.0"),
            "Update to v0.4.0"
        );
        assert_eq!(
            MenuEntry::update_label(Lang::Ko, "0.4.0"),
            "v0.4.0(으)로 업데이트"
        );

        let installing = TrayStatus {
            update: found(Phase::Installing),
            ..status()
        };
        assert!(!installing.menu().iter().any(|e| matches!(e, Update(_))));
        assert_eq!(installing.details(), ["Installing update v0.4.0..."]);

        let failed = TrayStatus {
            update: found(Phase::Failed("checksum mismatch".into())),
            ..status()
        };
        assert!(
            failed.menu().contains(&Update("0.4.0".into())),
            "to try again"
        );
        assert_eq!(failed.details(), ["Update failed: checksum mismatch"]);

        let check_failed = TrayStatus {
            update: update::Status {
                phase: Phase::Failed("cannot get x".into()),
                available: None,
            },
            ..status()
        };
        assert_eq!(check_failed.details(), ["Update failed: cannot get x"]);
        assert!(!check_failed.menu().iter().any(|e| matches!(e, Update(_))));

        for phase in [
            Phase::NotChecked,
            Phase::Off,
            Phase::Checking,
            Phase::UpToDate,
        ] {
            let s = TrayStatus {
                update: update::Status {
                    phase,
                    available: None,
                },
                ..status()
            };
            assert!(s.details().is_empty());
            assert_eq!(s.menu(), status().menu());
        }
    }

    #[test]
    fn tooltip_names_state_rate_and_mode() {
        assert_eq!(
            status().tooltip(),
            "synergy-middle - Connected - 1000 Hz adaptive"
        );
        let s = TrayStatus {
            state: State::UpstreamUnreachable,
            polling_rate_hz: 250,
            mode: Mode::Fixed,
            ..status()
        };
        assert_eq!(s.summary(), "Upstream unreachable - 250 Hz fixed");
        assert!(!s.connected());
        assert!(status().connected());
    }

    #[test]
    fn details_list_signal_trace_then_error() {
        assert!(status().details().is_empty());
        let s = TrayStatus {
            adaptive_signal: Some("wayland backlog".into()),
            last_error: Some("polling_rate: 300 is not allowed".into()),
            trace: Some("/tmp/trace.tsv".into()),
            ..status()
        };
        assert_eq!(
            s.details(),
            [
                "Signal: wayland backlog",
                "Trace: /tmp/trace.tsv",
                "Error: polling_rate: 300 is not allowed"
            ]
        );
    }

    #[test]
    fn the_signal_line_is_in_the_trays_language() {
        let s = TrayStatus {
            lang: Lang::Ko,
            adaptive_signal: Some(
                "synergy-core[5407] -> gnome-shell[2694] via libei, 1 socket".into(),
            ),
            ..status()
        };
        let line = s.details().remove(0);
        assert_eq!(
            line,
            fill(
                Key::LineSignal.text(Lang::Ko),
                &[(
                    "signal",
                    &crate::info_ui::signal_text(
                        Lang::Ko,
                        "synergy-core[5407] -> gnome-shell[2694] via libei, 1 socket"
                    )
                )]
            )
        );
        assert!(!line.contains("via libei, 1 socket"), "{line}");
    }

    #[test]
    fn the_clipboard_line_follows_the_signal() {
        let s = TrayStatus {
            adaptive_signal: Some("wayland backlog".into()),
            clipboard: Some(ClipState::WaitingForPermission),
            last_error: Some("x".into()),
            ..status()
        };
        assert_eq!(
            s.details(),
            [
                "Signal: wayland backlog",
                "Clipboard: waiting for permission",
                "Error: x"
            ]
        );
    }

    #[test]
    fn every_text_follows_the_language() {
        let s = TrayStatus {
            adaptive_signal: Some("app[1] -> kwin_wayland[2] via Wayland".into()),
            clipboard: Some(ClipState::Stopped("portal closed".into())),
            trace: Some("/tmp/t.tsv".into()),
            last_error: Some("x".into()),
            lang: Lang::Ko,
            ..status()
        };
        assert_eq!(s.tooltip(), "synergy-middle - 연결됨 - 1000 Hz adaptive");
        assert_eq!(
            s.details(),
            [
                "측정 대상: app[1] -> kwin_wayland[2] via Wayland",
                "클립보드: 멈춤: portal closed",
                "트레이스: /tmp/t.tsv",
                "오류: x"
            ]
        );
        assert_eq!(s.text(Key::MenuQuit), "종료");
        let ja = TrayStatus {
            state: State::ConfigError,
            lang: Lang::Ja,
            ..s.clone()
        };
        assert_eq!(ja.summary(), "設定エラー - 1000 Hz adaptive");
        let en = TrayStatus {
            lang: Lang::En,
            ..s.clone()
        };
        assert_ne!(s, en, "a new language is a change the tray is sent");
        assert_eq!(
            en.clipboard_line().unwrap(),
            "Clipboard: stopped: portal closed"
        );
        for (clip, want) in [
            (ClipState::Off, "剪贴板：关闭"),
            (ClipState::Opening, "剪贴板：正在打开"),
            (ClipState::WaitingForPermission, "剪贴板：等待授权"),
            (ClipState::Ready, "剪贴板：就绪"),
            (
                ClipState::Reconnecting("y".into()),
                "剪贴板：正在重新连接：y",
            ),
        ] {
            assert_eq!(clipboard_line(Lang::ZhCn, &clip), want);
        }
        assert_eq!(
            clipboard_line(Lang::En, &ClipState::Ready),
            ClipState::Ready.line(),
            "English matches the log line"
        );
    }

    #[test]
    fn the_menu_has_one_status_line_and_the_actions() {
        use MenuEntry::*;
        assert_eq!(
            status().menu(),
            [
                Status("Connected · 1000 Hz".into()),
                Separator,
                Settings,
                Info,
                Trace { checked: false },
                Install,
                Separator,
                Quit
            ]
        );

        let busy = TrayStatus {
            adaptive_signal: Some("wayland backlog".into()),
            clipboard: Some(ClipState::Ready),
            trace: Some("/tmp/t.tsv".into()),
            last_error: Some("polling_rate: 300 is not allowed".into()),
            ..status()
        };
        assert_eq!(
            busy.menu(),
            [
                Status("Connected · 1000 Hz".into()),
                Separator,
                Settings,
                Info,
                Trace { checked: true },
                Install,
                Separator,
                Quit
            ]
        );
        assert_eq!(
            busy.details().len(),
            4,
            "what left the menu is in the tooltip"
        );

        for (state, line) in [
            (State::ConfigError, "Config error"),
            (State::UpstreamUnreachable, "No server"),
            (State::WaitingForClient, "Waiting · 1000 Hz"),
        ] {
            let s = TrayStatus {
                state,
                ..busy.clone()
            };
            assert_eq!(s.menu()[0], Status(line.into()), "{state:?}");
            assert_eq!(s.menu_line(), line);
        }
        let ko = TrayStatus {
            state: State::ConfigError,
            lang: Lang::Ko,
            ..busy.clone()
        };
        assert_eq!(ko.menu_line(), "설정 오류");
        let ko = TrayStatus {
            state: State::WaitingForClient,
            ..ko
        };
        assert_eq!(ko.menu_line(), "대기 중 · 1000 Hz");
        assert_eq!(
            ko.tooltip(),
            "synergy-middle - 클라이언트 기다리는 중 - 1000 Hz adaptive",
            "the tooltip keeps the long state and the mode"
        );
    }

    #[test]
    fn short_state_labels_are_no_longer_than_the_long_ones() {
        for state in [
            State::WaitingForClient,
            State::Connected,
            State::UpstreamUnreachable,
            State::ConfigError,
        ] {
            for lang in Lang::ALL {
                let short = state.short_label(lang);
                let long = state.label(lang);
                assert!(!short.trim().is_empty(), "{state:?} {lang:?}");
                assert!(
                    short.chars().count() <= long.chars().count(),
                    "{state:?} {lang:?}: {short} is longer than {long}"
                );
            }
        }
        assert_eq!(
            State::UpstreamUnreachable.short_label(Lang::Ja),
            "サーバーなし"
        );
    }

    #[test]
    fn reconnect_is_offered_only_when_the_clipboard_stopped() {
        use MenuEntry::*;
        for (clip, offered) in [
            (None, false),
            (Some(ClipState::Off), false),
            (Some(ClipState::Opening), false),
            (Some(ClipState::WaitingForPermission), false),
            (Some(ClipState::Ready), false),
            (Some(ClipState::Reconnecting("x".into())), true),
            (Some(ClipState::Stopped("x".into())), true),
        ] {
            let s = TrayStatus {
                clipboard: clip.clone(),
                ..status()
            };
            let mut want = vec![
                Status("Connected · 1000 Hz".into()),
                Separator,
                Settings,
                Info,
                Trace { checked: false },
            ];
            if offered {
                want.push(ReconnectClipboard);
            }
            want.extend([Install, Separator, Quit]);
            assert_eq!(s.menu(), want, "{clip:?}");
        }
    }

    #[test]
    fn the_menu_offers_install_or_uninstall_never_both() {
        use MenuEntry::*;
        let count = |s: &TrayStatus, e: &MenuEntry| s.menu().iter().filter(|m| *m == e).count();
        for clipboard in [None, Some(ClipState::Stopped("x".into()))] {
            let not = TrayStatus {
                clipboard: clipboard.clone(),
                ..status()
            };
            assert_eq!((count(&not, &Install), count(&not, &Uninstall)), (1, 0));
            let yes = TrayStatus {
                installed: true,
                ..not.clone()
            };
            assert_eq!((count(&yes, &Install), count(&yes, &Uninstall)), (0, 1));
            assert_ne!(yes, not, "installing is a change the tray is sent");
            let menu = yes.menu();
            let at = menu.iter().position(|e| *e == Uninstall).unwrap();
            assert_eq!(&menu[at + 1..], [Separator, Quit], "just above Quit");
        }
        assert_eq!(Key::MenuInstall.text(Lang::En), "Install...");
        assert_eq!(Key::MenuUninstall.text(Lang::En), "Uninstall...");
        assert_eq!(Key::MenuUninstall.text(Lang::Ko), "제거...");
    }

    #[test]
    fn retries_every_2_s_for_a_minute_then_every_30_s() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut r = Retry::new(t0);
        assert_eq!(r.next(), at(2));
        assert!(!r.due(at(1)));
        assert!(r.due(at(2)));
        r.failed_again(at(2));
        assert_eq!(r.next(), at(4));
        r.failed_again(at(59));
        assert_eq!(r.next(), at(61));
        r.failed_again(at(61));
        assert_eq!(r.next(), at(91));
        assert!(!r.due(at(90)));
        assert_eq!(r.waited(at(91)), Duration::from_secs(91));
    }
}
