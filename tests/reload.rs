//! The relay binary follows its config file while running: rates, listen
//! address and mode change without a restart, and a broken file keeps the
//! previous settings.

use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use synergy_middle::frame::{FrameBuf, abs_move, is_abs_move};

/// A fake Synergy server: every connection gets a stream of cursor moves,
/// far more than any polling rate lets through.
struct Server {
    addr: SocketAddr,
    accepted: Arc<AtomicUsize>,
}

fn server() -> Server {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&accepted);
    thread::spawn(move || {
        for conn in l.incoming() {
            let Ok(mut s) = conn else { return };
            count.fetch_add(1, Ordering::Relaxed);
            thread::spawn(move || {
                let _ = s.set_nodelay(true);
                for i in 0u32.. {
                    let v = (i % 1000) as i16;
                    if s.write_all(&abs_move(v, v)).is_err() {
                        return;
                    }
                    thread::sleep(Duration::from_micros(200));
                }
            });
        }
    });
    Server { addr, accepted }
}

/// A Synergy client that counts the moves it receives.
struct Client {
    moves: Arc<AtomicU64>,
    open: Arc<AtomicBool>,
}

fn client(addr: SocketAddr) -> Client {
    let mut s = TcpStream::connect(addr).unwrap();
    let moves = Arc::new(AtomicU64::new(0));
    let open = Arc::new(AtomicBool::new(true));
    let (m, o) = (Arc::clone(&moves), Arc::clone(&open));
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
        o.store(false, Ordering::Relaxed);
    });
    Client { moves, open }
}

impl Client {
    /// Moves received per second, over `over`.
    fn rate(&self, over: Duration) -> f64 {
        let before = self.moves.load(Ordering::Relaxed);
        thread::sleep(over);
        (self.moves.load(Ordering::Relaxed) - before) as f64 / over.as_secs_f64()
    }

    fn wait_for_moves(&self) {
        let until = Instant::now() + Duration::from_secs(5);
        while self.moves.load(Ordering::Relaxed) == 0 {
            assert!(Instant::now() < until, "no moves arrived");
            thread::sleep(Duration::from_millis(10));
        }
    }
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
    dir: PathBuf,
    lines: Arc<Mutex<Vec<String>>>,
}

impl Drop for Relay {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Relay {
    /// Starts the binary on `config.yaml` in a directory of its own.
    fn start(name: &str, config: &str, args: &[&str]) -> Relay {
        Relay::start_env(name, config, args, &[])
    }

