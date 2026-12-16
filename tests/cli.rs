use std::io::Read;
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const RATES: &str = "125, 250, 500, 1000, 2000, 4000, 8000";

/// An empty config home of its own, so the user's real config is never read.
fn config_home(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("cli-{name}"));
    std::fs::create_dir_all(dir.join("synergy-middle")).unwrap();
    dir
}

/// Runs the binary with `config.yaml` in the default place and returns
/// (exit code, stderr).
fn run(name: &str, config: Option<&str>, args: &[&str]) -> (Option<i32>, String) {
    let home = config_home(name);
    let file = home.join("synergy-middle").join("config.yaml");
    match config {
        Some(text) => std::fs::write(&file, text).unwrap(),
        None => assert!(!file.exists(), "{} is left from elsewhere", file.display()),
    }
    let out = Command::new(env!("CARGO_BIN_EXE_synergy-middle"))
        .args(args)
        .env("XDG_CONFIG_HOME", &home)
        .env("APPDATA", &home)
        .env("XDG_STATE_HOME", home.join("state"))
        .env("LOCALAPPDATA", home.join("state"))
        .output()
        .unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn rate_outside_the_list_exits_2() {
    let (code, err) = run(
        "rate",
        Some("upstream: 192.0.2.10:24800\npolling_rate: 300\n"),
        &[],
    );
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("polling_rate must be one of"), "{err}");
    assert!(err.contains(RATES), "{err}");
}

#[test]
fn hex_rate_on_the_command_line_exits_2() {
    let (code, err) = run(
        "hex",
        None,
        &["--upstream", "192.0.2.10:24800", "--polling-rate", "0x7D"],
    );
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("--polling-rate must be one of"), "{err}");
    assert!(err.contains(RATES), "{err}");
}

#[test]
fn old_key_exits_2() {
    let (code, err) = run(
        "oldkey",
        Some("upstream: 192.0.2.10:24800\ninterval_ms: 4\n"),
        &[],
    );
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("unknown key \"interval_ms\""), "{err}");
}

/// `text` with the time taken off the front of every line, as
/// `[2026-12-15T21:40:02.123] `; fails on a line without it.
#[cfg(target_os = "linux")]
fn unstamp(text: &str) -> String {
    text.split_inclusive('\n')
        .map(|line| {
            let (stamp, rest) = line.split_at_checked(26).unwrap_or(("", line));
            let shape: String = stamp
                .chars()
                .map(|c| if c.is_ascii_digit() { '9' } else { c })
                .collect();
            assert_eq!(shape, "[9999-99-99T99:99:99.999] ", "{line:?}");
            rest
        })
        .collect()
}

#[cfg(target_os = "linux")]
#[test]
fn the_relay_log_goes_to_stderr_and_the_state_folder() {
    let log = config_home("logfile")
        .join("state")
        .join("synergy-middle")
        .join("synergy-middle.log");
    let _ = std::fs::remove_file(&log);
    let (code, err) = run(
        "logfile",
        Some("upstream: 192.0.2.10:24800\ninterval_ms: 4\n"),
        &[],
    );
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("unknown key \"interval_ms\""), "{err}");
    let written = std::fs::read_to_string(&log).unwrap();
    assert!(!err.contains('['), "{err}");
    assert_eq!(unstamp(&written), err, "{written}");

    let state = config_home("logfile-version").join("state");
    let _ = std::fs::remove_dir_all(&state);
    let (code, _) = run("logfile-version", None, &["--version"]);
    assert_eq!(code, Some(0));
    assert!(!state.exists(), "--version made {}", state.display());
}

#[test]
fn adaptive_rate_outside_the_range_exits_2() {
    let (code, err) = run(
        "range",
        Some("upstream: 192.0.2.10:24800\nmode: adaptive\npolling_rate: 125\n"),
        &[],
    );
    assert_eq!(code, Some(2), "{err}");
    assert!(
        err.contains("outside min_polling_rate..max_polling_rate"),
        "{err}"
    );
}

#[test]
fn listen_equal_to_upstream_exits_2() {
    let (code, err) = run(
        "self",
        None,
        &[
            "--listen",
            "127.0.0.1:24899",
            "--upstream",
            "127.0.0.1:24899",
        ],
    );
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("own listen address"), "{err}");
}

