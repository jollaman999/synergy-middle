//! Raising the priority of the relay threads: the one that sends moves to
//! the client and the one that copies the client's clicks and keys to the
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
//! clicks. rtkit sets SCHED_RESET_ON_FORK, so child processes start with
//! ordinary priority.
//!
//! On Windows each thread joins the MMCSS "Games" task at high priority, or
//! failing that gets THREAD_PRIORITY_HIGHEST. Either is undone when the
//! thread ends.

use std::cell::Cell;
use std::fmt;
use std::sync::Mutex;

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
            Self::Unchanged { reason } => write!(f, "unchanged ({reason})"),
        }
    }
}

static LAST: Mutex<Option<Outcome>> = Mutex::new(None);

/// Raises the calling thread's priority once; later calls on the same
/// thread do nothing. The result is logged when it differs from the last
/// one logged.
pub fn raise_this_thread() {
    thread_local! {
        static DONE: Cell<bool> = const { Cell::new(false) };
    }
    if DONE.with(|d| d.replace(true)) {
        return;
    }
    #[cfg(target_os = "linux")]
    report(linux::raise());
    #[cfg(windows)]
    report(windows::raise());
}

/// The last outcome, from any thread.
pub fn last_outcome() -> Option<Outcome> {
    LAST.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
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

fn unchanged(reason: String) -> Outcome {
    Outcome::Unchanged {
        reason: format!("rtkit: {reason}"),
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::{c_int, c_ulong};
    use std::io;
    use std::sync::OnceLock;
    use std::sync::mpsc::{self, Sender};
    use std::thread;
    use std::time::Duration;

    use zbus::blocking::{Connection, Proxy, connection, proxy};
    use zbus::proxy::CacheProperties;

    use super::{Limits, Outcome, decide, rttime_limits, unchanged};

    const RTKIT: &str = "org.freedesktop.RealtimeKit1";
    const RTKIT_PATH: &str = "/org/freedesktop/RealtimeKit1";
    /// Longest a relay thread waits for rtkit before going on unchanged.
    const WAIT: Duration = Duration::from_secs(1);
    const RLIMIT_RTTIME: c_int = 15;

    #[repr(C)]
    struct Rlimit {
        cur: c_ulong,
        max: c_ulong,
    }

    unsafe extern "C" {
        fn gettid() -> c_int;
        fn getrlimit(resource: c_int, rlim: *mut Rlimit) -> c_int;
        fn setrlimit(resource: c_int, rlim: *const Rlimit) -> c_int;
    }

    struct Request {
        tid: u64,
        reply: Sender<Outcome>,
    }

    /// Asks the rtkit thread to raise the calling thread and waits at most
    /// `WAIT`. The system bus is reached from a thread of its own so that a
    /// bus that does not answer only delays the relay by `WAIT`.
    pub fn raise() -> Outcome {
        // SAFETY: gettid has no preconditions.
        let tid = unsafe { gettid() } as u64;
        let Some(worker) = worker() else {
            return unchanged("could not start the rtkit thread".into());
        };
        let (reply, answer) = mpsc::channel();
        if worker.send(Request { tid, reply }).is_err() {
            return unchanged("the rtkit thread has ended".into());
        }
        answer
            .recv_timeout(WAIT)
            .unwrap_or_else(|_| unchanged(format!("no answer within {} s", WAIT.as_secs())))
    }

    fn worker() -> Option<&'static Sender<Request>> {
        static WORKER: OnceLock<Option<Sender<Request>>> = OnceLock::new();
        WORKER
            .get_or_init(|| {
                let (tx, rx) = mpsc::channel::<Request>();
                thread::Builder::new()
                    .name("rtkit".into())
                    .spawn(move || {
                        let mut bus = None;
                        for req in rx {
                            let o = serve(&mut bus, req.tid);
                            if let Err(late) = req.reply.send(o) {
                                // The relay thread stopped waiting; still say
                                // what became of it.
                                super::report(late.0);
                            }
                        }
                    })
                    .ok()
                    .map(|_| tx)
            })
            .as_ref()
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

    /// Lowers the process's RLIMIT_RTTIME so that its hard limit is at most
    /// `max` microseconds.
    fn set_rttime(max: u64) -> io::Result<()> {
        let mut r = Rlimit { cur: 0, max: 0 };
        // SAFETY: r is a valid rlimit for the call to fill.
        if unsafe { getrlimit(RLIMIT_RTTIME, &mut r) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let (soft, hard) = rttime_limits((r.cur as u64, r.max as u64), max);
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