    /// `start` with environment variables set, or removed where `None`.
    fn start_env(name: &str, config: &str, args: &[&str], env: &[(&str, Option<&str>)]) -> Relay {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("reload-{name}"));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.yaml");
        std::fs::write(&path, config).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_synergy-middle"));
        command
            .arg("--no-tray")
            .arg("--config")
            .arg(&path)
            .args(["--clipboard", "false"])
            .args(args)
            .env("XDG_CONFIG_HOME", &dir)
            .env("XDG_STATE_HOME", dir.join("state"))
            .env("LOCALAPPDATA", dir.join("state"));
        for (var, value) in env {
            match value {
                Some(v) => command.env(var, v),
                None => command.env_remove(var),
            };
        }
        let mut child = command.stderr(Stdio::piped()).spawn().unwrap();
        let lines = Arc::new(Mutex::new(Vec::new()));
        let out = Arc::clone(&lines);
        let stderr = child.stderr.take().unwrap();
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines() {
                let Ok(line) = line else { return };
                out.lock().unwrap().push(line);
            }
        });
        let relay = Relay { child, dir, lines };
        relay.wait_line("listening on", Duration::from_secs(5));
        relay
    }

    /// Replaces the config file the way an editor saving it would.
    fn write(&self, config: &str) -> Instant {
        let tmp = self.dir.join("config.yaml.new");
        std::fs::write(&tmp, config).unwrap();
        std::fs::rename(&tmp, self.dir.join("config.yaml")).unwrap();
        Instant::now()
    }

    /// Waits for a stderr line containing `text` that was not matched
    /// before, and returns it with the time it was seen.
    fn wait_line(&self, text: &str, within: Duration) -> (String, Instant) {
        let until = Instant::now() + within;
        loop {
            {
                let mut lines = self.lines.lock().unwrap();
                if let Some(i) = lines.iter().position(|l| l.contains(text)) {
                    let line = lines.remove(i);
                    return (line, Instant::now());
                }
            }
            assert!(
                Instant::now() < until,
                "no line with {text:?} in {within:?}; got: {:#?}",
                self.lines.lock().unwrap()
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn has_line(&self, text: &str) -> bool {
        self.lines.lock().unwrap().iter().any(|l| l.contains(text))
    }

    fn alive(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }
}

fn fixed(upstream: SocketAddr, listen: u16, rate: u32) -> String {
    format!("upstream: {upstream}\nlisten: 127.0.0.1:{listen}\nmode: fixed\npolling_rate: {rate}\n")
}

const SECOND: Duration = Duration::from_secs(1);

/// 125 Hz and 500 Hz, measured over a second on a busy test machine.
fn assert_about(rate: f64, hz: u32) {
    match hz {
        125 => assert!(
            (60.0..=170.0).contains(&rate),
            "expected ~125/s, got {rate}"
        ),
        500 => assert!(
            (300.0..=560.0).contains(&rate),
            "expected ~500/s, got {rate}"
        ),
        _ => unreachable!(),
    }
}

#[test]
fn polling_rate_change_applies_within_a_second() {
    let srv = server();
    let port = free_port();
    let relay = Relay::start("rate", &fixed(srv.addr, port, 125), &[]);
    let c = client(([127, 0, 0, 1], port).into());
    c.wait_for_moves();
    assert_about(c.rate(SECOND), 125);

    let saved = relay.write(&fixed(srv.addr, port, 500));
    let (line, seen) = relay.wait_line("settings applied", SECOND * 2);
    assert_eq!(line, "settings applied: polling_rate 125 -> 500");
    assert!(seen - saved < SECOND, "applied after {:?}", seen - saved);
    assert_about(c.rate(SECOND), 500);
}

#[test]
fn smoothing_change_applies_on_the_open_connection() {
    let srv = server();
    let port = free_port();
    let relay = Relay::start("smoothing", &fixed(srv.addr, port, 500), &[]);
    let c = client(([127, 0, 0, 1], port).into());
    c.wait_for_moves();

    let off = format!("{}smoothing: false\n", fixed(srv.addr, port, 500));
    relay.write(&off);
    let (line, _) = relay.wait_line("settings applied", SECOND * 2);
    assert_eq!(line, "settings applied: smoothing true -> false");
    assert_about(c.rate(SECOND), 500);
    assert!(c.open.load(Ordering::Relaxed), "the connection stays open");
    assert_eq!(srv.accepted.load(Ordering::Relaxed), 1);

    relay.write(&fixed(srv.addr, port, 500));
    let (line, _) = relay.wait_line("settings applied", SECOND * 2);
    assert_eq!(line, "settings applied: smoothing false -> true");
    assert_about(c.rate(SECOND), 500);
}

#[test]
fn smoothing_from_the_command_line_wins_over_the_file() {
    let srv = server();
    let port = free_port();
    let relay = Relay::start(
        "smoothing-cli",
        &fixed(srv.addr, port, 500),
        &["--smoothing", "false"],
    );
    let on = format!("{}smoothing: true\n", fixed(srv.addr, port, 500));
    relay.write(&on);
    let (line, _) = relay.wait_line("ignored", SECOND * 2);
    assert_eq!(
        line,
        "config: smoothing changed in the file but is ignored: set on the command line"
    );
    assert!(!relay.has_line("settings applied"));
}

#[test]
fn listen_change_moves_new_clients_and_keeps_old_ones() {
    let srv = server();
    let (old, new) = (free_port(), free_port());
    let relay = Relay::start("listen", &fixed(srv.addr, old, 500), &[]);
    let first = client(([127, 0, 0, 1], old).into());
    first.wait_for_moves();

    relay.write(&fixed(srv.addr, new, 500));
    let (line, _) = relay.wait_line("settings applied", SECOND * 2);
    assert_eq!(
        line,
        format!("settings applied: listen 127.0.0.1:{old} -> 127.0.0.1:{new}")
    );
    assert!(
        !relay.has_line("did not wake up"),
        "the old accept thread was left behind"
    );

    let refused = TcpStream::connect(("127.0.0.1", old)).map(|_| ());
    assert_eq!(
        refused.unwrap_err().kind(),
        ErrorKind::ConnectionRefused,
        "the old port takes no new clients"
    );
    let second = client(([127, 0, 0, 1], new).into());
    second.wait_for_moves();
    assert_eq!(srv.accepted.load(Ordering::Relaxed), 2);
    assert!(first.open.load(Ordering::Relaxed), "the old client was cut");
    assert_about(first.rate(SECOND), 500);
    assert_about(second.rate(SECOND), 500);
}

#[test]
fn broken_file_keeps_the_previous_settings() {
    let srv = server();
    let port = free_port();
    let mut relay = Relay::start("broken", &fixed(srv.addr, port, 125), &[]);
    let c = client(([127, 0, 0, 1], port).into());
    c.wait_for_moves();

    relay.write(&fixed(srv.addr, port, 125).replace("125", "300"));
    let (line, _) = relay.wait_line("config error", SECOND * 2);
    assert!(
        line.contains("keeping the previous settings") && line.contains("polling_rate"),
        "{line}"
    );
    assert!(relay.alive(), "the relay stopped on a broken file");
    assert_about(c.rate(SECOND), 125);

    // A listen address that is taken keeps the old one, the rest applies.
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let busy = taken.local_addr().unwrap().port();
    relay.write(&fixed(srv.addr, busy, 500));
    let (line, _) = relay.wait_line("settings applied", SECOND * 2);
    assert_eq!(line, "settings applied: polling_rate 125 -> 500");
    let (line, _) = relay.wait_line("config error", SECOND);
    assert!(
        line.contains(&format!("cannot listen on 127.0.0.1:{busy}")),
        "{line}"
    );
    assert!(TcpStream::connect(("127.0.0.1", port)).is_ok());
    assert_about(c.rate(SECOND), 500);

    relay.write(&fixed(srv.addr, port, 125));
    let (line, _) = relay.wait_line("settings applied", SECOND * 2);
    assert_eq!(line, "settings applied: polling_rate 500 -> 125");
    assert!(
        !relay.has_line("config error"),
        "the fixed file is still an error"
    );
    assert_about(c.rate(SECOND), 125);
}

#[cfg(target_os = "linux")]
#[test]
fn mode_switches_between_adaptive_and_fixed() {
    let srv = server();
    let port = free_port();
    let relay = Relay::start("mode", &fixed(srv.addr, port, 125), &[]);
    let c = client(([127, 0, 0, 1], port).into());
    c.wait_for_moves();

    relay.write(&format!(
        "upstream: {}\nlisten: 127.0.0.1:{port}\nmode: adaptive\npolling_rate: 500\n\
         min_polling_rate: 250\nmax_polling_rate: 1000\n",
        srv.addr
    ));
    let (line, _) = relay.wait_line("settings applied", SECOND * 2);
    assert_eq!(
        line,
        "settings applied: mode fixed -> adaptive, polling_rate 125 -> 500, max_polling_rate 8000 -> 1000"
    );
    relay.wait_line("adaptive signal", SECOND * 2);
    assert_about(c.rate(SECOND), 500);

    relay.write(&fixed(srv.addr, port, 125));
    let (line, _) = relay.wait_line("settings applied", SECOND * 2);
    assert_eq!(
        line,
        "settings applied: mode adaptive -> fixed, polling_rate 500 -> 125"
    );
    assert_about(c.rate(SECOND), 125);
}

#[test]
fn command_line_values_stay() {
    let srv = server();
    let port = free_port();
    let relay = Relay::start(
        "cli",
        &fixed(srv.addr, port, 500),
        &["--polling-rate", "125"],
    );
    let c = client(([127, 0, 0, 1], port).into());
    c.wait_for_moves();
    assert_about(c.rate(SECOND), 125);

    relay.write(&fixed(srv.addr, port, 1000));
    let (line, _) = relay.wait_line("ignored", SECOND * 2);
    assert_eq!(
        line,
        "config: polling_rate changed in the file but is ignored: set on the command line"
    );
    assert_about(c.rate(SECOND), 125);
    assert!(!relay.has_line("settings applied"));
}

#[test]
fn a_taken_listen_port_is_tried_again_until_it_is_free() {
    let srv = server();
    let port = free_port();
    let relay = Relay::start("retry", &fixed(srv.addr, port, 500), &[]);
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let busy = taken.local_addr().unwrap().port();

    relay.write(&fixed(srv.addr, busy, 500));
    let (line, _) = relay.wait_line("config error", SECOND * 2);
    assert!(
        line.contains(&format!("cannot listen on 127.0.0.1:{busy}")),
        "{line}"
    );
    thread::sleep(SECOND * 6);
    assert!(!relay.has_line("config error"), "a failed retry is logged");
    assert!(!relay.has_line("settings applied"));

    let freed = Instant::now();
    drop(taken);
    let (line, seen) = relay.wait_line("settings applied", SECOND * 7);
    assert_eq!(
        line,
        format!("settings applied: listen 127.0.0.1:{port} -> 127.0.0.1:{busy}")
    );
    assert!(seen - freed <= SECOND * 6, "took {:?}", seen - freed);
    let c = client(([127, 0, 0, 1], busy).into());
    c.wait_for_moves();
    let refused = TcpStream::connect(("127.0.0.1", port)).map(|_| ());
    assert_eq!(refused.unwrap_err().kind(), ErrorKind::ConnectionRefused);
}

/// A locale that says German, whatever the machine runs in.
#[cfg(not(windows))]
const GERMAN: &[(&str, Option<&str>)] = &[
    ("LC_ALL", None),
    ("LC_MESSAGES", None),
    ("LANG", Some("de_DE.UTF-8")),
];

#[cfg(not(windows))]
#[test]
fn language_follows_the_system_then_the_file() {
    let srv = server();
    let port = free_port();
    let base = fixed(srv.addr, port, 500);
    let relay = Relay::start_env("language", &base, &[], GERMAN);
    let (line, _) = relay.wait_line("tray language", SECOND);
    assert_eq!(line, "tray language: de (the system language)");

    relay.write(&format!("{base}language: ko\n"));
    let (line, _) = relay.wait_line("settings applied", SECOND * 2);
    assert_eq!(line, "settings applied: language auto -> ko");
    let (line, _) = relay.wait_line("tray language", SECOND);
    assert_eq!(line, "tray language: ko (set)");

    relay.write(&format!("{base}language: kr\n"));
    let (line, _) = relay.wait_line("config error", SECOND * 2);
    assert!(
        line.contains("language must be one of auto, en, ko, ja, zh-CN, zh-TW, de, fr, es, got kr"),
        "{line}"
    );

    relay.write(&base);
    let (line, _) = relay.wait_line("settings applied", SECOND * 2);
    assert_eq!(line, "settings applied: language ko -> auto");
    let (line, _) = relay.wait_line("tray language", SECOND);
    assert_eq!(line, "tray language: de (the system language)");
}

#[test]
fn language_from_the_command_line_wins_over_the_file() {
    let srv = server();
    let port = free_port();
    let base = fixed(srv.addr, port, 500);
    let relay = Relay::start("language-cli", &base, &["--language", "ja"]);
    let (line, _) = relay.wait_line("tray language", SECOND);
    assert_eq!(line, "tray language: ja (set)");

    relay.write(&format!("{base}language: fr\n"));
    let (line, _) = relay.wait_line("ignored", SECOND * 2);
    assert_eq!(
        line,
        "config: language changed in the file but is ignored: set on the command line"
    );
    assert!(!relay.has_line("settings applied"));
    assert!(!relay.has_line("tray language"));
}

#[cfg(target_os = "linux")]
#[test]
fn the_log_file_path_is_logged_at_start() {
    let srv = server();
    let port = free_port();
    let relay = Relay::start("log-path", &fixed(srv.addr, port, 500), &[]);
    let (line, _) = relay.wait_line("log file: ", SECOND);
    let want = relay.dir.join("state/synergy-middle/synergy-middle.log");
    assert_eq!(line, format!("log file: {}", want.display()));
}
