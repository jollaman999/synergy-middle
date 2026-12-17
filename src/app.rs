//! The running relay: listens for the local Synergy client, relays it to the
//! server, follows the config file while running, drives the tray, keeps
//! `status.json` up to date for the info window and looks for updates.
//!
//! The settings in use sit behind a mutex that is only taken to copy them or
//! to swap in new ones. The relay loop itself reads nothing but the
//! `interval_us` atomic, which the rate thread in `adapt` owns, and the
//! `smoothing` atomic, which `apply` sets.

use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use crate::adapt::{self, Controller, Rates};
use crate::clipboard::Hub;
use crate::config::{self, Mode, RawConfig, Settings};
use crate::i18n::{self, Choice, Lang};
use crate::info_ui;
use crate::instance::{self, Hold};
use crate::relay;
use crate::roundtrip::RoundTrips;
use crate::settings_ui;
use crate::setup;
use crate::setup_ui;
use crate::status_file::{self, Snapshot};
use crate::trace::{self, TRACE};
use crate::tray::{self, State, TrayAction, TrayStatus};
use crate::update::{self, Updater};

/// How often the config file is checked for changes.
pub const WATCH_EVERY: Duration = Duration::from_millis(500);

/// How often a listen address that could not be opened is tried again.
pub const LISTEN_RETRY_EVERY: Duration = Duration::from_secs(5);

/// How often a run of identical upstream failures is summed up in the log.
const FAILURE_SUMMARY_EVERY: Duration = Duration::from_secs(60);

/// Connections handled at once; more are closed as soon as they are
/// accepted. One person runs one Synergy client, and a reconnect can
/// overlap the end of the old connection, so a handful is all that is
/// ever used. Each takes two sockets and a few threads, so 16 keeps a
/// flood of stray connections far below the usual limit of 1024 open
/// files.
const MAX_CLIENTS: usize = 16;

/// How long accepting rests after it failed, e.g. with no file descriptor
/// left (EMFILE), instead of failing again at once on the same waiting
/// connection.
const ACCEPT_RETRY_AFTER: Duration = Duration::from_millis(100);

/// What `run` is started with.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Options {
    /// Values from the command line; they win over the file.
    pub cli: RawConfig,
    /// `--config`: the file must exist.
    pub config: Option<PathBuf>,
    pub tray: bool,
    /// `--trace`: record a trace to this file from the start.
    pub trace: Option<PathBuf>,
    /// Started by the relay it replaces after an update: wait for that one
    /// to let go of the lock.
    pub after_update: bool,
}

/// Keeps the log short while the upstream server cannot be reached: the
/// first failure and every change are logged, a run of the same failure is
/// summed up once a minute.
#[derive(Default)]
struct Attempts {
    failing: Option<String>,
    repeats: u64,
    since: Option<Instant>,
}

impl Attempts {
    /// Lines to log for a failed attempt by the client at `peer`.
    fn failed(&mut self, peer: &str, error: String, now: Instant) -> Vec<String> {
        if self.failing.as_ref() == Some(&error) {
            self.repeats += 1;
            let since = *self.since.get_or_insert(now);
            if now.duration_since(since) < FAILURE_SUMMARY_EVERY {
                return Vec::new();
            }
            return self.summary(now).into_iter().collect();
        }
        let mut lines: Vec<String> = self.summary(now).into_iter().collect();
        lines.push(format!(
            "client {peer} connected but the upstream server is unreachable: {error}"
        ));
        self.failing = Some(error);
        lines
    }

    /// Lines to log for a successful attempt, before the line that names
    /// the new connection.
    fn succeeded(&mut self, now: Instant) -> Vec<String> {
        let line = self.summary(now);
        self.failing = None;
        line.into_iter().collect()
    }

    fn summary(&mut self, now: Instant) -> Option<String> {
        let since = self.since.replace(now)?;
        let repeats = std::mem::take(&mut self.repeats);
        let error = self.failing.as_ref()?;
        (repeats > 0).then(|| {
            format!(
                "{repeats} connection attempts failed in the last {:.0} s: {error}",
                now.duration_since(since).as_secs_f64()
            )
        })
    }
}

/// Keeps the log of an accept loop short: the first refused connection
/// is logged, and the first accept failure and every change; a run of the
/// same failure is summed up once a minute, also across the connections
/// accepted in between.
#[derive(Default)]
struct Door {
    refused: u64,
    failing: Option<String>,
    failures: u64,
    since: Option<Instant>,
}

impl Door {
    /// A connection was accepted while `busy` were handled: whether to
    /// take it, and the lines to log.
    fn accepted(&mut self, busy: usize) -> (bool, Vec<String>) {
        if busy >= MAX_CLIENTS {
            let first = self.refused == 0;
            self.refused += 1;
            let line = format!(
                "{MAX_CLIENTS} connections are open already; closing new ones until one ends"
            );
            return (false, first.then_some(line).into_iter().collect());
        }
        let refused = std::mem::take(&mut self.refused);
        let line = format!("taking new connections again after closing {refused}");
        (true, (refused > 0).then_some(line).into_iter().collect())
    }

    /// Accepting failed with `error` at `now`: the lines to log.
    fn failed(&mut self, error: String, now: Instant) -> Vec<String> {
        if self.failing.as_ref() == Some(&error) {
            self.failures += 1;
            let since = *self.since.get_or_insert(now);
            if now.duration_since(since) < FAILURE_SUMMARY_EVERY {
                return Vec::new();
            }
            return self.summary(now).into_iter().collect();
        }
        let mut lines: Vec<String> = self.summary(now).into_iter().collect();
        lines.push(format!(
            "accept failed: {error}; trying again every {} ms",
            ACCEPT_RETRY_AFTER.as_millis()
        ));
        self.failing = Some(error);
        lines
    }

    fn summary(&mut self, now: Instant) -> Option<String> {
        let since = self.since.replace(now)?;
        let n = std::mem::take(&mut self.failures);
        let error = self.failing.as_ref()?;
        (n > 0).then(|| {
            format!(
                "accept failed {n} more times in the last {:.0} s: {error}",
                now.duration_since(since).as_secs_f64()
            )
        })
    }
}

/// Counts a connection as handled until it is dropped.
struct Handling(Arc<Shared>);

impl Handling {
    fn new(shared: &Arc<Shared>) -> Self {
        shared.handling.fetch_add(1, Ordering::Relaxed);
        Self(Arc::clone(shared))
    }
}

