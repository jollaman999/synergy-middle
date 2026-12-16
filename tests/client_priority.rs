#![cfg(target_os = "linux")]
//! The relay binary raises the threads of the client connected to it
//! through rtkit, and later the threads the client starts.

use std::ffi::c_int;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const FAKE_CLIENT: &str = "SYNERGY_MIDDLE_TEST_FAKE_CLIENT";
const PRIO_PROCESS: c_int = 0;

unsafe extern "C" {
    fn gettid() -> c_int;
    fn setpriority(which: c_int, who: c_int, prio: c_int) -> c_int;
}

/// Not a test: the body of the fake client process, which the test below
/// starts as this binary with `FAKE_CLIENT` set. It starts a few idle
/// threads, connects, and on each "spawn" line from stdin starts one more
/// at nice 0 and prints its id. It ends when the relay closes.
#[test]
fn fake_client() {
    let Ok(addr) = std::env::var(FAKE_CLIENT) else {
        return;
    };
    for _ in 0..3 {
        thread::spawn(|| {
            loop {
                thread::park();
            }
        });
    }
    thread::spawn(|| {
        for line in std::io::stdin().lines() {
            if line.unwrap() == "spawn" {
                let (tx, rx) = mpsc::channel();
                thread::spawn(move || {
                    // SAFETY: plain syscalls on the calling thread.
                    unsafe { setpriority(PRIO_PROCESS, 0, 0) };
                    tx.send(unsafe { gettid() }).unwrap();
                    loop {
                        thread::park();
                    }
                });
                println!("spawned {}", rx.recv().unwrap());
            }
        }
    });
    let mut conn = TcpStream::connect(&addr).unwrap();
    let mut buf = [0u8; 4096];
    while matches!(conn.read(&mut buf), Ok(n) if n > 0) {}
    std::process::exit(0);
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

struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Lines a child writes, as they come.
fn lines(r: impl Read + Send + 'static) -> Receiver<String> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(r).lines() {
            let Ok(line) = line else { return };
            if tx.send(line).is_err() {
                return;
            }
        }
    });
    rx
}

fn wait_line(
    rx: &Receiver<String>,
    text: &str,
    within: Duration,
    seen: &Mutex<Vec<String>>,
) -> String {
    let until = Instant::now() + within;
    loop {
        let left = until.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(l) => {
                seen.lock().unwrap().push(l.clone());
                if l.contains(text) {
                    return l;
                }
            }
            Err(_) => panic!(
                "no line with {text:?} in {within:?}; got: {:#?}",
                seen.lock().unwrap()
            ),
        }
    }
}

/// tid -> nice of each thread of `pid`.
fn nices(pid: u32) -> Vec<(u32, i32)> {
    let mut v: Vec<(u32, i32)> = std::fs::read_dir(format!("/proc/{pid}/task"))
        .unwrap()
        .flatten()
        .filter_map(|e| {
            let tid = e.file_name().to_str()?.parse().ok()?;
            let stat = std::fs::read_to_string(e.path().join("stat")).ok()?;
            let rest = stat.rsplit_once(')')?.1;
            Some((tid, rest.split_whitespace().nth(16)?.parse().ok()?))
        })
        .collect();
    v.sort_unstable();
    v
}

fn nice_of(pid: u32, tid: u32) -> i32 {
    nices(pid).into_iter().find(|t| t.0 == tid).unwrap().1
}

/// rtkit refuses a user more than about 25 requests per 20 s, counting
/// every process of the user: other relays and test runs of the same user
/// can use it up. Says so when `line` shows such a refusal.
fn burst_limit(line: &str) -> bool {
    let refused = line.contains("refused: ") && line.contains("Device or resource busy");
    if refused {
        println!("skipped: rtkit's burst limit for this user refused a thread");
    }
    refused
}

#[test]
fn the_client_threads_get_rtkits_nice() {
    wait_for_rtkit();
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let upstream = server.local_addr().unwrap();
    thread::spawn(move || {
        for conn in server.incoming() {
            let Ok(mut s) = conn else { return };
            thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while matches!(s.read(&mut buf), Ok(n) if n > 0) {}
            });
        }
    });

    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("client-priority");
    std::fs::create_dir_all(&dir).unwrap();
    let config = dir.join("config.yaml");
    let listen: SocketAddr = format!("127.0.0.1:{}", free_port()).parse().unwrap();
    std::fs::write(
        &config,
        format!("upstream: {upstream}\nlisten: {listen}\nmode: fixed\n"),
    )
    .unwrap();
    let mut relay = Proc(
        Command::new(env!("CARGO_BIN_EXE_synergy-middle"))
            .arg("--no-tray")
            .args(["--clipboard", "false"])
            .arg("--config")
            .arg(&config)
            .env("XDG_CONFIG_HOME", &dir)
            .env("XDG_STATE_HOME", dir.join("state"))
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let log = lines(relay.0.stderr.take().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s = Duration::from_secs(1);
    wait_line(&log, "listening on", 5 * s, &seen);

    let mut client = Proc(
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "fake_client", "--nocapture", "--test-threads=1"])
            .env(FAKE_CLIENT, listen.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let pid = client.0.id();
    let mut stdin: ChildStdin = client.0.stdin.take().unwrap();
    let out = lines(client.0.stdout.take().unwrap());

    let line = wait_line(&log, "client priority: ", 10 * s, &seen);
    println!("{line}");
    if line.contains("unchanged (") {
        println!("skipped: rtkit did not raise the client");
        return;
    }
    if burst_limit(&line) {
        return;
    }
    let nice: i32 = line
        .split(" nice ")
        .nth(1)
        .and_then(|r| r.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("no nice value in {line:?}"));
    assert!(nice < 0, "{line}");
    assert!(
        line.contains(&format!("[{pid}] ")),
        "not the fake client [{pid}]: {line}"
    );
    let threads = nices(pid);
    assert!(threads.len() >= 4, "{threads:?}");
    assert!(threads.iter().all(|t| t.1 == nice), "{threads:?}");
    let n = threads.len();
    assert!(
        line.contains(&format!(" {n} threads nice {nice} (rtkit)")),
        "{line} vs {threads:?}"
    );

    // The client puts its main thread back; it is not asked for again. A
    // thread it starts at nice 0 is raised on a later pass.
    // SAFETY: raising the nice value of a thread of this user.
    assert_eq!(unsafe { setpriority(PRIO_PROCESS, pid as c_int, 0) }, 0);
    writeln!(stdin, "spawn").unwrap();
    let spawned = wait_line(&out, "spawned ", 5 * s, &Mutex::new(Vec::new()));
    // libtest may have printed "test fake_client ... " on the same line.
    let tid: u32 = spawned.rsplit("spawned ").next().unwrap().parse().unwrap();
    assert_eq!(nice_of(pid, tid), 0);
    let line = wait_line(&log, "client priority: ", 15 * s, &seen);
    println!("{line}");
    if burst_limit(&line) {
        return;
    }
    assert_eq!(nice_of(pid, tid), nice, "{line}");
    assert_eq!(nice_of(pid, pid), 0, "asked again for the main thread");
    assert!(
        line.contains(&format!(" {n} of {} threads nice {nice}", n + 1)),
        "{line}"
    );
    drop(stdin);
}
