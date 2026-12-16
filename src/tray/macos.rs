//! The macOS menu bar icon. AppKit only works on the main thread, and only
//! while that thread runs the application's event loop, so `with_event_loop`
//! runs the relay on a thread of its own and keeps the main thread in
//! `[NSApp run]` until the relay returns. The icon and its menu are made and
//! changed on the main thread through the main dispatch queue.
//!
//! The few AppKit calls needed here go through the Objective-C runtime
//! directly; tray-icon brings AppKit and the runtime into the program.
//!
//! The menu opens with either button, as menu bar items do on macOS, so a
//! click on the icon itself has no action of its own.

use std::cell::RefCell;
use std::ffi::{CStr, c_char, c_void};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

use super::{APP_NAME, MenuEntry, TrayAction, TrayStatus, icon};
use crate::i18n::Key;

/// Height of the icon in the menu bar, in points. The menu bar is 22 points
/// tall and its own items are drawn about this high.
pub const ICON_POINTS: u32 = 18;
/// Pixels per point the icon is drawn at, so it stays sharp on Retina
/// displays; others scale it down.
pub const ICON_SCALE: u32 = 2;
const SETTINGS_ID: &str = "synergy-middle-settings";
const INFO_ID: &str = "synergy-middle-info";
const QUIT_ID: &str = "synergy-middle-quit";
const TRACE_ID: &str = "synergy-middle-trace";
const RECONNECT_ID: &str = "synergy-middle-reconnect-clipboard";
const UPDATE_ID: &str = "synergy-middle-update";
const SETUP_ID: &str = "synergy-middle-setup";

/// NSApplicationActivationPolicyAccessory: no Dock icon and no menu of its
/// own, like an `LSUIElement` app.
const ACTIVATION_POLICY_ACCESSORY: i64 = 1;
/// NSEventTypeApplicationDefined.
const EVENT_APPLICATION_DEFINED: u64 = 15;

/// Set while the main thread runs the event loop; only then can an icon
/// be shown.
static LOOP_RUNNING: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// The icon, kept on the main thread that made it.
    static TRAY: RefCell<Option<TrayIcon>> = const { RefCell::new(None) };
}

type Id = *mut c_void;
type Sel = *const c_void;

#[repr(C)]
#[derive(Clone, Copy)]
struct Point {
    x: f64,
    y: f64,
}

#[repr(C)]
struct DispatchQueue {
    _opaque: [u8; 0],
}

#[link(name = "objc")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> Id;
    fn sel_registerName(name: *const c_char) -> Sel;
    fn objc_msgSend();
}

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {}

unsafe extern "C" {
    /// What `dispatch_get_main_queue()` returns.
    static _dispatch_main_q: DispatchQueue;
    fn dispatch_async_f(
        queue: *const DispatchQueue,
        ctx: *mut c_void,
        work: extern "C" fn(*mut c_void),
    );
    fn dispatch_sync_f(
        queue: *const DispatchQueue,
        ctx: *mut c_void,
        work: extern "C" fn(*mut c_void),
    );
    fn pthread_main_np() -> i32;
}

fn class(name: &CStr) -> Id {
    // SAFETY: a NUL terminated name; null when there is no such class.
    unsafe { objc_getClass(name.as_ptr()) }
}

fn sel(name: &CStr) -> Sel {
    // SAFETY: a NUL terminated name; selectors are made on first use.
    unsafe { sel_registerName(name.as_ptr()) }
}

/// `[NSApplication sharedApplication]`, made on first use.
fn shared_application() -> Id {
    // SAFETY: the method takes no arguments and returns an object.
    unsafe {
        let send: unsafe extern "C" fn(Id, Sel) -> Id =
            std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        send(class(c"NSApplication"), sel(c"sharedApplication"))
    }
}

fn is_main_thread() -> bool {
    // SAFETY: plain call without arguments.
    unsafe { pthread_main_np() != 0 }
}

fn main_queue() -> *const DispatchQueue {
    &raw const _dispatch_main_q
}

type Job = Box<dyn FnOnce() + Send>;

extern "C" fn run_job(ctx: *mut c_void) {
    // SAFETY: `on_main` passed a `Box<Job>` it gave up.
    let job = unsafe { Box::from_raw(ctx.cast::<Job>()) };
    job();
}

/// Runs `job` on the main thread later.
fn on_main(job: Job) {
    let ctx = Box::into_raw(Box::new(job)).cast::<c_void>();
    // SAFETY: `run_job` takes back the box exactly once.
    unsafe { dispatch_async_f(main_queue(), ctx, run_job) };
}

