//! `--trace FILE` records timing only, and nothing is written without it.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use synergy_middle::frame::{FrameBuf, abs_move, encode, is_abs_move};
use synergy_middle::trace::FIELDS;

/// Clipboard text and key data the server sends; none of it may show up.
const SECRET: &[u8] = b"hunter2-clipboard";

/// A fake server: bursts of moves with a key press and a clipboard chunk
/// in between.
fn server() -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    thread::spawn(move || {
        for conn in l.incoming() {
            let Ok(mut s) = conn else { return };
            thread::spawn(move || {
                // On a macOS runner a 0.7 ms sleep of an ordinary thread
                // took 3.5 ms (median), too slow for the moves counted
                // below; the relay's own priority makes it keep time.
                #[cfg(target_os = "macos")]
                synergy_middle::wait::precise_timers();
                let _ = s.set_nodelay(true);
                let mut key = b"DKDN".to_vec();
                key.extend_from_slice(&[0, 0x61, 0, 0, 0, 0x1e]);
                let mut clip = b"DCLP".to_vec();
                clip.extend_from_slice(SECRET);
                for i in 0u32.. {
                    let mut burst = Vec::new();
                    for k in 0..3 {
                        let v = ((i * 3 + k) % 1000) as i16;
                        burst.extend(abs_move(v, v));
                    }
                    if i % 50 == 0 {
                        burst.extend(encode(&key));
                        burst.extend(encode(&clip));
                    }
                    if s.write_all(&burst).is_err() {
                        return;
                    }
                    thread::sleep(Duration::from_micros(700));
                }
            });
        }
    });
    addr
}

