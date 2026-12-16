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
use std::time::{Duration, Instant};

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

/// How long the writer leaves the file alone after it could not open,
/// move or empty it, so a failure that lasts costs a call a second rather
/// than one a line.
const RETRY: Duration = Duration::from_secs(1);

/// The log file as the relay writes it: each line stamped with the time,
/// and moved to `.1` once past the limit. When it cannot be moved it is
/// emptied instead, and when it cannot be opened again after a move the
/// writer tries again later; either way a line in the file says so.
pub struct Writer {
    /// None while the file could not be opened after a move.
    file: Option<std::fs::File>,
    path: PathBuf,
    size: u64,
    limit: u64,
    stamper: Stamper,
    /// No new try to open, move or empty the file before then.
    retry_at: Option<Instant>,
    /// Why the file could not be opened, and how much was lost meanwhile.
    closed: Option<(io::Error, u64)>,
    open: fn(&Path) -> io::Result<std::fs::File>,
}

impl Writer {
    /// Opens `path` for appending, to be moved to `path.1` once it passed
    /// `limit`.
    pub fn open(path: &Path, limit: u64) -> io::Result<Self> {
        let file = open(path)?;
        let size = file.metadata()?.len();
        Ok(Writer {
            file: Some(file),
            path: path.to_path_buf(),
            size,
            limit,
            stamper: Stamper::default(),
            retry_at: None,
            closed: None,
            open,
        })
    }

    /// Appends `piece`, stamped with the time now.
    pub fn write(&mut self, piece: &[u8]) {
        let stamp = LocalTime::now().map(|t| t.stamp()).unwrap_or_default();
        self.write_stamped(piece, stamp.as_bytes(), Instant::now());
    }

    /// The file is moved, emptied or opened only between lines, so no
    /// line is split over two files.
    fn write_stamped(&mut self, piece: &[u8], stamp: &[u8], now: Instant) {
        if self.stamper.line_start && self.retry_at.is_none_or(|t| now >= t) {
            if self.file.is_none() {
                self.reopen(stamp, now);
            } else if self.size > self.limit {
                self.rotate(stamp, now);
            }
        }
        let out = self.stamper.apply(piece, stamp);
        match (&mut self.file, &mut self.closed) {
            (Some(f), _) => {
                if f.write_all(&out).is_ok() {
                    self.size += out.len() as u64;
                }
            }
            (None, Some((_, lost))) => *lost += out.len() as u64,
            (None, None) => {}
        }
    }

    /// Moves the file to `.1`, or empties it when it cannot be moved.
    fn rotate(&mut self, stamp: &[u8], now: Instant) {
        match std::fs::metadata(&self.path) {
            // Removed, replaced or cut short by someone else: what this
            // writes to is no longer the file at `path`.
            Ok(m) if m.len() <= self.limit => return self.reopen(stamp, now),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return self.reopen(stamp, now),
            Ok(_) | Err(_) => {}
        }
        let to = rotated(&self.path);
        match std::fs::rename(&self.path, &to) {
            Ok(()) => {
                self.file = None;
                self.reopen(stamp, now);
            }
            Err(e) => {
                // Windows may refuse to cut short a file opened only for
                // appending; one opened anew to be truncated is allowed to.
                let emptied = self.file.as_ref().is_some_and(|f| f.set_len(0).is_ok())
                    || std::fs::OpenOptions::new()
                        .write(true)
                        .truncate(true)
                        .open(&self.path)
                        .is_ok();
                if emptied {
                    self.size = 0;
                    self.retry_at = None;
                    let note = format!(
                        "log: cannot move this file to {}: {e}; emptied it instead\n",
                        to.display()
                    );
                    self.note(stamp, &note);
                } else {
                    self.retry_at = Some(now + RETRY);
                }
            }
        }
    }

    /// Opens the file at `path` anew, or tries again after `RETRY`.
    fn reopen(&mut self, stamp: &[u8], now: Instant) {
        match (self.open)(&self.path) {
            Ok(f) => {
                self.size = f.metadata().map_or(0, |m| m.len());
                self.file = Some(f);
                self.retry_at = None;
                if let Some((e, lost)) = self.closed.take() {
                    let note = format!(
                        "log: could not open this file for a while: {e}; {lost} bytes were not kept\n"
                    );
                    self.note(stamp, &note);
                }
            }
            Err(e) => {
                self.file = None;
                let lost = self.closed.take().map_or(0, |(_, n)| n);
                self.closed = Some((e, lost));
                self.retry_at = Some(now + RETRY);
            }
        }
    }

