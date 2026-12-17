//! Raising the priority of the Synergy client connected to the relay.
//!
//! The client turns the moves it receives into input events. When it waits
//! behind other work for its turn, moves the relay sent evenly reach the
//! desktop bunched up again.
//!
//! On Linux every thread of the client gets the lowest nice value rtkit
//! offers (MinNiceLevel) through MakeThreadHighPriorityWithPID. Realtime is
//! not asked for: a realtime thread that runs past RLIMIT_RTTIME without
//! blocking is killed, and the client was not written for that. The client
//! is the process holding the other end of the connection
//! (`detect::peer`); a client of another user or on another machine is left
//! alone. Its threads are looked at when the connection opens and every
//! `EVERY` after, so threads it starts later are raised too. Each thread is
//! asked for once; one the client puts back is left as it is. rtkit refuses
//! a user more than about 25 requests per 20 s, and that budget is shared
//! with the relay's own threads and the sound server, so at most
//! `MAX_PER_WINDOW` per `WINDOW` are spent here and the rest wait.
//!
//! On Windows the relay process and the client process go to
//! HIGH_PRIORITY_CLASS. The client is found in the TCP table
//! (GetExtendedTcpTable); one this user may not change is only logged.
//!
//! On macOS the client is left as it is; the log says so once.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{SocketAddr, TcpStream};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::detect::{Peer, Process};
use crate::rt::pick_nice;

/// How often the client's threads are looked at again.
pub const EVERY: Duration = Duration::from_secs(5);
/// rtkit counts requests per user over this long.
pub const WINDOW: Duration = Duration::from_secs(20);
/// Requests spent on clients per `WINDOW`; rtkit allows about 25 in all.
pub const MAX_PER_WINDOW: usize = 12;
/// Refusals after which a thread is not asked for again.
const MAX_TRIES: u32 = 2;
/// Failed lookups after which a client is left alone.
const MAX_FINDS: u32 = 3;

static LAST: Mutex<Option<String>> = Mutex::new(None);

/// Logs `line` unless it is the last line logged.
fn log(line: String) {
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if last.as_deref() != Some(line.as_str()) {
        eprintln!("{line}");
    }
    *last = Some(line);
}

/// The line last logged.
fn logged() -> Option<String> {
    LAST.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// What the last attempt on a client did, as logged without the
/// "client priority: " in front, for the info window. A client that
/// went away does not leave its line here while another is connected
/// (see `Shown`).
pub fn last_line() -> Option<String> {
    logged()
        .as_deref()
        .and_then(|l| l.strip_prefix("client priority: "))
        .map(str::to_string)
}

/// What each watched client (or thread, in `rt`) logged last, newest
/// last, so that one that goes away, such as a client that closed before
/// it was looked up, does not leave its result as the one shown.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct Shown<T>(Vec<(u64, T)>);

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl<T: PartialEq + Clone> Shown<T> {
    pub const fn new() -> Self {
        Self(Vec::new())
    }

    /// Notes that `id` logged `what`.
    pub fn logged(&mut self, id: u64, what: T) {
        self.0.retain(|(i, _)| *i != id);
        self.0.push((id, what));
    }

    /// Forgets `id`. When `shown` is what it logged, returns the newest
    /// result of one still watched to log in its place.
    pub fn gone(&mut self, id: u64, shown: Option<&T>) -> Option<T> {
        let at = self.0.iter().position(|(i, _)| *i == id)?;
        let (_, what) = self.0.remove(at);
        if shown != Some(&what) {
            return None;
        }
        self.0.last().map(|(_, w)| w.clone()).filter(|w| *w != what)
    }
}

/// Told the client's process once it is found (Linux only).
pub type Found = Box<dyn FnOnce(&Process) + Send>;

/// Calls `found` with the process `peer` names, if it names one; until
/// then `found` is kept for a later lookup.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn tell(found: &mut Option<Found>, peer: &Result<Peer, String>) {
    if let Ok(Peer::Local(p)) = peer
        && let Some(f) = found.take()
    {
        f(p);
    }
}

/// Keeps the client of one connection raised while it lives.
pub struct Watch {
    #[cfg(target_os = "linux")]
    id: Option<u64>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        if let Some(id) = self.id {
            linux::unwatch(id);
        }
    }
}

/// Raises the process at the other end of `client`, and on Windows this
/// process. Returns at once; on Linux the work goes on in a thread of its
/// own until the returned `Watch` is dropped, and `found` is called there
/// with the process once it is found, so the connection is looked up only
/// once.
pub fn watch(client: &TcpStream, found: Found) -> Watch {
    let ends = client
        .local_addr()
        .and_then(|ours| Ok((ours, client.peer_addr()?)));
    let (ours, theirs) = match ends {
        Ok(e) => e,
        Err(e) => {
            log(format!("client priority: unchanged ({e})"));
            return Watch {
                #[cfg(target_os = "linux")]
                id: None,
            };
        }
    };
    #[cfg(target_os = "linux")]
    return Watch {
        id: linux::watch(ours, theirs, found),
    };
    #[cfg(not(target_os = "linux"))]
    {
        drop(found);
        #[cfg(windows)]
        windows::raise(ours, theirs);
        #[cfg(not(windows))]
        let _ = (ours, theirs);
        #[cfg(target_os = "macos")]
        log("client priority: unchanged (not supported on macOS)".into());
        Watch {}
    }
}

