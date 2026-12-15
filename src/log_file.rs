//! The relay's log file: where it is, how it is rotated, and on Linux and
//! macOS the copy of stderr that fills it.
//!
//! The relay writes its log with `eprintln!` from many threads. On Windows
//! stderr is pointed at a pipe that a thread copies into the file (see
//! `app::console`). On Linux and macOS stderr stays where it was (the
//! terminal, or the journal or nowhere when started at login) and a thread
//! copies everything written to it into the file as well.
//!
//! Every line in the file starts with the local time it was written at,
//! as in the Synergy log: `[2026-12-15T21:40:02.123] `. What goes to the
//! terminal or the journal stays as it was; the journal adds its own time.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Size at which the log file is moved to `.1` and started anew.
pub const LIMIT: u64 = 1024 * 1024;

/// `synergy-middle.log` in the state folder: `$XDG_STATE_HOME/synergy-middle`
/// (or `~/.local/state/synergy-middle`) on Linux and
/// `%LOCALAPPDATA%\synergy-middle` on Windows.
#[cfg(not(target_os = "macos"))]
pub fn path() -> Option<PathBuf> {
    crate::trace::default_dir().map(|d| d.join("synergy-middle.log"))
}

/// `synergy-middle.log` in `~/Library/Logs/synergy-middle`, where Console
/// finds it, or in `$XDG_STATE_HOME/synergy-middle` when that is set.
#[cfg(target_os = "macos")]
pub fn path() -> Option<PathBuf> {
    crate::config::macos_dir(
        std::env::var_os("XDG_STATE_HOME"),
        std::env::var_os("HOME"),
        "Logs",
    )
    .map(|d| d.join("synergy-middle.log"))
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

/// A wall-clock time in the local time zone, to the millisecond.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalTime {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    pub millis: u32,
}

impl LocalTime {
    /// The time now, or None where the local time cannot be had.
    pub fn now() -> Option<Self> {
        clock::now()
    }

