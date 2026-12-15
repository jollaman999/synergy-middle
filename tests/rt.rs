#![cfg(target_os = "linux")]

use std::ffi::c_int;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::sync::{mpsc, mpsc::Receiver};
use std::thread;
use std::time::{Duration, Instant};

use synergy_middle::frame::abs_move;
use synergy_middle::relay;
use synergy_middle::rt::{self, Outcome};

const SCHED_OTHER: c_int = 0;
const SCHED_RR: c_int = 2;
const SCHED_RESET_ON_FORK: c_int = 0x4000_0000;

#[repr(C)]
struct SchedParam {
    priority: c_int,
}

unsafe extern "C" {
    fn gettid() -> c_int;
    fn sched_getscheduler(pid: c_int) -> c_int;
    fn sched_getparam(pid: c_int, param: *mut SchedParam) -> c_int;
    fn getpriority(which: c_int, who: c_int) -> c_int;
}

/// The tests count the realtime threads of this process; one at a time.
fn serial() -> MutexGuard<'static, ()> {
    static SERIAL: Mutex<()> = Mutex::new(());
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

/// Waits at most 3 s for thread `tid` to become realtime.
fn becomes_realtime(tid: c_int) -> bool {
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(3) {
        if realtime_threads().contains(&tid) {
            return true;
        }
        thread::sleep(Duration::from_millis(5));
    }
    false
}