impl Drop for Handling {
    fn drop(&mut self) {
        self.0.handling.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Resolves and connects to the upstream server for one client.
fn open_upstream(upstream: &str, listen: SocketAddr) -> Result<(TcpStream, SocketAddr), String> {
    let addr = match upstream.to_socket_addrs().map(|mut a| a.next()) {
        Ok(Some(a)) => a,
        Ok(None) => return Err(format!("no address for {upstream}")),
        Err(e) => return Err(format!("cannot resolve {upstream}: {e}")),
    };
    if config::reaches_listen(listen, addr) {
        return Err(format!(
            "upstream resolves to our own listen address ({upstream} is {addr})"
        ));
    }
    match relay::connect(addr) {
        Ok(s) => Ok((s, addr)),
        Err(e) => Err(format!("cannot connect to {upstream} ({addr}): {e}")),
    }
}

/// Wakes the main loop.
enum Event {
    Tray(TrayAction),
    /// A connection started, ended or failed.
    Connections,
}

/// What the connection threads share with the main loop.
struct Shared {
    /// The settings in use. Taken only to copy a value or swap them.
    settings: Mutex<Settings>,
    interval_us: Arc<AtomicU64>,
    rate_hz: Arc<AtomicU32>,
    moves_in: Arc<AtomicU64>,
    smoothing: Arc<AtomicBool>,
    /// Probes timing the client in adaptive mode (see `roundtrip`).
    trips: Arc<RoundTrips>,
    /// Clients relayed to the server right now.
    sessions: AtomicUsize,
    /// Accepted connections whose thread runs, relayed or not yet.
    handling: AtomicUsize,
    /// The last attempt to reach the server failed.
    unreachable: AtomicBool,
    attempts: Mutex<Attempts>,
    events: Sender<Event>,
    /// The clipboard thread; none on Windows.
    clip: Option<Hub>,
    /// The clients relayed right now, by the number of their connection.
    clients: Mutex<Vec<(u64, status_file::Client)>>,
    next_client: AtomicU64,
}

impl Shared {
    fn upstream(&self) -> String {
        self.settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .upstream
            .clone()
    }

    fn changed(&self) {
        let _ = self.events.send(Event::Connections);
    }

    fn clients(&self) -> std::sync::MutexGuard<'_, Vec<(u64, status_file::Client)>> {
        self.clients.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Adds a client at `address`; returns its number.
    fn add_client(&self, address: String) -> u64 {
        let id = self.next_client.fetch_add(1, Ordering::Relaxed);
        self.clients().push((
            id,
            status_file::Client {
                address,
                process: None,
            },
        ));
        id
    }

    fn remove_client(&self, id: u64) {
        self.clients().retain(|(n, _)| *n != id);
    }
}

fn serve_client(shared: &Arc<Shared>, client: TcpStream, listen: SocketAddr) {
    let peer = client
        .peer_addr()
        .map(|a| a.to_string())
        .unwrap_or_default();
    let upstream = shared.upstream();
    let opened = open_upstream(&upstream, listen);
    let lines = {
        let mut a = shared.attempts.lock().unwrap_or_else(|e| e.into_inner());
        match &opened {
            Ok(_) => a.succeeded(Instant::now()),
            Err(e) => a.failed(&peer, e.clone(), Instant::now()),
        }
    };
    for line in lines {
        eprintln!("{line}");
    }
    let Ok((server, addr)) = opened else {
        shared.unreachable.store(true, Ordering::Relaxed);
        shared.changed();
        return;
    };
    shared.unreachable.store(false, Ordering::Relaxed);
    shared.sessions.fetch_add(1, Ordering::Relaxed);
    let id = shared.add_client(peer.clone());
    shared.changed();
    eprintln!("client {peer} connected to upstream {upstream} ({addr})");
    let named = Arc::clone(shared);
    let _priority = crate::client_priority::watch(
        &client,
        Box::new(move |p| {
            if let Some((_, c)) = named.clients().iter_mut().find(|(n, _)| *n == id) {
                c.process = Some(p.to_string());
            }
            named.changed();
        }),
    );
    match relay::serve_with(
        client,
        server,
        Arc::clone(&shared.interval_us),
        Arc::clone(&shared.rate_hz),
        Arc::clone(&shared.moves_in),
        Arc::clone(&shared.smoothing),
        shared.clip.as_ref(),
        Some(&shared.trips),
    ) {
        Ok(s) => eprintln!(
            "client {peer} closed: moves received {} sent {}",
            s.received, s.sent
        ),
        Err(e) => eprintln!("client {peer} ended: {e}"),
    }
    shared.remove_client(id);
    shared.sessions.fetch_sub(1, Ordering::Relaxed);
    shared.changed();
}

/// How long stopping a listening socket waits for its accept thread to
/// end before leaving it behind.
const ACCEPT_STOP_WAIT: Duration = Duration::from_secs(1);

/// A listening socket and the thread accepting on it.
struct Listening {
    addr: SocketAddr,
    socket: TcpListener,
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
    /// Disconnected once the thread has ended.
    ended: mpsc::Receiver<()>,
}

impl Listening {
    fn start(socket: TcpListener, shared: &Arc<Shared>) -> io::Result<Self> {
        let addr = socket.local_addr()?;
        let accepting = socket.try_clone()?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let shared = Arc::clone(shared);
        let (ending, ended) = mpsc::channel::<()>();
        let thread = thread::spawn(move || {
            let _ending = ending;
            let mut door = Door::default();
            for conn in accepting.incoming() {
                if stopped.load(Ordering::Relaxed) {
                    break;
                }
                let client = match conn {
                    Ok(c) => c,
                    Err(e) => {
                        for line in door.failed(e.to_string(), Instant::now()) {
                            eprintln!("{line}");
                        }
                        thread::sleep(ACCEPT_RETRY_AFTER);
                        continue;
                    }
                };
                let (take, lines) = door.accepted(shared.handling.load(Ordering::Relaxed));
                for line in lines {
                    eprintln!("{line}");
                }
                if !take {
                    continue;
                }
                let handling = Handling::new(&shared);
                let started = thread::Builder::new().spawn(move || {
                    serve_client(&handling.0, client, addr);
                    drop(handling);
                });
                if let Err(e) = started {
                    eprintln!("cannot start a thread for a new connection: {e}");
                }
            }
        });
        Ok(Self {
            addr,
            socket,
            stop,
            thread,
            ended,
        })
    }

    /// Stops accepting and closes the socket. Connections already accepted
    /// keep running. An accept thread that could not be woken, e.g. when
    /// the interface of the address went away, is left behind rather than
    /// waited for: it ends at the next connection it accepts.
    fn stop(self) {
        self.stop.store(true, Ordering::Relaxed);
        wake_accept(&self.socket, self.addr);
        if !join_within(self.thread, &self.ended, ACCEPT_STOP_WAIT) {
            eprintln!(
                "stopped listening on {}, but its thread did not wake up; left behind",
                self.addr
            );
        }
    }
}

/// Joins `thread` if `ended` disconnects within `wait`, as it does when
/// the thread ends; otherwise lets the thread run on. Returns whether it
/// was joined.
fn join_within(thread: JoinHandle<()>, ended: &mpsc::Receiver<()>, wait: Duration) -> bool {
    match ended.recv_timeout(wait) {
        Err(RecvTimeoutError::Timeout) => false,
        Ok(()) | Err(RecvTimeoutError::Disconnected) => {
            let _ = thread.join();
            true
        }
    }
}

/// Makes a blocked `accept` on `socket` return. On Linux `shutdown(SHUT_RD)`
/// on a listening socket fails the waiting accept with EINVAL and refuses
/// new connections at once (measured: woken in about 20 us). Elsewhere a
/// connection to the socket itself does it.
#[cfg(target_os = "linux")]
fn wake_accept(socket: &TcpListener, _addr: SocketAddr) {
    use std::os::fd::AsRawFd;
    unsafe extern "C" {
        fn shutdown(fd: i32, how: i32) -> i32;
    }
    const SHUT_RD: i32 = 0;
    unsafe { shutdown(socket.as_raw_fd(), SHUT_RD) };
}

#[cfg(not(target_os = "linux"))]
fn wake_accept(_socket: &TcpListener, addr: SocketAddr) {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    let mut to = addr;
    if to.ip().is_unspecified() {
        to.set_ip(match to.ip() {
            IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        });
    }
    let _ = TcpStream::connect_timeout(&to, Duration::from_secs(1));
}

/// What the relay on Windows does with the stderr it was started with,
/// before it listens.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, PartialEq)]
enum EarlyLog {
    /// None (started from Explorer or at login): the log file only, from
    /// the start, errors in the settings included.
    File,
    /// A pipe of the parent, which may never be read: passed on there from
    /// a queue that leaves out what does not fit, and kept in the log file.
    PassOn,
    /// A console, a file or a device: left as it is for now.
    Leave,
}

/// `EarlyLog` for a stderr that is `missing`, a `terminal` or a `pipe`. A
/// terminal that is a pipe (MSYS or Cygwin) is left as a console is.
#[cfg_attr(not(windows), allow(dead_code))]
fn early_log(missing: bool, terminal: bool, pipe: bool) -> EarlyLog {
    if missing {
        EarlyLog::File
    } else if pipe && !terminal {
        EarlyLog::PassOn
    } else {
        EarlyLog::Leave
    }
}

/// The console and the log file on Windows, where the program is built for
/// the windows subsystem and starts without a console.
#[cfg(windows)]
pub mod console {
    use std::fs::{File, OpenOptions};
    use std::io::{IsTerminal, PipeReader, PipeWriter, Read};
    use std::mem::ManuallyDrop;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, IntoRawHandle};
    use std::path::PathBuf;
    use std::sync::{Arc, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType};
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, FreeConsole, GetStdHandle, STD_ERROR_HANDLE,
        STD_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
    };

    use super::EarlyLog;
    use crate::log_file::{self, Held, LIMIT};

    fn missing(which: STD_HANDLE) -> bool {
        // SAFETY: reads the process's standard handle.
        let h = unsafe { GetStdHandle(which) };
        h.is_null() || h == INVALID_HANDLE_VALUE
    }