    /// A line of its own about the file, at the start of a line.
    fn note(&mut self, stamp: &[u8], text: &str) {
        let Some(f) = &mut self.file else { return };
        let mut line = stamp.to_vec();
        line.extend_from_slice(text.as_bytes());
        if f.write_all(&line).is_ok() {
            self.size += line.len() as u64;
        }
    }

    pub fn flush(&mut self) {
        if let Some(f) = &mut self.file {
            let _ = f.flush();
        }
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
        let now = Instant::now();
        w.write_stamped(b"0123456789", b"[s] ", now);
        w.write_stamped(b"a\n", b"[t] ", now);
        assert_eq!(std::fs::read(&path).unwrap(), b"[s] 0123456789a\n");
        w.write_stamped(b"b\n", b"[u] ", now);
        assert_eq!(std::fs::read(rotated(&path)).unwrap(), b"[s] 0123456789a\n");
        assert_eq!(std::fs::read(&path).unwrap(), b"[u] b\n");
        w.write(b"c\n");
        let text = std::fs::read_to_string(&path).unwrap();
        let rest = text.strip_prefix("[u] b\n").unwrap();
        assert_eq!(unstamp(rest), "c\n");
    }

    #[test]
    fn a_log_that_cannot_be_moved_is_started_anew() {
        let dir = temp_dir("stuck");
        let path = dir.0.join("x.log");
        std::fs::create_dir_all(rotated(&path).join("in-the-way")).unwrap();
        let mut w = Writer::open(&path, 10_000).unwrap();
        for i in 0..5_000 {
            w.write(format!("line {i}\n").as_bytes());
        }
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.len() < 12_000, "grew to {} bytes", text.len());
        let first = unstamp(text.lines().next().unwrap());
        assert!(
            first.starts_with("log: cannot move this file to ") && first.contains("x.log.1"),
            "{first}"
        );
        assert!(text.ends_with("line 4999\n"));
    }

    #[test]
    fn a_log_past_the_limit_moves_to_dot_1() {
        let dir = temp_dir("rotate");
        let path = dir.0.join("sub").join("x.log");
        let mut w = Writer::open(&path, 10).unwrap();
        std::fs::write(rotated(&path), b"older").unwrap();
        let now = Instant::now();
        w.write_stamped(b"0123456789\n", b"", now);
        w.write_stamped(b"a\n", b"", now);
        assert_eq!(std::fs::read(rotated(&path)).unwrap(), b"0123456789\n");
        assert_eq!(std::fs::read(&path).unwrap(), b"a\n");

        // Removed by someone else: the next move finds it gone and starts
        // a new file rather than writing on into the removed one.
        w.write_stamped(b"0123456789\n", b"", now);
        std::fs::remove_file(&path).unwrap();
        w.write_stamped(b"b\n", b"", now);
        assert_eq!(std::fs::read(&path).unwrap(), b"b\n");
        assert_eq!(std::fs::read(rotated(&path)).unwrap(), b"0123456789\n");
    }

    thread_local! {
        /// (calls, fail) for `open_or_fail`.
        static OPENS: std::cell::Cell<(u32, bool)> = const { std::cell::Cell::new((0, false)) };
    }

    fn open_or_fail(path: &Path) -> io::Result<std::fs::File> {
        let (calls, fail) = OPENS.get();
        OPENS.set((calls + 1, fail));
        if fail {
            Err(io::Error::other("too many open files"))
        } else {
            open(path)
        }
    }

    #[test]
    fn a_log_that_cannot_be_opened_after_a_move_is_opened_later() {
        let dir = temp_dir("reopen");
        let path = dir.0.join("x.log");
        let mut w = Writer::open(&path, 10).unwrap();
        w.open = open_or_fail;
        OPENS.set((0, true));
        let t0 = Instant::now();
        w.write_stamped(b"0123456789a\n", b"[a] ", t0);
        w.write_stamped(b"b\n", b"[b] ", t0);
        assert_eq!(std::fs::read(rotated(&path)).unwrap(), b"[a] 0123456789a\n");
        assert!(!path.exists());
        assert_eq!(OPENS.get().0, 1);

        // Not tried again on every line while it keeps failing.
        w.write_stamped(b"c\n", b"[c] ", t0 + RETRY / 2);
        assert_eq!(OPENS.get().0, 1);
        assert!(!path.exists());

        OPENS.set((1, false));
        w.write_stamped(b"d\n", b"[d] ", t0 + RETRY);
        assert_eq!(OPENS.get().0, 2);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "[d] log: could not open this file for a while: too many open files; \
             12 bytes were not kept\n[d] d\n"
        );
        assert_eq!(std::fs::read(rotated(&path)).unwrap(), b"[a] 0123456789a\n");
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
