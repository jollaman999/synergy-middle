//! The Windows notification area icon. tray-icon needs a message loop on
//! the thread that created the icon, so the icon lives on its own thread
//! and updates are posted to it.
//!
//! tray-icon keeps the first click handler it is given for the life of the
//! process, so that handler only forwards to `CLICKS`, which the tray thread
//! empties when it ends; otherwise the action sender would never be dropped.

use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, Once};
use std::thread::JoinHandle;

use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, GetSystemMetrics, MSG, PM_NOREMOVE, PeekMessageW,
    PostThreadMessageW, SM_CXSMICON, TranslateMessage, WM_APP, WM_USER,
};

use super::{APP_NAME, MenuEntry, TrayAction, TrayStatus, icon};
use crate::i18n::Key;

const WM_TRAY_UPDATE: u32 = WM_APP + 1;
const WM_TRAY_QUIT: u32 = WM_APP + 2;
/// Used when Windows does not tell the small icon size.
const ICON_SIZE: u32 = 16;
/// NOTIFYICONDATAW.szTip holds 128 UTF-16 units including the terminator.
const TOOLTIP_MAX: usize = 127;
const SETTINGS_ID: &str = "synergy-middle-settings";
const INFO_ID: &str = "synergy-middle-info";
const QUIT_ID: &str = "synergy-middle-quit";
const TRACE_ID: &str = "synergy-middle-trace";
const RECONNECT_ID: &str = "synergy-middle-reconnect-clipboard";
const UPDATE_ID: &str = "synergy-middle-update";
const SETUP_ID: &str = "synergy-middle-setup";

/// Where left clicks on the icon go while a tray thread runs.
static CLICKS: Mutex<Option<Sender<TrayAction>>> = Mutex::new(None);
static CLICK_HANDLER: Once = Once::new();

pub struct Handle {
    thread_id: u32,
    pending: Arc<Mutex<Option<TrayStatus>>>,
    thread: Option<JoinHandle<()>>,
}

impl Handle {
    pub fn update(&self, status: TrayStatus) {
        *self.pending.lock().unwrap() = Some(status);
        unsafe {
            PostThreadMessageW(self.thread_id, WM_TRAY_UPDATE, 0, 0);
        }
    }
}

/// Removes the icon and waits for its thread, which drops the action
/// senders it holds.
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            PostThreadMessageW(self.thread_id, WM_TRAY_QUIT, 0, 0);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn tooltip(status: &TrayStatus) -> String {
    let mut text = status.tooltip();
    for line in status.details() {
        text.push('\n');
        text.push_str(&line);
    }
    let mut units = 0;
    text.chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= TOOLTIP_MAX
        })
        .collect()
}

/// The notification area shows small icons; one drawn at that size is not
/// scaled. The size follows the display scaling the process is aware of: a
/// process that is not DPI aware gets 16 and Windows scales the icon up.
fn icon_size() -> u32 {
    match unsafe { GetSystemMetrics(SM_CXSMICON) } {
        n if n > 0 => n as u32,
        _ => ICON_SIZE,
    }
}

fn make_icon(status: &TrayStatus) -> Result<Icon, String> {
    let size = icon_size();
    let image = icon::render(size, icon::dot(status.state));
    Icon::from_rgba(image.rgba_bytes(), size, size).map_err(|e| e.to_string())
}

/// Win32 menus read a single ampersand as an access key marker.
fn escape_label(s: &str) -> String {
    s.replace('&', "&&")
}

