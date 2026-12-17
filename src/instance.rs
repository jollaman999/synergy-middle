//! One relay, one settings window, one info window and one setup window
//! at a time: each holds an exclusive lock on a file in the state folder
//! while it runs, `instance.lock` for the relay, `settings.lock`,
//! `info.lock` and `setup.lock` for the windows. The system lets go of the
//! lock when the process ends, however it ends, so nothing is left behind
//! after a crash or a kill.
//!
//! A window started while its like is open asks the open one to come to
//! the front instead: it leaves `<name>.raise` beside the lock, which the
//! open window looks for every `RAISE_CHECK_EVERY` and takes away. The open
//! window keeps its process id in `<name>.pid`, which on Windows lets the
//! asking process hand it the right to take the foreground.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eframe::egui;

/// Held by the running relay.
pub const RELAY: &str = "instance.lock";
/// Held by the open settings window.
pub const SETTINGS: &str = "settings.lock";
/// Held by the open info window.
pub const INFO: &str = "info.lock";
/// Held by the open install or uninstall window.
pub const SETUP: &str = "setup.lock";

/// `name` in the state folder (`trace::default_dir`).
pub fn path(name: &str) -> Option<PathBuf> {
    crate::trace::default_dir().map(|d| d.join(name))
}

/// The path of `name` for messages, or the bare name without a folder.
pub fn shown(name: &str) -> String {
    path(name).map_or_else(|| name.to_string(), |p| p.display().to_string())
}

#[derive(Debug)]
pub enum Hold {
    /// This process holds the lock until the file is dropped.
    Held(File),
    /// Another process holds it.
    Taken,
    /// Whether another process holds it cannot be told, e.g. the folder
    /// cannot be made or the filesystem has no locks.
    Unknown(String),
}

/// Takes the lock on `path` without waiting, creating the file and its
/// folder if needed.
pub fn hold(path: &Path) -> Hold {
    if let Some(dir) = path.parent()
        && let Err(e) = std::fs::create_dir_all(dir)
    {
        return Hold::Unknown(format!("cannot create {}: {e}", dir.display()));
    }
    let file = match OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
    {
        Ok(f) => f,
        Err(e) => return Hold::Unknown(format!("cannot open {}: {e}", path.display())),
    };
    match file.try_lock() {
        Ok(()) => Hold::Held(file),
        Err(TryLockError::WouldBlock) => Hold::Taken,
        Err(TryLockError::Error(e)) => {
            Hold::Unknown(format!("cannot lock {}: {e}", path.display()))
        }
    }
}

/// How often `hold_waiting` tries again.
pub const WAIT_STEP: std::time::Duration = std::time::Duration::from_millis(100);

/// `hold`, trying again while another process holds the lock, for up to
/// `wait`. Gives `Hold::Taken` when it is still held then.
pub fn hold_waiting(path: &Path, wait: std::time::Duration) -> Hold {
    let end = std::time::Instant::now() + wait;
    loop {
        match hold(path) {
            Hold::Taken if std::time::Instant::now() < end => std::thread::sleep(WAIT_STEP),
            other => return other,
        }
    }
}

/// `hold` on `name` in the state folder.
pub fn hold_named(name: &str) -> Hold {
    match path(name) {
        Some(p) => hold(&p),
        None => Hold::Unknown("no state folder (HOME is not set)".into()),
    }
}

/// How often an open window looks for a request to come to the front.
pub const RAISE_CHECK_EVERY: Duration = Duration::from_millis(250);

/// How long after a raise the window waits to be focused before it asks
/// for the user's attention instead.
const FOCUS_WAIT: Duration = Duration::from_secs(1);

/// `<name>.<ext>` for the lock `<name>.lock`.
fn beside(lock: &str, ext: &str) -> String {
    format!("{}.{ext}", lock.strip_suffix(".lock").unwrap_or(lock))
}

/// For the window that took `lock` in `dir`: drops a request to come to
/// the front left from before and notes this process in `<name>.pid`.
pub fn opened_in(dir: &Path, lock: &str) {
    take_raise_in(dir, lock);
    let pid = dir.join(beside(lock, "pid"));
    if let Err(e) = std::fs::write(&pid, std::process::id().to_string()) {
        eprintln!("cannot write {}: {e}", pid.display());
    }
}

/// `opened_in` the state folder.
pub fn opened(lock: &str) {
    if let Some(dir) = crate::trace::default_dir() {
        opened_in(&dir, lock);
    }
}

