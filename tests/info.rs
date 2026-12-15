//! The relay's `status.json` as the info window reads it, and the info
//! window started from the command line.

use std::io::{BufRead, BufReader};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use synergy_middle::status_file::{self, Found, Snapshot};
use synergy_middle::tray::State;

const WAIT: Duration = Duration::from_secs(10);

/// A folder of its own for config and state, emptied first.
fn home(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("info-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("synergy-middle")).unwrap();
    dir
}

fn status_path(home: &Path) -> PathBuf {
    home.join("state")
        .join("synergy-middle")
        .join(status_file::FILE)
}

/// A running binary whose stderr lines arrive on `lines`; killed when dropped.
struct Proc {
    child: Child,
    lines: Receiver<String>,
    seen: Vec<String>,
}

impl Proc {
    fn start(home: &Path, args: &[&str]) -> Proc {
        let mut child = Command::new(env!("CARGO_BIN_EXE_synergy-middle"))
            .args(args)
            .env("XDG_CONFIG_HOME", home)
            .env("APPDATA", home)
            .env("XDG_STATE_HOME", home.join("state"))
            .env("LOCALAPPDATA", home.join("state"))
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = child.stderr.take().unwrap();
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Proc {
            child,
            lines,
            seen: Vec::new(),
        }
    }

    fn wait_line(&mut self, text: &str) {
        let end = Instant::now() + WAIT;
        while Instant::now() < end {
            if let Ok(line) = self.lines.recv_timeout(Duration::from_millis(100)) {
                let found = line.contains(text);
                self.seen.push(line);
                if found {
                    return;
                }
            }
        }
        panic!("no line with {text:?} in {:#?}", self.seen);
    }

    /// Waits for the process to end and returns its exit code and stderr.
    fn wait_exit(mut self) -> (Option<i32>, String) {
        let end = Instant::now() + WAIT;
        let status = loop {
            if let Some(s) = self.child.try_wait().unwrap() {
                break s;
            }
            assert!(Instant::now() < end, "still running: {:#?}", self.seen);
            thread::sleep(Duration::from_millis(50));
        };
        while let Ok(line) = self.lines.recv_timeout(Duration::from_secs(2)) {
            self.seen.push(line);
        }
        (status.code(), self.seen.join("\n"))
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Reads `path` until `ok` holds for what the relay wrote, and returns it.
fn wait_status(path: &Path, what: &str, ok: impl Fn(&Snapshot) -> bool) -> Snapshot {
    let end = Instant::now() + WAIT;
    let mut last = Found::NotRunning;
    while Instant::now() < end {
        last = status_file::read(path, status_file::alive);
        if let Found::Running(s) = &last
            && ok(s)
        {
            return s.clone();
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("{what}: last read {last:?}");
}

#[test]
fn the_relay_writes_its_status_and_a_killed_one_reads_as_gone() {
    let home = home("status");
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let upstream = server.local_addr().unwrap().to_string();
    let listen = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .to_string();
    let mut relay = Proc::start(
        &home,
        &[
            "--no-tray",
            "--clipboard",
            "false",
            "--mode",
            "fixed",
            "--polling-rate",
            "500",
            "--language",
            "de",
            "--upstream",
            &upstream,
            "--listen",
            &listen,
        ],
    );
    relay.wait_line("listening on");
    let path = status_path(&home);
    let s = wait_status(&path, "waiting", |s| s.state == State::WaitingForClient);
    assert_eq!(s.pid, relay.child.id());
    assert_eq!(s.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(s.listen, listen);
    assert_eq!(s.upstream, upstream);
    assert_eq!(s.polling_rate_hz, 500);
    assert_eq!(s.lang.code(), "de");
    assert!(s.clients.is_empty());
    if cfg!(target_os = "linux") {
        assert_eq!(s.clipboard, Some(synergy_middle::clipboard::ClipState::Off));
    }

    let client = TcpStream::connect(&listen).unwrap();
    let (_server_end, _) = server.accept().unwrap();
    let ours = client.local_addr().unwrap().to_string();
    let s = wait_status(&path, "a named client", |s| {
        s.state == State::Connected
            && s.clients.len() == 1
            && (s.clients[0].process.is_some() || !cfg!(target_os = "linux"))
    });
    assert_eq!(s.clients[0].address, ours);
    if cfg!(target_os = "linux") {
        let me = format!("[{}]", std::process::id());
        let name = s.clients[0].process.as_deref().unwrap();
        assert!(name.ends_with(&me), "{name}");
    }
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        !text.contains(home.to_str().unwrap()),
        "a path in the status: {text}"
    );

    drop(client);
    wait_status(&path, "the client gone", |s| s.clients.is_empty());

    relay.child.kill().unwrap();
    relay.child.wait().unwrap();
    assert!(path.exists(), "a killed relay cannot remove it");
    assert_eq!(
        status_file::read(&path, status_file::alive),
        Found::NotRunning
    );
}

#[test]
fn a_second_info_window_exits_0() {
    let home = home("single");
    // Without a display the window cannot open: the lock was free. Windows
    // always has a desktop to open it on.
    if cfg!(target_os = "linux") {
        let (code, err) = Proc::start(&home, &["--info"]).wait_exit();
        assert_eq!(code, Some(1), "{err}");
        assert!(err.contains("cannot open the info window"), "{err}");
    }

    let state = home.join("state").join("synergy-middle");
    std::fs::create_dir_all(&state).unwrap();
    let held = std::fs::File::create(state.join("info.lock")).unwrap();
    held.try_lock().unwrap();
    let (code, err) = Proc::start(&home, &["--info"]).wait_exit();
    assert_eq!(code, Some(0), "{err}");
    assert!(err.contains("the info window is already open"), "{err}");
    assert!(!err.contains("cannot open the info window"), "{err}");

    // The settings window has a lock of its own.
    let held_settings = std::fs::File::create(state.join("settings.lock")).unwrap();
    held_settings.try_lock().unwrap();
    drop(held);
    if cfg!(target_os = "linux") {
        let (code, err) = Proc::start(&home, &["--info"]).wait_exit();
        assert_eq!(code, Some(1), "{err}");
        assert!(!err.contains("already open"), "{err}");
    }
}