fn build_menu(status: &TrayStatus) -> Result<Menu, String> {
    let menu = Menu::new();
    let e = |e: tray_icon::menu::Error| e.to_string();
    let action =
        |id: &str, label: Key| MenuItem::with_id(id, escape_label(status.text(label)), true, None);
    for entry in status.menu() {
        match entry {
            MenuEntry::Status(line) => {
                menu.append(&MenuItem::new(escape_label(&line), false, None))
            }
            MenuEntry::Separator => menu.append(&PredefinedMenuItem::separator()),
            MenuEntry::Settings => menu.append(&action(SETTINGS_ID, Key::MenuSettings)),
            MenuEntry::Info => menu.append(&action(INFO_ID, Key::MenuInfo)),
            MenuEntry::Trace { checked } => menu.append(&CheckMenuItem::with_id(
                TRACE_ID,
                escape_label(status.text(Key::MenuTrace)),
                true,
                checked,
                None,
            )),
            MenuEntry::ReconnectClipboard => {
                menu.append(&action(RECONNECT_ID, Key::MenuReconnectClipboard))
            }
            MenuEntry::Update(version) => menu.append(&MenuItem::with_id(
                UPDATE_ID,
                escape_label(&MenuEntry::update_label(status.lang, &version)),
                true,
                None,
            )),
            MenuEntry::Install => menu.append(&action(SETUP_ID, Key::MenuInstall)),
            MenuEntry::Uninstall => menu.append(&action(SETUP_ID, Key::MenuUninstall)),
            MenuEntry::Quit => menu.append(&action(QUIT_ID, Key::MenuQuit)),
        }
        .map_err(e)?;
    }
    Ok(menu)
}

fn build(status: &TrayStatus) -> Result<TrayIcon, String> {
    TrayIconBuilder::new()
        .with_id(APP_NAME)
        .with_menu(Box::new(build_menu(status)?))
        .with_menu_on_left_click(false)
        .with_tooltip(tooltip(status))
        .with_icon(make_icon(status)?)
        .build()
        .map_err(|e| e.to_string())
}

/// The menu is rebuilt because muda items cannot be hidden, and the
/// entries follow `TrayStatus::menu`.
fn apply(tray: &TrayIcon, status: &TrayStatus) {
    if let Ok(menu) = build_menu(status) {
        tray.set_menu(Some(Box::new(menu)));
    }
    let _ = tray.set_tooltip(Some(tooltip(status)));
    if let Ok(icon) = make_icon(status) {
        let _ = tray.set_icon(Some(icon));
    }
}

/// A left click or a double click on the icon opens the settings window.
/// A double click also brings the clicks of a single one; the relay opens
/// no second window while one is open.
fn click_action(event: &TrayIconEvent) -> Option<TrayAction> {
    match event {
        TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        }
        | TrayIconEvent::DoubleClick {
            button: MouseButton::Left,
            ..
        } => Some(TrayAction::OpenSettings),
        _ => None,
    }
}

fn run(
    initial: TrayStatus,
    actions: Sender<TrayAction>,
    pending: Arc<Mutex<Option<TrayStatus>>>,
    ready: Sender<Result<u32, String>>,
) {
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    // Creates this thread's message queue before anyone posts to it.
    unsafe {
        PeekMessageW(
            &mut msg,
            std::ptr::null_mut(),
            WM_USER,
            WM_USER,
            PM_NOREMOVE,
        );
    }
    let tray = match build(&initial) {
        Ok(tray) => tray,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let menu_actions = actions.clone();
    MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
        let action = if event.id == SETTINGS_ID {
            TrayAction::OpenSettings
        } else if event.id == INFO_ID {
            TrayAction::OpenInfo
        } else if event.id == TRACE_ID {
            TrayAction::ToggleTrace
        } else if event.id == RECONNECT_ID {
            TrayAction::ReconnectClipboard
        } else if event.id == UPDATE_ID {
            TrayAction::InstallUpdate
        } else if event.id == SETUP_ID {
            TrayAction::OpenSetup
        } else if event.id == QUIT_ID {
            TrayAction::Quit
        } else {
            return;
        };
        let _ = menu_actions.send(action);
    })));
    *CLICKS.lock().unwrap_or_else(|e| e.into_inner()) = Some(actions);
    CLICK_HANDLER.call_once(|| {
        TrayIconEvent::set_event_handler(Some(|event: TrayIconEvent| {
            if let Some(action) = click_action(&event)
                && let Some(clicks) = CLICKS.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
            {
                let _ = clicks.send(action);
            }
        }));
    });
    let _ = ready.send(Ok(unsafe { GetCurrentThreadId() }));

    loop {
        let r = unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) };
        if r <= 0 {
            break;
        }
        if msg.hwnd.is_null() && msg.message == WM_TRAY_QUIT {
            break;
        }
        if msg.hwnd.is_null() && msg.message == WM_TRAY_UPDATE {
            if let Some(status) = pending.lock().unwrap().take() {
                apply(&tray, &status);
            }
            continue;
        }
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    MenuEvent::set_event_handler(None);
    *CLICKS.lock().unwrap_or_else(|e| e.into_inner()) = None;
    drop(tray);
}

