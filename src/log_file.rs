//! The relay's log file: where it is, how it is rotated, and on Linux the
//! copy of stderr that fills it.
//!
//! The relay writes its log with `eprintln!` from many threads. On Windows
//! stderr is pointed at the file (see `app::console`). On Linux stderr stays
//! where it was (the terminal, or the journal when started at login) and a
//! thread copies everything written to it into the file as well.

use std::io;
use std::path::{Path, PathBuf};

/// Size at which the log file is moved to `.1` and started anew.
pub const LIMIT: u64 = 1024 * 1024;

/// `synergy-middle.log` in the state folder: `$XDG_STATE_HOME/synergy-middle`
/// (or `~/.local/state/synergy-middle`) on Linux and
/// `%LOCALAPPDATA%\synergy-middle` on Windows.
pub fn path() -> Option<PathBuf> {
    crate::trace::default_dir().map(|d| d.join("synergy-middle.log"))
}

/// `path` with `.1` added.
pub fn rotated(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".1");
    PathBuf::from(name)
}

/// Opens `path` for appending, creating it and its folder if needed.
pub fn open(path: &Path) -> io::Result<std::fs::File> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
}

/// When `path` has grown past `limit`, moves it to `path.1` (replacing an
/// older one) and returns a new, empty file at `path`.
pub fn rotate_if_over(path: &Path, limit: u64) -> io::Result<Option<std::fs::File>> {
    let size = match std::fs::metadata(path) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
        Err(e) => return Err(e),
    };
    if size <= limit {
        return Ok(None);
    }
    std::fs::rename(path, rotated(path))?;
    open(path).map(Some)
}

#[cfg(target_os = "linux")]
pub use tee::Tee;

#[cfg(target_os = "linux")]
mod tee {
    use std::fs::File;
    use std::io::{self, Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread::{self, JoinHandle};

    use super::{LIMIT, open, rotate_if_over};

    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }

    unsafe extern "C" {
        fn pipe2(fds: *mut i32, flags: i32) -> i32;
        fn dup2(old: i32, new: i32) -> i32;
        fn fcntl(fd: i32, cmd: i32, ...) -> i32;
        fn poll(fds: *mut PollFd, n: std::ffi::c_ulong, timeout_ms: i32) -> i32;
    }

    const O_CLOEXEC: i32 = 0o2000000;
    const F_DUPFD_CLOEXEC: i32 = 1030;
    const POLLIN: i16 = 1;
    /// How long the copying thread waits for output before it looks
    /// whether it is to stop.
    const STOP_CHECK_MS: i32 = 250;

    /// Copies what is written to one file descriptor (stderr) to where it
    /// went before and to the log file. Dropping it points the descriptor
    /// back, copies what is still on the way and closes the file.
    pub struct Tee {
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
        path: PathBuf,
    }

    /// Where the copying thread writes.
    struct Sink {
        before: File,
        log: File,
        path: PathBuf,
        size: u64,
        limit: u64,
    }

    impl Sink {
        fn write(&mut self, chunk: &[u8]) {
            let _ = self.before.write_all(chunk);
            if self.size > self.limit {
                match rotate_if_over(&self.path, self.limit) {
                    Ok(Some(file)) => {
                        self.log = file;
                        self.size = 0;
                    }
                    Ok(None) => {}
                    Err(_) => self.size = 0,
                }
            }
            if self.log.write_all(chunk).is_ok() {
                self.size += chunk.len() as u64;
            }
        }
    }

