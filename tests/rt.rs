#![cfg(target_os = "linux")]

use std::ffi::c_int;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use synergy_middle::frame::abs_move;
use synergy_middle::relay;
use synergy_middle::rt::{self, Outcome};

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

    match &outcome {
        Outcome::Realtime { priority } => {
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
    drop(server);
    let stats = relay_thread.join().unwrap().unwrap();
    assert!(reader.join().unwrap() > 0);
    assert!(stats.sent > 3000, "sent {}", stats.sent);
}