    /// Writes to the console of the program that started this one, if any,
    /// so `--help`, `--version` and errors show up there. Output the parent
    /// redirected stays redirected.
    pub fn attach() {
        if !missing(STD_OUTPUT_HANDLE) && !missing(STD_ERROR_HANDLE) {
            return;
        }
        // SAFETY: plain call; fails when there is no parent console.
        if unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } == 0 {
            return;
        }
        for which in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            if missing(which)
                && let Ok(f) = OpenOptions::new().write(true).open("CONOUT$")
            {
                // SAFETY: the handle is open and stays open for the process.
                unsafe { SetStdHandle(which, f.into_raw_handle()) };
            }
        }
    }

    /// How long the end of the run waits for the last lines to reach the
    /// file. A settings window started by the relay holds a copy of the
    /// pipe while it is open, so the copying thread may not see its end.
    const DRAIN_WAIT: Duration = Duration::from_secs(1);

    /// stderr pointed at a pipe whose lines a thread writes to the log
    /// file with the time in front. Rust looks the handle up on every
    /// write, so threads already running follow it too.
    ///
    /// When stderr was a pipe, the lines also go on there, written by a
    /// thread of its own from a queue: when nothing reads that pipe, the
    /// writers of stderr go on and only that thread waits.
    pub struct Log {
        /// The log file, or None when stderr is only passed on.
        pub(super) path: Option<PathBuf>,
        pipe: Option<PipeWriter>,
        /// The pipe stderr was, while the lines are passed on there. It
        /// stays the process's own and is never closed here.
        before: Option<Arc<ManuallyDrop<File>>>,
        /// One message from each thread as it ends.
        ended: mpsc::Receiver<()>,
        threads: usize,
    }

    impl Log {
        /// Points stderr at a new pipe whose lines go to `log`, if any,
        /// and on to `before`, if any.
        fn start(
            log: Option<log_file::Writer>,
            before: Option<ManuallyDrop<File>>,
        ) -> std::io::Result<Self> {
            let path = log.as_ref().map(|w| w.path().to_path_buf());
            let (read, pipe) = std::io::pipe()?;
            let before = before.map(Arc::new);
            let held = before.as_ref().map(|_| Arc::new(Held::default()));
            let (end, ended) = mpsc::channel();
            thread::Builder::new().name("log".into()).spawn({
                let (held, end) = (held.clone(), end.clone());
                move || {
                    copy(read, log, held.as_deref());
                    let _ = end.send(());
                }
            })?;
            let mut threads = 1;
            if let (Some(before), Some(held)) = (&before, held) {
                let before = Arc::clone(before);
                thread::Builder::new()
                    .name("log-out".into())
                    .spawn(move || {
                        held.pass_on(&**before);
                        let _ = end.send(());
                    })?;
                threads += 1;
            }
            // SAFETY: `pipe` stays open while it is the standard handle.
            unsafe { SetStdHandle(STD_ERROR_HANDLE, pipe.as_raw_handle()) };
            Ok(Self {
                path,
                pipe: Some(pipe),
                before,
                ended,
                threads,
            })
        }

        /// The log file alone.
        fn file_only() -> Option<Self> {
            let path = log_file::path()?;
            let log = log_file::Writer::open(&path, LIMIT).ok()?;
            Self::start(Some(log), None).ok()
        }

        /// The pipe stderr is now, passed on, and the log file. Without the
        /// log file (the reason then goes to stderr) the pipe is still
        /// passed on. None, with the reason on stderr, only when the copy
        /// cannot be started; stderr is left alone then.
        fn pass_on() -> Option<Self> {
            // SAFETY: stderr is a pipe, so the handle is open; wrapped so
            // that it is never closed.
            let before =
                ManuallyDrop::new(unsafe { File::from_raw_handle(GetStdHandle(STD_ERROR_HANDLE)) });
            let (log, why) = match log_file::path() {
                Some(p) => match log_file::Writer::open(&p, LIMIT) {
                    Ok(w) => (Some(w), None),
                    Err(e) => (
                        None,
                        Some(format!("log: cannot write {}: {e}", p.display())),
                    ),
                },
                None => (None, None),
            };
            let log = Self::start(log, Some(before));
            if let Some(why) = why {
                eprintln!("{why}");
            }
            match log {
                Ok(l) => Some(l),
                Err(e) => {
                    eprintln!("log: cannot copy stderr: {e}");
                    None
                }
            }
        }

        /// Without stderr (started from Explorer or at login) the log goes
        /// to the file from the start, errors in the settings included. A
        /// pipe as stderr is passed on from the start as well.
        pub fn early() -> Option<Self> {
            let missing = missing(STD_ERROR_HANDLE);
            // SAFETY: asks the type of the process's standard handle.
            let pipe = !missing
                && unsafe { GetFileType(GetStdHandle(STD_ERROR_HANDLE)) } == FILE_TYPE_PIPE;
            match super::early_log(missing, std::io::stderr().is_terminal(), pipe) {
                EarlyLog::File => Self::file_only(),
                EarlyLog::PassOn => Self::pass_on(),
                EarlyLog::Leave => None,
            }
        }

        /// Once the relay runs, stderr on a console moves to the file and
        /// the console is let go, so closing it does not end the relay. A
        /// file or device the parent handed over stays.
        pub fn started(log: Option<Self>) -> Option<Self> {
            if log.is_some() || !std::io::stderr().is_terminal() {
                return log;
            }
            let log = Self::file_only()?;
            // SAFETY: a null stdout makes child processes start without
            // one instead of failing on a handle of the console let go.
            unsafe {
                SetStdHandle(STD_OUTPUT_HANDLE, std::ptr::null_mut());
                FreeConsole();
            }
            Some(log)
        }
    }

    /// Copies what comes through the pipe to the log file and to `held`
    /// until every write end is closed.
    fn copy(mut read: PipeReader, mut log: Option<log_file::Writer>, held: Option<&Held>) {
        let mut buf = [0u8; 8192];
        loop {
            match read.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if let Some(held) = held {
                        held.push(&buf[..n]);
                    }
                    if let Some(log) = &mut log {
                        log.write(&buf[..n]);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        if let Some(held) = held {
            held.close();
        }
        if let Some(log) = &mut log {
            log.flush();
        }
    }

    impl Drop for Log {
        /// Points stderr back at the pipe it was or, without one, at the
        /// file itself, so what is written from here on is kept (without
        /// the time). Then closes the pipe and waits up to `DRAIN_WAIT`
        /// for the lines still in it; a thread held up writing to a pipe
        /// nobody reads is left to it.
        fn drop(&mut self) {
            let handle = match (&self.before, &self.path) {
                (Some(before), _) => before.as_raw_handle(),
                (None, Some(path)) => match log_file::open(path) {
                    Ok(f) => f.into_raw_handle(),
                    Err(_) => std::ptr::null_mut(),
                },
                (None, None) => std::ptr::null_mut(),
            };
            // SAFETY: the pipe stderr was stays open for the process, and
            // the file is left open for the rest of it.
            unsafe { SetStdHandle(STD_ERROR_HANDLE, handle) };
            drop(self.pipe.take());
            let deadline = Instant::now() + DRAIN_WAIT;
            for _ in 0..self.threads {
                let left = deadline.saturating_duration_since(Instant::now());
                if self.ended.recv_timeout(left).is_err() {
                    return;
                }
            }
        }
    }
}

/// The rate thread's orders for `s`. In adaptive mode the rate starts at
/// `start`, which `Controller::new` brings into the range.
fn rate_command(s: &Settings, start: u32) -> adapt::Command {
    match s.mode {
        Mode::Adaptive => adapt::Command::Adaptive(Controller::new(
            s.min_polling_rate,
            s.max_polling_rate,
            start,
        )),
        Mode::Fixed => adapt::Command::Fixed(s.polling_rate),
    }
}

/// Where adaptive mode starts after going from `old` to `new` while the
/// rate is `running`: a new range alone goes on from the running rate, so
/// that raising the highest rate does not drop it to the starting one.
/// Coming from fixed mode, or with a new `polling_rate`, it starts at
/// `polling_rate`.
fn adaptive_start(old: &Settings, new: &Settings, running: u32) -> u32 {
    if old.mode == Mode::Adaptive
        && new.mode == Mode::Adaptive
        && old.polling_rate == new.polling_rate
    {
        running
    } else {
        new.polling_rate
    }
}

/// True when going from `old` to `new` changes how the rate is chosen.
fn rate_changed(old: &Settings, new: &Settings) -> bool {
    old.mode != new.mode
        || old.polling_rate != new.polling_rate
        || (new.mode == Mode::Adaptive
            && (old.min_polling_rate, old.max_polling_rate)
                != (new.min_polling_rate, new.max_polling_rate))
}

/// "polling_rate 1000 -> 500" for every setting that differs. The range is
/// left out when the new mode is fixed, where it is not used.
fn differences(old: &Settings, new: &Settings) -> Vec<String> {
    let mut out = Vec::new();
    let mut add = |key: &str, a: String, b: String| {
        if a != b {
            out.push(format!("{key} {a} -> {b}"));
        }
    };
    add("listen", old.listen.to_string(), new.listen.to_string());
    add("upstream", old.upstream.clone(), new.upstream.clone());
    add("mode", old.mode.as_str().into(), new.mode.as_str().into());
    add(
        "polling_rate",
        old.polling_rate.to_string(),
        new.polling_rate.to_string(),
    );
    if new.mode == Mode::Adaptive {
        add(
            "min_polling_rate",
            old.min_polling_rate.to_string(),
            new.min_polling_rate.to_string(),
        );
        add(
            "max_polling_rate",
            old.max_polling_rate.to_string(),
            new.max_polling_rate.to_string(),
        );
    }
    add(
        "smoothing",
        old.smoothing.to_string(),
        new.smoothing.to_string(),
    );
    add(
        "clipboard",
        old.clipboard.to_string(),
        new.clipboard.to_string(),
    );
    add(
        "language",
        old.language.as_str().into(),
        new.language.as_str().into(),
    );
    add(
        "update",
        old.update.as_str().into(),
        new.update.as_str().into(),
    );
    out
}

/// The language the tray shows for `choice`, and where it came from.
fn shown_language(choice: Choice) -> (Lang, &'static str) {
    match choice {
        Choice::Auto => (choice.resolve(), "the system language"),
        Choice::Lang(l) => (l, "set"),
    }
}

/// Keys the command line sets whose value in the file changed.
fn ignored_keys(cli: &RawConfig, old: &RawConfig, new: &RawConfig) -> Vec<&'static str> {
    let rate = |v: Option<u32>| v.map(|r| r.to_string());
    [
        ("listen", cli.listen.is_some(), &old.listen, &new.listen),
        (
            "upstream",
            cli.upstream.is_some(),
            &old.upstream,
            &new.upstream,
        ),
        ("mode", cli.mode.is_some(), &old.mode, &new.mode),
    ]
    .into_iter()
    .filter(|(_, pinned, a, b)| *pinned && a != b)
    .map(|(key, ..)| key)
    .chain(
        [
            (
                "polling_rate",
                cli.polling_rate,
                old.polling_rate,
                new.polling_rate,
            ),
            (
                "min_polling_rate",
                cli.min_polling_rate,
                old.min_polling_rate,
                new.min_polling_rate,
            ),
            (
                "max_polling_rate",
                cli.max_polling_rate,
                old.max_polling_rate,
                new.max_polling_rate,
            ),
        ]
        .into_iter()
        .filter(|(_, pinned, a, b)| pinned.is_some() && rate(*a) != rate(*b))
        .map(|(key, ..)| key),
    )
    .chain((cli.smoothing.is_some() && old.smoothing != new.smoothing).then_some("smoothing"))
    .chain((cli.clipboard.is_some() && old.clipboard != new.clipboard).then_some("clipboard"))
    .chain((cli.language.is_some() && old.language != new.language).then_some("language"))
    .chain((cli.update.is_some() && old.update != new.update).then_some("update"))
    .collect()
}