/// The owner of the far end of the connection from `ours` to `theirs`,
/// among `conns` of (local, remote, pid).
#[cfg_attr(not(windows), allow(dead_code))]
pub fn owner_of(
    conns: &[(SocketAddr, SocketAddr, u32)],
    ours: SocketAddr,
    theirs: SocketAddr,
) -> Option<u32> {
    let canon = |a: SocketAddr| SocketAddr::new(a.ip().to_canonical(), a.port());
    let (ours, theirs) = (canon(ours), canon(theirs));
    conns
        .iter()
        .find(|c| canon(c.0) == theirs && canon(c.1) == ours)
        .map(|c| c.2)
}

/// The nice value in a `/proc/<pid>/task/<tid>/stat` line.
pub fn parse_nice(stat: &str) -> Option<i32> {
    let (_, rest) = stat.rsplit_once(')')?;
    rest.split_whitespace().nth(16)?.parse().ok()
}

/// Requests taken within a sliding window.
#[derive(Debug)]
pub struct RateLimit {
    max: usize,
    window: Duration,
    taken: VecDeque<Instant>,
}

impl RateLimit {
    pub fn new(max: usize, window: Duration) -> Self {
        Self {
            max,
            window,
            taken: VecDeque::new(),
        }
    }

    /// Takes one request at `now` if fewer than `max` were taken in the
    /// `window` before it.
    pub fn take(&mut self, now: Instant) -> bool {
        while let Some(&t) = self.taken.front() {
            if now.saturating_duration_since(t) < self.window {
                break;
            }
            self.taken.pop_front();
        }
        if self.taken.len() >= self.max {
            return false;
        }
        self.taken.push_back(now);
        true
    }
}

/// What one pass over the client's threads did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Pass {
    /// Threads the client has.
    pub threads: usize,
    /// Threads at the asked for nice value or lower.
    pub raised: usize,
    /// Requests sent to rtkit.
    pub asked: usize,
    /// Threads left for a later pass by the rate limit or a refusal.
    pub waiting: usize,
    /// The last refusal.
    pub refused: Option<String>,
}

impl Pass {
    pub fn line(&self, process: &Process, nice: i32) -> String {
        if self.raised == 0
            && let Some(e) = &self.refused
        {
            return format!("unchanged ({process}: rtkit: {e})");
        }
        let mut s = if self.raised == self.threads {
            format!("{process} {} threads nice {nice} (rtkit)", self.threads)
        } else {
            format!(
                "{process} {} of {} threads nice {nice} (rtkit)",
                self.raised, self.threads
            )
        };
        if self.waiting > 0 {
            s += &format!(", {} left for later (rtkit rate limit)", self.waiting);
        }
        if let Some(e) = &self.refused {
            s += &format!("; refused: {e}");
        }
        s
    }
}

/// The threads of one client process that were asked for.
#[derive(Debug, Default)]
pub struct Threads {
    asked: HashSet<u32>,
    refused: HashMap<u32, u32>,
    quiet_until: Option<Instant>,
}

impl Threads {
    /// Asks, through `ask`, for each of `threads` (tid, nice) above `nice`
    /// that has not been asked for yet, as far as `limit` lets. After a
    /// refusal nothing is asked for one `WINDOW`.
    pub fn pass(
        &mut self,
        threads: &[(u32, i32)],
        nice: i32,
        now: Instant,
        limit: &mut RateLimit,
        mut ask: impl FnMut(u32) -> Result<(), String>,
    ) -> Pass {
        let present: HashSet<u32> = threads.iter().map(|t| t.0).collect();
        self.asked.retain(|t| present.contains(t));
        self.refused.retain(|t, _| present.contains(t));
        let mut sorted = threads.to_vec();
        sorted.sort_unstable();
        let mut quiet = self.quiet_until.is_some_and(|q| now < q);
        let mut p = Pass {
            threads: threads.len(),
            ..Pass::default()
        };
        for (tid, n) in sorted {
            if n <= nice {
                p.raised += 1;
                continue;
            }
            if self.asked.contains(&tid)
                || self.refused.get(&tid).copied().unwrap_or(0) >= MAX_TRIES
            {
                continue;
            }
            if quiet || !limit.take(now) {
                p.waiting += 1;
                continue;
            }
            p.asked += 1;
            match ask(tid) {
                Ok(()) => {
                    self.asked.insert(tid);
                    p.raised += 1;
                }
                Err(e) => {
                    *self.refused.entry(tid).or_default() += 1;
                    p.refused = Some(e);
                    quiet = true;
                    self.quiet_until = Some(now + WINDOW);
                }
            }
        }
        p
    }
}

