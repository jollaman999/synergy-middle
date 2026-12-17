//! One relay and one settings window per state folder.

use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(10);

/// A folder of its own for config and state, emptied first.
fn home(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("instance-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("synergy-middle")).unwrap();
    dir
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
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

    fn relay(home: &Path) -> Proc {
        let listen = format!("127.0.0.1:{}", free_port());
        Proc::start(
            home,
            &[
                "--no-tray",
                "--clipboard",
                "false",
                "--mode",
                "fixed",
                "--upstream",
                "127.0.0.1:9",
                "--listen",
                &listen,
            ],
        )
    }

    /// Waits for a stderr line containing `text`.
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

    /// Waits for the process to end and returns its status and stderr.
    fn wait_exit(mut self) -> (ExitStatus, String) {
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
        (status, self.seen.join("\n"))
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn state_dir(home: &Path) -> PathBuf {
    home.join("state").join("synergy-middle")
}

#[test]
fn a_second_relay_on_the_same_state_folder_exits_0() {
    let home = home("second");
    let mut first = Proc::relay(&home);
    first.wait_line("listening on");
    let (status, err) = Proc::relay(&home).wait_exit();
    assert_eq!(status.code(), Some(0), "{err}");
    assert!(err.contains("synergy-middle is already running"), "{err}");
    assert!(!err.contains("listening on"), "{err}");
    let lock = state_dir(&home).join("instance.lock");
    assert!(err.contains(&lock.display().to_string()), "{err}");
    if cfg!(target_os = "linux") {
        let log = std::fs::read_to_string(state_dir(&home).join("synergy-middle.log")).unwrap();
        assert!(log.contains("synergy-middle is already running"), "{log}");
    }
    assert!(
        first.child.try_wait().unwrap().is_none(),
        "the first keeps running"
    );
}

#[test]
fn relays_on_different_state_folders_both_run() {
    let mut a = Proc::relay(&home("apart-a"));
    let mut b = Proc::relay(&home("apart-b"));
    a.wait_line("listening on");
    b.wait_line("listening on");
    assert!(a.child.try_wait().unwrap().is_none());
    assert!(b.child.try_wait().unwrap().is_none());
}

/// SIGKILL gives the relay no chance to clean up; the lock goes with the
/// process all the same.
#[test]
fn a_killed_relay_leaves_no_lock_behind() {
    let home = home("killed");
    let mut first = Proc::relay(&home);
    first.wait_line("listening on");
    first.child.kill().unwrap();
    first.child.wait().unwrap();
    assert!(state_dir(&home).join("instance.lock").exists());
    let mut again = Proc::relay(&home);
    again.wait_line("listening on");
    assert!(again.child.try_wait().unwrap().is_none());
}

/// The relay started after an update waits for the one it replaces to end
/// (Windows, where the new one is a process of its own) instead of exiting.
#[test]
fn after_an_update_the_new_relay_waits_for_the_lock() {
    let home = home("after-update");
    let mut old = Proc::relay(&home);
    old.wait_line("listening on");
    let listen = format!("127.0.0.1:{}", free_port());
    let mut new = Proc::start(
        &home,
        &[
            "--no-tray",
            "--clipboard",
            "false",
            "--mode",
            "fixed",
            "--upstream",
            "127.0.0.1:9",
            "--listen",
            &listen,
            "--after-update",
        ],
    );
    thread::sleep(Duration::from_millis(1500));
    assert!(new.child.try_wait().unwrap().is_none(), "{:#?}", new.seen);
    let killed = Instant::now();
    old.child.kill().unwrap();
    old.child.wait().unwrap();
    new.wait_line("started after an update");
    new.wait_line("listening on");
    assert!(killed.elapsed() < Duration::from_secs(5));
    assert!(
        !new.seen.iter().any(|l| l.contains("already running")),
        "{:#?}",
        new.seen
    );
}

#[test]
fn a_second_settings_window_exits_0() {
    let home = home("settings");
    let config = home.join("synergy-middle").join("config.yaml");
    std::fs::write(&config, "upstream: 192.0.2.10:24800\n").unwrap();
    let args = ["--settings", "--config", config.to_str().unwrap()];

    // Without a display the window cannot open: the lock was free. Windows
    // always has a desktop to open it on.
    if cfg!(target_os = "linux") {
        let (status, err) = Proc::start(&home, &args).wait_exit();
        assert_eq!(status.code(), Some(1), "{err}");
        assert!(err.contains("cannot open the settings window"), "{err}");
    }

    std::fs::create_dir_all(state_dir(&home)).unwrap();
    let held = std::fs::File::create(state_dir(&home).join("settings.lock")).unwrap();
    held.try_lock().unwrap();
    let (status, err) = Proc::start(&home, &args).wait_exit();
    assert_eq!(status.code(), Some(0), "{err}");
    assert!(err.contains("the settings window is already open"), "{err}");
    assert!(!err.contains("cannot open the settings window"), "{err}");
    assert!(
        state_dir(&home).join("settings.raise").exists(),
        "the open window is asked to come to the front: {err}"
    );

    // The relay's lock is another file: a settings window does not stop it.
    let mut relay = Proc::relay(&home);
    relay.wait_line("listening on");
    drop(held);
}