/// What the tray shows for these facts.
fn state_of(config_error: bool, sessions: usize, unreachable: bool) -> State {
    if config_error {
        State::ConfigError
    } else if sessions > 0 {
        State::Connected
    } else if unreachable {
        State::UpstreamUnreachable
    } else {
        State::WaitingForClient
    }
}

/// The parts of the file's metadata that change when it is written.
type Stamp = Option<(Option<SystemTime>, u64)>;

/// File times may only move once per timer tick, so a file written within
/// this long is compared by its text even when its metadata looks the same.
const RECENT: Duration = Duration::from_secs(2);

fn stamp(path: &Path) -> Stamp {
    std::fs::metadata(path)
        .ok()
        .map(|m| (m.modified().ok(), m.len()))
}

fn recent(stamp: &Stamp) -> bool {
    match stamp {
        Some((Some(t), _)) => SystemTime::now()
            .duration_since(*t)
            .map_or(true, |age| age < RECENT),
        _ => false,
    }
}

/// Notices changes to the config file by its metadata, then by its text.
struct Watch {
    path: PathBuf,
    /// Given with `--config`: a missing file is an error. The default file
    /// may be missing, which reads as an empty file.
    explicit: bool,
    stamp: Stamp,
    /// The last read: the text, `None` for a missing default file.
    last: Result<Option<String>, String>,
    /// The values last read without error.
    file: RawConfig,
}

impl Watch {
    /// Call before the file is first loaded, so no write after that load
    /// goes unnoticed.
    fn new(path: PathBuf, explicit: bool) -> Self {
        let stamp = stamp(&path);
        let mut w = Self {
            path,
            explicit,
            stamp,
            last: Ok(None),
            file: RawConfig::default(),
        };
        w.last = w.read();
        w
    }

    fn read(&self) -> Result<Option<String>, String> {
        match std::fs::read_to_string(&self.path) {
            Ok(t) => Ok(Some(t)),
            Err(e) if e.kind() == io::ErrorKind::NotFound && !self.explicit => Ok(None),
            Err(e) => Err(format!("cannot read {}: {e}", self.path.display())),
        }
    }

    /// Returns the file's values when it changed since the last call.
    fn poll(&mut self) -> Option<Result<RawConfig, String>> {
        let now = stamp(&self.path);
        if now == self.stamp && !recent(&now) {
            return None;
        }
        self.stamp = now;
        let read = self.read();
        if read == self.last {
            return None;
        }
        self.last = read.clone();
        Some(match read {
            Err(e) => Err(e),
            Ok(None) => Ok(RawConfig::default()),
            Ok(Some(t)) => config::parse(&t).map_err(|e| format!("{}: {e}", self.path.display())),
        })
    }
}

/// The running relay apart from its threads.
struct Relay {
    cli: RawConfig,
    /// The language the tray shows.
    lang: Lang,
    shared: Arc<Shared>,
    rates: Rates,
    listening: Option<Listening>,
    watch: Option<Watch>,
    /// Why the file's settings are not (all) in use.
    error: Option<String>,
    /// The file's listen address that could not be opened, and when to try
    /// it again. While set, `error` says why.
    retry_listen: Option<(SocketAddr, Instant)>,
    updater: Updater,
    /// The program is installed for this user, as last looked.
    installed: bool,
}

