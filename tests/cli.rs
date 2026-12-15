use std::io::Read;
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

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
    let want = if cfg!(windows) {
        "mode adaptive is not available on Windows"
    } else if cfg!(target_os = "macos") {
        "mode adaptive is not available on macOS"
    } else {
        "outside min_polling_rate..max_polling_rate"
    };
    assert!(err.contains(want), "{err}");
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
