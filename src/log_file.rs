//! The relay's log file: where it is, how it is rotated, and on Linux and
//! macOS the copy of stderr that fills it.
//!
//! The relay writes its log with `eprintln!` from many threads. On Windows
//! stderr is pointed at a pipe that a thread copies into the file and, when
//! the relay was started with a pipe as stderr, on to that pipe (see
//! `app::console`). On Linux and macOS stderr stays where it was (the
//! terminal, or the journal or nowhere when started at login) and a thread
//! copies everything written to it into the file as well.
//!
//! Where stderr went before is written from a queue (`Held`) by a thread
//! of its own, so when nothing reads it the writers of stderr go on and
//! what does not fit is left out there, but kept in the file.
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

    /// The file it writes to.
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn flush(&mut self) {
        if let Some(f) = &mut self.file {
            let _ = f.flush();
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub use held::Held;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod held {
    use std::io::Write;
    use std::sync::{Condvar, Mutex};

    /// Most output held for where stderr went before while that takes
    /// none (a terminal stopped with Ctrl-S, a pipe nobody reads). What
    /// comes on top is left out there, and counted; the log file still
    /// gets all of it.
    pub(super) const HELD_MAX: usize = 64 * 1024;

    /// Output on its way to where stderr went before.
    #[derive(Default)]
    pub struct Held {
        queue: Mutex<Queue>,
        changed: Condvar,
    }

    #[derive(Default)]
    struct Queue {
        out: Vec<u8>,
        /// Bytes left out since the last note about it.
        left_out: u64,
        /// The last byte queued did not end a line.
        mid_line: bool,
        closed: bool,
    }

    impl Queue {
        /// Says, on a line of its own, how much was left out.
        fn note(&mut self) {
            if self.mid_line {
                self.out.push(b'\n');
            }
            let note = format!(
                "log: left out {} bytes here while nothing read them; the log file has them\n",
                self.left_out
            );
            self.out.extend_from_slice(note.as_bytes());
            self.left_out = 0;
            self.mid_line = false;
        }
    }

    impl Held {
        fn lock(&self) -> std::sync::MutexGuard<'_, Queue> {
            self.queue.lock().unwrap_or_else(|e| e.into_inner())
        }

        /// Queues `chunk`, or counts it when too much is waiting already.
        pub fn push(&self, chunk: &[u8]) {
            if chunk.is_empty() {
                return;
            }
            let mut q = self.lock();
            // Once something was left out, the rest is too until the
            // writing thread took what was queued, so the gaps and the
            // notes about them stay few.
            if q.out.len() + chunk.len() > HELD_MAX || (q.left_out > 0 && !q.out.is_empty()) {
                q.left_out += chunk.len() as u64;
                return;
            }
            if q.left_out > 0 {
                q.note();
            }
            q.out.extend_from_slice(chunk);
            q.mid_line = !chunk.ends_with(b"\n");
            self.changed.notify_one();
        }

        /// Nothing more comes; what is queued is still written.
        pub fn close(&self) {
            self.lock().closed = true;
            self.changed.notify_one();
        }

        /// Writes what is queued to `before` until closed and emptied.
        pub fn pass_on(&self, mut before: impl Write) {
            loop {
                let out = {
                    let mut q = self.lock();
                    while q.out.is_empty() && !q.closed {
                        q = self.changed.wait(q).unwrap_or_else(|e| e.into_inner());
                    }
                    if q.out.is_empty() && q.left_out > 0 {
                        q.note();
                    }
                    if q.out.is_empty() {
                        return;
                    }
                    std::mem::take(&mut q.out)
                };
                let _ = before.write_all(&out);
            }
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use tee::Tee;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod tee {
    use std::fs::File;
    use std::io::{self, Read};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, mpsc};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use super::{Held, LIMIT, Writer};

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

    /// How long dropping the Tee waits for the output still on its way.
    const DRAIN_WAIT: Duration = Duration::from_secs(1);

    /// Copies what is written to one file descriptor (stderr) to where it
    /// went before and to the log file. Dropping it points the descriptor
    /// back, copies what is still on the way and closes the file.
    ///
    /// Where it went before is written by a thread of its own, so when
    /// that takes nothing, writers of stderr and the log file go on and
    /// only that thread waits.
    pub struct Tee {
        stop: Arc<AtomicBool>,
        threads: Vec<JoinHandle<()>>,
        /// One message from each thread as it ends.
        ended: mpsc::Receiver<()>,
        path: Option<PathBuf>,
    }

    /// Where the copying thread writes.
    struct Sink {
        before: Arc<File>,
        held: Arc<Held>,
        log: Option<Writer>,
    }

    impl Sink {
        fn write(&mut self, chunk: &[u8]) {
            self.held.push(chunk);
            if let Some(log) = &mut self.log {
                log.write(chunk);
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
        /// Without such a path, or when the file cannot be opened (the
        /// reason then goes to stderr), stderr still goes through the
        /// copy, so a stderr nobody reads does not hold up its writers.
        /// None, with the reason on stderr, only when the copy cannot be
        /// started; stderr is left alone then.
        pub fn stderr() -> Option<Self> {
            let (log, why) = match super::path() {
                Some(p) => match Writer::open(&p, LIMIT) {
                    Ok(w) => (Some(w), None),
                    Err(e) => (
                        None,
                        Some(format!("log: cannot write {}: {e}", p.display())),
                    ),
                },
                None => (None, None),
            };
            let tee = Self::begin(2, log);
            if let Some(why) = why {
                eprintln!("{why}");
            }
            match tee {
                Ok(t) => Some(t),
                Err(e) => {
                    eprintln!("log: cannot copy stderr: {e}");
                    None
                }
            }
        }

        /// Starts copying what is written to `target` to where `target`
        /// pointed so far and to `path`, which is moved to `path.1` once
        /// it passed `limit`.
        pub fn start(target: RawFd, path: &Path, limit: u64) -> io::Result<Self> {
            Self::begin(target, Some(Writer::open(path, limit)?))
        }

        /// Starts copying what is written to `target` to where `target`
        /// pointed so far and to `log`, if any.
        pub(super) fn begin(target: RawFd, log: Option<Writer>) -> io::Result<Self> {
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
            let before = Arc::new(before);
            let held = Arc::new(Held::default());
            let stop = Arc::new(AtomicBool::new(false));
            let (end, ended) = mpsc::channel();
            let mut tee = Tee {
                stop: Arc::clone(&stop),
                threads: Vec::new(),
                ended,
                path: log.as_ref().map(|w| w.path().to_path_buf()),
            };
            tee.threads
                .push(thread::Builder::new().name("log-out".into()).spawn({
                    let (before, held, end) = (Arc::clone(&before), Arc::clone(&held), end.clone());
                    move || {
                        held.pass_on(&*before);
                        let _ = end.send(());
                    }
                })?);
            let sink = Sink { before, held, log };
            tee.threads
                .push(thread::Builder::new().name("log".into()).spawn(move || {
                    copy(read, sink, target, &stop);
                    let _ = end.send(());
                })?);
            // SAFETY: `target` is replaced by the write end, which children
            // started from now on inherit. `write` itself is closed below;
            // `target` keeps the pipe open.
            if unsafe { dup2(write.as_raw_fd(), target) } < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(tee)
        }

        /// The log file, or None when stderr is only passed on.
        pub fn path(&self) -> Option<&Path> {
            self.path.as_deref()
        }
    }

    /// Runs until told to stop or until nothing can be read any more, then
    /// points `target` back at `sink.before` and copies what is left.
    fn copy(mut read: File, mut sink: Sink, target: RawFd, stop: &AtomicBool) {
        let mut buf = [0u8; 8192];
        let fd = read.as_raw_fd();
        while !stop.load(Ordering::Relaxed) {
            if !ready(fd, STOP_CHECK_MS) {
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
        if let Some(log) = &mut sink.log {
            log.flush();
        }
    }

    impl Drop for Sink {
        fn drop(&mut self) {
            self.held.close();
        }
    }

    impl Drop for Tee {
        /// Waits up to `DRAIN_WAIT` for the threads; one held up writing
        /// where stderr went before is left to it.
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            let deadline = Instant::now() + DRAIN_WAIT;
            for _ in 0..self.threads.len() {
                let left = deadline.saturating_duration_since(Instant::now());
                if self.ended.recv_timeout(left).is_err() {
                    return;
                }
            }
            for t in self.threads.drain(..) {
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
        assert_eq!(tee.path(), Some(log_path.as_path()));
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

    /// Writes into `w` until the pipe is full, leaving it blocking again.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn fill(w: &std::io::PipeWriter) -> usize {
        use std::io::Write;
        use std::os::fd::AsRawFd;

        unsafe extern "C" {
            fn fcntl(fd: i32, cmd: i32, ...) -> i32;
        }
        const F_GETFL: i32 = 3;
        const F_SETFL: i32 = 4;
        #[cfg(target_os = "linux")]
        const O_NONBLOCK: i32 = 0o4000;
        #[cfg(target_os = "macos")]
        const O_NONBLOCK: i32 = 4;

        let fd = w.as_raw_fd();
        // SAFETY: plain flag calls on a descriptor `w` keeps open.
        let flags = unsafe { fcntl(fd, F_GETFL) };
        assert_eq!(unsafe { fcntl(fd, F_SETFL, flags | O_NONBLOCK) }, 0);
        let mut filled = 0;
        let mut w = w;
        while let Ok(n) = w.write(&[b'x'; 4096]) {
            filled += n;
        }
        assert_eq!(unsafe { fcntl(fd, F_SETFL, flags) }, 0);
        filled
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn output_nobody_reads_holds_up_neither_writers_nor_the_end() {
        let dir = temp_dir("stuck-stderr");
        stuck_stderr(Some(&dir.0.join("x.log")));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn without_a_log_file_output_nobody_reads_holds_up_no_writer() {
        stuck_stderr(None);
    }

    /// Writes through a Tee onto a pipe nobody reads, with the log file at
    /// `log_path` or none, and checks that writers and the end go on and
    /// that what was left out is told once it is read again.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn stuck_stderr(log_path: Option<&Path>) {
        use std::io::{Read, Write};
        use std::os::fd::AsRawFd;
        use std::sync::mpsc;
        use std::time::Duration;

        let (mut r, w) = std::io::pipe().unwrap();
        let filled = fill(&w);

        let tee = match log_path {
            Some(p) => Tee::start(w.as_raw_fd(), p, LIMIT).unwrap(),
            None => Tee::begin(w.as_raw_fd(), None).unwrap(),
        };
        assert_eq!(tee.path(), log_path);
        let mut writer = w.try_clone().unwrap();
        let lines: Vec<String> = (0..20_000).map(|i| format!("line {i}\n")).collect();
        let total: usize = lines.iter().map(String::len).sum();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn({
            let lines = lines.clone();
            move || {
                for line in &lines {
                    writer.write_all(line.as_bytes()).unwrap();
                }
                tx.send(()).unwrap();
            }
        });
        assert!(
            rx.recv_timeout(Duration::from_secs(10)).is_ok(),
            "writers held up by output nobody reads"
        );
        let t = Instant::now();
        drop(tee);
        assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
        if let Some(p) = log_path {
            assert_eq!(
                unstamp(&std::fs::read_to_string(p).unwrap()),
                lines.concat()
            );
        }

        // Once read again, what was kept comes out, and a line tells how
        // much was left out.
        drop(w);
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut got = Vec::new();
            let _ = r.read_to_end(&mut got);
            let _ = tx.send(got);
        });
        let got = rx.recv_timeout(Duration::from_secs(10)).expect("read");
        assert!(got[..filled].iter().all(|&b| b == b'x'));
        let rest = String::from_utf8(got[filled..].to_vec()).unwrap();
        let (mut kept, mut left_out, mut notes) = (rest.as_str(), 0, 0);
        let mut text = String::new();
        while let Some(at) = kept.find("log: left out ") {
            let end = at + kept[at..].find('\n').unwrap() + 1;
            let n: usize = kept[at + "log: left out ".len()..]
                .split(' ')
                .next()
                .unwrap()
                .parse()
                .unwrap();
            assert!(n > 0, "{}", &kept[at..end]);
            left_out += n;
            notes += 1;
            text.push_str(&kept[..at]);
            kept = &kept[end..];
        }
        text.push_str(kept);
        assert!(notes > 0, "no note");
        // A note that came in the middle of a line starts a line of its own.
        assert!(
            (total..=total + notes).contains(&(text.len() + left_out)),
            "kept {} left out {left_out} of {total} in {notes} notes",
            text.len()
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

    /// What `Stuck` was given, and whether it takes it yet.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[derive(Default)]
    struct StuckState {
        open: bool,
        waiting: bool,
        got: Vec<u8>,
    }

    /// A writer that takes nothing until opened, as a pipe nobody reads.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[derive(Clone, Default)]
    struct Stuck(std::sync::Arc<(std::sync::Mutex<StuckState>, std::sync::Condvar)>);

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    impl Write for Stuck {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let (m, changed) = &*self.0;
            let mut s = m.lock().unwrap();
            s.waiting = true;
            changed.notify_all();
            while !s.open {
                s = changed.wait(s).unwrap();
            }
            s.waiting = false;
            s.got.extend_from_slice(buf);
            changed.notify_all();
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    impl Stuck {
        fn wait_until(&self, what: &str, done: impl Fn(&StuckState) -> bool) {
            let (m, changed) = &*self.0;
            let s = m.lock().unwrap();
            let (_s, t) = changed
                .wait_timeout_while(s, Duration::from_secs(10), |s| !done(s))
                .unwrap();
            assert!(!t.timed_out(), "{what}");
        }

        fn open(&self) {
            let (m, changed) = &*self.0;
            m.lock().unwrap().open = true;
            changed.notify_all();
        }

        fn got(&self) -> String {
            String::from_utf8(self.0.0.lock().unwrap().got.clone()).unwrap()
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn a_writer_that_takes_nothing_holds_up_no_one_who_queues() {
        use std::sync::{Arc, mpsc};

        let held = Arc::new(Held::default());
        let out = Stuck::default();
        let (end, ended) = mpsc::channel();
        std::thread::spawn({
            let (held, out) = (Arc::clone(&held), out.clone());
            move || {
                held.pass_on(out);
                let _ = end.send(());
            }
        });
        held.push(b"first\n");
        out.wait_until("first line not taken", |s| s.waiting);

        let lines: Vec<String> = (0..20_000).map(|i| format!("line {i}\n")).collect();
        let (end, queued) = mpsc::channel();
        std::thread::spawn({
            let (held, lines) = (Arc::clone(&held), lines.clone());
            move || {
                for line in &lines {
                    held.push(line.as_bytes());
                }
                let _ = end.send(());
            }
        });
        assert!(
            queued.recv_timeout(Duration::from_secs(10)).is_ok(),
            "held up by a writer that takes nothing"
        );

        let (mut fit, mut size) = (0, 0);
        while size + lines[fit].len() <= held::HELD_MAX {
            size += lines[fit].len();
            fit += 1;
        }
        let left_out: usize = lines[fit..].iter().map(String::len).sum();
        let kept = format!("first\n{}", lines[..fit].concat());

        // Taken again: what was queued comes out, and the next line after
        // a note on what was left out.
        out.open();
        out.wait_until("queue not written", |s| s.got.len() == kept.len());
        held.push(b"later\n");
        held.close();
        assert!(
            ended.recv_timeout(Duration::from_secs(10)).is_ok(),
            "did not end once closed"
        );
        assert_eq!(
            out.got(),
            format!(
                "{kept}log: left out {left_out} bytes here while nothing read them; \
                 the log file has them\nlater\n"
            )
        );
    }
}
