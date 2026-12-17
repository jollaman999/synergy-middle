//! Raising the priority of the relay threads: the one that passes what the
//! server sends (moves, clicks, keys) to the client and the one that passes
//! what the client sends back (keep-alives, screen info, clipboard) to the
//! server.
//!
//! The first wakes once per tick. Under CPU load an ordinary thread waits
//! behind others for its turn and the move goes out late. The second wakes
//! only when the client sends something.
//!
//! On Linux each thread is made SCHED_RR through rtkit, the service desktop
//! sound servers use for the same purpose, or failing that given a lower
//! nice value. rtkit only does this for a process whose RLIMIT_RTTIME is at
//! most its RTTimeUSecMax: a realtime thread that runs that long without
//! blocking is stopped by the kernel instead of starving the machine. The
//! relay threads block in `ppoll` between ticks and in `read` between
//! clicks; while bytes come faster than they are handled they never block,
//! so `Breather` makes them sleep a moment every `BREATHE_EVERY`. Should a
//! realtime thread still reach the soft limit, the SIGXCPU the kernel sends
//! there puts it back to ordinary scheduling instead of the process being
//! killed at the hard limit. rtkit sets SCHED_RESET_ON_FORK, so child
//! processes start with ordinary priority.
//!
//! rtkit is asked from a thread of its own, one thread at a time; a relay
//! thread only queues itself and goes on, so a system bus that does not
//! answer does not hold up the relay. rtkit refuses a user more than about
//! 25 requests per 20 s. The relay threads spend at most `MAX_PER_WINDOW`
//! of them, and when rtkit is busy or does not answer, the same thread is
//! asked for again `RETRY_AFTER` later if it still runs.
//!
//! On Windows each thread joins the MMCSS "Games" task at high priority, or
//! failing that gets THREAD_PRIORITY_HIGHEST. Either is undone when the
//! thread ends.
//!
//! On macOS each thread gets the Mach time constraint policy, the realtime
//! class audio threads use: the kernel runs it ahead of ordinary threads as
//! long as it needs no more than its computation time per period, and puts
//! it back to ordinary scheduling for a while when it keeps running past
//! that, so it cannot take the machine. Failing that it gets the
//! user-interactive QoS class. Either ends with the thread.

use std::cell::Cell;
use std::fmt;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::client_priority::RateLimit;

/// Realtime priority asked for; rtkit's MaxRealtimePriority caps it.
pub const PRIORITY: i32 = 10;

/// What happened to a thread's priority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// SCHED_RR at this priority.
    Realtime { priority: u32 },
    /// Ordinary scheduling at this nice value, after realtime was refused.
    Nice { nice: i32, realtime_refused: String },
    /// MMCSS "Games" task at high priority.
    Mmcss,
    /// THREAD_PRIORITY_HIGHEST, after MMCSS was refused.
    Highest { mmcss_refused: String },
    /// The Mach time constraint policy (macOS).
    TimeConstraint,
    /// The user-interactive QoS class, after the time constraint policy
    /// was refused (macOS).
    UserInteractive { time_constraint_refused: String },
    /// Left as it was.
    Unchanged { reason: String },
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Realtime { priority } => write!(f, "realtime (SCHED_RR {priority}, rtkit)"),
            Self::Nice {
                nice,
                realtime_refused,
            } => write!(
                f,
                "nice {nice} (rtkit; realtime refused: {realtime_refused})"
            ),
            Self::Mmcss => write!(f, "MMCSS Games, high"),
            Self::Highest { mmcss_refused } => {
                write!(f, "highest (MMCSS refused: {mmcss_refused})")
            }
            Self::TimeConstraint => write!(f, "realtime (Mach time constraint)"),
            Self::UserInteractive {
                time_constraint_refused,
            } => write!(
                f,
                "QoS user-interactive (time constraint refused: {time_constraint_refused})"
            ),
            Self::Unchanged { reason } => write!(f, "unchanged ({reason})"),
        }
    }
}

static LAST: Mutex<Option<Outcome>> = Mutex::new(None);

/// Raises the calling thread's priority once; later calls on the same
/// thread do nothing. The result is logged when it differs from the last
/// one logged; that of a thread that ended before rtkit answered is not,
/// and when a thread whose result is shown ends, that of a thread still
/// running is shown again (Linux).
pub fn raise_this_thread() {
    thread_local! {
        static DONE: Cell<bool> = const { Cell::new(false) };
    }
    if DONE.with(|d| d.replace(true)) {
        return;
    }
    #[cfg(target_os = "linux")]
    linux::raise();
    #[cfg(windows)]
    report(windows::raise());
    #[cfg(target_os = "macos")]
    report(macos::raise());
}

/// Logs the realtime threads that ran past RLIMIT_RTTIME and were put back
/// to ordinary scheduling. The rtkit thread calls it every second.
pub fn report_overruns() {
    #[cfg(target_os = "linux")]
    linux::report_overruns();
}

/// How long a thread may go without sleeping before `Breather` makes it.
pub const BREATHE_EVERY: Duration = Duration::from_millis(20);

/// How long `Breather` sleeps.
pub const BREATH: Duration = Duration::from_micros(50);