/// The process id the window holding `lock` in `dir` noted.
pub fn open_pid_in(dir: &Path, lock: &str) -> Option<u32> {
    std::fs::read_to_string(dir.join(beside(lock, "pid")))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Asks the window holding `lock` in `dir` to come to the front.
pub fn request_raise_in(dir: &Path, lock: &str) -> std::io::Result<()> {
    std::fs::write(dir.join(beside(lock, "raise")), "")
}

/// Asks the window holding `lock` to come to the front. On Windows this
/// process, started from the tray, may take the foreground and passes
/// that on to the open window first, else the system would only flash it
/// on the taskbar.
pub fn request_raise(lock: &str) {
    let Some(dir) = crate::trace::default_dir() else {
        return;
    };
    #[cfg(windows)]
    allow_foreground(open_pid_in(&dir, lock));
    if let Err(e) = request_raise_in(&dir, lock) {
        eprintln!("cannot ask the open window to come to the front: {e}");
    }
}

#[cfg(windows)]
fn allow_foreground(pid: Option<u32>) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow};
    // SAFETY: takes a plain process id; ASFW_ANY is for any process.
    if unsafe { AllowSetForegroundWindow(pid.unwrap_or(ASFW_ANY)) } == 0 {
        eprintln!(
            "cannot let the open window take the foreground: {}",
            std::io::Error::last_os_error()
        );
    }
}

/// Whether the window holding `lock` in `dir` was asked to come to the
/// front; takes the request away.
pub fn take_raise_in(dir: &Path, lock: &str) -> bool {
    std::fs::remove_file(dir.join(beside(lock, "raise"))).is_ok()
}

/// `take_raise_in` the state folder.
pub fn take_raise(lock: &str) -> bool {
    crate::trace::default_dir().is_some_and(|dir| take_raise_in(&dir, lock))
}

/// Where a window asked to come to the front is on the way there.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Raising {
    /// Focus was asked for; once more when `again` and the window is no
    /// longer minimized, and attention when it is not focused by `until`.
    Focusing { until: Instant, again: bool },
    /// Attention was asked for, to be let go once the window is focused.
    Attention,
}

/// What to send the window next.
#[derive(Debug, PartialEq)]
enum Step {
    Nothing,
    Focus,
    Attention,
    /// Drop a request for attention, now that the window is focused.
    Reset,
}

/// The next step from `raising`, and where that leaves it.
fn step(
    raising: Raising,
    now: Instant,
    minimized: Option<bool>,
    focused: Option<bool>,
) -> (Step, Option<Raising>) {
    match raising {
        _ if focused == Some(true) => (Step::Reset, None),
        Raising::Focusing { until, .. } if now >= until => {
            (Step::Attention, Some(Raising::Attention))
        }
        Raising::Focusing { until, again: true } if minimized != Some(true) => (
            Step::Focus,
            Some(Raising::Focusing {
                until,
                again: false,
            }),
        ),
        other => (Step::Nothing, Some(other)),
    }
}

