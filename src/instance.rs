//! One relay, one settings window, one info window and one setup window
//! at a time: each holds an exclusive lock on a file in the state folder
//! while it runs, `instance.lock` for the relay, `settings.lock`,
//! `info.lock` and `setup.lock` for the windows. The system lets go of the
//! lock when the process ends, however it ends, so nothing is left behind
//! after a crash or a kill.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};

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
}