/// Keeps a realtime thread that never runs out of work from running past
/// RLIMIT_RTTIME. A relay thread sleeps whenever it waits for the next
/// tick or the next bytes, but while bytes keep coming faster than it
/// handles them, a clipboard flood say, it never waits. Every
/// `BREATHE_EVERY` the thread looks whether it slept since the last look;
/// if not it sleeps `BREATH`, which starts its realtime budget over.
pub struct Breather {
    #[cfg(target_os = "linux")]
    looked: Instant,
    #[cfg(target_os = "linux")]
    switches: u64,
}

impl Default for Breather {
    fn default() -> Self {
        Self::new()
    }
}

impl Breather {
    pub fn new() -> Self {
        Self {
            #[cfg(target_os = "linux")]
            looked: Instant::now(),
            #[cfg(target_os = "linux")]
            switches: linux::voluntary_switches(),
        }
    }

    /// Call once per round of work. Returns whether it slept.
    pub fn breathe(&mut self) -> bool {
        #[cfg(target_os = "linux")]
        {
            let now = Instant::now();
            if now.saturating_duration_since(self.looked) < BREATHE_EVERY {
                return false;
            }
            let switches = linux::voluntary_switches();
            let slept = switches == self.switches;
            if slept {
                std::thread::sleep(BREATH);
            }
            self.switches = linux::voluntary_switches();
            self.looked = Instant::now();
            slept
        }
        #[cfg(not(target_os = "linux"))]
        false
    }
}

/// The last outcome, from any thread.
pub fn last_outcome() -> Option<Outcome> {
    LAST.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", windows)),
    allow(dead_code)
)]
fn report(o: Outcome) {
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if last.as_ref() != Some(&o) {
        eprintln!("thread priority: {o}");
    }
    *last = Some(o);
}

/// The realtime priority to ask for, `None` when realtime is not offered.
pub fn pick_priority(max: i32) -> Option<u32> {
    (max >= 1).then(|| max.min(PRIORITY) as u32)
}

/// The nice value to ask for, `None` when nothing below 0 is offered.
pub fn pick_nice(min: i32) -> Option<i32> {
    (min < 0).then(|| min.max(-20))
}

/// RLIMIT_RTTIME (soft, hard) in microseconds for a process whose limits are
/// now `cur`, so that the hard limit is at most `max`. Limits are only
/// lowered. The soft limit is half the hard one: the kernel sends SIGXCPU
/// there, which names the cause, rather than going straight to SIGKILL.
pub fn rttime_limits(cur: (u64, u64), max: u64) -> (u64, u64) {
    let hard = cur.1.min(max);
    (cur.0.min(hard / 2), hard)
}

/// Longest one rtkit call may take.
pub const WAIT: Duration = Duration::from_secs(1);

/// How long rtkit is left alone after it said it is busy or did not answer
/// within `WAIT`. It counts a user's requests over 20 s.
pub const RETRY_AFTER: Duration = Duration::from_secs(21);

/// Requests the relay threads may send per `client_priority::WINDOW`. With
/// the client's `client_priority::MAX_PER_WINDOW` this stays below the
/// about 25 rtkit allows a user, leaving some for the sound server.
pub const MAX_PER_WINDOW: usize = 10;

/// Threads waiting to be raised, oldest first, and when rtkit may be asked
/// next. A thread is in it once however often it asks, and leaves it when
/// it ends.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct Asks {
    waiting: Vec<u64>,
    hold_until: Option<Instant>,
    limit: RateLimit,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl Asks {
    pub fn new() -> Self {
        Self {
            waiting: Vec::new(),
            hold_until: None,
            limit: RateLimit::new(MAX_PER_WINDOW, crate::client_priority::WINDOW),
        }
    }

    pub fn add(&mut self, tid: u64) {
        if !self.waiting.contains(&tid) {
            self.waiting.push(tid);
        }
    }

    pub fn ended(&mut self, tid: u64) {
        self.waiting.retain(|&t| t != tid);
    }

    pub fn waiting(&self) -> &[u64] {
        &self.waiting
    }

    /// The thread to ask for at `now`, if rtkit may be asked: not while it
    /// is left alone after a refusal, and not past `MAX_PER_WINDOW`.
    pub fn next(&mut self, now: Instant) -> Option<u64> {
        if self.hold_until.is_some_and(|h| now < h) {
            return None;
        }
        let tid = *self.waiting.first()?;
        self.limit.take(now).then_some(tid)
    }

    /// Takes rtkit's answer `o` for `tid`, which took `took`, and returns
    /// the outcome to report: none when the thread ended meanwhile, as
    /// rtkit then only failed to find it. A busy rtkit, or one that did not
    /// answer in time, is asked for the same thread again `RETRY_AFTER`
    /// later if it still runs; the outcome says so.
    pub fn answered(
        &mut self,
        tid: u64,
        o: Outcome,
        took: Duration,
        now: Instant,
    ) -> Option<Outcome> {
        if !self.waiting.contains(&tid) {
            return None;
        }
        let again = match &o {
            Outcome::Unchanged { reason } => reason.contains("busy") || took >= WAIT,
            _ => false,
        };
        if !again {
            self.ended(tid);
            return Some(o);
        }
        self.hold_until = Some(now + RETRY_AFTER);
        Some(match o {
            Outcome::Unchanged { reason } => Outcome::Unchanged {
                reason: format!("{reason}; asking again in {} s", RETRY_AFTER.as_secs()),
            },
            o => o,
        })
    }
}