impl Relay {
    fn settings(&self) -> Settings {
        self.shared
            .settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn set_error(&mut self, error: String) {
        eprintln!("config error, keeping the previous settings: {error}");
        self.error = Some(error);
        self.retry_listen = None;
    }

    /// Tries again to open the listen address from the file that could not
    /// be opened before. Failures stay quiet: the error is already shown.
    fn retry_listen(&mut self, now: Instant) {
        let Some((addr, at)) = self.retry_listen else {
            return;
        };
        if now < at {
            return;
        }
        if self.relisten(addr).is_err() {
            self.retry_listen = Some((addr, now + LISTEN_RETRY_EVERY));
            return;
        }
        self.retry_listen = None;
        self.error = None;
        self.rates.send(adapt::Command::Listen(addr));
        let old = {
            let mut s = self
                .shared
                .settings
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            std::mem::replace(&mut s.listen, addr)
        };
        eprintln!("settings applied: listen {old} -> {addr}");
    }

    /// Checks the config file and applies what changed in it.
    fn poll_config(&mut self) {
        let Some(watch) = self.watch.as_mut() else {
            return;
        };
        let Some(read) = watch.poll() else {
            return;
        };
        let file = match read {
            Ok(f) => f,
            Err(e) => return self.set_error(e),
        };
        let ignored = ignored_keys(&self.cli, &watch.file, &file);
        watch.file = file.clone();
        for key in ignored {
            eprintln!("config: {key} changed in the file but is ignored: set on the command line");
        }
        match config::resolve(self.cli.clone(), file) {
            Ok(s) => self.apply(s),
            Err(e) => {
                let source = watch.path.display().to_string();
                self.set_error(format!("{source}: {e}"));
            }
        }
    }

    /// Switches to `new`, keeping the old listen address if the new one
    /// cannot be opened.
    fn apply(&mut self, mut new: Settings) {
        let old = self.settings();
        let was_error = self.error.take();
        self.retry_listen = None;
        if new.listen != old.listen {
            match self.relisten(new.listen) {
                Ok(()) => self.rates.send(adapt::Command::Listen(new.listen)),
                Err(e) => {
                    self.retry_listen = Some((new.listen, Instant::now() + LISTEN_RETRY_EVERY));
                    new.listen = old.listen;
                    self.error = Some(e);
                }
            }
        }
        if rate_changed(&old, &new) {
            let start = adaptive_start(&old, &new, self.rates.hz());
            if new.mode == Mode::Adaptive && start != new.polling_rate {
                let lo = new.min_polling_rate.min(new.max_polling_rate);
                let hi = new.max_polling_rate.max(new.min_polling_rate);
                eprintln!(
                    "polling rate goes on from {}Hz in {lo}..{hi}Hz",
                    start.clamp(lo, hi)
                );
            }
            self.rates.send(rate_command(&new, start));
        }
        if new.upstream != old.upstream {
            self.shared.unreachable.store(false, Ordering::Relaxed);
        }
        self.shared
            .smoothing
            .store(new.smoothing, Ordering::Relaxed);
        if new.clipboard != old.clipboard
            && let Some(h) = &self.shared.clip
        {
            h.set_enabled(new.clipboard);
        }
        let language = (new.language != old.language).then_some(new.language);
        self.updater.set_policy(new.update);
        let diff = differences(&old, &new);
        *self
            .shared
            .settings
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = new;
        if !diff.is_empty() {
            eprintln!("settings applied: {}", diff.join(", "));
        } else if was_error.is_some() && self.error.is_none() {
            eprintln!("config error fixed, nothing else changed");
        }
        if let Some(choice) = language {
            self.set_language(choice);
        }
        if let Some(e) = &self.error {
            eprintln!("config error, keeping the previous settings: {e}");
        }
    }

    /// Opens `addr` and then closes the old socket. When the new address
    /// takes the same port and the old socket is in the way, the old one is
    /// closed first and opened again if the new one still fails.
    fn relisten(&mut self, addr: SocketAddr) -> Result<(), String> {
        let socket = match TcpListener::bind(addr) {
            Ok(s) => s,
            Err(e) => {
                let old = self.listening.as_ref().map(|l| l.addr);
                let same_port = old.is_some_and(|o| o.port() == addr.port());
                if e.kind() != io::ErrorKind::AddrInUse || !same_port {
                    return Err(format!("cannot listen on {addr}: {e}"));
                }
                if let Some(l) = self.listening.take() {
                    l.stop();
                }
                match TcpListener::bind(addr) {
                    Ok(s) => s,
                    Err(e) => {
                        let error = format!("cannot listen on {addr}: {e}");
                        let back = old.expect("checked above");
                        match TcpListener::bind(back)
                            .and_then(|s| Listening::start(s, &self.shared))
                        {
                            Ok(l) => self.listening = Some(l),
                            Err(e2) => {
                                return Err(format!(
                                    "{error}; listening on {back} again failed too: {e2}"
                                ));
                            }
                        }
                        return Err(error);
                    }
                }
            }
        };
        let started = Listening::start(socket, &self.shared)
            .map_err(|e| format!("cannot listen on {addr}: {e}"))?;
        if let Some(l) = self.listening.replace(started) {
            l.stop();
        }
        Ok(())
    }

    fn status(&self) -> TrayStatus {
        let s = self.settings();
        TrayStatus {
            state: state_of(
                self.error.is_some(),
                self.shared.sessions.load(Ordering::Relaxed),
                self.shared.unreachable.load(Ordering::Relaxed),
            ),
            polling_rate_hz: self.rates.hz(),
            mode: s.mode,
            adaptive_signal: match s.mode {
                Mode::Adaptive => self.rates.signal(),
                Mode::Fixed => None,
            },
            last_error: self.error.clone(),
            trace: TRACE.path().map(|p| p.display().to_string()),
            clipboard: self.shared.clip.as_ref().map(Hub::state),
            lang: self.lang,
            update: self.updater.status(),
            installed: self.installed,
        }
    }

    /// What the info window shows, from the tray's `status`.
    fn snapshot(&self, status: &TrayStatus, started: &Started) -> Snapshot {
        let s = self.settings();
        let config = self.watch.as_ref().map(|w| w.path.as_path());
        Snapshot {
            pid: std::process::id(),
            version: env!("CARGO_PKG_VERSION").into(),
            commit: Some(crate::info_ui::COMMIT.into()),
            lang: status.lang,
            started: started.local.clone(),
            started_unix: started.unix,
            state: status.state,
            error: status
                .last_error
                .as_deref()
                .map(|e| without_path(e, config)),
            polling_rate_hz: status.polling_rate_hz,
            mode: s.mode,
            min_polling_rate: s.min_polling_rate,
            max_polling_rate: s.max_polling_rate,
            listen: s.listen.to_string(),
            upstream: s.upstream,
            signal: status.adaptive_signal.clone(),
            clipboard: status.clipboard.clone(),
            thread_priority: crate::rt::last_outcome().map(|o| o.to_string()),
            client_priority: crate::client_priority::last_line(),
            clients: self
                .shared
                .clients()
                .iter()
                .map(|(_, c)| c.clone())
                .collect(),
            update: status.update.available.clone(),
            update_state: status.update.phase.clone(),
        }
    }

    /// Shows the tray in the language `choice` stands for from now on.
    fn set_language(&mut self, choice: Choice) {
        let (lang, from) = shown_language(choice);
        if lang != self.lang {
            eprintln!("tray language: {} ({from})", lang.code());
        }
        self.lang = lang;
        i18n::set(lang);
    }
}

/// `error` with the config file's path cut down to its name: the info
/// window shows no paths, the log has them.
fn without_path(error: &str, config: Option<&Path>) -> String {
    let Some(path) = config else {
        return error.to_string();
    };
    let name = path
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    error.replace(&path.display().to_string(), &name)
}

/// When the relay started, for the info window.
struct Started {
    /// "2026-12-16 09:30:05" in local time; empty when it cannot be had.
    local: String,
    unix: u64,
}

impl Started {
    fn now() -> Self {
        let local = crate::log_file::LocalTime::now().map_or_else(String::new, |t| {
            format!(
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
                t.year, t.month, t.day, t.hour, t.minute, t.second
            )
        });
        let unix = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        Started { local, unix }
    }
}

/// Starts a trace in a new file under `trace::default_dir`, or stops the
/// one being recorded.
fn toggle_trace() {
    if let Some(ended) = TRACE.stop() {
        eprintln!("{ended}");
        return;
    }
    let Some(path) = trace::default_file() else {
        eprintln!("trace: no directory for it (HOME is not set)");
        return;
    };
    start_trace(&path);
}

fn start_trace(path: &Path) -> bool {
    match TRACE.start(path) {
        Ok(()) => {
            let shown = TRACE.path().unwrap_or_else(|| path.to_path_buf());
            eprintln!("trace: recording to {}", shown.display());
            true
        }
        Err(e) => {
            eprintln!("trace: {e}");
            false
        }
    }
}

/// Starts the clipboard thread, which opens the portal session right away
/// when `on`. Its state changes wake the main loop for the tray.
#[cfg(target_os = "linux")]
fn start_clipboard(on: bool, events: &Sender<Event>) -> Option<Hub> {
    let events = events.clone();
    let opener = crate::clipboard::portal::opener(crate::portal_clip::default_token_file());
    let notify = Box::new(move || {
        let _ = events.send(Event::Connections);
    });
    match Hub::start(opener, on, notify) {
        Ok(h) => Some(h),
        Err(e) => {
            eprintln!("clipboard: cannot start its thread: {e}");
            None
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn start_clipboard(_on: bool, _events: &Sender<Event>) -> Option<Hub> {
    None
}

/// Shows the tray and passes what is chosen in it to the main loop.
fn start_tray(status: &TrayStatus, events: Sender<Event>) -> tray::Tray {
    let (actions, chosen) = mpsc::channel();
    thread::spawn(move || {
        for a in chosen {
            if events.send(Event::Tray(a)).is_err() {
                break;
            }
        }
    });
    tray::Tray::start(status, actions)
}

/// The settings window started from the tray.
struct SettingsWindow {
    path: Option<PathBuf>,
    child: Option<Child>,
}

impl SettingsWindow {
    fn open(&mut self) {
        if let Some(c) = self.child.as_mut()
            && matches!(c.try_wait(), Ok(None))
        {
            instance::request_raise(instance::SETTINGS);
            return;
        }
        let Some(path) = &self.path else {
            eprintln!("settings: no config file path (HOME is not set)");
            return;
        };
        let exe = match std::env::current_exe() {
            Ok(e) => e,
            Err(e) => {
                eprintln!("settings: cannot find this program: {e}");
                return;
            }
        };
        match Command::new(exe)
            .arg("--settings")
            .arg("--config")
            .arg(path)
            .env(settings_ui::FROM_RELAY_ENV, "1")
            .spawn()
        {
            Ok(c) => self.child = Some(c),
            Err(e) => eprintln!("settings: cannot open the window: {e}"),
        }
    }

    /// True when the window closed asking the relay to stop.
    fn quit_requested(&mut self) -> bool {
        let Some(c) = self.child.as_mut() else {
            return false;
        };
        match c.try_wait() {
            Ok(Some(status)) => {
                self.child = None;
                status.code() == Some(i32::from(settings_ui::QUIT_RELAY_EXIT))
            }
            _ => false,
        }
    }
}

/// The window goes with the relay; unsaved edits in it are dropped.
impl Drop for SettingsWindow {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            if matches!(c.try_wait(), Ok(None)) {
                eprintln!("closing the settings window");
                let _ = c.kill();
            }
            let _ = c.wait();
        }
    }
}

/// The info window started from the tray.
struct InfoWindow {
    child: Option<Child>,
}

impl InfoWindow {
    fn open(&mut self) {
        if let Some(c) = self.child.as_mut()
            && matches!(c.try_wait(), Ok(None))
        {
            instance::request_raise(instance::INFO);
            return;
        }
        let exe = match std::env::current_exe() {
            Ok(e) => e,
            Err(e) => {
                eprintln!("info: cannot find this program: {e}");
                return;
            }
        };
        match Command::new(exe).arg(info_ui::FLAG).spawn() {
            Ok(c) => self.child = Some(c),
            Err(e) => eprintln!("info: cannot open the window: {e}"),
        }
    }
}

/// The window goes with the relay.
impl InfoWindow {
    /// Lets go of a window that closed, so no finished process is left
    /// behind until the next time the window is opened.
    fn reap(&mut self) {
        if let Some(c) = self.child.as_mut()
            && !matches!(c.try_wait(), Ok(None))
        {
            self.child = None;
        }
    }
}

impl Drop for InfoWindow {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            if matches!(c.try_wait(), Ok(None)) {
                eprintln!("closing the info window");
                let _ = c.kill();
            }
            let _ = c.wait();
        }
    }
}