/// "Max realtime timeout" soft and hard limits of this process.
fn rttime_limits() -> String {
    let limits = std::fs::read_to_string("/proc/self/limits").unwrap();
    let line = limits
        .lines()
        .find(|l| l.starts_with("Max realtime timeout"))
        .unwrap();
    line.split_whitespace()
        .skip(3)
        .take(2)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Waits, at most 25 s, until rtkit takes requests from this user again.
/// Its limit (about 25 per 20 s) is shared by every process of the user,
/// and the tests before this one may have used it up. The probe asks for
/// nice 0 for the calling thread.
fn wait_for_rtkit() {
    const RTKIT: &str = "org.freedesktop.RealtimeKit1";
    let Ok(bus) = zbus::blocking::Connection::system() else {
        return;
    };
    // SAFETY: gettid has no preconditions.
    let tid = unsafe { gettid() } as u64;
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(25) {
        let r = bus.call_method(
            Some(RTKIT),
            "/org/freedesktop/RealtimeKit1",
            Some(RTKIT),
            "MakeThreadHighPriority",
            &(tid, 0i32),
        );
        match r {
            Err(e) if e.to_string().contains("busy") => thread::sleep(Duration::from_secs(1)),
            _ => break,
        }
    }
    if t0.elapsed() > Duration::from_secs(1) {
        println!("waited {:?} for rtkit's rate limit", t0.elapsed());
    }
}

/// Threads of this process under SCHED_RR.
fn realtime_threads() -> Vec<c_int> {
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        // SAFETY: plain syscall on a thread id of this process.
        .filter(|&t| unsafe { sched_getscheduler(t) } & !SCHED_RESET_ON_FORK == SCHED_RR)
        .collect()
}

/// utime + stime of thread `tid` of this process, in clock ticks.
fn cpu_ticks(tid: c_int) -> u64 {
    let stat = std::fs::read_to_string(format!("/proc/self/task/{tid}/stat")).unwrap();
    let rest = stat.rsplit_once(')').unwrap().1;
    let f: Vec<&str> = rest.split_whitespace().collect();
    f[11].parse::<u64>().unwrap() + f[12].parse::<u64>().unwrap()
}

/// Sends moves every `every` until `until`.
fn flood(server: &mut TcpStream, every: Duration, until: Instant) {
    let mut i: i16 = 0;
    let mut next = Instant::now();
    while Instant::now() < until {
        i = i.wrapping_add(1);
        server.write_all(&abs_move(i, i)).unwrap();
        next += every;
        if let Some(d) = next.checked_duration_since(Instant::now()) {
            thread::sleep(d);
        }
    }
}

#[test]
fn relay_thread_runs_realtime_and_survives_moves() {
    let _serial = serial();
    wait_for_rtkit();
    let server_l = TcpListener::bind("127.0.0.1:0").unwrap();
    let relay_l = TcpListener::bind("127.0.0.1:0").unwrap();
    let upstream = server_l.local_addr().unwrap();
    let relay_addr = relay_l.local_addr().unwrap();
    let interval_us = Arc::new(AtomicU64::new(1000));
    let iv = Arc::clone(&interval_us);
    let (tid_tx, tid_rx) = mpsc::channel();
    let relay_thread = thread::spawn(move || {
        // SAFETY: gettid has no preconditions.
        tid_tx.send(unsafe { gettid() }).unwrap();
        let (c, _) = relay_l.accept().unwrap();
        let s = relay::connect(upstream).unwrap();
        relay::serve(
            c,
            s,
            iv,
            Arc::new(AtomicU32::new(0)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicBool::new(true)),
        )
    });
    let tid = tid_rx.recv().unwrap();
    let mut client = TcpStream::connect(relay_addr).unwrap();
    let (mut server, _) = server_l.accept().unwrap();

    let reader = thread::spawn(move || {
        let mut buf = [0u8; 4096];
        let mut got = 0usize;
        while let Ok(n) = client.read(&mut buf) {
            if n == 0 {
                break;
            }
            got += n;
        }
        got
    });

    let t0 = Instant::now();
    let outcome = loop {
        if let Some(o) = rt::last_outcome() {
            break o;
        }
        assert!(t0.elapsed() < Duration::from_secs(3), "no outcome");
        thread::sleep(Duration::from_millis(5));
    };
    println!("thread priority: {outcome}");

    let mut upward = None;
    match &outcome {
        Outcome::Realtime { priority } => {
            // Both relay threads ask; the outcome seen may be either's.
            let t0 = Instant::now();
            let up = loop {
                let others = realtime_threads()
                    .into_iter()
                    .filter(|&t| t != tid)
                    .collect::<Vec<_>>();
                if !others.is_empty() && realtime_threads().contains(&tid) {
                    assert_eq!(others.len(), 1, "realtime threads {others:?}");
                    break others[0];
                }
                // rtkit refuses past its per-user burst limit, which the
                // tests before this one may have used up; the relay asks
                // again 21 s later (rt::RETRY_AFTER).
                assert!(
                    t0.elapsed() < Duration::from_secs(25),
                    "relay {tid} and one more thread should be realtime: {:?}",
                    realtime_threads()
                );
                thread::sleep(Duration::from_millis(5));
            };
            println!("upward thread {up} is realtime too");
            upward = Some((up, cpu_ticks(up)));
            // SAFETY: plain syscalls on a thread of this process.
            let policy = unsafe { sched_getscheduler(tid) };
            assert_eq!(
                policy & !SCHED_RESET_ON_FORK,
                SCHED_RR,
                "policy {policy:#x}"
            );
            assert_ne!(policy & SCHED_RESET_ON_FORK, 0, "children would inherit");
            let mut p = SchedParam { priority: 0 };
            assert_eq!(unsafe { sched_getparam(tid, &mut p) }, 0);
            assert_eq!(p.priority as u32, *priority);
            assert!(*priority >= 1 && *priority <= rt::PRIORITY as u32);
            let limits = rttime_limits();
            assert_ne!(limits, "unlimited unlimited", "RLIMIT_RTTIME not set");
            println!("RLIMIT_RTTIME {limits}");
        }
        Outcome::Nice { nice, .. } => {
            // SAFETY: PRIO_PROCESS with a thread id reads that thread.
            assert_eq!(unsafe { getpriority(0, tid) }, *nice);
            println!("realtime refused; checked nice only");
        }
        Outcome::Unchanged { reason } => {
            println!("skipped: rtkit did not raise the relay thread ({reason})");
        }
        other => panic!("unexpected outcome on Linux: {other:?}"),
    }

    // A realtime thread that never blocks gets SIGXCPU once RLIMIT_RTTIME
    // runs out; moves at 1000 Hz and then 2000 Hz must not get it there.
    flood(
        &mut server,
        Duration::from_micros(300),
        Instant::now() + Duration::from_millis(3200),
    );
    interval_us.store(500, Ordering::Relaxed);
    flood(
        &mut server,
        Duration::from_micros(150),
        Instant::now() + Duration::from_millis(3200),
    );
    // The client sent nothing; the upward thread slept in read throughout.
    if let Some((up, before)) = upward {
        let used = cpu_ticks(up) - before;
        assert!(used <= 2, "upward thread used {used} ticks while idle");
    }
    drop(server);
    let stats = relay_thread.join().unwrap().unwrap();
    assert!(reader.join().unwrap() > 0);
    assert!(stats.sent > 3000, "sent {}", stats.sent);
}

/// A relay whose server never stops sending, with the relay thread's id.
fn flooded_relay() -> (
    thread::JoinHandle<std::io::Result<relay::Stats>>,
    c_int,
    TcpStream,
    thread::JoinHandle<usize>,
) {
    let server_l = TcpListener::bind("127.0.0.1:0").unwrap();
    let relay_l = TcpListener::bind("127.0.0.1:0").unwrap();
    let upstream = server_l.local_addr().unwrap();
    let relay_addr = relay_l.local_addr().unwrap();
    let (tid_tx, tid_rx): (_, Receiver<c_int>) = mpsc::channel();
    let relay_thread = thread::spawn(move || {
        // SAFETY: gettid has no preconditions.
        tid_tx.send(unsafe { gettid() }).unwrap();
        let (c, _) = relay_l.accept().unwrap();
        let s = relay::connect(upstream).unwrap();
        relay::serve(
            c,
            s,
            Arc::new(AtomicU64::new(125)),
            Arc::new(AtomicU32::new(8000)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicBool::new(true)),
        )
    });
    let tid = tid_rx.recv().unwrap();
    let mut client = TcpStream::connect(relay_addr).unwrap();
    let (server, _) = server_l.accept().unwrap();
    let reader = thread::spawn(move || {
        let mut buf = vec![0u8; 1 << 16];
        let mut got = 0;
        while let Ok(n) = client.read(&mut buf) {
            if n == 0 {
                break;
            }
            got += n;
        }
        got
    });
    (relay_thread, tid, server, reader)
}

#[test]
fn a_flooded_relay_thread_stays_realtime_and_alive() {
    let _serial = serial();
    wait_for_rtkit();
    let (relay_thread, tid, mut server, reader) = flooded_relay();
    if !becomes_realtime(tid) {
        println!("skipped: the relay thread did not become realtime");
        return;
    }
    // Moves back to back for 1 s, five times the hard RLIMIT_RTTIME: the
    // relay thread never has to wait for bytes and must sleep by itself.
    let chunk: Vec<u8> = (0..4096).flat_map(|i| abs_move(i, i)).collect();
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(1) {
        server.write_all(&chunk).unwrap();
    }
    assert!(realtime_threads().contains(&tid), "relay thread lowered");
    drop(server);
    let stats = relay_thread.join().unwrap().unwrap();
    assert!(reader.join().unwrap() > 0);
    assert!(stats.received > 100_000, "received {}", stats.received);
}

#[test]
fn a_realtime_thread_that_never_sleeps_is_lowered_not_killed() {
    let _serial = serial();
    wait_for_rtkit();
    let spinner = thread::spawn(|| {
        rt::raise_this_thread();
        // SAFETY: gettid has no preconditions.
        let tid = unsafe { gettid() };
        if !becomes_realtime(tid) {
            return None;
        }
        let limits = rttime_limits();
        // Twice the hard limit without sleeping.
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_millis(400) {
            std::hint::spin_loop();
        }
        // SAFETY: plain syscall on this thread.
        Some((limits, unsafe { sched_getscheduler(0) }))
    });
    let Some((limits, policy)) = spinner.join().unwrap() else {
        println!("skipped: the thread did not become realtime");
        return;
    };
    assert_eq!(policy & !SCHED_RESET_ON_FORK, SCHED_OTHER, "{policy:#x}");
    assert_ne!(policy & SCHED_RESET_ON_FORK, 0, "{policy:#x}");
    assert_eq!(rttime_limits(), limits, "the soft limit is put back");
}