/// What the client side needs from rtkit.
pub trait Rtkit {
    /// rtkit's MinNiceLevel.
    fn min_nice(&mut self) -> Result<i32, String>;
    /// MakeThreadHighPriorityWithPID.
    fn raise(&mut self, pid: u32, tid: u32, nice: i32) -> Result<(), String>;
}

enum State {
    Find { tries: u32 },
    Raise { process: Process, threads: Threads },
    Left,
}

/// The client at the other end of one connection.
pub struct Client {
    ours: SocketAddr,
    theirs: SocketAddr,
    state: State,
    reported: bool,
}

impl Client {
    pub fn new(ours: SocketAddr, theirs: SocketAddr) -> Self {
        Self {
            ours,
            theirs,
            state: State::Find { tries: 0 },
            reported: false,
        }
    }

    /// True once there is nothing more to do for this client.
    pub fn left(&self) -> bool {
        matches!(self.state, State::Left)
    }

    /// Finds the client the first time, then raises its threads that are
    /// not raised yet. `find` is `detect::peer`; `threads` lists (tid, nice)
    /// of a process, `None` once it is gone. Returns the line to log: on the
    /// first pass, and on later ones that asked rtkit for something.
    pub fn step(
        &mut self,
        now: Instant,
        limit: &mut RateLimit,
        rtkit: &mut impl Rtkit,
        find: impl FnOnce(SocketAddr, SocketAddr) -> Result<Peer, String>,
        threads: impl FnOnce(u32) -> Option<Vec<(u32, i32)>>,
    ) -> Option<String> {
        if let State::Find { tries } = &mut self.state {
            let theirs = self.theirs;
            match find(self.ours, theirs) {
                Ok(Peer::Local(process)) => {
                    self.state = State::Raise {
                        process,
                        threads: Threads::default(),
                    };
                }
                Ok(Peer::OtherUser(uid)) => {
                    self.state = State::Left;
                    return Some(format!(
                        "unchanged (the client at {theirs} belongs to uid {uid})"
                    ));
                }
                Ok(Peer::Remote) => {
                    self.state = State::Left;
                    return Some(format!(
                        "unchanged (the client at {theirs} is not on this machine)"
                    ));
                }
                Err(e) => {
                    *tries += 1;
                    if *tries >= MAX_FINDS {
                        self.state = State::Left;
                    }
                    return Some(format!("unchanged ({e})"));
                }
            }
        }
        let State::Raise {
            process,
            threads: t,
        } = &mut self.state
        else {
            return None;
        };
        let Some(list) = threads(process.pid) else {
            self.state = State::Left;
            return None;
        };
        let nice = match rtkit
            .min_nice()
            .and_then(|m| pick_nice(m).ok_or(format!("MinNiceLevel is {m}")))
        {
            Ok(n) => n,
            Err(e) => return Some(format!("unchanged (rtkit: {e})")),
        };
        let pid = process.pid;
        let pass = t.pass(&list, nice, now, limit, |tid| rtkit.raise(pid, tid, nice));
        let first = !std::mem::replace(&mut self.reported, true);
        (first || pass.asked > 0).then(|| pass.line(process, nice))
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::BTreeMap;
    use std::net::SocketAddr;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
    use std::thread;
    use std::time::{Duration, Instant};

    use zbus::blocking::{Connection, Proxy, connection, proxy};
    use zbus::proxy::CacheProperties;

    use super::{
        Client, EVERY, Found, MAX_PER_WINDOW, RateLimit, Rtkit, Shown, WINDOW, log, logged,
        parse_nice, tell,
    };
    use crate::detect;

    const RTKIT: &str = "org.freedesktop.RealtimeKit1";
    const RTKIT_PATH: &str = "/org/freedesktop/RealtimeKit1";
    const WAIT: Duration = Duration::from_secs(1);

    enum Cmd {
        Add(u64, SocketAddr, SocketAddr, Found),
        Remove(u64),
    }

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    pub fn watch(ours: SocketAddr, theirs: SocketAddr, found: Found) -> Option<u64> {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let Some(w) = worker() else {
            log("client priority: unchanged (could not start its thread)".into());
            return None;
        };
        w.send(Cmd::Add(id, ours, theirs, found)).ok()?;
        Some(id)
    }

    pub fn unwatch(id: u64) {
        if let Some(w) = worker() {
            let _ = w.send(Cmd::Remove(id));
        }
    }

    fn worker() -> Option<&'static Sender<Cmd>> {
        static WORKER: OnceLock<Option<Sender<Cmd>>> = OnceLock::new();
        WORKER
            .get_or_init(|| {
                let (tx, rx) = mpsc::channel();
                thread::Builder::new()
                    .name("client-priority".into())
                    .spawn(move || run(rx))
                    .ok()
                    .map(|_| tx)
            })
            .as_ref()
    }