/// The install and uninstall window started from the tray. It is left
/// open when the relay quits: it may be removing the relay's files.
struct SetupWindow {
    child: Option<Child>,
}

impl SetupWindow {
    fn open(&mut self) {
        if let Some(c) = self.child.as_mut()
            && matches!(c.try_wait(), Ok(None))
        {
            instance::request_raise(instance::SETUP);
            return;
        }
        let exe = match std::env::current_exe() {
            Ok(e) => e,
            Err(e) => {
                eprintln!("setup: cannot find this program: {e}");
                return;
            }
        };
        let mut cmd = Command::new(exe);
        cmd.arg(setup_ui::FLAG)
            .env(setup_ui::RELAY_PID_ENV, std::process::id().to_string());
        // Its own process group: launchd ends the whole group of the relay
        // it started when the window unloads the LaunchAgent.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        match cmd.spawn() {
            Ok(c) => self.child = Some(c),
            Err(e) => eprintln!("setup: cannot open the window: {e}"),
        }
    }

    /// The window's exit status once it closed, once.
    fn ended(&mut self) -> Option<u8> {
        let c = self.child.as_mut()?;
        match c.try_wait() {
            Ok(Some(status)) => {
                self.child = None;
                status.code().and_then(|c| u8::try_from(c).ok())
            }
            _ => None,
        }
    }
}

/// What the relay does once its loop ended.
#[derive(Debug, PartialEq)]
enum Next {
    Exit,
    /// Start this program in its place: an update or an install put it there.
    Start(PathBuf),
    /// Uninstalled: remove the logs and state it wrote meanwhile.
    Forget,
}

/// Runs the relay until Quit is chosen. Errors before it is listening end
/// it with 2 (settings) or 1 (cannot listen). Once an update is in place, or
/// the program was installed from the tray, the installed binary takes over
/// (see `update::restart`); once it was uninstalled the relay ends.
pub fn run(opts: Options) -> ExitCode {
    let (code, next) = serve(opts);
    match next {
        Next::Start(exe) => update::restart(&exe),
        Next::Forget => {
            setup::forget_state();
            code
        }
        Next::Exit => code,
    }
}

/// Opens the settings window of the relay already running, with its config
/// file when known.
fn open_settings_for_running(config: Option<&Path>) {
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("settings: cannot find this program: {e}");
            return;
        }
    };
    let mut cmd = Command::new(exe);
    cmd.arg("--settings");
    if let Some(path) = config {
        cmd.arg("--config").arg(path);
    }
    match cmd.spawn() {
        Ok(_) => eprintln!("opened the settings window of the running relay"),
        Err(e) => eprintln!("settings: cannot open the window: {e}"),
    }
}

/// Takes the relay lock, waiting up to `update::AFTER_UPDATE_WAIT` for the
/// relay this one replaces when `after_update`.
fn hold_relay(after_update: bool) -> Hold {
    match instance::path(instance::RELAY) {
        Some(p) if after_update => instance::hold_waiting(&p, update::AFTER_UPDATE_WAIT),
        _ => instance::hold_named(instance::RELAY),
    }
}