    /// `[2026-12-15T21:40:02.123] `, put before every line of the file.
    pub fn stamp(&self) -> String {
        format!(
            "[{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}] ",
            self.year, self.month, self.day, self.hour, self.minute, self.second, self.millis
        )
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod clock {
    use std::ffi::{c_char, c_int, c_long};
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::LocalTime;

    #[repr(C)]
    struct Tm {
        sec: c_int,
        min: c_int,
        hour: c_int,
        mday: c_int,
        mon: c_int,
        year: c_int,
        wday: c_int,
        yday: c_int,
        isdst: c_int,
        gmtoff: c_long,
        zone: *const c_char,
    }

    unsafe extern "C" {
        fn localtime_r(t: *const c_long, out: *mut Tm) -> *mut Tm;
    }

    pub fn now() -> Option<LocalTime> {
        let since = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
        let t = c_long::try_from(since.as_secs()).ok()?;
        // SAFETY: zeroed is a valid `Tm`: integers and a null pointer.
        let mut tm: Tm = unsafe { std::mem::zeroed() };
        // SAFETY: both pointers are valid for the call.
        if unsafe { localtime_r(&t, &mut tm) }.is_null() {
            return None;
        }
        Some(LocalTime {
            year: tm.year + 1900,
            month: (tm.mon + 1) as u32,
            day: tm.mday as u32,
            hour: tm.hour as u32,
            minute: tm.min as u32,
            second: tm.sec as u32,
            millis: since.subsec_millis(),
        })
    }
}

#[cfg(windows)]
mod clock {
    use super::LocalTime;

    #[repr(C)]
    struct SystemTime {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        millis: u16,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLocalTime(out: *mut SystemTime);
    }

    pub fn now() -> Option<LocalTime> {
        let mut t = SystemTime {
            year: 0,
            month: 0,
            day_of_week: 0,
            day: 0,
            hour: 0,
            minute: 0,
            second: 0,
            millis: 0,
        };
        // SAFETY: fills the one struct it is given.
        unsafe { GetLocalTime(&mut t) };
        Some(LocalTime {
            year: i32::from(t.year),
            month: u32::from(t.month),
            day: u32::from(t.day),
            hour: u32::from(t.hour),
            minute: u32::from(t.minute),
            second: u32::from(t.second),
            millis: u32::from(t.millis),
        })
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod clock {
    pub fn now() -> Option<super::LocalTime> {
        None
    }
}

/// Puts a time stamp before every line of what is written in pieces:
/// a piece that ends inside a line gets no stamp for the rest of it.
#[derive(Debug)]
pub struct Stamper {
    line_start: bool,
}

impl Default for Stamper {
    fn default() -> Self {
        Stamper { line_start: true }
    }
}

impl Stamper {
    /// `piece` with `stamp` before each line that starts in it.
    pub fn apply(&mut self, piece: &[u8], stamp: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(piece.len() + stamp.len());
        for line in piece.split_inclusive(|&b| b == b'\n') {
            if self.line_start {
                out.extend_from_slice(stamp);
            }
            out.extend_from_slice(line);
            self.line_start = line.ends_with(b"\n");
        }
        out
    }
}

/// The log file as the relay writes it: each line stamped with the time,
/// and moved to `.1` once past the limit.
pub struct Writer {
    file: std::fs::File,
    path: PathBuf,
    size: u64,
    limit: u64,
    stamper: Stamper,
}

impl Writer {
    /// Opens `path` for appending, to be moved to `path.1` once it passed
    /// `limit`.
    pub fn open(path: &Path, limit: u64) -> io::Result<Self> {
        let file = open(path)?;
        let size = file.metadata()?.len();
        Ok(Writer {
            file,
            path: path.to_path_buf(),
            size,
            limit,
            stamper: Stamper::default(),
        })
    }

    /// Appends `piece`, stamped with the time now.
    pub fn write(&mut self, piece: &[u8]) {
        let stamp = LocalTime::now().map(|t| t.stamp()).unwrap_or_default();
        self.write_stamped(piece, stamp.as_bytes());
    }

    /// The file is moved only between lines, so no line is split over
    /// the two files.
    fn write_stamped(&mut self, piece: &[u8], stamp: &[u8]) {
        if self.size > self.limit && self.stamper.line_start {
            match rotate_if_over(&self.path, self.limit) {
                Ok(Some(file)) => {
                    self.file = file;
                    self.size = 0;
                }
                Ok(None) => {}
                Err(_) => self.size = 0,
            }
        }
        let out = self.stamper.apply(piece, stamp);
        if self.file.write_all(&out).is_ok() {
            self.size += out.len() as u64;
        }
    }

    pub fn flush(&mut self) {
        let _ = self.file.flush();
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use tee::Tee;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod tee {
    use std::fs::File;
    use std::io::{self, Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread::{self, JoinHandle};

    use super::{LIMIT, Writer};

    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }

    unsafe extern "C" {
        #[cfg(target_os = "linux")]
        fn pipe2(fds: *mut i32, flags: i32) -> i32;
        #[cfg(target_os = "macos")]
        fn pipe(fds: *mut i32) -> i32;
        fn dup2(old: i32, new: i32) -> i32;
        fn fcntl(fd: i32, cmd: i32, ...) -> i32;
        #[cfg(target_os = "linux")]
        fn poll(fds: *mut PollFd, n: std::ffi::c_ulong, timeout_ms: i32) -> i32;
        #[cfg(target_os = "macos")]
        fn poll(fds: *mut PollFd, n: std::ffi::c_uint, timeout_ms: i32) -> i32;
    }

    #[cfg(target_os = "linux")]
    const O_CLOEXEC: i32 = 0o2000000;
    #[cfg(target_os = "linux")]
    const F_DUPFD_CLOEXEC: i32 = 1030;
    #[cfg(target_os = "macos")]
    const F_DUPFD_CLOEXEC: i32 = 67;
    #[cfg(target_os = "macos")]
    const F_SETFD: i32 = 2;
    #[cfg(target_os = "macos")]
    const FD_CLOEXEC: i32 = 1;
    const POLLIN: i16 = 1;

    /// A pipe whose two ends are not passed on to child processes.
    #[cfg(target_os = "linux")]
    fn cloexec_pipe(fds: &mut [i32; 2]) -> io::Result<()> {
        // SAFETY: `fds` has room for the two descriptors.
        if unsafe { pipe2(fds.as_mut_ptr(), O_CLOEXEC) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// A pipe whose two ends are not passed on to child processes. macOS
    /// has no pipe2; no child is started while the relay sets up its log.
    #[cfg(target_os = "macos")]
    fn cloexec_pipe(fds: &mut [i32; 2]) -> io::Result<()> {
        // SAFETY: `fds` has room for the two descriptors.
        if unsafe { pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        for fd in *fds {
            // SAFETY: `fd` was just made and is open.
            if unsafe { fcntl(fd, F_SETFD, FD_CLOEXEC) } != 0 {
                let e = io::Error::last_os_error();
                // SAFETY: both were made above and are owned by nobody else.
                unsafe { drop((File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1]))) };
                return Err(e);
            }
        }
        Ok(())
    }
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
        log: Writer,
    }

    impl Sink {
        fn write(&mut self, chunk: &[u8]) {
            let _ = self.before.write_all(chunk);
            self.log.write(chunk);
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
            let log = Writer::open(path, limit)?;
            // SAFETY: duplicates `target` to a new descriptor this owns.
            let before = unsafe { fcntl(target, F_DUPFD_CLOEXEC, 3) };
            if before < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `before` was just made and nothing else owns it.
            let before = unsafe { File::from_raw_fd(before) };
            let mut fds = [0i32; 2];
            cloexec_pipe(&mut fds)?;
            // SAFETY: both were just made and nothing else owns them.
            let (read, write) =
                unsafe { (File::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
            let stop = Arc::new(AtomicBool::new(false));
            let sink = Sink { before, log };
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
        sink.log.flush();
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
    use std::time::{SystemTime, UNIX_EPOCH};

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

    /// `text` with the stamp taken off every line; fails on a line
    /// without one.
    fn unstamp(text: &str) -> String {
        text.split_inclusive('\n')
            .map(|line| {
                let (stamp, rest) = line.split_at_checked(26).unwrap_or(("", line));
                let digits = stamp.bytes().filter(u8::is_ascii_digit).count();
                assert!(
                    digits == 17
                        && stamp.starts_with('[')
                        && stamp.ends_with("] ")
                        && stamp.find('T') == Some(11),
                    "no stamp: {line:?}"
                );
                rest
            })
            .collect()
    }

    #[test]
    fn the_stamp_is_the_local_time_to_the_millisecond() {
        let t = LocalTime {
            year: 2026,
            month: 1,
            day: 5,
            hour: 7,
            minute: 3,
            second: 9,
            millis: 42,
        };
        assert_eq!(t.stamp(), "[2026-01-05T07:03:09.042] ");
        assert_eq!(unstamp(&format!("{}x\n", t.stamp())), "x\n");
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn now_agrees_with_the_system_clock() {
        // Time zones are whole minutes apart from UTC (a few historical
        // ones aside), so seconds and milliseconds match it.
        for _ in 0..5 {
            let before = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
            let t = LocalTime::now().expect("local time");
            let after = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
            if before.as_secs() != after.as_secs() {
                continue;
            }
            assert_eq!(u64::from(t.second), before.as_secs() % 60);
            assert!((before.subsec_millis()..=after.subsec_millis()).contains(&t.millis));
            assert!(t.year >= 2026 && (1..=12).contains(&t.month) && (1..=31).contains(&t.day));
            assert!(t.hour < 24 && t.minute < 60);
            return;
        }
        panic!("the second turned over every time");
    }

    #[test]
    fn every_line_is_stamped_once_also_across_pieces() {
        let mut s = Stamper::default();
        assert_eq!(s.apply(b"one\ntwo", b"A "), b"A one\nA two");
        assert_eq!(s.apply(b" more\n", b"B "), b" more\n");
        assert_eq!(s.apply(b"\n\nx\n", b"C "), b"C \nC \nC x\n");
        assert_eq!(s.apply(b"", b"D "), b"");
        assert_eq!(s.apply(b"y", b"E "), b"E y");
    }

    #[test]
    fn the_writer_stamps_and_rotates() {
        let dir = temp_dir("writer");
        let path = dir.0.join("x.log");
        let mut w = Writer::open(&path, 10).unwrap();
        w.write_stamped(b"0123456789", b"[s] ");
        w.write_stamped(b"a\n", b"[t] ");
        assert_eq!(std::fs::read(&path).unwrap(), b"[s] 0123456789a\n");
        w.write_stamped(b"b\n", b"[u] ");
        assert_eq!(std::fs::read(rotated(&path)).unwrap(), b"[s] 0123456789a\n");
        assert_eq!(std::fs::read(&path).unwrap(), b"[u] b\n");
        w.write(b"c\n");
        let text = std::fs::read_to_string(&path).unwrap();
        let rest = text.strip_prefix("[u] b\n").unwrap();
        assert_eq!(unstamp(rest), "c\n");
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

    #[cfg(any(target_os = "linux", target_os = "macos"))]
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
            unstamp(&std::fs::read_to_string(rotated(&log_path)).unwrap()),
            "first line 0123456789\n"
        );
        assert_eq!(
            unstamp(&std::fs::read_to_string(&log_path).unwrap()),
            "second\n"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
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