    fn run(rx: Receiver<Cmd>) {
        let mut clients: BTreeMap<u64, (Client, Option<Found>)> = BTreeMap::new();
        let mut limit = RateLimit::new(MAX_PER_WINDOW, WINDOW);
        let mut bus = Bus::default();
        let mut shown = Shown::new();
        let mut next = Instant::now() + EVERY;
        loop {
            match rx.recv_timeout(next.saturating_duration_since(Instant::now())) {
                Ok(Cmd::Add(id, ours, theirs, found)) => {
                    let mut c = (Client::new(ours, theirs), Some(found));
                    step(id, &mut c, &mut limit, &mut bus, &mut shown);
                    clients.insert(id, c);
                }
                Ok(Cmd::Remove(id)) => {
                    clients.remove(&id);
                    if let Some(line) = shown.gone(id, logged().as_ref()) {
                        log(line);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            if Instant::now() >= next {
                for (id, c) in clients.iter_mut().filter(|(_, c)| !c.0.left()) {
                    step(*id, c, &mut limit, &mut bus, &mut shown);
                }
                next = Instant::now() + EVERY;
            }
        }
    }

    fn step(
        id: u64,
        (c, found): &mut (Client, Option<Found>),
        limit: &mut RateLimit,
        bus: &mut Bus,
        shown: &mut Shown<String>,
    ) {
        let find = |ours, theirs| {
            let peer = detect::peer(ours, theirs);
            tell(found, &peer);
            peer
        };
        if let Some(line) = c.step(Instant::now(), limit, bus, find, threads) {
            let line = format!("client priority: {line}");
            shown.logged(id, line.clone());
            log(line);
        }
    }

    /// (tid, nice) of each thread of `pid`.
    fn threads(pid: u32) -> Option<Vec<(u32, i32)>> {
        let dir = std::fs::read_dir(format!("/proc/{pid}/task")).ok()?;
        Some(
            dir.flatten()
                .filter_map(|e| {
                    let tid = e.file_name().to_str()?.parse().ok()?;
                    let stat = std::fs::read_to_string(e.path().join("stat")).ok()?;
                    Some((tid, parse_nice(&stat)?))
                })
                .collect(),
        )
    }

    /// The system bus, connected when first needed.
    #[derive(Default)]
    struct Bus {
        conn: Option<Connection>,
        min_nice: Option<i32>,
    }

    impl Bus {
        fn rtkit(&mut self) -> Result<Proxy<'static>, String> {
            if self.conn.is_none() {
                let c = connection::Builder::system()
                    .and_then(|b| b.method_timeout(WAIT).build())
                    .map_err(|e| format!("system bus: {e}"))?;
                self.conn = Some(c);
            }
            proxy::Builder::new(self.conn.as_ref().expect("set above"))
                .destination(RTKIT)
                .and_then(|b| b.path(RTKIT_PATH))
                .and_then(|b| b.interface(RTKIT))
                .map(|b| b.cache_properties(CacheProperties::No))
                .and_then(|b| b.build())
                .map_err(|e| e.to_string())
        }
    }

    impl Rtkit for Bus {
        fn min_nice(&mut self) -> Result<i32, String> {
            if let Some(n) = self.min_nice {
                return Ok(n);
            }
            let got = self.rtkit().and_then(|p| {
                p.get_property::<i32>("MinNiceLevel")
                    .map_err(|e| e.to_string())
            });
            match got {
                Ok(n) => {
                    self.min_nice = Some(n);
                    Ok(n)
                }
                Err(e) => {
                    self.conn = None;
                    Err(e)
                }
            }
        }

        fn raise(&mut self, pid: u32, tid: u32, nice: i32) -> Result<(), String> {
            self.rtkit()?
                .call::<_, _, ()>(
                    "MakeThreadHighPriorityWithPID",
                    &(pid as u64, tid as u64, nice),
                )
                .map_err(|e| e.to_string())
        }
    }
}

#[cfg(windows)]
mod windows {
    use std::ffi::c_void;
    use std::io;
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
    use std::sync::Once;

    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_INSUFFICIENT_BUFFER, HANDLE};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, MIB_TCP6ROW_OWNER_PID, MIB_TCPROW_OWNER_PID,
        TCP_TABLE_OWNER_PID_CONNECTIONS,
    };
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetPriorityClass, HIGH_PRIORITY_CLASS, OpenProcess, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_INFORMATION, QueryFullProcessImageNameW,
        REALTIME_PRIORITY_CLASS, SetPriorityClass,
    };

    use super::{log, owner_of};
    use crate::detect::Process;

    pub fn raise(ours: SocketAddr, theirs: SocketAddr) {
        static SELF: Once = Once::new();
        SELF.call_once(|| {
            // SAFETY: GetCurrentProcess is a pseudo handle for this process.
            let line = match set_high(unsafe { GetCurrentProcess() }) {
                Ok(()) => "process priority: high".to_string(),
                Err(e) => format!("process priority: unchanged (SetPriorityClass: {e})"),
            };
            log(line);
        });
        log(format!("client priority: {}", client(ours, theirs)));
    }

    fn client(ours: SocketAddr, theirs: SocketAddr) -> String {
        let family = if theirs.is_ipv4() { AF_INET } else { AF_INET6 };
        let conns = match tcp_table(family) {
            Ok(c) => c,
            Err(e) => return format!("unchanged (GetExtendedTcpTable: {e})"),
        };
        let Some(pid) = owner_of(&conns, ours, theirs) else {
            return format!("unchanged (the client at {theirs} is not on this machine)");
        };
        if pid == std::process::id() {
            return "unchanged (the client is this process)".into();
        }
        // SAFETY: plain call; the handle is checked and closed below.
        let h = unsafe {
            OpenProcess(
                PROCESS_SET_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                pid,
            )
        };
        if h.is_null() {
            let e = io::Error::last_os_error();
            return format!("unchanged (process [{pid}]: OpenProcess: {e})");
        }
        let process = Process {
            pid,
            name: image_name(h),
        };
        let r = set_high(h);
        // SAFETY: h came from OpenProcess above and is not used after.
        unsafe { CloseHandle(h) };
        match r {
            Ok(()) => format!("{process} high"),
            Err(e) => format!("unchanged ({process}: SetPriorityClass: {e})"),
        }
    }

    /// Puts process `h` in HIGH_PRIORITY_CLASS unless it is in realtime.
    fn set_high(h: HANDLE) -> io::Result<()> {
        // SAFETY: h is a process handle with the needed access.
        unsafe {
            if GetPriorityClass(h) == REALTIME_PRIORITY_CLASS {
                return Ok(());
            }
            if SetPriorityClass(h, HIGH_PRIORITY_CLASS) == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    /// The file name of process `h`, empty if it cannot be read.
    fn image_name(h: HANDLE) -> String {
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        // SAFETY: buf is writable for len characters.
        if unsafe { QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len) }
            == 0
        {
            return String::new();
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        path.rsplit(['\\', '/'])
            .next()
            .unwrap_or_default()
            .to_string()
    }

    /// (local, remote, pid) of each TCP connection of `family`.
    fn tcp_table(family: u16) -> io::Result<Vec<(SocketAddr, SocketAddr, u32)>> {
        let mut size = 0u32;
        let mut buf: Vec<u64> = Vec::new();
        for _ in 0..4 {
            // SAFETY: buf holds at least size bytes, or is not written when
            // size is too small.
            let r = unsafe {
                GetExtendedTcpTable(
                    buf.as_mut_ptr() as *mut c_void,
                    &mut size,
                    0,
                    family as u32,
                    TCP_TABLE_OWNER_PID_CONNECTIONS,
                    0,
                )
            };
            if r == ERROR_INSUFFICIENT_BUFFER {
                buf = vec![0u64; (size as usize).div_ceil(8) + 1];
                size = (buf.len() * 8) as u32;
                continue;
            }
            if r != 0 {
                return Err(io::Error::from_raw_os_error(r as i32));
            }
            // SAFETY: the call filled buf with a table of this family.
            return Ok(unsafe { rows(buf.as_ptr() as *const u8, family) });
        }
        Err(io::Error::other("the table kept growing"))
    }

    /// Reads a MIB_TCPTABLE_OWNER_PID or MIB_TCP6TABLE_OWNER_PID.
    ///
    /// # Safety
    /// `p` points at a filled table of `family`.
    unsafe fn rows(p: *const u8, family: u16) -> Vec<(SocketAddr, SocketAddr, u32)> {
        let port = |dw: u32| u16::from_be(dw as u16);
        // SAFETY: the caller's promise; rows follow the count at offset 4.
        unsafe {
            let n = (p as *const u32).read_unaligned() as usize;
            let at = p.add(4);
            (0..n)
                .map(|i| {
                    if family == AF_INET {
                        let r = (at as *const MIB_TCPROW_OWNER_PID).add(i).read_unaligned();
                        (
                            SocketAddr::from((
                                Ipv4Addr::from(r.dwLocalAddr.to_ne_bytes()),
                                port(r.dwLocalPort),
                            )),
                            SocketAddr::from((
                                Ipv4Addr::from(r.dwRemoteAddr.to_ne_bytes()),
                                port(r.dwRemotePort),
                            )),
                            r.dwOwningPid,
                        )
                    } else {
                        let r = (at as *const MIB_TCP6ROW_OWNER_PID).add(i).read_unaligned();
                        (
                            SocketAddr::from((Ipv6Addr::from(r.ucLocalAddr), port(r.dwLocalPort))),
                            SocketAddr::from((
                                Ipv6Addr::from(r.ucRemoteAddr),
                                port(r.dwRemotePort),
                            )),
                            r.dwOwningPid,
                        )
                    }
                })
                .collect()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn the_found_process_is_told_once_and_only_when_local() {
        let told = std::sync::Arc::new(Mutex::new(Vec::new()));
        let into = std::sync::Arc::clone(&told);
        let mut found: Option<Found> = Some(Box::new(move |p: &Process| {
            into.lock().unwrap().push(p.to_string())
        }));
        tell(&mut found, &Err("netlink failed".into()));
        tell(&mut found, &Ok(Peer::Remote));
        tell(&mut found, &Ok(Peer::OtherUser(1001)));
        assert!(found.is_some(), "kept for a later lookup");
        assert!(told.lock().unwrap().is_empty());
        tell(&mut found, &Ok(Peer::Local(synergy())));
        tell(&mut found, &Ok(Peer::Local(synergy())));
        assert!(found.is_none());
        assert_eq!(*told.lock().unwrap(), ["synergy-core[1234]"]);
    }

    fn synergy() -> Process {
        Process {
            pid: 1234,
            name: "synergy-core".into(),
        }
    }

    #[derive(Default)]
    struct FakeRtkit {
        min_nice: i32,
        calls: Vec<(u32, u32, i32)>,
        refuse: HashSet<u32>,
    }

    impl Rtkit for FakeRtkit {
        fn min_nice(&mut self) -> Result<i32, String> {
            Ok(self.min_nice)
        }
        fn raise(&mut self, pid: u32, tid: u32, nice: i32) -> Result<(), String> {
            self.calls.push((pid, tid, nice));
            if self.refuse.contains(&tid) {
                Err("Access denied".into())
            } else {
                Ok(())
            }
        }
    }

    fn rtkit() -> FakeRtkit {
        FakeRtkit {
            min_nice: -15,
            ..FakeRtkit::default()
        }
    }

    #[test]
    fn rate_limit_slides() {
        let t0 = Instant::now();
        let mut l = RateLimit::new(3, WINDOW);
        assert!(l.take(t0));
        assert!(l.take(t0));
        assert!(l.take(t0 + Duration::from_secs(10)));
        assert!(!l.take(t0 + Duration::from_secs(19)));
        assert!(l.take(t0 + WINDOW));
        assert!(l.take(t0 + WINDOW));
        assert!(!l.take(t0 + WINDOW));
        assert!(l.take(t0 + Duration::from_secs(30)));
    }

    #[test]
    fn reads_nice_past_an_odd_name() {
        let stat = "4242 (a) b (c) S 1 4242 4242 0 -1 4194560 100 0 0 0 \
                    5 6 0 0 25 5 13 0 100 0 0";
        assert_eq!(parse_nice(stat), Some(5));
        let stat = "7 (x) S 1 7 7 0 -1 0 0 0 0 0 0 0 0 0 5 -15 1 0";
        assert_eq!(parse_nice(stat), Some(-15));
        assert_eq!(parse_nice("7 (x) S 1"), None);
    }

    #[test]
    fn each_thread_is_asked_for_once() {
        let now = Instant::now();
        let mut l = RateLimit::new(MAX_PER_WINDOW, WINDOW);
        let mut t = Threads::default();
        let mut asked = Vec::new();
        let p = t.pass(&[(12, 0), (10, 0), (11, -15)], -15, now, &mut l, |tid| {
            asked.push(tid);
            Ok(())
        });
        assert_eq!(asked, [10, 12]);
        assert_eq!(
            p,
            Pass {
                threads: 3,
                raised: 3,
                asked: 2,
                waiting: 0,
                refused: None
            }
        );
        // Raised as asked, plus a new thread that started raised: nothing
        // to ask. Then the client puts thread 10 back: not asked again.
        let mut again = Vec::new();
        for list in [
            vec![(10, -15), (11, -15), (12, -15), (13, -15)],
            vec![(10, 0), (11, -15), (12, -15), (13, -15)],
        ] {
            let p = t.pass(&list, -15, now, &mut l, |tid| {
                again.push(tid);
                Ok(())
            });
            assert_eq!(p.asked, 0);
        }
        assert!(again.is_empty(), "asked again for {again:?}");
        // A new thread at nice 0 is asked for.
        let p = t.pass(&[(10, 0), (14, 0)], -15, now, &mut l, |tid| {
            again.push(tid);
            Ok(())
        });
        assert_eq!(again, [14]);
        assert_eq!((p.raised, p.threads), (1, 2));
    }

    #[test]
    fn the_rate_limit_leaves_threads_for_later() {
        let t0 = Instant::now();
        let mut l = RateLimit::new(MAX_PER_WINDOW, WINDOW);
        let mut t = Threads::default();
        let list: Vec<(u32, i32)> = (100..113).map(|tid| (tid, 0)).collect();
        let mut asked = 0;
        let p = t.pass(&list, -15, t0, &mut l, |_| {
            asked += 1;
            Ok(())
        });
        assert_eq!(asked, MAX_PER_WINDOW);
        assert_eq!((p.raised, p.waiting), (12, 1));
        assert_eq!(
            p.line(&synergy(), -15),
            "synergy-core[1234] 12 of 13 threads nice -15 (rtkit), 1 left for later (rtkit rate limit)"
        );
        let mut list = list;
        for t in list.iter_mut().take(12) {
            t.1 = -15;
        }
        let p = t.pass(&list, -15, t0 + EVERY, &mut l, |_| panic!("over the limit"));
        assert_eq!(p.waiting, 1);
        let p = t.pass(&list, -15, t0 + WINDOW, &mut l, |tid| {
            assert_eq!(tid, 112);
            Ok(())
        });
        assert_eq!(p.asked, 1);
        assert_eq!(
            p.line(&synergy(), -15),
            "synergy-core[1234] 13 threads nice -15 (rtkit)"
        );
    }

    #[test]
    fn a_refusal_stops_asking_for_a_window() {
        let t0 = Instant::now();
        let mut l = RateLimit::new(MAX_PER_WINDOW, WINDOW);
        let mut t = Threads::default();
        let list = [(1, 0), (2, 0), (3, 0)];
        let mut asked = Vec::new();
        let p = t.pass(&list, -15, t0, &mut l, |tid| {
            asked.push(tid);
            Err("Access denied".into())
        });
        assert_eq!(asked, [1]);
        assert_eq!((p.raised, p.waiting), (0, 2));
        assert_eq!(
            p.line(&synergy(), -15),
            "unchanged (synergy-core[1234]: rtkit: Access denied)"
        );
        let p = t.pass(&list, -15, t0 + EVERY, &mut l, |_| panic!("quiet"));
        assert_eq!(p.asked, 0);
        // After the window thread 1 gets its second and last try.
        let mut later = || {
            let mut asked = Vec::new();
            t.pass(&list, -15, t0 + WINDOW * 3, &mut l, |tid| {
                asked.push(tid);
                if tid == 1 { Err("no".into()) } else { Ok(()) }
            });
            asked
        };
        assert_eq!(later(), [1]);
        let mut asked = Vec::new();
        t.pass(&list, -15, t0 + WINDOW * 5, &mut l, |tid| {
            asked.push(tid);
            Ok(())
        });
        assert_eq!(asked, [2, 3]);
    }

    #[test]
    fn other_users_and_remote_clients_are_left_alone() {
        let ours = addr("127.0.0.1:24800");
        let mut l = RateLimit::new(MAX_PER_WINDOW, WINDOW);
        for (peer, line) in [
            (
                Peer::OtherUser(1001),
                "unchanged (the client at 127.0.0.1:40000 belongs to uid 1001)",
            ),
            (
                Peer::Remote,
                "unchanged (the client at 127.0.0.1:40000 is not on this machine)",
            ),
        ] {
            let mut r = rtkit();
            let mut c = Client::new(ours, addr("127.0.0.1:40000"));
            let p = peer.clone();
            let got = c.step(
                Instant::now(),
                &mut l,
                &mut r,
                |_, _| Ok(p),
                |_| panic!("threads of a skipped client"),
            );
            assert_eq!(got.as_deref(), Some(line));
            assert!(c.left());
            let got = c.step(
                Instant::now(),
                &mut l,
                &mut r,
                |_, _| panic!("looked up again"),
                |_| panic!("threads of a skipped client"),
            );
            assert_eq!(got, None);
            assert!(r.calls.is_empty());
        }
    }

    #[test]
    fn a_client_is_raised_then_only_new_threads() {
        let t0 = Instant::now();
        let mut l = RateLimit::new(MAX_PER_WINDOW, WINDOW);
        let mut r = rtkit();
        let mut c = Client::new(addr("127.0.0.1:24800"), addr("127.0.0.1:40000"));
        let found = |_, _| Ok(Peer::Local(synergy()));
        let line = c.step(t0, &mut l, &mut r, found, |pid| {
            assert_eq!(pid, 1234);
            Some(vec![(1234, 0), (1235, 0)])
        });
        assert_eq!(
            line.as_deref(),
            Some("synergy-core[1234] 2 threads nice -15 (rtkit)")
        );
        assert_eq!(r.calls, [(1234, 1234, -15), (1234, 1235, -15)]);
        let line = c.step(
            t0 + EVERY,
            &mut l,
            &mut r,
            |_, _| panic!(),
            |_| Some(vec![(1234, -15), (1235, -15)]),
        );
        assert_eq!(line, None);
        let line = c.step(
            t0 + EVERY * 2,
            &mut l,
            &mut r,
            |_, _| panic!(),
            |_| Some(vec![(1234, -15), (1235, -15), (1240, 0)]),
        );
        assert_eq!(
            line.as_deref(),
            Some("synergy-core[1234] 3 threads nice -15 (rtkit)")
        );
        assert_eq!(r.calls.len(), 3);
        let line = c.step(t0 + EVERY * 3, &mut l, &mut r, |_, _| panic!(), |_| None);
        assert_eq!(line, None);
        assert!(c.left());
    }

    #[test]
    fn a_client_that_closed_at_once_does_not_leave_its_line_shown() {
        let t0 = Instant::now();
        let ours = addr("127.0.0.1:24800");
        let mut l = RateLimit::new(MAX_PER_WINDOW, WINDOW);
        let mut r = rtkit();
        let mut stays = Client::new(ours, addr("127.0.0.1:40000"));
        let mut closes = Client::new(ours, addr("127.0.0.1:40002"));
        let mut lines = Shown::new();
        let mut shown = None;
        let raised = stays.step(
            t0,
            &mut l,
            &mut r,
            |_, _| Ok(Peer::Local(synergy())),
            |_| Some(vec![(1234, 0)]),
        );
        let raised = raised.expect("the first pass says what it did");
        assert_eq!(raised, "synergy-core[1234] 1 threads nice -15 (rtkit)");
        lines.logged(0, raised.clone());
        shown = Some(raised.clone()).or(shown);
        let gone = closes.step(t0, &mut l, &mut r, |_, _| Ok(Peer::Remote), |_| panic!());
        let gone = gone.expect("the first pass says what it did");
        lines.logged(1, gone.clone());
        shown = Some(gone).or(shown);
        drop(closes);
        shown = lines.gone(1, shown.as_ref()).or(shown);
        assert_eq!(shown.as_ref(), Some(&raised));
        assert_eq!(lines.gone(0, shown.as_ref()), None, "nobody left to show");
    }

    #[test]
    fn a_client_that_goes_away_unseen_changes_nothing() {
        let mut lines = Shown::new();
        lines.logged(0, "a");
        lines.logged(1, "b");
        lines.logged(0, "c");
        assert_eq!(lines.gone(1, Some(&"c")), None);
        assert_eq!(lines.gone(7, Some(&"c")), None);
        lines.logged(2, "c");
        assert_eq!(lines.gone(2, Some(&"c")), None, "the same line is shown");
        lines.logged(3, "d");
        assert_eq!(lines.gone(3, Some(&"d")), Some("c"));
    }

    #[test]
    fn no_nice_offered_asks_for_nothing() {
        let mut l = RateLimit::new(MAX_PER_WINDOW, WINDOW);
        let mut r = FakeRtkit::default();
        let mut c = Client::new(addr("127.0.0.1:24800"), addr("127.0.0.1:40000"));
        let line = c.step(
            Instant::now(),
            &mut l,
            &mut r,
            |_, _| Ok(Peer::Local(synergy())),
            |_| Some(vec![(1234, 0)]),
        );
        assert_eq!(
            line.as_deref(),
            Some("unchanged (rtkit: MinNiceLevel is 0)")
        );
        assert!(r.calls.is_empty());
    }

    #[test]
    fn a_failed_lookup_is_tried_a_few_times() {
        let mut l = RateLimit::new(MAX_PER_WINDOW, WINDOW);
        let mut r = rtkit();
        let mut c = Client::new(addr("127.0.0.1:24800"), addr("127.0.0.1:40000"));
        for _ in 0..MAX_FINDS {
            assert!(!c.left());
            let line = c.step(
                Instant::now(),
                &mut l,
                &mut r,
                |_, _| Err("gone".into()),
                |_| panic!(),
            );
            assert_eq!(line.as_deref(), Some("unchanged (gone)"));
        }
        assert!(c.left());
    }

    #[test]
    fn the_owner_is_the_far_end() {
        let conns = [
            (addr("127.0.0.1:24800"), addr("127.0.0.1:40000"), 4),
            (addr("127.0.0.1:40000"), addr("127.0.0.1:24800"), 1234),
            (addr("192.0.2.5:35614"), addr("192.0.2.10:24800"), 4),
        ];
        let ours = addr("127.0.0.1:24800");
        assert_eq!(owner_of(&conns, ours, addr("127.0.0.1:40000")), Some(1234));
        assert_eq!(owner_of(&conns, ours, addr("192.0.2.7:40000")), None);
        let mapped = [(
            addr("[::ffff:127.0.0.1]:40000"),
            addr("[::ffff:127.0.0.1]:24800"),
            77,
        )];
        assert_eq!(owner_of(&mapped, ours, addr("127.0.0.1:40000")), Some(77));
    }
}