/// Runs `job` on the main thread and waits for its result. Must not be
/// called on the main thread itself.
fn on_main_wait<T: Send, F: FnOnce() -> T + Send>(job: F) -> T {
    struct Call<F, T> {
        job: Option<F>,
        out: Option<T>,
    }
    extern "C" fn run<F: FnOnce() -> T, T>(ctx: *mut c_void) {
        // SAFETY: `ctx` is the `Call` below, alive until dispatch_sync_f returns.
        let call = unsafe { &mut *ctx.cast::<Call<F, T>>() };
        if let Some(job) = call.job.take() {
            call.out = Some(job());
        }
    }
    let mut call = Call {
        job: Some(job),
        out: None,
    };
    let ctx = (&raw mut call).cast::<c_void>();
    // SAFETY: dispatch_sync_f returns only after `run` ran with `ctx`.
    unsafe { dispatch_sync_f(main_queue(), ctx, run::<F, T>) };
    call.out.expect("the main queue ran the job")
}

/// Ends `[NSApp run]`. `stop:` takes effect once the next event has been
/// handled, so an event of no meaning is posted after it.
fn stop_event_loop() {
    let app = shared_application();
    // SAFETY: the signatures are those of the methods sent.
    unsafe {
        let stop: unsafe extern "C" fn(Id, Sel, Id) =
            std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        stop(app, sel(c"stop:"), std::ptr::null_mut());
        let make: unsafe extern "C" fn(
            Id,
            Sel,
            u64,
            Point,
            u64,
            f64,
            i64,
            Id,
            i16,
            i64,
            i64,
        ) -> Id = std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        let event = make(
            class(c"NSEvent"),
            sel(c"otherEventWithType:location:modifierFlags:timestamp:windowNumber:context:subtype:data1:data2:"),
            EVENT_APPLICATION_DEFINED,
            Point { x: 0.0, y: 0.0 },
            0,
            0.0,
            0,
            std::ptr::null_mut(),
            0,
            0,
            0,
        );
        if !event.is_null() {
            let post: unsafe extern "C" fn(Id, Sel, Id, bool) =
                std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
            post(app, sel(c"postEvent:atStart:"), event, true);
        }
    }
}

