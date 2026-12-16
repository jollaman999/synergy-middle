//! The Windows notification area icon. tray-icon needs a message loop on
//! the thread that created the icon, so the icon lives on its own thread
//! and updates are posted to it.
//!
//! They are posted to a message-only window of that thread rather than to
//! the thread itself: while the menu is open its own loop runs and drops
//! messages that have no window, and a quit lost that way would leave
//! `Drop` waiting for the thread forever.
//!
//! tray-icon keeps the first click handler it is given for the life of the
//! process, so that handler only forwards to `CLICKS`, which the tray thread
//! empties when it ends; otherwise the action sender would never be dropped.

use std::cell::Cell;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, Once};
use std::thread::JoinHandle;

use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, CreateWindowExW, DestroyWindow, DispatchMessageW, EndMenu, GWLP_WNDPROC,
    GetMessageW, GetSystemMetrics, HWND_MESSAGE, MSG, PostMessageW, SM_CXSMICON, SetWindowLongPtrW,
    TranslateMessage, WM_APP, WNDPROC,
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
/// The window procedure of the STATIC class, which the message window
/// passes on to for everything but its own messages.
static STATIC_PROC: AtomicIsize = AtomicIsize::new(0);

thread_local! {
    /// Set on the tray thread when the quit message arrived.
    static QUITTING: Cell<bool> = const { Cell::new(false) };
}

pub struct Handle {
    /// The message window, as an integer so that the handle can be sent.
    window: usize,
    pending: Arc<Mutex<Option<TrayStatus>>>,
    thread: Option<JoinHandle<()>>,
}

impl Handle {
    pub fn update(&self, status: TrayStatus) {
        *self.pending.lock().unwrap() = Some(status);
        unsafe {
            PostMessageW(self.window as HWND, WM_TRAY_UPDATE, 0, 0);
        }
    }
}

/// Removes the icon and waits for its thread, which drops the action
/// senders it holds.
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            PostMessageW(self.window as HWND, WM_TRAY_QUIT, 0, 0);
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
    let image = icon::cached(size, icon::dot(status.state));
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

/// Handles the messages `Handle` posts. The menu's loop calls it too, so a
/// quit ends an open menu; an update is applied by `run` once the menu's
/// loop has returned.
unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_TRAY_QUIT => {
            QUITTING.with(|q| q.set(true));
            unsafe {
                EndMenu();
            }
            0
        }
        WM_TRAY_UPDATE => 0,
        _ => {
            let previous = STATIC_PROC.load(Ordering::Relaxed);
            // SAFETY: `previous` is what SetWindowLongPtrW returned for
            // GWLP_WNDPROC, a window procedure or 0, the same size as WNDPROC.
            let previous = unsafe { std::mem::transmute::<isize, WNDPROC>(previous) };
            unsafe { CallWindowProcW(previous, window, message, wparam, lparam) }
        }
    }
}

/// A message-only window on this thread whose procedure is `window_proc`.
/// It is of the system's STATIC class, so no class has to be registered.
fn message_window() -> Result<HWND, String> {
    let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
    let window = unsafe {
        CreateWindowExW(
            0,
            class.as_ptr(),
            std::ptr::null(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
        )
    };
    if window.is_null() {
        return Err(format!(
            "cannot create the tray message window: {}",
            std::io::Error::last_os_error()
        ));
    }
    let proc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT = window_proc;
    let previous = unsafe { SetWindowLongPtrW(window, GWLP_WNDPROC, proc as usize as isize) };
    STATIC_PROC.store(previous, Ordering::Relaxed);
    Ok(window)
}

fn run(
    initial: TrayStatus,
    actions: Sender<TrayAction>,
    pending: Arc<Mutex<Option<TrayStatus>>>,
    ready: Sender<Result<usize, String>>,
) {
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    let tray = match build(&initial) {
        Ok(tray) => tray,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let window = match message_window() {
        Ok(window) => window,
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
    let _ = ready.send(Ok(window as usize));

    loop {
        let r = unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) };
        if r <= 0 {
            break;
        }
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        if QUITTING.with(Cell::get) {
            break;
        }
        if let Some(status) = pending.lock().unwrap().take() {
            apply(&tray, &status);
        }
    }
    unsafe {
        DestroyWindow(window);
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
    let window = match ready_rx.recv() {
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
        window,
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
    fn a_quit_reaches_the_window_through_a_loop_that_knows_nothing_of_it() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{PM_REMOVE, PeekMessageW};
        let window = message_window().unwrap();
        unsafe {
            PostMessageW(window, WM_TRAY_UPDATE, 0, 0);
            PostMessageW(window, WM_TRAY_QUIT, 0, 0);
        }
        // Like the menu's loop: it dispatches what it gets and drops thread
        // messages, which have no window to go to.
        let mut msg: MSG = unsafe { std::mem::zeroed() };
        let mut dispatched = 0;
        while unsafe { PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
            dispatched += 1;
            unsafe {
                DispatchMessageW(&msg);
            }
        }
        assert!(dispatched >= 2, "{dispatched}");
        assert!(QUITTING.with(Cell::get));
        unsafe {
            DestroyWindow(window);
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