impl Default for Asks {
    fn default() -> Self {
        Self::new()
    }
}

/// What rtkit offers.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_priority: i32,
    pub min_nice: i32,
    pub rttime_max_us: i64,
}

/// Tries realtime, then nice. `set_rttime` lowers RLIMIT_RTTIME to at most
/// the given microseconds; `realtime` and `nice` ask rtkit.
pub fn decide(
    limits: Result<Limits, String>,
    set_rttime: impl FnOnce(u64) -> Result<(), String>,
    realtime: impl FnOnce(u32) -> Result<(), String>,
    nice: impl FnOnce(i32) -> Result<(), String>,
) -> Outcome {
    let l = match limits {
        Ok(l) => l,
        Err(e) => return unchanged(e),
    };
    let refused = match pick_priority(l.max_priority) {
        None => format!("MaxRealtimePriority is {}", l.max_priority),
        Some(_) if l.rttime_max_us <= 0 => format!("RTTimeUSecMax is {}", l.rttime_max_us),
        Some(p) => match set_rttime(l.rttime_max_us as u64).and_then(|()| realtime(p)) {
            Ok(()) => return Outcome::Realtime { priority: p },
            // Asking for nice would only be refused the same way and
            // count against the rate limit once more.
            Err(e) if e.contains("busy") => return unchanged(format!("realtime: {e}")),
            Err(e) => e,
        },
    };
    match pick_nice(l.min_nice) {
        None => unchanged(format!(
            "realtime: {refused}; nice: MinNiceLevel is {}",
            l.min_nice
        )),
        Some(n) => match nice(n) {
            Ok(()) => Outcome::Nice {
                nice: n,
                realtime_refused: refused,
            },
            Err(e) => unchanged(format!("realtime: {refused}; nice: {e}")),
        },
    }
}

/// Nominal time between two ticks the time constraint policy is set up for:
/// one tick at 1000 Hz. The policy does not hold the thread to it.
pub const MACH_PERIOD_NS: u64 = 1_000_000;
/// Most CPU time a relay thread takes in one period.
pub const MACH_COMPUTATION_NS: u64 = 200_000;
/// The work of a period is done within this long of its start.
pub const MACH_CONSTRAINT_NS: u64 = 1_000_000;

/// The thread_time_constraint_policy (period, computation, constraint,
/// preemptible) in Mach absolute time units, for a timebase of
/// `numer / denom` nanoseconds per unit.
#[cfg(any(target_os = "macos", test))]
pub fn mach_time_constraint(numer: u32, denom: u32) -> [u32; 4] {
    let units = |ns: u64| {
        let u = u128::from(ns) * u128::from(denom.max(1)) / u128::from(numer.max(1));
        u32::try_from(u).unwrap_or(u32::MAX)
    };
    [
        units(MACH_PERIOD_NS),
        units(MACH_COMPUTATION_NS),
        units(MACH_CONSTRAINT_NS),
        1,
    ]
}