/// Runs `f` on a new thread while the main thread runs the application's
/// event loop, and returns what `f` returned once it did. Called anywhere
/// but on the main thread, or when no thread can be started, it runs `f`
/// right there, without a menu bar icon.
pub fn with_event_loop<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    if !is_main_thread() {
        return f();
    }
    let app = shared_application();
    // SAFETY: the signature is that of setActivationPolicy:.
    unsafe {
        let policy: unsafe extern "C" fn(Id, Sel, i64) -> bool =
            std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        policy(
            app,
            sel(c"setActivationPolicy:"),
            ACTIVATION_POLICY_ACCESSORY,
        );
    }
    let out: Arc<Mutex<Option<std::thread::Result<T>>>> = Arc::new(Mutex::new(None));
    let slot = Arc::clone(&out);
    let f = Arc::new(Mutex::new(Some(f)));
    let job = Arc::clone(&f);
    LOOP_RUNNING.store(true, Ordering::SeqCst);
    let started = std::thread::Builder::new()
        .name("relay".into())
        .spawn(move || {
            let f = job.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(f) = f {
                // A panic still ends the event loop, and is passed on
                // below on the main thread.
                let t = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(t);
            }
            LOOP_RUNNING.store(false, Ordering::SeqCst);
            on_main(Box::new(stop_event_loop));
        });
    let thread = match started {
        Ok(t) => t,
        Err(e) => {
            LOOP_RUNNING.store(false, Ordering::SeqCst);
            eprintln!("tray: cannot start the relay thread ({e}); running without an icon");
            let f = f.lock().unwrap_or_else(|e| e.into_inner()).take();
            return f.expect("the thread did not start")();
        }
    };
    // SAFETY: `run` takes no arguments; it returns after `stop_event_loop`.
    unsafe {
        let run: unsafe extern "C" fn(Id, Sel) =
            std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        run(app, sel(c"run"));
    }
    let _ = thread.join();
    let t = out.lock().unwrap_or_else(|e| e.into_inner()).take();
    match t.expect("the relay thread returned") {
        Ok(t) => t,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

/// Keeps the icon in the menu bar. Dropping it removes the icon.
pub struct Handle {
    _private: (),
}

impl Handle {
    pub fn update(&self, status: TrayStatus) {
        on_main(Box::new(move || {
            TRAY.with(|t| {
                if let Some(tray) = t.borrow().as_ref() {
                    apply(tray, &status);
                }
            });
        }));
    }
}

/// Removes the icon and drops the action sender of the menu handler.
impl Drop for Handle {
    fn drop(&mut self) {
        if !LOOP_RUNNING.load(Ordering::SeqCst) {
            return;
        }
        on_main_wait(|| {
            MenuEvent::set_event_handler(None);
            TRAY.with(|t| drop(t.borrow_mut().take()));
        });
    }
}

fn tooltip(status: &TrayStatus) -> String {
    let mut text = status.tooltip();
    for line in status.details() {
        text.push('\n');
        text.push_str(&line);
    }
    text
}

fn make_icon(status: &TrayStatus) -> Result<Icon, String> {
    let size = ICON_POINTS * ICON_SCALE;
    let image = icon::render(size, icon::dot(status.state));
    Icon::from_rgba_with_scale(image.rgba_bytes(), size, size, f64::from(ICON_SCALE))
        .map_err(|e| e.to_string())
}

fn build_menu(status: &TrayStatus) -> Result<Menu, String> {
    let menu = Menu::new();
    let e = |e: tray_icon::menu::Error| e.to_string();
    let action = |id: &str, label: Key| MenuItem::with_id(id, status.text(label), true, None);
    for entry in status.menu() {
        match entry {
            MenuEntry::Status(line) => menu.append(&MenuItem::new(line, false, None)),
            MenuEntry::Separator => menu.append(&PredefinedMenuItem::separator()),
            MenuEntry::Settings => menu.append(&action(SETTINGS_ID, Key::MenuSettings)),
            MenuEntry::Info => menu.append(&action(INFO_ID, Key::MenuInfo)),
            MenuEntry::Trace { checked } => menu.append(&CheckMenuItem::with_id(
                TRACE_ID,
                status.text(Key::MenuTrace),
                true,
                checked,
                None,
            )),
            MenuEntry::ReconnectClipboard => {
                menu.append(&action(RECONNECT_ID, Key::MenuReconnectClipboard))
            }
            MenuEntry::Update(version) => menu.append(&MenuItem::with_id(
                UPDATE_ID,
                MenuEntry::update_label(status.lang, &version),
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

/// The action of the menu item `id`, if it is one of ours.
fn menu_action(id: &str) -> Option<TrayAction> {
    Some(match id {
        SETTINGS_ID => TrayAction::OpenSettings,
        INFO_ID => TrayAction::OpenInfo,
        TRACE_ID => TrayAction::ToggleTrace,
        RECONNECT_ID => TrayAction::ReconnectClipboard,
        UPDATE_ID => TrayAction::InstallUpdate,
        SETUP_ID => TrayAction::OpenSetup,
        QUIT_ID => TrayAction::Quit,
        _ => return None,
    })
}

/// The colours of the state dot are what the icon tells, so it is not a
/// template image, which macOS would draw in one colour. The white pointer
/// with its black edge reads on light and dark menu bars alike.
fn build(status: &TrayStatus) -> Result<TrayIcon, String> {
    TrayIconBuilder::new()
        .with_id(APP_NAME)
        .with_autosave_name(APP_NAME)
        .with_menu(Box::new(build_menu(status)?))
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

pub fn spawn(initial: TrayStatus, actions: Sender<TrayAction>) -> Result<Handle, String> {
    if !LOOP_RUNNING.load(Ordering::SeqCst) || is_main_thread() {
        return Err("the main thread runs no event loop for a menu bar icon".into());
    }
    on_main_wait(move || {
        let tray = build(&initial)?;
        MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
            if let Some(action) = menu_action(event.id.as_ref()) {
                let _ = actions.send(action);
            }
        })));
        TRAY.with(|t| *t.borrow_mut() = Some(tray));
        Ok::<(), String>(())
    })?;
    Ok(Handle { _private: () })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn menu_items_map_to_actions() {
        assert_eq!(menu_action(SETTINGS_ID), Some(TrayAction::OpenSettings));
        assert_eq!(menu_action(INFO_ID), Some(TrayAction::OpenInfo));
        assert_eq!(menu_action(TRACE_ID), Some(TrayAction::ToggleTrace));
        assert_eq!(
            menu_action(RECONNECT_ID),
            Some(TrayAction::ReconnectClipboard)
        );
        assert_eq!(menu_action(UPDATE_ID), Some(TrayAction::InstallUpdate));
        assert_eq!(menu_action(SETUP_ID), Some(TrayAction::OpenSetup));
        assert_eq!(menu_action(QUIT_ID), Some(TrayAction::Quit));
        assert_eq!(menu_action("something-else"), None);
    }

    #[test]
    fn without_an_event_loop_no_icon_is_shown() {
        let (tx, rx) = mpsc::channel();
        let status = TrayStatus {
            state: super::super::State::WaitingForClient,
            polling_rate_hz: 1000,
            mode: crate::config::Mode::Fixed,
            adaptive_signal: None,
            last_error: None,
            trace: None,
            clipboard: None,
            lang: crate::i18n::Lang::En,
            update: crate::update::Status::default(),
            installed: false,
        };
        assert!(spawn(status, tx).is_err());
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }

    #[test]
    fn off_the_main_thread_f_runs_in_place() {
        let here = std::thread::current().id();
        assert!(with_event_loop(move || std::thread::current().id() == here));
    }
}