fn client(addr: SocketAddr) -> Arc<AtomicU64> {
    let mut s = TcpStream::connect(addr).unwrap();
    let moves = Arc::new(AtomicU64::new(0));
    let m = Arc::clone(&moves);
    thread::spawn(move || {
        let mut fb = FrameBuf::new();
        let mut buf = [0u8; 4096];
        loop {
            match s.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => fb.extend(&buf[..n]),
            }
            while let Ok(Some(f)) = fb.next_frame() {
                if is_abs_move(&f) {
                    m.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    });
    moves
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct Relay {
    child: Child,
    lines: Arc<Mutex<Vec<String>>>,
}

impl Drop for Relay {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("trace-{name}"));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn start(dir: &Path, upstream: SocketAddr, port: u16, args: &[&str]) -> Relay {
    let config = dir.join("config.yaml");
    std::fs::write(
        &config,
        format!("upstream: {upstream}\nlisten: 127.0.0.1:{port}\nmode: fixed\npolling_rate: 250\n"),
    )
    .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_synergy-middle"))
        .arg("--no-tray")
        .arg("--config")
        .arg(&config)
        .args(["--clipboard", "false"])
        .args(args)
        .env("XDG_CONFIG_HOME", dir)
        .env("APPDATA", dir)
        .env("XDG_STATE_HOME", dir.join("state"))
        .env("LOCALAPPDATA", dir.join("state"))
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let lines = Arc::new(Mutex::new(Vec::new()));
    let out = Arc::clone(&lines);
    let stderr = child.stderr.take().unwrap();
    thread::spawn(move || {
        for line in BufReader::new(stderr).lines() {
            let Ok(line) = line else { return };
            out.lock().unwrap().push(line);
        }
    });
    let relay = Relay { child, lines };
    let until = Instant::now() + Duration::from_secs(5);
    while !relay.has_line("listening on") {
        assert!(Instant::now() < until, "relay did not start");
        thread::sleep(Duration::from_millis(10));
    }
    relay
}

impl Relay {
    fn has_line(&self, text: &str) -> bool {
        self.lines.lock().unwrap().iter().any(|l| l.contains(text))
    }

    /// Waits up to 2 s for a log line: some lines come after "listening on".
    fn wait_line(&self, text: &str) -> bool {
        let until = Instant::now() + Duration::from_secs(2);
        while !self.has_line(text) {
            if Instant::now() >= until {
                return false;
            }
            thread::sleep(Duration::from_millis(10));
        }
        true
    }
}

/// Relays moves for `secs` seconds and returns how many the client got.
fn relay_moves(port: u16, secs: f64) -> u64 {
    let moves = client(([127, 0, 0, 1], port).into());
    thread::sleep(Duration::from_secs_f64(secs));
    let n = moves.load(Ordering::Relaxed);
    assert!(n > 0, "no moves arrived");
    n
}

#[test]
fn trace_has_timing_and_no_content() {
    let d = dir("on");
    let file = d.join("out").join("t.tsv");
    let port = free_port();
    let relay = start(&d, server(), port, &["--trace", file.to_str().unwrap()]);
    let shown = std::path::absolute(&file).unwrap();
    assert!(
        relay.wait_line(&format!("trace: recording to {}", shown.display())),
        "{:?}",
        relay.lines.lock().unwrap()
    );
    let received = relay_moves(port, 1.5);
    drop(relay);

    let bytes = std::fs::read(&file).unwrap();
    assert!(
        !bytes.windows(SECRET.len()).any(|w| w == SECRET),
        "clipboard text in the trace"
    );
    let text = String::from_utf8(bytes).unwrap();
    assert!(text.starts_with("# synergy-middle "), "{text}");
    let mut count = std::collections::HashMap::<&str, u64>::new();
    let mut moves_in = 0u64;
    for line in text.lines().filter(|l| !l.starts_with('#')) {
        let f: Vec<&str> = line.split('\t').collect();
        let _: u64 = f[0].parse().unwrap();
        let fields = FIELDS
            .iter()
            .find(|(k, _)| *k == f[1])
            .unwrap_or_else(|| panic!("unknown kind: {line}"))
            .1;
        assert_eq!(f.len(), 2 + fields.split(' ').count(), "{line}");
        *count.entry(f[1]).or_default() += 1;
        match f[1] {
            "open" => assert_eq!(f[2], "1"),
            "recv" => {
                let (bytes, moves, other): (u64, u64, u64) = (
                    f[3].parse().unwrap(),
                    f[4].parse().unwrap(),
                    f[5].parse().unwrap(),
                );
                assert!(moves + other > 0 && bytes >= 12 * moves, "{line}");
                moves_in += moves;
            }
            "send" => {
                assert!(["tick", "fresh", "flush"].contains(&f[3]), "{line}");
                let _: i64 = f[4].parse().unwrap();
                assert_eq!(f[5], "4000", "{line}");
            }
            "msg" => assert_eq!(f[3], "DCLP", "keyboard messages must not be traced: {line}"),
            "rate" | "hold" | "dropped" => {}
            other => panic!("unexpected kind {other}: {line}"),
        }
    }
    assert_eq!(count.get("open"), Some(&1));
    // 3 moves per ~0.8 ms burst for 1.5 s, some still buffered at the kill.
    assert!(moves_in > 1000, "moves in the trace: {moves_in}");
    let sends = count.get("send").copied().unwrap_or(0);
    assert!(
        sends > 100 && sends <= received + 10,
        "sends {sends}, client got {received}"
    );
    assert!(count.get("msg").copied().unwrap_or(0) >= 2);
}

/// A fake server that types: key downs and ups only, then one mouse
/// button press after a pause.
fn typing_server(keys: usize) -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    thread::spawn(move || {
        let Ok((mut s, _)) = l.accept() else { return };
        let _ = s.set_nodelay(true);
        thread::sleep(Duration::from_millis(300));
        for i in 0..keys {
            let code: &[u8] = if i % 2 == 0 { b"DKDN" } else { b"DKUP" };
            let mut key = code.to_vec();
            key.extend_from_slice(&[0, 0x61, 0, 0, 0, 0x1e]);
            if s.write_all(&encode(&key)).is_err() {
                return;
            }
            thread::sleep(Duration::from_millis(30 + 20 * (i as u64 % 3)));
        }
        thread::sleep(Duration::from_millis(100));
        let _ = s.write_all(&encode(b"DMDN\x01"));
        thread::sleep(Duration::from_secs(10));
    });
    addr
}

#[test]
fn key_presses_leave_no_time_in_the_trace() {
    const KEYS: usize = 12;
    let d = dir("keys");
    let file = d.join("t.tsv");
    let port = free_port();
    let relay = start(
        &d,
        typing_server(KEYS),
        port,
        &["--trace", file.to_str().unwrap()],
    );
    assert!(relay.wait_line("trace: recording to"));
    let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let (mut fb, mut buf, mut codes) = (FrameBuf::new(), [0u8; 4096], Vec::new());
    while codes.len() < KEYS + 1 {
        let n = c.read(&mut buf).unwrap();
        assert!(n > 0, "relay closed after {codes:?}");
        fb.extend(&buf[..n]);
        while let Ok(Some(f)) = fb.next_frame() {
            codes.push(String::from_utf8_lossy(&f[4..8]).into_owned());
        }
    }
    assert_eq!(codes.iter().filter(|c| c.starts_with("DK")).count(), KEYS);
    assert_eq!(codes.last().map(String::as_str), Some("DMDN"));
    // The writer flushes every 500 ms; the relay is killed, not stopped.
    thread::sleep(Duration::from_secs(1));
    drop(relay);

    let text = std::fs::read_to_string(&file).unwrap();
    let events: Vec<Vec<&str>> = text
        .lines()
        .filter(|l| !l.starts_with('#'))
        .map(|l| l.split('\t').collect())
        .collect();
    let kinds: Vec<&str> = events
        .iter()
        .filter(|f| f[1] != "open" && f[1] != "rate")
        .map(|f| f[1])
        .collect();
    // Only the button press shows: one read with one message in it.
    assert_eq!(kinds, ["msg", "recv"], "{text}");
    let recv = events.iter().find(|f| f[1] == "recv").unwrap();
    assert_eq!(recv[4..], ["0", "1"], "{text}");
    let msg = events.iter().find(|f| f[1] == "msg").unwrap();
    assert_eq!(msg[3], "DMDN", "{text}");
}

#[test]
fn without_trace_nothing_is_written() {
    let d = dir("off");
    let port = free_port();
    let relay = start(&d, server(), port, &[]);
    relay_moves(port, 0.5);
    drop(relay);
    let written: Vec<String> = match std::fs::read_dir(d.join("state").join("synergy-middle")) {
        Ok(dir) => dir
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect(),
        Err(_) => Vec::new(),
    };
    assert!(
        written
            .iter()
            .all(|n| ["synergy-middle.log", "instance.lock", "status.json"].contains(&n.as_str())),
        "written to the state dir: {written:?}"
    );
}

#[test]
fn a_trace_file_that_cannot_be_made_stops_the_start() {
    let d = dir("bad");
    std::fs::write(d.join("plain"), "").unwrap();
    let bad = d.join("plain").join("t.tsv");
    let out = Command::new(env!("CARGO_BIN_EXE_synergy-middle"))
        .args(["--no-tray", "--clipboard", "false"])
        .args(["--upstream", "127.0.0.1:9", "--listen"])
        .arg(format!("127.0.0.1:{}", free_port()))
        .arg("--trace")
        .arg(&bad)
        .env("XDG_CONFIG_HOME", &d)
        .env("APPDATA", &d)
        .env("XDG_STATE_HOME", d.join("state"))
        .env("LOCALAPPDATA", d.join("state"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("trace: cannot create"), "{err}");
}

#[test]
fn summary_script_reads_a_trace() {
    let d = dir("summary");
    let file = d.join("t.tsv");
    let mut t = String::from("# synergy-middle test trace\n");
    t.push_str("0\topen\t1\n");
    // Reads 1 ms apart carrying 1, 2, 3 and 4 moves, then a pause.
    for (i, n) in [1, 2, 3, 4].iter().enumerate() {
        t.push_str(&format!("{}\trecv\t1\t{}\t{n}\t0\n", 1000 * i, 12 * n));
    }
    t.push_str("500000\trecv\t1\t12\t1\t0\n");
    t.push_str("500000\trecv\t1\t20\t0\t1\n500000\tmsg\t1\tDKDN\n");
    for (i, late) in [10, 20, 30, 600].iter().enumerate() {
        t.push_str(&format!("{}\tsend\t1\ttick\t{late}\t1000\n", 1000 * i));
    }
    t.push_str("9000\tsend\t1\tfresh\t0\t1000\n9100\thold\t1\t24\t3\n");
    for (b, moving) in [(0, 1), (52, 1), (0, 0), (8, 1)] {
        t.push_str(&format!("10000\tsample\t{b}\t{moving}\n"));
    }
    t.push_str("10000\tsample\t-\t1\n10000\twindow\tbusy\t2\t40\t1000\n");
    t.push_str("10000\trate\t1000\t500\tadaptive\n10000\tdropped\t3\n10000\tstop\tstopped\n");
    std::fs::write(&file, t).unwrap();

    let sources = Path::new(env!("CARGO_MANIFEST_DIR"));
    if !sources.exists() {
        eprintln!(
            "skipped: the sources are not at {}, the test was built elsewhere",
            sources.display()
        );
        return;
    }
    let script = sources.join("scripts").join("trace-summary.py");
    match Command::new("python3")
        .args(["-I", "-c", "print('ok')"])
        .output()
    {
        Ok(o) if o.status.success() && o.stdout.trim_ascii() == b"ok" => {}
        Ok(o) => {
            eprintln!(
                "skipped: python3 does not run Python ({}): {}",
                o.status,
                String::from_utf8_lossy(&o.stderr).trim()
            );
            return;
        }
        Err(e) => {
            eprintln!("skipped: cannot run python3: {e}");
            return;
        }
    }
    let out = Command::new("python3")
        .arg("-I")
        .arg(&script)
        .arg(&file)
        .output()
        .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        out.status.success(),
        "{text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    for want in [
        "dropped 3, ended: stopped",
        "arrivals: 5 reads with moves, 11 moves",
        "gap between reads while moving (ms): p50 1.00  p90 1.00  p99 1.00  max 1.00  (1 pauses",
        "    1-2 ms        3   75.0%",
        "  >= 100 ms        1   25.0%",
        "        1        2   40.0%",
        "    4        1   20.0%",
        "sends: 5 (tick 4, fresh 1, flush 0)",
        "late after the tick (us): p50 20  p99 600  max 600; later than half an interval: 1 (25.0%)",
        "held for an unread client: 1 ticks, unread bytes p50 24 max 24",
        "other messages: DKDN 1",
        "samples: 5, unreadable 1; readable while moving 3, of them with a backlog 2 (66.7%), largest 52 bytes",
        "windows: busy 1",
        "0.010 s  1000 -> 500 Hz  (adaptive)",
    ] {
        assert!(text.contains(want), "missing {want:?} in:\n{text}");
    }
}