    fn ready(fd: RawFd, timeout_ms: i32) -> bool {
        let mut p = PollFd {
            fd,
            events: POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd.
        unsafe { poll(&mut p, 1, timeout_ms) > 0 }
    }

    impl Tee {
        /// Starts copying stderr into the log file at `log_file::path()`.
        /// None, with the reason on stderr, when there is no such path or
        /// the file cannot be opened; stderr is left alone then.
        pub fn stderr() -> Option<Self> {
            let path = super::path()?;
            match Self::start(2, &path, LIMIT) {
                Ok(t) => Some(t),
                Err(e) => {
                    eprintln!("log: cannot write {}: {e}", path.display());
                    None
                }
            }
        }

        /// Starts copying what is written to `target` to where `target`
        /// pointed so far and to `path`, which is moved to `path.1` once
        /// it passed `limit`.
        pub fn start(target: RawFd, path: &Path, limit: u64) -> io::Result<Self> {
            let log = open(path)?;
            let size = log.metadata()?.len();
            // SAFETY: duplicates `target` to a new descriptor this owns.
            let before = unsafe { fcntl(target, F_DUPFD_CLOEXEC, 3) };
            if before < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `before` was just made and nothing else owns it.
            let before = unsafe { File::from_raw_fd(before) };
            let mut fds = [0i32; 2];
            // SAFETY: `fds` has room for the two descriptors.
            if unsafe { pipe2(fds.as_mut_ptr(), O_CLOEXEC) } != 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: both were just made and nothing else owns them.
            let (read, write) =
                unsafe { (File::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
            let stop = Arc::new(AtomicBool::new(false));
            let sink = Sink {
                before,
                log,
                path: path.to_path_buf(),
                size,
                limit,
            };
            let thread = thread::Builder::new().name("log".into()).spawn({
                let stop = Arc::clone(&stop);
                move || copy(read, sink, target, &stop)
            })?;
            let tee = Tee {
                stop,
                thread: Some(thread),
                path: path.to_path_buf(),
            };
            // SAFETY: `target` is replaced by the write end, which children
            // started from now on inherit. `write` itself is closed below;
            // `target` keeps the pipe open.
            if unsafe { dup2(write.as_raw_fd(), target) } < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(tee)
        }

        pub fn path(&self) -> &Path {
            &self.path
        }
    }

    /// Runs until told to stop or until nothing can be read any more, then
    /// points `target` back at `sink.before` and copies what is left.
    fn copy(mut read: File, mut sink: Sink, target: RawFd, stop: &AtomicBool) {
        let mut buf = [0u8; 8192];
        let fd = read.as_raw_fd();
        loop {
            if !ready(fd, STOP_CHECK_MS) {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                continue;
            }
            match read.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => sink.write(&buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        // SAFETY: `before` stays open until this returns; from here on
        // writes to `target` go there directly and never wait on the pipe.
        unsafe { dup2(sink.before.as_raw_fd(), target) };
        while ready(fd, 0) {
            match read.read(&mut buf) {
                Ok(n) if n > 0 => sink.write(&buf[..n]),
                _ => break,
            }
        }
        let _ = sink.log.flush();
    }

    impl Drop for Tee {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory of the test's own, removed with what is in it even
    /// when the test fails.
    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_dir(name: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!(
            "synergy-middle-log-file-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    #[test]
    fn a_log_past_the_limit_moves_to_dot_1() {
        use std::io::Write;
        let dir = temp_dir("rotate");
        let path = dir.0.join("sub").join("x.log");
        let mut open_file = open(&path).unwrap();
        open_file.write_all(b"0123456789").unwrap();
        assert!(rotate_if_over(&path, 10).unwrap().is_none());
        open_file.write_all(b"a").unwrap();
        std::fs::write(rotated(&path), b"older").unwrap();
        let mut new = rotate_if_over(&path, 10).unwrap().expect("rotated");
        assert_eq!(std::fs::read(rotated(&path)).unwrap(), b"0123456789a");
        assert_eq!(std::fs::read(&path).unwrap(), b"");
        new.write_all(b"b").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"b");
        drop((open_file, new));
        assert!(
            rotate_if_over(&dir.0.join("missing.log"), 10)
                .unwrap()
                .is_none()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn tee_copies_to_both_and_rotates() {
        use std::io::Write;
        use std::os::fd::AsRawFd;

        let dir = temp_dir("tee");
        let before_path = dir.0.join("journal");
        let log_path = dir.0.join("state").join("synergy-middle.log");
        let mut target = std::fs::File::create(&before_path).unwrap();
        let fd = target.as_raw_fd();

        let tee = Tee::start(fd, &log_path, 20).unwrap();
        assert_eq!(tee.path(), log_path);
        target.write_all(b"first line 0123456789\n").unwrap();
        // Let the first line reach the file before the next one, so the
        // move to `.1` falls between them.
        for _ in 0..200 {
            if std::fs::metadata(&log_path).unwrap().len() > 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        target.write_all(b"second\n").unwrap();
        drop(tee);
        target.write_all(b"after\n").unwrap();

        assert_eq!(
            std::fs::read_to_string(&before_path).unwrap(),
            "first line 0123456789\nsecond\nafter\n"
        );
        assert_eq!(
            std::fs::read_to_string(rotated(&log_path)).unwrap(),
            "first line 0123456789\n"
        );
        assert_eq!(std::fs::read_to_string(&log_path).unwrap(), "second\n");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_folder_that_cannot_be_made_leaves_the_descriptor_alone() {
        use std::io::Write;
        use std::os::fd::AsRawFd;

        let dir = temp_dir("bad");
        std::fs::write(dir.0.join("plain"), "").unwrap();
        let journal = dir.0.join("journal");
        let mut target = std::fs::File::create(&journal).unwrap();
        assert!(
            Tee::start(
                target.as_raw_fd(),
                &dir.0.join("plain").join("x.log"),
                LIMIT
            )
            .is_err()
        );
        target.write_all(b"still here\n").unwrap();
        assert_eq!(std::fs::read_to_string(&journal).unwrap(), "still here\n");
    }
}