fn unchanged(reason: String) -> Outcome {
    Outcome::Unchanged {
        reason: format!("rtkit: {reason}"),
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::cell::Cell;
    use std::ffi::{c_int, c_long, c_ulong};
    use std::io;
    use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
    use std::sync::{Condvar, Mutex, MutexGuard, Once, OnceLock};
    use std::thread;
    use std::time::{Duration, Instant};

    use zbus::blocking::{Connection, Proxy, connection, proxy};
    use zbus::proxy::CacheProperties;

    use super::{
        Asks, Limits, Outcome, WAIT, decide, last_outcome, report, rttime_limits, unchanged,
    };
    use crate::client_priority::Shown;

    const RTKIT: &str = "org.freedesktop.RealtimeKit1";
    const RTKIT_PATH: &str = "/org/freedesktop/RealtimeKit1";
    /// How often the rtkit thread looks for overruns to log and for a
    /// request it may send again.
    const LOOK_EVERY: Duration = Duration::from_secs(1);
    const RLIMIT_RTTIME: c_int = 15;
    const RUSAGE_THREAD: c_int = 1;
    const SIGXCPU: c_int = 24;
    const SCHED_OTHER: c_int = 0;
    const SCHED_RESET_ON_FORK: c_int = 0x4000_0000;

    #[repr(C)]
    struct Rlimit {
        cur: c_ulong,
        max: c_ulong,
    }

    #[repr(C)]
    struct Rusage {
        utime: [c_long; 2],
        stime: [c_long; 2],
        /// maxrss .. nivcsw; nvcsw is the 13th.
        rest: [c_long; 14],
    }

    #[repr(C)]
    struct SchedParam {
        priority: c_int,
    }

    unsafe extern "C" {
        fn gettid() -> c_int;
        fn getrlimit(resource: c_int, rlim: *mut Rlimit) -> c_int;
        fn setrlimit(resource: c_int, rlim: *const Rlimit) -> c_int;
        fn getrusage(who: c_int, usage: *mut Rusage) -> c_int;
        fn sched_setscheduler(pid: c_int, policy: c_int, param: *const SchedParam) -> c_int;
        fn signal(signum: c_int, handler: usize) -> usize;
        fn __errno_location() -> *mut c_int;
    }

    static ASKS: Mutex<Option<Asks>> = Mutex::new(None);
    static WAKE: Condvar = Condvar::new();
    /// What each thread was reported as last. Taken before `ASKS`, so that
    /// a thread ending and rtkit's answer for it come one after the other.
    static SHOWN: Mutex<Shown<Outcome>> = Mutex::new(Shown::new());

    /// Takes the thread out of the queue when it ends before rtkit got to
    /// it, and when its outcome is the one shown, shows that of a thread
    /// still running instead.
    struct Queued(Cell<Option<u64>>);

    impl Drop for Queued {
        fn drop(&mut self) {
            if let Some(tid) = self.0.get() {
                let mut shown = shown();
                with_asks(|a| a.ended(tid));
                if let Some(o) = shown.gone(tid, last_outcome().as_ref()) {
                    report(o);
                }
            }
        }
    }

    fn shown() -> MutexGuard<'static, Shown<Outcome>> {
        SHOWN.lock().unwrap_or_else(|e| e.into_inner())
    }

    thread_local! {
        static QUEUED: Queued = const { Queued(Cell::new(None)) };
    }

    fn with_asks<T>(f: impl FnOnce(&mut Asks) -> T) -> T {
        let mut a = ASKS.lock().unwrap_or_else(|e| e.into_inner());
        f(a.get_or_insert_with(Asks::new))
    }

    /// Queues the calling thread for the rtkit thread and returns at once:
    /// a system bus that does not answer must not hold up the relay. The
    /// rtkit thread logs what came of it.
    pub fn raise() {
        // SAFETY: gettid has no preconditions.
        let tid = unsafe { gettid() } as u64;
        if !worker_started() {
            report(unchanged("could not start the rtkit thread".into()));
            return;
        }
        QUEUED.with(|q| q.0.set(Some(tid)));
        with_asks(|a| a.add(tid));
        WAKE.notify_one();
    }

    fn worker_started() -> bool {
        static STARTED: OnceLock<bool> = OnceLock::new();
        *STARTED.get_or_init(|| {
            thread::Builder::new()
                .name("rtkit".into())
                .spawn(run)
                .is_ok()
        })
    }

    fn run() {
        let mut bus = None;
        loop {
            report_overruns();
            let next = {
                let mut a = ASKS.lock().unwrap_or_else(|e| e.into_inner());
                match a.get_or_insert_with(Asks::new).next(Instant::now()) {
                    Some(tid) => Some(tid),
                    None => {
                        let _ = WAKE.wait_timeout(a, LOOK_EVERY);
                        None
                    }
                }
            };
            let Some(tid) = next else { continue };
            let started = Instant::now();
            let o = serve(&mut bus, tid);
            let took = started.elapsed();
            let mut shown = shown();
            if let Some(o) = with_asks(|a| a.answered(tid, o, took, Instant::now())) {
                shown.logged(tid, o.clone());
                report(o);
            }
        }
    }

    /// Raises thread `tid`; keeps the bus connection while it works.
    fn serve(bus: &mut Option<Connection>, tid: u64) -> Outcome {
        if bus.is_none() {
            match connection::Builder::system().and_then(|b| b.method_timeout(WAIT).build()) {
                Ok(c) => *bus = Some(c),
                Err(e) => return unchanged(format!("system bus: {e}")),
            }
        }
        let o = with_rtkit(bus.as_ref().expect("set above"), tid);
        if matches!(o, Outcome::Unchanged { .. }) {
            *bus = None;
        }
        o
    }

    fn with_rtkit(conn: &Connection, tid: u64) -> Outcome {
        let rtkit: Proxy = match proxy::Builder::new(conn)
            .destination(RTKIT)
            .and_then(|b| b.path(RTKIT_PATH))
            .and_then(|b| b.interface(RTKIT))
            .map(|b| b.cache_properties(CacheProperties::No))
            .and_then(|b| b.build())
        {
            Ok(p) => p,
            Err(e) => return unchanged(e.to_string()),
        };
        let limits = (|| {
            Ok(Limits {
                max_priority: rtkit.get_property("MaxRealtimePriority")?,
                min_nice: rtkit.get_property("MinNiceLevel")?,
                rttime_max_us: rtkit.get_property("RTTimeUSecMax")?,
            })
        })()
        .map_err(|e: zbus::Error| e.to_string());
        decide(
            limits,
            |max| set_rttime(max).map_err(|e| format!("RLIMIT_RTTIME: {e}")),
            |p| {
                rtkit
                    .call::<_, _, ()>("MakeThreadRealtime", &(tid, p))
                    .map_err(|e| e.to_string())
            },
            |n| {
                rtkit
                    .call::<_, _, ()>("MakeThreadHighPriority", &(tid, n))
                    .map_err(|e| e.to_string())
            },
        )
    }

    /// The soft RLIMIT_RTTIME set, which the handler puts back.
    static SOFT_US: AtomicU64 = AtomicU64::new(u64::MAX);
    /// Threads the handler put back to ordinary scheduling, not logged yet.
    static LOWERED: AtomicU32 = AtomicU32::new(0);
    /// Threads the handler could not put back, not logged yet.
    static NOT_LOWERED: AtomicU32 = AtomicU32::new(0);

    /// Runs on the thread that used up its soft RLIMIT_RTTIME: it goes
    /// back to ordinary scheduling before the hard limit kills the process.
    /// The kernel raised the soft limit by a second when it sent the
    /// signal, which would leave the next overrun no warning; it is put
    /// back. Only system calls and atomics here.
    extern "C" fn on_sigxcpu(_: c_int) {
        // SAFETY: errno is this thread's; it is put back before returning.
        let errno = unsafe { *__errno_location() };
        let p = SchedParam { priority: 0 };
        // SAFETY: plain system call on the calling thread; leaving realtime
        // needs no privilege, and SCHED_RESET_ON_FORK must be kept.
        let lowered = unsafe { sched_setscheduler(0, SCHED_OTHER | SCHED_RESET_ON_FORK, &p) } == 0;
        let soft = SOFT_US.load(Ordering::Relaxed);
        let mut r = Rlimit { cur: 0, max: 0 };
        // SAFETY: r is a valid rlimit; the limit is only lowered.
        unsafe {
            if getrlimit(RLIMIT_RTTIME, &mut r) == 0 && (r.cur as u64) > soft {
                r.cur = soft as c_ulong;
                setrlimit(RLIMIT_RTTIME, &r);
            }
            *__errno_location() = errno;
        }
        if lowered {
            LOWERED.fetch_add(1, Ordering::Relaxed);
        } else {
            NOT_LOWERED.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn install_overrun_handler() {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            // SAFETY: on_sigxcpu only makes system calls and touches atomics.
            unsafe { signal(SIGXCPU, on_sigxcpu as extern "C" fn(c_int) as usize) };
        });
    }

    /// Logs the threads the SIGXCPU handler lowered since the last call.
    pub fn report_overruns() {
        let lowered = LOWERED.swap(0, Ordering::Relaxed);
        let failed = NOT_LOWERED.swap(0, Ordering::Relaxed);
        if lowered > 0 {
            eprintln!(
                "thread priority: {lowered} realtime thread(s) ran past RLIMIT_RTTIME without \
                 sleeping; now ordinary scheduling"
            );
        }
        if failed > 0 {
            eprintln!(
                "thread priority: {failed} realtime thread(s) ran past RLIMIT_RTTIME and could \
                 not leave realtime"
            );
        }
    }

    /// Voluntary context switches of the calling thread.
    pub fn voluntary_switches() -> u64 {
        let mut r = Rusage {
            utime: [0; 2],
            stime: [0; 2],
            rest: [0; 14],
        };
        // SAFETY: r is a valid rusage for the call to fill.
        if unsafe { getrusage(RUSAGE_THREAD, &mut r) } != 0 {
            return 0;
        }
        r.rest[12] as u64
    }

    /// Lowers the process's RLIMIT_RTTIME so that its hard limit is at most
    /// `max` microseconds, with the SIGXCPU handler in place first.
    fn set_rttime(max: u64) -> io::Result<()> {
        let mut r = Rlimit { cur: 0, max: 0 };
        // SAFETY: r is a valid rlimit for the call to fill.
        if unsafe { getrlimit(RLIMIT_RTTIME, &mut r) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let (soft, hard) = rttime_limits((r.cur as u64, r.max as u64), max);
        install_overrun_handler();
        SOFT_US.store(soft, Ordering::Relaxed);
        let new = Rlimit {
            cur: soft as c_ulong,
            max: hard as c_ulong,
        };
        // SAFETY: new is a valid rlimit; limits are only lowered.
        if unsafe { setrlimit(RLIMIT_RTTIME, &new) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(windows)]
mod windows {
    use std::cell::RefCell;
    use std::io;

    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Threading::{
        AVRT_PRIORITY_HIGH, AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
        AvSetMmThreadPriority, GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
        THREAD_PRIORITY_NORMAL,
    };

    use super::Outcome;

    /// Undoes the raise when the thread ends.
    enum Raised {
        Mmcss(HANDLE),
        Highest,
    }

    impl Drop for Raised {
        fn drop(&mut self) {
            // SAFETY: runs on the thread that was raised; the handle came
            // from AvSetMmThreadCharacteristicsW on it.
            unsafe {
                match self {
                    Self::Mmcss(h) => {
                        AvRevertMmThreadCharacteristics(*h);
                    }
                    Self::Highest => {
                        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_NORMAL);
                    }
                }
            }
        }
    }

    thread_local! {
        static RAISED: RefCell<Option<Raised>> = const { RefCell::new(None) };
    }

    pub fn raise() -> Outcome {
        let mmcss = join_games();
        let (raised, outcome) = match mmcss {
            Ok(h) => (Raised::Mmcss(h), Outcome::Mmcss),
            Err(refused) => {
                // SAFETY: GetCurrentThread is a pseudo handle for this thread.
                if unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) } == 0 {
                    let e = io::Error::last_os_error();
                    return Outcome::Unchanged {
                        reason: format!("MMCSS: {refused}; SetThreadPriority: {e}"),
                    };
                }
                (
                    Raised::Highest,
                    Outcome::Highest {
                        mmcss_refused: refused,
                    },
                )
            }
        };
        RAISED.with(|r| *r.borrow_mut() = Some(raised));
        outcome
    }

    /// Joins the MMCSS "Games" task at high priority.
    fn join_games() -> Result<HANDLE, String> {
        let task: Vec<u16> = "Games\0".encode_utf16().collect();
        let mut index = 0u32;
        // SAFETY: task is NUL terminated and outlives the call.
        let h = unsafe { AvSetMmThreadCharacteristicsW(task.as_ptr(), &mut index) };
        if h.is_null() {
            return Err(io::Error::last_os_error().to_string());
        }
        // SAFETY: h was just returned for this thread.
        if unsafe { AvSetMmThreadPriority(h, AVRT_PRIORITY_HIGH) } == 0 {
            let e = io::Error::last_os_error().to_string();
            unsafe { AvRevertMmThreadCharacteristics(h) };
            return Err(format!("AvSetMmThreadPriority: {e}"));
        }
        Ok(h)
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::io;

    use super::{Outcome, mach_time_constraint};

    #[repr(C)]
    struct Timebase {
        numer: u32,
        denom: u32,
    }

    unsafe extern "C" {
        static mach_task_self_: u32;
        fn mach_thread_self() -> u32;
        fn mach_port_deallocate(task: u32, name: u32) -> i32;
        fn mach_timebase_info(info: *mut Timebase) -> i32;
        fn thread_policy_set(thread: u32, flavor: u32, info: *const u32, count: u32) -> i32;
        fn pthread_set_qos_class_self_np(class: u32, relative_priority: i32) -> i32;
    }

    const THREAD_TIME_CONSTRAINT_POLICY: u32 = 2;
    const THREAD_TIME_CONSTRAINT_POLICY_COUNT: u32 = 4;
    const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;

    pub fn raise() -> Outcome {
        let refused = match time_constraint() {
            Ok(()) => return Outcome::TimeConstraint,
            Err(e) => e,
        };
        // SAFETY: plain call on the calling thread.
        let r = unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0) };
        if r == 0 {
            return Outcome::UserInteractive {
                time_constraint_refused: refused,
            };
        }
        Outcome::Unchanged {
            reason: format!(
                "time constraint: {refused}; QoS: {}",
                io::Error::from_raw_os_error(r)
            ),
        }
    }

    fn time_constraint() -> Result<(), String> {
        let mut tb = Timebase { numer: 0, denom: 0 };
        // SAFETY: fills the one struct it is given.
        let kr = unsafe { mach_timebase_info(&mut tb) };
        if kr != 0 || tb.numer == 0 || tb.denom == 0 {
            return Err(format!("mach_timebase_info: kern_return {kr}"));
        }
        let policy = mach_time_constraint(tb.numer, tb.denom);
        // SAFETY: the port names this thread; it is given back below.
        let thread = unsafe { mach_thread_self() };
        // SAFETY: `policy` holds THREAD_TIME_CONSTRAINT_POLICY_COUNT words.
        let kr = unsafe {
            thread_policy_set(
                thread,
                THREAD_TIME_CONSTRAINT_POLICY,
                policy.as_ptr(),
                THREAD_TIME_CONSTRAINT_POLICY_COUNT,
            )
        };
        // SAFETY: gives back the reference mach_thread_self took.
        unsafe { mach_port_deallocate(mach_task_self_, thread) };
        if kr != 0 {
            return Err(format!("thread_policy_set: kern_return {kr}"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RTKIT: Limits = Limits {
        max_priority: 20,
        min_nice: -15,
        rttime_max_us: 200_000,
    };

    #[test]
    fn priority_is_capped_by_rtkit() {
        assert_eq!(pick_priority(20), Some(10));
        assert_eq!(pick_priority(10), Some(10));
        assert_eq!(pick_priority(5), Some(5));
        assert_eq!(pick_priority(1), Some(1));
        assert_eq!(pick_priority(0), None);
        assert_eq!(pick_priority(-1), None);
    }

    #[test]
    fn nice_goes_to_the_lowest_offered() {
        assert_eq!(pick_nice(-15), Some(-15));
        assert_eq!(pick_nice(-1), Some(-1));
        assert_eq!(pick_nice(-40), Some(-20));
        assert_eq!(pick_nice(0), None);
        assert_eq!(pick_nice(5), None);
    }

    #[test]
    fn rttime_is_only_lowered() {
        let inf = u64::MAX;
        assert_eq!(rttime_limits((inf, inf), 200_000), (100_000, 200_000));
        assert_eq!(rttime_limits((50_000, 150_000), 200_000), (50_000, 150_000));
        assert_eq!(rttime_limits((inf, 150_000), 200_000), (75_000, 150_000));
        assert_eq!(rttime_limits((300_000, inf), 200_000), (100_000, 200_000));
    }

    #[test]
    fn realtime_first() {
        let mut rttime = None;
        let o = decide(
            Ok(RTKIT),
            |m| {
                rttime = Some(m);
                Ok(())
            },
            |p| {
                assert_eq!(p, 10);
                Ok(())
            },
            |_| panic!("nice must not be asked for"),
        );
        assert_eq!(o, Outcome::Realtime { priority: 10 });
        assert_eq!(rttime, Some(200_000));
        assert_eq!(o.to_string(), "realtime (SCHED_RR 10, rtkit)");
    }

    #[test]
    fn nice_when_realtime_is_refused() {
        let o = decide(
            Ok(RTKIT),
            |_| Ok(()),
            |_| Err("denied".into()),
            |n| {
                assert_eq!(n, -15);
                Ok(())
            },
        );
        assert_eq!(
            o,
            Outcome::Nice {
                nice: -15,
                realtime_refused: "denied".into()
            }
        );
        assert_eq!(o.to_string(), "nice -15 (rtkit; realtime refused: denied)");
    }

    #[test]
    fn no_realtime_call_when_the_limit_cannot_be_set() {
        let o = decide(
            Ok(RTKIT),
            |_| Err("RLIMIT_RTTIME: no".into()),
            |_| panic!("realtime must not be asked for"),
            |_| Ok(()),
        );
        assert_eq!(
            o,
            Outcome::Nice {
                nice: -15,
                realtime_refused: "RLIMIT_RTTIME: no".into()
            }
        );
    }

    #[test]
    fn nothing_offered_leaves_it_unchanged() {
        let l = Limits {
            max_priority: 0,
            min_nice: 0,
            rttime_max_us: 200_000,
        };
        let o = decide(
            Ok(l),
            |_| panic!("no realtime offered"),
            |_| panic!("no realtime offered"),
            |_| panic!("no nice offered"),
        );
        assert_eq!(
            o.to_string(),
            "unchanged (rtkit: realtime: MaxRealtimePriority is 0; nice: MinNiceLevel is 0)"
        );
    }

    #[test]
    fn both_refused_leaves_it_unchanged() {
        let o = decide(
            Ok(RTKIT),
            |_| Ok(()),
            |_| Err("a".into()),
            |_| Err("b".into()),
        );
        assert_eq!(
            o,
            Outcome::Unchanged {
                reason: "rtkit: realtime: a; nice: b".into()
            }
        );
    }

    #[test]
    fn no_rtkit_leaves_it_unchanged() {
        let o = decide(
            Err("ServiceUnknown".into()),
            |_| panic!(),
            |_| panic!(),
            |_| panic!(),
        );
        assert_eq!(o.to_string(), "unchanged (rtkit: ServiceUnknown)");
    }

    #[test]
    fn a_busy_rtkit_is_not_asked_for_nice_too() {
        let busy = "org.freedesktop.DBus.Error.AccessDenied: Device or resource busy";
        let o = decide(
            Ok(RTKIT),
            |_| Ok(()),
            |_| Err(busy.into()),
            |_| panic!("nice would be refused as busy too"),
        );
        assert_eq!(
            o,
            Outcome::Unchanged {
                reason: format!("rtkit: realtime: {busy}")
            }
        );
    }

    fn busy() -> Outcome {
        unchanged("realtime: Device or resource busy".into())
    }

    #[test]
    fn a_thread_waits_once_and_leaves_when_answered() {
        let t0 = Instant::now();
        let mut a = Asks::new();
        a.add(7);
        a.add(8);
        a.add(7);
        assert_eq!(a.waiting(), [7, 8]);
        assert_eq!(a.next(t0), Some(7));
        let ok = Outcome::Realtime { priority: 10 };
        let ms = Duration::from_millis(3);
        assert_eq!(a.answered(7, ok.clone(), ms, t0), Some(ok));
        assert_eq!(a.waiting(), [8]);
        let denied = unchanged("realtime: denied; nice: denied".into());
        assert_eq!(a.answered(8, denied.clone(), ms, t0), Some(denied));
        assert_eq!(a.next(t0), None);
    }

    #[test]
    fn a_thread_that_ended_is_not_asked_for() {
        let t0 = Instant::now();
        let mut a = Asks::new();
        a.add(7);
        a.add(8);
        a.ended(7);
        assert_eq!(a.next(t0), Some(8));
    }

    #[test]
    fn busy_or_silent_rtkit_is_asked_again_for_the_same_thread_later() {
        let t0 = Instant::now();
        for (o, took) in [
            (busy(), Duration::from_millis(3)),
            (unchanged("no reply".into()), WAIT),
        ] {
            let mut a = Asks::new();
            a.add(7);
            a.add(8);
            assert_eq!(a.next(t0), Some(7));
            let said = a.answered(7, o.clone(), took, t0);
            let Some(Outcome::Unchanged { reason }) = said else {
                panic!("{said:?}")
            };
            assert!(reason.ends_with("; asking again in 21 s"), "{reason}");
            assert_eq!(a.waiting(), [7, 8]);
            assert_eq!(a.next(t0 + RETRY_AFTER - Duration::from_millis(1)), None);
            assert_eq!(a.next(t0 + RETRY_AFTER), Some(7));
        }
    }

    #[test]
    fn a_busy_answer_for_a_thread_that_ended_meanwhile_holds_nothing() {
        let t0 = Instant::now();
        let mut a = Asks::new();
        a.add(7);
        a.add(8);
        assert_eq!(a.next(t0), Some(7));
        a.ended(7);
        assert_eq!(a.answered(7, busy(), Duration::ZERO, t0), None);
        assert_eq!(a.next(t0), Some(8));
    }

    #[test]
    fn the_answer_for_a_thread_that_ended_meanwhile_is_not_reported() {
        let t0 = Instant::now();
        let ms = Duration::from_millis(3);
        let mut a = Asks::new();
        let mut reported = None;
        a.add(7);
        a.add(8);
        assert_eq!(a.next(t0), Some(7));
        let ok = Outcome::Realtime { priority: 10 };
        reported = a.answered(7, ok.clone(), ms, t0).or(reported);
        assert_eq!(a.next(t0), Some(8));
        a.ended(8);
        let gone = unchanged("realtime: No such file or directory".into());
        reported = a.answered(8, gone, ms, t0).or(reported);
        assert_eq!(reported, Some(ok));
        assert!(a.waiting().is_empty());
    }

    #[test]
    fn a_thread_that_ends_after_its_answer_does_not_leave_it_shown() {
        let t0 = Instant::now();
        let ms = Duration::from_millis(3);
        let mut a = Asks::new();
        let mut threads = crate::client_priority::Shown::new();
        let mut reported = None;
        a.add(7);
        a.add(8);
        let ok = Outcome::Realtime { priority: 10 };
        for (tid, o) in [(7, ok.clone()), (8, busy())] {
            assert_eq!(a.next(t0), Some(tid));
            let o = a.answered(tid, o, ms, t0).expect("both still run");
            threads.logged(tid, o.clone());
            reported = Some(o);
        }
        assert_ne!(reported.as_ref(), Some(&ok));
        a.ended(8);
        reported = threads.gone(8, reported.as_ref()).or(reported);
        assert_eq!(reported, Some(ok));
    }

    #[test]
    fn requests_stay_within_their_share_of_the_rate_limit() {
        let t0 = Instant::now();
        let mut a = Asks::new();
        let ok = Outcome::Realtime { priority: 10 };
        for tid in 0..30 {
            a.add(tid);
        }
        let mut asked = Vec::new();
        while let Some(tid) = a.next(t0) {
            asked.push(tid);
            a.answered(tid, ok.clone(), Duration::ZERO, t0);
        }
        assert_eq!(asked, (0..MAX_PER_WINDOW as u64).collect::<Vec<_>>());
        let later = t0 + crate::client_priority::WINDOW;
        assert_eq!(a.next(later), Some(MAX_PER_WINDOW as u64));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn breather_sleeps_only_a_thread_that_never_sleeps() {
        let run = |sleeps: bool| {
            std::thread::spawn(move || {
                let mut b = Breather::new();
                let t0 = Instant::now();
                let mut breaths = 0;
                while t0.elapsed() < BREATHE_EVERY * 5 {
                    if sleeps {
                        std::thread::sleep(Duration::from_micros(200));
                    }
                    breaths += u32::from(b.breathe());
                }
                breaths
            })
            .join()
            .unwrap()
        };
        assert_eq!(run(true), 0);
        let busy = run(false);
        assert!((3..=5).contains(&busy), "{busy}");
    }

    #[test]
    fn mach_policy_is_in_timebase_units() {
        // Intel Macs count nanoseconds; Apple silicon 24 MHz ticks, 125/3 ns each.
        assert_eq!(
            mach_time_constraint(1, 1),
            [1_000_000, 200_000, 1_000_000, 1]
        );
        assert_eq!(mach_time_constraint(125, 3), [24_000, 4_800, 24_000, 1]);
        assert_eq!(mach_time_constraint(1, u32::MAX)[0], u32::MAX);
        assert_eq!(
            Outcome::TimeConstraint.to_string(),
            "realtime (Mach time constraint)"
        );
        assert_eq!(
            Outcome::UserInteractive {
                time_constraint_refused: "kern_return 4".into()
            }
            .to_string(),
            "QoS user-interactive (time constraint refused: kern_return 4)"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_thread_gets_the_time_constraint_policy() {
        let o = std::thread::spawn(macos::raise).join().unwrap();
        assert_eq!(o, Outcome::TimeConstraint);
    }

    #[test]
    fn no_rttime_limit_means_no_realtime() {
        let l = Limits {
            rttime_max_us: 0,
            ..RTKIT
        };
        let o = decide(Ok(l), |_| panic!(), |_| panic!(), |_| Ok(()));
        assert_eq!(
            o,
            Outcome::Nice {
                nice: -15,
                realtime_refused: "RTTimeUSecMax is 0".into()
            }
        );
    }
}