/// A host name that resolves to the relay's own listen address must not make
/// the relay connect to itself over and over.
#[test]
fn upstream_name_resolving_to_listen_is_not_connected() {
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let listen = ("localhost", port)
        .to_socket_addrs()
        .unwrap()
        .next()
        .unwrap();
    let home = config_home("selfname");
    let mut child = Command::new(env!("CARGO_BIN_EXE_synergy-middle"))
        .args([
            "--no-tray",
            "--clipboard",
            "false",
            "--mode",
            "fixed",
            "--listen",
            &listen.to_string(),
        ])
        .args(["--upstream", &format!("localhost:{port}")])
        .env("XDG_CONFIG_HOME", &home)
        .env("APPDATA", &home)
        .env("XDG_STATE_HOME", home.join("state"))
        .env("LOCALAPPDATA", home.join("state"))
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut conn = None;
    for _ in 0..50 {
        if let Ok(c) = TcpStream::connect(listen) {
            conn = Some(c);
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let mut conn = conn.expect("relay did not start listening");
    conn.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut buf = [0u8; 16];
    let n = conn.read(&mut buf).unwrap_or(usize::MAX);
    thread::sleep(Duration::from_millis(500));
    child.kill().unwrap();
    let mut err = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    child.wait().unwrap();
    assert_eq!(n, 0, "the relay closes the connection");
    assert_eq!(err.matches("connected").count(), 1, "{err}");
    assert!(
        err.contains("upstream resolves to our own listen address"),
        "{err}"
    );
}

/// Connections past the 16th are closed at once and logged once; when one
/// of the 16 ends, new ones are taken again.
#[test]
fn connections_past_the_limit_are_closed() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let upstream = server.local_addr().unwrap();
    let held = Arc::new(Mutex::new(Vec::new()));
    let keep = Arc::clone(&held);
    thread::spawn(move || {
        for conn in server.incoming() {
            let Ok(c) = conn else { return };
            keep.lock().unwrap().push(c);
        }
    });
    let upstream_count = || held.lock().unwrap().len();
    let wait_upstream = |n: usize| {
        let until = Instant::now() + Duration::from_secs(10);
        while upstream_count() < n {
            assert!(
                Instant::now() < until,
                "{} of {n} reached the server",
                upstream_count()
            );
            thread::sleep(Duration::from_millis(10));
        }
    };
    let listen = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let home = config_home("limit");
    let mut child = Command::new(env!("CARGO_BIN_EXE_synergy-middle"))
        .args(["--no-tray", "--clipboard", "false", "--mode", "fixed"])
        .args(["--listen", &listen.to_string()])
        .args(["--upstream", &upstream.to_string()])
        .env("XDG_CONFIG_HOME", &home)
        .env("APPDATA", &home)
        .env("XDG_STATE_HOME", home.join("state"))
        .env("LOCALAPPDATA", home.join("state"))
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let connect = || {
        for _ in 0..100 {
            if let Ok(c) = TcpStream::connect(listen) {
                c.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                return c;
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!("relay did not start listening");
    };
    let closed = |mut c: TcpStream| {
        let mut buf = [0u8; 16];
        match c.read(&mut buf) {
            Ok(0) => true,
            Ok(_) => false,
            Err(e) => !matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ),
        }
    };

    let mut open: Vec<TcpStream> = (0..16).map(|_| connect()).collect();
    wait_upstream(16);
    for i in 0..4 {
        assert!(
            closed(connect()),
            "connection {} past the limit stayed open",
            i + 1
        );
    }
    assert_eq!(
        upstream_count(),
        16,
        "a connection past the limit reached the server"
    );

    drop(open.pop());
    let until = Instant::now() + Duration::from_secs(10);
    let again = loop {
        let c = connect();
        thread::sleep(Duration::from_millis(100));
        if upstream_count() == 17 {
            break c;
        }
        assert!(closed(c), "neither taken nor closed");
        assert!(
            Instant::now() < until,
            "no connection was taken after one ended"
        );
    };

    thread::sleep(Duration::from_millis(300));
    child.kill().unwrap();
    let mut err = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    child.wait().unwrap();
    drop((open, again));
    assert_eq!(
        err.matches("16 connections are open already; closing new ones until one ends")
            .count(),
        1,
        "{err}"
    );
    assert!(
        err.contains("taking new connections again after closing"),
        "{err}"
    );
}

/// `--install`, `--uninstall` and `--uninstall --purge` in a home folder of
/// their own. Linux only: elsewhere they would reach the registry or
/// launchd of the user running the tests.
#[cfg(target_os = "linux")]
#[test]
fn install_and_uninstall_in_a_home_of_their_own() {
    let home = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("cli-install-home");
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_synergy-middle"))
            .args(args)
            .env("HOME", &home)
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_STATE_HOME")
            .env_remove("SYNERGY_MIDDLE_RELAY_PID")
            .output()
            .unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let program = home.join(".local/bin/synergy-middle");
    let config = home.join(".config/synergy-middle/config.yaml");
    let autostart = home.join(".config/autostart/synergy-middle.desktop");

    let (code, out, err) = run(&["--install"]);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(
        out.lines().collect::<Vec<_>>(),
        [
            format!("installed {}", program.display()),
            format!("created {}", config.display()),
            format!(
                "installed {}",
                home.join(".local/share/icons/hicolor/scalable/apps/synergy-middle.svg")
                    .display()
            ),
            format!(
                "installed {}",
                home.join(".local/share/applications/synergy-middle-settings.desktop")
                    .display()
            ),
            format!("installed {}", autostart.display()),
        ]
    );
    assert_eq!(
        std::fs::read(&program).unwrap(),
        std::fs::read(env!("CARGO_BIN_EXE_synergy-middle")).unwrap()
    );
    let (code, out, _) = run(&["--install"]);
    assert_eq!(code, Some(0));
    assert!(
        out.contains(&format!("kept existing {}", config.display())),
        "{out}"
    );

    let (code, out, err) = run(&["--uninstall"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(
        out.contains(&format!("removed {}", program.display())),
        "{out}"
    );
    assert!(
        out.ends_with(&format!("kept {}\n", config.display())),
        "{out}"
    );
    assert!(!program.exists() && !autostart.exists() && config.exists());

    let (code, out, _) = run(&["--uninstall", "--purge"]);
    assert_eq!(code, Some(0));
    assert_eq!(out, format!("removed {}\n", config.display()));
    assert!(!config.exists());

    let (code, _, err) = run(&["--purge"]);
    assert_eq!(code, Some(2));
    assert!(err.starts_with("--purge goes with --uninstall"), "{err}");
    std::fs::remove_dir_all(&home).unwrap();
}