/// The relay until it ends, and what to do then.
fn serve(opts: Options) -> (ExitCode, Next) {
    let started = Started::now();
    #[cfg(windows)]
    let log = console::Log::early();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let tee = crate::log_file::Tee::stderr();
    let watch_path = opts.config.clone().or_else(config::default_path);
    let mut watch = watch_path.map(|p| Watch::new(p, opts.config.is_some()));

    let (file, path) = match config::load_file(opts.config.as_deref()) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("{e}");
            return (ExitCode::from(2), Next::Exit);
        }
    };
    let source = match &path {
        Some(p) => p.display().to_string(),
        None => "command line only".to_string(),
    };
    let cfg = match config::resolve(opts.cli.clone(), file.clone()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("invalid settings ({source}): {e}");
            return (ExitCode::from(2), Next::Exit);
        }
    };
    if let Some(w) = watch.as_mut() {
        w.file = file;
    }

    let _instance = match hold_relay(opts.after_update) {
        Hold::Held(f) => Some(f),
        Hold::Taken => {
            eprintln!(
                "synergy-middle is already running (another one holds {}); exiting",
                instance::shown(instance::RELAY)
            );
            // Started again from the menu entry or the dock: show the
            // settings window, which comes to the front if it is open.
            if opts.tray && !opts.after_update {
                open_settings_for_running(watch.as_ref().map(|w| w.path.as_path()));
            }
            return (ExitCode::SUCCESS, Next::Exit);
        }
        Hold::Unknown(e) => {
            eprintln!("cannot tell whether synergy-middle is already running ({e}); starting");
            None
        }
    };

    if opts.after_update {
        eprintln!("started after an update");
    }
    if let Ok(exe) = std::env::current_exe() {
        update::remove_old(&exe);
    }

    let socket = match TcpListener::bind(cfg.listen) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("cannot listen on {}: {e}", cfg.listen);
            return (ExitCode::FAILURE, Next::Exit);
        }
    };
    #[cfg(windows)]
    let log = console::Log::started(log);
    eprintln!(
        "synergy-middle {} settings from {}",
        env!("CARGO_PKG_VERSION"),
        source
    );
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let log_path = tee.as_ref().and_then(|t| t.path()).map(Path::to_path_buf);
    #[cfg(windows)]
    let log_path = log.as_ref().and_then(|l| l.path.clone());
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    let log_path: Option<PathBuf> = None;
    if let Some(p) = log_path {
        eprintln!("log file: {}", p.display());
    }
    eprintln!(
        "listening on {} -> {} mode {} polling rate {}Hz smoothing {} clipboard {}",
        cfg.listen,
        cfg.upstream,
        cfg.mode.as_str(),
        cfg.polling_rate,
        cfg.smoothing,
        cfg.clipboard
    );
    if cfg.mode == Mode::Adaptive {
        eprintln!(
            "adapting to any rate between {}Hz and {}Hz",
            cfg.min_polling_rate, cfg.max_polling_rate
        );
    }
    let (lang, from) = shown_language(cfg.language);
    i18n::set(lang);
    eprintln!("tray language: {} ({from})", lang.code());
    if let Some(w) = &watch {
        eprintln!(
            "watching {} for changes every {} ms",
            w.path.display(),
            WATCH_EVERY.as_millis()
        );
    }
    if let Some(p) = &opts.trace
        && !start_trace(p)
    {
        return (ExitCode::FAILURE, Next::Exit);
    }

    let interval_us = Arc::new(AtomicU64::new(config::interval_us(cfg.polling_rate)));
    let moves_in = Arc::new(AtomicU64::new(0));
    let smoothing = Arc::new(AtomicBool::new(cfg.smoothing));
    let rates = adapt::spawn(
        Arc::clone(&interval_us),
        Arc::clone(&moves_in),
        cfg.listen,
        rate_command(&cfg, cfg.polling_rate),
    );
    let cfg_update = cfg.update;
    let (events, rx) = mpsc::channel();
    let clip = start_clipboard(cfg.clipboard, &events);
    let shared = Arc::new(Shared {
        settings: Mutex::new(cfg),
        interval_us,
        rate_hz: rates.hz_shared(),
        moves_in,
        smoothing,
        trips: rates.round_trips(),
        sessions: AtomicUsize::new(0),
        handling: AtomicUsize::new(0),
        unreachable: AtomicBool::new(false),
        attempts: Mutex::new(Attempts::default()),
        events: events.clone(),
        clip,
        clients: Mutex::new(Vec::new()),
        next_client: AtomicU64::new(0),
    });
    let listening = match Listening::start(socket, &shared) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("cannot listen: {e}");
            return (ExitCode::FAILURE, Next::Exit);
        }
    };
    let mut window = SettingsWindow {
        path: watch.as_ref().map(|w| w.path.clone()),
        child: None,
    };
    let mut info = InfoWindow { child: None };
    let mut setup_window = SetupWindow { child: None };
    let (client, update_url) = update::Client::from_env();
    let wake = events.clone();
    let updater = Updater::new(
        client,
        update_url,
        cfg_update,
        Instant::now(),
        crate::trace::default_dir().as_deref(),
        Arc::new(move || {
            let _ = wake.send(Event::Connections);
        }),
    );
    let mut published = status_file::Writer::new(status_file::path());
    let mut relay = Relay {
        cli: opts.cli,
        lang,
        shared,
        rates,
        listening: Some(listening),
        watch,
        error: None,
        retry_listen: None,
        updater,
        installed: setup::is_installed(),
    };

    let mut shown = relay.status();
    let mut tray = opts.tray.then(|| start_tray(&shown, events));

    let mut next = Next::Exit;
    let mut next_poll = Instant::now() + WATCH_EVERY;
    loop {
        match rx.recv_timeout(next_poll.saturating_duration_since(Instant::now())) {
            Ok(Event::Tray(TrayAction::OpenSettings)) => window.open(),
            Ok(Event::Tray(TrayAction::OpenInfo)) => info.open(),
            Ok(Event::Tray(TrayAction::ToggleTrace)) => toggle_trace(),
            Ok(Event::Tray(TrayAction::ReconnectClipboard)) => {
                if let Some(h) = &relay.shared.clip {
                    h.reconnect();
                }
            }
            Ok(Event::Tray(TrayAction::InstallUpdate)) => relay.updater.install(),
            Ok(Event::Tray(TrayAction::OpenSetup)) => setup_window.open(),
            Ok(Event::Tray(TrayAction::Quit)) => {
                eprintln!("quit from the tray");
                break;
            }
            Ok(Event::Connections) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if Instant::now() >= next_poll {
            next_poll += WATCH_EVERY;
            if next_poll < Instant::now() {
                next_poll = Instant::now() + WATCH_EVERY;
            }
            relay.poll_config();
            relay.retry_listen(Instant::now());
            if let Some(ended) = TRACE.ended() {
                eprintln!("{ended}");
            }
            if window.quit_requested() {
                eprintln!("quit from the settings window");
                break;
            }
            info.reap();
            if let Some(exe) = relay.updater.poll(Instant::now()) {
                eprintln!("update: in place, starting {}", exe.display());
                next = Next::Start(exe);
                break;
            }
            relay.installed = setup::is_installed();
            match setup_window.ended() {
                Some(setup_ui::INSTALLED_EXIT) => {
                    if let Some(exe) = setup::other_installed_program() {
                        eprintln!("setup: installed, starting {}", exe.display());
                        next = Next::Start(exe);
                        break;
                    }
                    eprintln!("setup: installed");
                }
                Some(setup_ui::UNINSTALLED_EXIT) => {
                    eprintln!("setup: uninstalled, quitting");
                    next = Next::Forget;
                    break;
                }
                _ => {}
            }
        }
        let status = relay.status();
        published.offer(&relay.snapshot(&status, &started), Instant::now());
        if let Some(t) = &mut tray {
            t.retry(&status, Instant::now());
        }
        if status != shown {
            if let Some(t) = &tray {
                t.update(status.clone());
            }
            shown = status;
        }
    }
    drop(window);
    drop(info);
    drop(tray);
    published.remove();
    if let Some(ended) = TRACE.stop() {
        eprintln!("{ended}");
    }
    (ExitCode::SUCCESS, next)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(mode: Mode, rate: u32, min: u32, max: u32) -> Settings {
        Settings {
            listen: "127.0.0.1:24801".parse().unwrap(),
            upstream: "192.0.2.10:24800".into(),
            mode,
            polling_rate: rate,
            min_polling_rate: min,
            max_polling_rate: max,
            smoothing: true,
            clipboard: true,
            language: Choice::Auto,
            update: update::Policy::Notify,
        }
    }

    #[test]
    fn on_windows_only_a_pipe_that_is_no_terminal_is_passed_on_through_the_queue() {
        assert_eq!(early_log(true, false, false), EarlyLog::File);
        assert_eq!(early_log(false, false, true), EarlyLog::PassOn);
        assert_eq!(early_log(false, true, true), EarlyLog::Leave);
        assert_eq!(early_log(false, true, false), EarlyLog::Leave);
        assert_eq!(early_log(false, false, false), EarlyLog::Leave);
    }

    #[test]
    fn repeated_upstream_failures_are_summed_up() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let refused = || "cannot connect to a:1: refused".to_string();
        let mut a = Attempts::default();
        assert!(a.succeeded(at(0)).is_empty(), "nothing failed before");
        assert_eq!(
            a.failed("p:1", refused(), at(0)),
            [
                "client p:1 connected but the upstream server is unreachable: cannot connect to a:1: refused"
            ]
        );
        for s in 1..60 {
            assert!(a.failed("p:1", refused(), at(s)).is_empty(), "second {s}");
        }
        assert_eq!(
            a.failed("p:1", refused(), at(61)),
            ["60 connection attempts failed in the last 61 s: cannot connect to a:1: refused"]
        );
        assert!(a.failed("p:1", refused(), at(62)).is_empty());
        assert_eq!(
            a.failed("p:2", "cannot resolve a:1: unknown".to_string(), at(70)),
            [
                "1 connection attempts failed in the last 9 s: cannot connect to a:1: refused",
                "client p:2 connected but the upstream server is unreachable: cannot resolve a:1: unknown",
            ]
        );
        assert!(a.succeeded(at(71)).is_empty());
        assert!(a.succeeded(at(72)).is_empty());
        assert_eq!(
            a.failed("p:1", refused(), at(80)),
            [
                "client p:1 connected but the upstream server is unreachable: cannot connect to a:1: refused"
            ]
        );
        assert!(a.failed("p:1", refused(), at(81)).is_empty());
        assert_eq!(
            a.succeeded(at(85)),
            ["1 connection attempts failed in the last 5 s: cannot connect to a:1: refused"]
        );
    }

    #[test]
    fn connections_over_the_limit_and_repeated_accept_failures_are_logged_once() {
        let mut d = Door::default();
        assert_eq!(d.accepted(0), (true, vec![]));
        assert_eq!(d.accepted(MAX_CLIENTS - 1), (true, vec![]));
        assert_eq!(
            d.accepted(MAX_CLIENTS),
            (
                false,
                vec![
                    "16 connections are open already; closing new ones until one ends".to_string()
                ]
            )
        );
        for _ in 0..100 {
            assert_eq!(d.accepted(MAX_CLIENTS + 3), (false, vec![]));
        }
        assert_eq!(
            d.accepted(MAX_CLIENTS - 1),
            (
                true,
                vec!["taking new connections again after closing 101".to_string()]
            )
        );
        assert_eq!(d.accepted(1), (true, vec![]));

        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let emfile = || "Too many open files (os error 24)".to_string();
        assert_eq!(
            d.failed(emfile(), at(0)),
            ["accept failed: Too many open files (os error 24); trying again every 100 ms"]
        );
        for i in 1..600 {
            assert!(d.failed(emfile(), at(i * 100)).is_empty(), "failure {i}");
            assert_eq!(d.accepted(0), (true, vec![]), "taken between failures");
        }
        assert_eq!(
            d.failed(emfile(), at(60_000)),
            ["accept failed 600 more times in the last 60 s: Too many open files (os error 24)"]
        );
        assert!(d.failed(emfile(), at(60_100)).is_empty());
        assert_eq!(
            d.failed("Invalid argument (os error 22)".to_string(), at(61_000)),
            [
                "accept failed 1 more times in the last 1 s: Too many open files (os error 24)",
                "accept failed: Invalid argument (os error 22); trying again every 100 ms"
            ]
        );
        assert!(
            d.failed("Invalid argument (os error 22)".to_string(), at(61_100))
                .is_empty()
        );
    }

    #[test]
    fn an_accept_thread_that_is_not_woken_is_left_behind() {
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = socket.local_addr().unwrap();
        let (ending, ended) = mpsc::channel::<()>();
        let stuck = thread::spawn(move || {
            let _ending = ending;
            let _ = socket.accept();
        });
        let t0 = Instant::now();
        assert!(!join_within(stuck, &ended, Duration::from_millis(200)));
        let waited = t0.elapsed();
        assert!(
            waited >= Duration::from_millis(200) && waited < Duration::from_secs(2),
            "{waited:?}"
        );
        let _ = TcpStream::connect(addr).unwrap();
        assert_eq!(
            ended.recv_timeout(Duration::from_secs(5)),
            Err(RecvTimeoutError::Disconnected),
            "the thread left behind ends at the next connection"
        );

        let (ending, ended) = mpsc::channel::<()>();
        let quick = thread::spawn(move || drop(ending));
        let t0 = Instant::now();
        assert!(join_within(quick, &ended, Duration::from_secs(5)));
        assert!(t0.elapsed() < Duration::from_secs(1), "{:?}", t0.elapsed());
    }

    #[test]
    fn differences_name_each_changed_setting() {
        let old = settings(Mode::Adaptive, 1000, 250, 2000);
        assert!(differences(&old, &old).is_empty());
        let mut new = settings(Mode::Adaptive, 500, 125, 2000);
        new.listen = "127.0.0.1:24802".parse().unwrap();
        assert_eq!(
            differences(&old, &new),
            [
                "listen 127.0.0.1:24801 -> 127.0.0.1:24802",
                "polling_rate 1000 -> 500",
                "min_polling_rate 250 -> 125"
            ]
        );
        let fixed = settings(Mode::Fixed, 1000, 250, 2000);
        let narrow = settings(Mode::Adaptive, 1000, 500, 1000);
        assert_eq!(differences(&narrow, &fixed), ["mode adaptive -> fixed"]);
        assert_eq!(
            differences(&fixed, &narrow),
            [
                "mode fixed -> adaptive",
                "min_polling_rate 250 -> 500",
                "max_polling_rate 2000 -> 1000"
            ]
        );
        let mut rough = fixed.clone();
        rough.smoothing = false;
        assert_eq!(differences(&fixed, &rough), ["smoothing true -> false"]);
        let mut bare = fixed.clone();
        bare.clipboard = false;
        assert_eq!(differences(&fixed, &bare), ["clipboard true -> false"]);
        let mut korean = fixed.clone();
        korean.language = Choice::Lang(Lang::ZhCn);
        assert_eq!(differences(&fixed, &korean), ["language auto -> zh-CN"]);
        assert!(!rate_changed(&fixed, &korean));
        assert!(!rate_changed(&fixed, &rough));
    }

    #[test]
    fn only_rate_settings_restart_the_rate() {
        let a = settings(Mode::Adaptive, 1000, 250, 2000);
        let mut b = a.clone();
        b.listen = "127.0.0.1:24802".parse().unwrap();
        b.upstream = "192.0.2.11:24800".into();
        assert!(!rate_changed(&a, &b));
        assert!(rate_changed(&a, &settings(Mode::Adaptive, 500, 250, 2000)));
        assert!(rate_changed(&a, &settings(Mode::Adaptive, 1000, 125, 2000)));
        assert!(rate_changed(&a, &settings(Mode::Adaptive, 1000, 250, 4000)));
        assert!(rate_changed(&a, &settings(Mode::Fixed, 1000, 250, 2000)));
        let f = settings(Mode::Fixed, 1000, 250, 2000);
        assert!(!rate_changed(&f, &settings(Mode::Fixed, 1000, 125, 500)));
        assert!(rate_changed(&f, &settings(Mode::Fixed, 500, 250, 2000)));
    }

    #[test]
    fn a_new_range_goes_on_from_the_running_rate() {
        let a = settings(Mode::Adaptive, 250, 250, 1000);
        // Raising the highest rate keeps the rate it had climbed to.
        let wider = settings(Mode::Adaptive, 250, 250, 8000);
        assert_eq!(adaptive_start(&a, &wider, 1000), 1000);
        // Lowering it brings the running rate down to the new top.
        let narrow = settings(Mode::Adaptive, 250, 250, 500);
        assert_eq!(adaptive_start(&a, &narrow, 1000), 1000);
        let adapt::Command::Adaptive(c) = rate_command(&narrow, 1000) else {
            panic!("adaptive");
        };
        assert_eq!(c.current_hz(), 500);
        // A new starting rate, or coming from fixed mode, starts there.
        let restart = settings(Mode::Adaptive, 2000, 250, 8000);
        assert_eq!(adaptive_start(&a, &restart, 1000), 2000);
        let f = settings(Mode::Fixed, 4000, 250, 1000);
        assert_eq!(adaptive_start(&f, &wider, 4000), 250);
    }

    #[test]
    fn command_line_keys_changed_in_the_file_are_reported() {
        let cli = RawConfig {
            polling_rate: Some(250),
            listen: Some("127.0.0.1:24801".into()),
            ..Default::default()
        };
        let old = RawConfig {
            upstream: Some("192.0.2.10:24800".into()),
            polling_rate: Some(1000),
            ..Default::default()
        };
        let mut new = old.clone();
        assert!(ignored_keys(&cli, &old, &new).is_empty());
        new.polling_rate = Some(500);
        new.upstream = Some("192.0.2.11:24800".into());
        new.listen = Some("127.0.0.1:24802".into());
        assert_eq!(ignored_keys(&cli, &old, &new), ["listen", "polling_rate"]);
        new.polling_rate = None;
        assert_eq!(ignored_keys(&cli, &old, &new), ["listen", "polling_rate"]);
        assert!(ignored_keys(&RawConfig::default(), &old, &new).is_empty());
        let cli = RawConfig {
            smoothing: Some(false),
            ..Default::default()
        };
        new.smoothing = Some(true);
        assert_eq!(ignored_keys(&cli, &old, &new), ["smoothing"]);
        assert!(ignored_keys(&cli, &new, &new).is_empty());
        let cli = RawConfig {
            clipboard: Some(false),
            ..Default::default()
        };
        new.clipboard = Some(true);
        assert_eq!(ignored_keys(&cli, &old, &new), ["clipboard"]);
        let cli = RawConfig {
            language: Some(Choice::Auto),
            ..Default::default()
        };
        new.language = Some(Choice::Lang(Lang::Fr));
        assert_eq!(ignored_keys(&cli, &old, &new), ["language"]);
    }

    #[test]
    fn the_config_path_in_an_error_is_cut_to_its_name() {
        let path = Path::new("/home/someone/.config/synergy-middle/config.yaml");
        let e = format!("{}: polling_rate must be one of 125", path.display());
        assert_eq!(
            without_path(&e, Some(path)),
            "config.yaml: polling_rate must be one of 125"
        );
        let e = format!("cannot read {}: denied", path.display());
        assert_eq!(
            without_path(&e, Some(path)),
            "cannot read config.yaml: denied"
        );
        assert_eq!(
            without_path("cannot listen on 127.0.0.1:1: in use", Some(path)),
            "cannot listen on 127.0.0.1:1: in use"
        );
        assert_eq!(without_path(&e, None), e);
    }

    #[test]
    fn config_error_wins_then_connections_then_failures() {
        assert_eq!(state_of(true, 1, true), State::ConfigError);
        assert_eq!(state_of(false, 1, true), State::Connected);
        assert_eq!(state_of(false, 0, true), State::UpstreamUnreachable);
        assert_eq!(state_of(false, 0, false), State::WaitingForClient);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dropping_the_window_ends_and_reaps_its_process() {
        let child = Command::new("sleep").arg("30").spawn().unwrap();
        let proc_dir = PathBuf::from(format!("/proc/{}", child.id()));
        assert!(proc_dir.exists());
        drop(SettingsWindow {
            path: None,
            child: Some(child),
        });
        assert!(!proc_dir.exists(), "still running or not reaped");
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("synergy-middle-app-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn watch_reports_each_change_of_text_once() {
        let dir = temp_dir("watch");
        let path = dir.join("config.yaml");
        std::fs::write(&path, "polling_rate: 500\n").unwrap();
        let mut w = Watch::new(path.clone(), true);
        assert!(w.poll().is_none(), "unchanged since new");

        std::fs::write(&path, "polling_rate: 250\n").unwrap();
        let got = w.poll().unwrap().unwrap();
        assert_eq!(got.polling_rate, Some(250));
        assert!(w.poll().is_none());

        // Same text written again: the metadata changes, the text does not.
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&path, "polling_rate: 250\n\n").unwrap();
        std::fs::write(&path, "polling_rate: 250\n").unwrap();
        assert!(w.poll().is_none());

        std::fs::write(&path, "polling_rate: 300\n").unwrap();
        let e = w.poll().unwrap().unwrap_err();
        assert!(e.contains("polling_rate must be one of"), "{e}");

        std::fs::remove_file(&path).unwrap();
        let e = w.poll().unwrap().unwrap_err();
        assert!(e.starts_with("cannot read"), "{e}");

        let mut d = Watch::new(path.clone(), false);
        std::fs::write(&path, "mode: fixed\n").unwrap();
        assert_eq!(d.poll().unwrap().unwrap().mode.as_deref(), Some("fixed"));
        std::fs::write(&path, "language: ko\n").unwrap();
        assert_eq!(
            d.poll().unwrap().unwrap().language,
            Some(Choice::Lang(Lang::Ko))
        );
        std::fs::remove_file(&path).unwrap();
        assert_eq!(d.poll().unwrap().unwrap(), RawConfig::default());
        std::fs::remove_dir(&dir).unwrap();
    }
}