/// Called from `App::logic` of the window holding `lock`, which runs while
/// the window is minimized too (`App::ui` does not): when it was asked to
/// come to the front it leaves the taskbar or dock and takes the focus.
/// It focuses once more when that first try came while it was still
/// minimized, and asks for the user's attention when it is not focused
/// within `FOCUS_WAIT`, as where the desktop does not let it.
pub fn raise_when_asked(ctx: &egui::Context, lock: &str) {
    use egui::{UserAttentionType, ViewportCommand};
    let id = egui::Id::unique(("synergy-middle-raise", lock));
    let now = Instant::now();
    if take_raise(lock) {
        eprintln!("asked to come to the front; focusing the window");
        ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(ViewportCommand::Focus);
        let raising = Raising::Focusing {
            until: now + FOCUS_WAIT,
            again: true,
        };
        ctx.data_mut(|d| d.insert_temp(id, raising));
    } else if let Some(raising) = ctx.data(|d| d.get_temp::<Raising>(id)) {
        let (minimized, focused) = ctx.input(|i| (i.viewport().minimized, i.viewport().focused));
        let (next, raising) = step(raising, now, minimized, focused);
        match next {
            Step::Nothing => {}
            Step::Focus => ctx.send_viewport_cmd(ViewportCommand::Focus),
            Step::Attention => {
                eprintln!("the window did not get the focus; asking for attention");
                ctx.send_viewport_cmd(ViewportCommand::RequestUserAttention(
                    UserAttentionType::Informational,
                ));
            }
            Step::Reset => ctx.send_viewport_cmd(ViewportCommand::RequestUserAttention(
                UserAttentionType::Reset,
            )),
        }
        ctx.data_mut(|d| match raising {
            Some(r) => {
                d.insert_temp(id, r);
            }
            None => d.remove::<Raising>(id),
        });
    }
    ctx.request_repaint_after(RAISE_CHECK_EVERY);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "synergy-middle-instance-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn a_second_hold_is_refused_until_the_first_is_dropped() {
        let dir = temp_dir("twice");
        let path = dir.join("sub").join(RELAY);
        let first = hold(&path);
        assert!(matches!(first, Hold::Held(_)), "{first:?}");
        assert!(matches!(hold(&path), Hold::Taken));
        let other = hold(&dir.join(SETTINGS));
        assert!(matches!(other, Hold::Held(_)), "another name is free");
        drop(first);
        assert!(matches!(hold(&path), Hold::Held(_)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn waiting_takes_the_lock_once_it_is_let_go() {
        use std::time::{Duration, Instant};
        let dir = temp_dir("wait");
        let path = dir.join(RELAY);
        let first = hold(&path);
        assert!(matches!(first, Hold::Held(_)));
        let t0 = Instant::now();
        assert!(matches!(
            hold_waiting(&path, Duration::from_millis(300)),
            Hold::Taken
        ));
        assert!(t0.elapsed() >= Duration::from_millis(300), "gave up early");
        let let_go = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            drop(first);
        });
        let t0 = Instant::now();
        let second = hold_waiting(&path, Duration::from_secs(5));
        let waited = t0.elapsed();
        assert!(matches!(second, Hold::Held(_)), "{second:?}");
        assert!(
            waited >= Duration::from_millis(350) && waited < Duration::from_secs(3),
            "{waited:?}"
        );
        let_go.join().unwrap();
        drop(second);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_folder_that_cannot_be_made_is_unknown() {
        let dir = temp_dir("plain");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("plain"), "").unwrap();
        match hold(&dir.join("plain").join(RELAY)) {
            Hold::Unknown(e) => assert!(e.starts_with("cannot create"), "{e}"),
            other => panic!("{other:?}"),
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_raise_request_is_taken_once() {
        let dir = temp_dir("raise");
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!take_raise_in(&dir, SETTINGS), "nothing asked yet");
        request_raise_in(&dir, SETTINGS).unwrap();
        assert!(dir.join("settings.raise").exists());
        assert!(!take_raise_in(&dir, INFO), "another window was not asked");
        assert!(take_raise_in(&dir, SETTINGS));
        assert!(!take_raise_in(&dir, SETTINGS), "taken away");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn opening_drops_an_old_request_and_notes_the_process() {
        let dir = temp_dir("opened");
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(open_pid_in(&dir, SETUP), None);
        request_raise_in(&dir, SETUP).unwrap();
        request_raise_in(&dir, INFO).unwrap();
        opened_in(&dir, SETUP);
        assert!(!take_raise_in(&dir, SETUP), "the old request is gone");
        assert!(take_raise_in(&dir, INFO), "another window's request stays");
        assert_eq!(open_pid_in(&dir, SETUP), Some(std::process::id()));
        assert_eq!(open_pid_in(&dir, INFO), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_raise_focuses_again_once_restored_then_asks_for_attention() {
        let t0 = Instant::now();
        let until = t0 + FOCUS_WAIT;
        let first = Raising::Focusing { until, again: true };
        assert_eq!(
            step(first, t0, Some(true), Some(false)),
            (Step::Nothing, Some(first)),
            "still minimized"
        );
        let second = Raising::Focusing {
            until,
            again: false,
        };
        assert_eq!(
            step(first, t0, Some(false), Some(false)),
            (Step::Focus, Some(second))
        );
        assert_eq!(
            step(first, t0, None, None),
            (Step::Focus, Some(second)),
            "unknown state"
        );
        assert_eq!(
            step(second, t0, Some(false), Some(false)),
            (Step::Nothing, Some(second))
        );
        assert_eq!(
            step(second, until, Some(false), Some(false)),
            (Step::Attention, Some(Raising::Attention))
        );
        assert_eq!(
            step(Raising::Attention, until, Some(false), None),
            (Step::Nothing, Some(Raising::Attention))
        );
        assert_eq!(
            step(Raising::Attention, until, Some(false), Some(true)),
            (Step::Reset, None)
        );
        assert_eq!(
            step(first, t0, Some(false), Some(true)),
            (Step::Reset, None),
            "focused at once"
        );
    }
}