pub fn spawn(initial: TrayStatus, actions: Sender<TrayAction>) -> Result<Handle, String> {
    let pending = Arc::new(Mutex::new(None));
    let (ready_tx, ready_rx) = mpsc::channel();
    let thread_pending = pending.clone();
    let thread = std::thread::Builder::new()
        .name("tray-windows".into())
        .spawn(move || run(initial, actions, thread_pending, ready_tx))
        .map_err(|e| e.to_string())?;
    let thread_id = match ready_rx.recv() {
        Ok(Ok(id)) => id,
        Ok(Err(e)) => {
            let _ = thread.join();
            return Err(e);
        }
        Err(_) => {
            let _ = thread.join();
            return Err("tray thread ended before the icon was created".to_string());
        }
    };
    Ok(Handle {
        thread_id,
        pending,
        thread: Some(thread),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Mode;
    use crate::i18n::Lang;
    use crate::tray::State;

    fn status() -> TrayStatus {
        TrayStatus {
            state: State::WaitingForClient,
            polling_rate_hz: 1000,
            mode: Mode::Fixed,
            adaptive_signal: None,
            last_error: None,
            trace: None,
            clipboard: None,
            lang: Lang::En,
            update: Default::default(),
            installed: false,
        }
    }

    #[test]
    fn dropping_the_handle_ends_the_thread_and_drops_the_senders() {
        for round in 0..2 {
            let (tx, rx) = mpsc::channel();
            let handle = spawn(status(), tx).unwrap();
            handle.update(TrayStatus {
                state: State::Connected,
                ..status()
            });
            drop(handle);
            assert_eq!(
                rx.try_recv(),
                Err(mpsc::TryRecvError::Disconnected),
                "round {round}"
            );
            assert!(CLICKS.lock().unwrap().is_none(), "round {round}");
        }
    }

    #[test]
    fn left_clicks_and_double_clicks_open_the_settings() {
        let rect = tray_icon::Rect::default();
        let position = tray_icon::dpi::PhysicalPosition::new(0.0, 0.0);
        let click = |button, button_state| TrayIconEvent::Click {
            id: APP_NAME.into(),
            position,
            rect,
            button,
            button_state,
        };
        let double = |button| TrayIconEvent::DoubleClick {
            id: APP_NAME.into(),
            position,
            rect,
            button,
        };
        let open = Some(TrayAction::OpenSettings);
        assert_eq!(
            click_action(&click(MouseButton::Left, MouseButtonState::Up)),
            open
        );
        assert_eq!(click_action(&double(MouseButton::Left)), open);
        assert_eq!(
            click_action(&click(MouseButton::Left, MouseButtonState::Down)),
            None
        );
        assert_eq!(
            click_action(&click(MouseButton::Right, MouseButtonState::Up)),
            None,
            "the right button opens the menu"
        );
        assert_eq!(click_action(&double(MouseButton::Right)), None);
    }

    #[test]
    fn ampersands_are_doubled() {
        assert_eq!(escape_label("a & b"), "a && b");
    }

    #[test]
    fn tooltip_fits_the_notification_area() {
        let status = TrayStatus {
            state: State::ConfigError,
            polling_rate_hz: 1000,
            mode: Mode::Fixed,
            adaptive_signal: None,
            last_error: Some("x".repeat(500)),
            trace: None,
            clipboard: None,
            lang: Lang::En,
            update: Default::default(),
            installed: false,
        };
        let text = tooltip(&status);
        assert_eq!(text.encode_utf16().count(), TOOLTIP_MAX);
        assert!(text.starts_with("synergy-middle - Config error - 1000 Hz fixed\nError: x"));
        let ko = tooltip(&TrayStatus {
            lang: Lang::Ko,
            ..status.clone()
        });
        assert!(ko.starts_with("synergy-middle - 설정 오류 - 1000 Hz fixed\n오류: x"));
        let wide = tooltip(&TrayStatus {
            last_error: Some("\u{20000}".repeat(100)),
            ..status
        });
        assert!(wide.encode_utf16().count() <= TOOLTIP_MAX);
        assert!(!wide.contains('\u{fffd}'), "a character cut in half");
    }
}
