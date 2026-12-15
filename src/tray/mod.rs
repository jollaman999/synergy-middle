//! The tray icon: shows how the relay is doing and offers the settings
//! window and Quit.
//!
//! Linux tries a StatusNotifierItem first (KDE, GNOME with the AppIndicator
//! extension, XFCE and others with an SNI host), then the older XEmbed
//! system tray when `DISPLAY` is set. Windows uses the notification area.
//! When no tray can be shown, `spawn` says why on stderr and returns `None`;
//! the relay keeps running without one.

use std::sync::mpsc::Sender;

use crate::config::Mode;

pub mod icon;
#[cfg(target_os = "linux")]
mod sni;
#[cfg(windows)]
mod windows;
#[cfg(target_os = "linux")]
pub mod xembed;

pub const APP_NAME: &str = "synergy-middle";
pub const SETTINGS_LABEL: &str = "Settings...";
pub const QUIT_LABEL: &str = "Quit";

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
    pub fn label(self) -> &'static str {
        match self {
            State::WaitingForClient => "Waiting for client",
            State::Connected => "Connected",
            State::UpstreamUnreachable => "Upstream unreachable",
            State::ConfigError => "Config error",
        }
    }

    pub fn color(self) -> icon::Rgb {
        match self {
            State::Connected => icon::GREEN,
            State::WaitingForClient => icon::AMBER,
            State::UpstreamUnreachable | State::ConfigError => icon::RED,
        }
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
}

impl TrayStatus {
    pub fn connected(&self) -> bool {
        self.state == State::Connected
    }

    /// "Connected - 1000 Hz adaptive": the disabled first line of the menu.
    pub fn summary(&self) -> String {
        format!(
            "{} - {} Hz {}",
            self.state.label(),
            self.polling_rate_hz,
            self.mode.as_str()
        )
    }

    /// "synergy-middle - Connected - 1000 Hz adaptive"
    pub fn tooltip(&self) -> String {
        format!("{APP_NAME} - {}", self.summary())
    }

    /// Extra lines below the tooltip title.
    pub fn details(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if let Some(signal) = &self.adaptive_signal {
            lines.push(format!("Signal: {signal}"));
        }
        if let Some(error) = &self.last_error {
            lines.push(format!("Error: {error}"));
        }
        lines
    }
}

/// What the user asked for from the tray.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    OpenSettings,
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
        }
    }

    /// "StatusNotifierItem", "XEmbed" or "Windows".
    pub fn kind(&self) -> &'static str {
        match &self.inner {
            #[cfg(target_os = "linux")]
            Backend::Sni(_) => "StatusNotifierItem",
            #[cfg(target_os = "linux")]
            Backend::Xembed(_) => "XEmbed",
            #[cfg(windows)]
            Backend::Windows(_) => "Windows",
        }
    }
}

/// Shows the tray icon. Actions chosen in it arrive on `actions`.
#[cfg(target_os = "linux")]
pub fn spawn(initial: TrayStatus, actions: Sender<TrayAction>) -> Option<TrayHandle> {
    let display = std::env::var("DISPLAY").ok().filter(|d| !d.is_empty());
    match open_linux(initial, actions, display.as_deref()) {
        Ok(handle) => Some(handle),
        Err(reason) => {
            eprintln!("tray: not shown: {reason}");
            None
        }
    }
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
pub fn spawn(initial: TrayStatus, actions: Sender<TrayAction>) -> Option<TrayHandle> {
    match windows::spawn(initial, actions) {
        Ok(h) => Some(TrayHandle {
            inner: Backend::Windows(h),
        }),
        Err(reason) => {
            eprintln!("tray: not shown: {reason}");
            None
        }
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
pub fn spawn(_initial: TrayStatus, _actions: Sender<TrayAction>) -> Option<TrayHandle> {
    eprintln!("tray: not shown: no tray support on this platform");
    None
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
    fn details_list_signal_then_error() {
        assert!(status().details().is_empty());
        let s = TrayStatus {
            adaptive_signal: Some("wayland backlog".into()),
            last_error: Some("polling_rate: 300 is not allowed".into()),
            ..status()
        };
        assert_eq!(
            s.details(),
            [
                "Signal: wayland backlog",
                "Error: polling_rate: 300 is not allowed"
            ]
        );
    }

    #[test]
    fn errors_are_red_waiting_amber_connected_green() {
        assert_eq!(State::Connected.color(), icon::GREEN);
        assert_eq!(State::WaitingForClient.color(), icon::AMBER);
        assert_eq!(State::UpstreamUnreachable.color(), icon::RED);
        assert_eq!(State::ConfigError.color(), icon::RED);
    }
}
