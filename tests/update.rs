//! Checking for and installing an update against a local server standing in
//! for GitHub (`update::URL_ENV`).

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use synergy_middle::info_ui;
use synergy_middle::update::{
    self, Client, LATEST_URL, Release, SUMS, Version, sha256, this_bundle,
};

/// Serves fixed files over plain HTTP, one request per connection, and
/// keeps the requests it got.
struct Server {
    base: String,
    files: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Server {
    fn start() -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let files: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::default();
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let (f, s) = (Arc::clone(&files), Arc::clone(&seen));
        thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(conn) = conn else { continue };
                let (f, s) = (Arc::clone(&f), Arc::clone(&s));
                thread::spawn(move || serve(conn, &f, &s));
            }
        });
        Server { base, files, seen }
    }

    fn put(&self, path: &str, body: impl Into<Vec<u8>>) {
        self.files
            .lock()
            .unwrap()
            .insert(path.to_string(), body.into());
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

fn serve(conn: TcpStream, files: &Mutex<HashMap<String, Vec<u8>>>, seen: &Mutex<Vec<String>>) {
    let mut reader = BufReader::new(conn.try_clone().unwrap());
    let mut first = String::new();
    if reader.read_line(&mut first).is_err() {
        return;
    }
    let mut agent = String::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
            break;
        }
        if let Some(v) = line.to_ascii_lowercase().strip_prefix("user-agent:") {
            agent = v.trim().to_string();
        }
    }
    let path = first.split_whitespace().nth(1).unwrap_or("").to_string();
    seen.lock().unwrap().push(format!("{path} {agent}"));
    let mut conn = conn;
    if let Some(to) = path.strip_prefix("/redirect") {
        let head = format!(
            "HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let _ = conn.write_all(head.as_bytes());
        return;
    }
    let body = files.lock().unwrap().get(&path).cloned();
    let (status, body) = match body {
        Some(b) => ("200 OK", b),
        None => ("404 Not Found", b"{\"message\": \"Not Found\"}".to_vec()),
    };
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = conn.write_all(head.as_bytes());
    let _ = conn.write_all(&body);
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A release archive of this system holding `binary`, as the release
/// script packs it.
fn bundle(version: Version, binary: &[u8]) -> (String, Vec<u8>) {
    let name = this_bundle(version).expect("a system releases are built for");
    let dir = name.trim_end_matches(".tar.gz").trim_end_matches(".zip");
    let inner = update::this_binary_path().join("/");
    let path = format!("{dir}/{inner}");
    let bytes = if name.ends_with(".zip") {
        let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        w.start_file(format!("{dir}/README.md"), opts).unwrap();
        w.write_all(b"readme").unwrap();
        w.start_file(path, opts).unwrap();
        w.write_all(binary).unwrap();
        w.finish().unwrap().into_inner()
    } else {
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut b = tar::Builder::new(gz);
        let mut h = tar::Header::new_gnu();
        h.set_size(binary.len() as u64);
        h.set_mode(0o755);
        h.set_cksum();
        b.append_data(&mut h, &path, binary).unwrap();
        let mut h = tar::Header::new_gnu();
        h.set_size(6);
        h.set_mode(0o644);
        h.set_cksum();
        b.append_data(&mut h, format!("{dir}/README.md"), &b"readme"[..])
            .unwrap();
        b.into_inner().unwrap().finish().unwrap()
    };
    (name, bytes)
}

/// Puts a release of `version` holding `binary` on `server`; gives the
/// archive's name.
fn publish(server: &Server, version: Version, binary: &[u8]) -> String {
    let (name, bytes) = bundle(version, binary);
    let sums = format!(
        "{}  other.zip\n{}  {name}\n",
        hex(&sha256(b"other")),
        hex(&sha256(&bytes))
    );
    server.put(&format!("/dl/{name}"), bytes);
    server.put(&format!("/dl/{SUMS}"), sums);
    let json = format!(
        r#"{{
  "html_url": "{page}",
  "tag_name": "v{version}",
  "name": "v{version} 🚀",
  "draft": false,
  "prerelease": false,
  "body": "notes",
  "assets": [
    {{"name": "{SUMS}", "browser_download_url": "{sums_url}"}},
    {{"name": "{name}", "browser_download_url": "{bundle_url}"}}
  ]
}}"#,
        page = server.url("/page"),
        sums_url = server.url(&format!("/dl/{SUMS}")),
        bundle_url = server.url(&format!("/redirect/dl/{name}")),
    );
    server.put("/latest", json);
    name
}

/// The page given for a release whose `html_url` is not on GitHub, as the
/// local server's is not.
fn own_page(version: Version) -> String {
    format!("{}/releases/tag/v{version}", info_ui::REPOSITORY)
}

fn scratch(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("update-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

const NEXT: Version = Version {
    major: 99,
    minor: 1,
    patch: 0,
};

#[test]
fn check_then_install_from_a_local_server() {
    let server = Server::start();
    let name = publish(&server, NEXT, b"the new binary");
    let client = Client::new(false);
    let release: Release = client.check(&server.url("/latest")).unwrap();
    assert_eq!(release.version, NEXT);
    assert_eq!(release.page, own_page(NEXT), "not on GitHub");
    let agent = format!("synergy-middle/{}", env!("CARGO_PKG_VERSION"));
    assert_eq!(server.seen(), [format!("/latest {agent}")]);

    let dir = scratch("install");
    let exe = dir
        .join("bin")
        .join(update::this_binary_path().last().unwrap());
    std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
    std::fs::write(&exe, b"the old binary").unwrap();
    let downloads = dir.join("state").join(update::DOWNLOAD_DIR);
    client.install(&release, &exe, &downloads).unwrap();
    assert_eq!(std::fs::read(&exe).unwrap(), b"the new binary");
    assert!(!downloads.exists(), "downloads are cleaned up");
    let seen = server.seen();
    assert_eq!(
        seen[1..],
        [
            format!("/dl/{SUMS} {agent}"),
            format!("/redirect/dl/{name} {agent}"),
            format!("/dl/{name} {agent}")
        ],
        "GitHub sends the archive through a redirect too"
    );

    // A download that does not match SHA256SUMS changes nothing.
    std::fs::write(&exe, b"the old binary").unwrap();
    let (_, other) = bundle(NEXT, b"a tampered binary");
    server.put(&format!("/dl/{name}"), other);
    let e = client.install(&release, &exe, &downloads).unwrap_err();
    assert!(
        e.starts_with(&format!("checksum mismatch for {name}")),
        "{e}"
    );
    assert_eq!(std::fs::read(&exe).unwrap(), b"the old binary");
    assert!(!downloads.exists());

    // A missing archive or checksum file stops it too.
    server.files.lock().unwrap().remove(&format!("/dl/{SUMS}"));
    let e = client.install(&release, &exe, &downloads).unwrap_err();
    assert!(e.contains("404"), "{e}");
    let bare = Release {
        assets: Vec::new(),
        ..release.clone()
    };
    let e = client.install(&bare, &exe, &downloads).unwrap_err();
    assert!(e.contains(&format!("has no {name}")), "{e}");
    assert_eq!(std::fs::read(&exe).unwrap(), b"the old binary");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn only_https_is_fetched_without_the_test_url() {
    let server = Server::start();
    publish(&server, NEXT, b"x");
    let e = Client::new(true).check(&server.url("/latest")).unwrap_err();
    assert!(e.contains("not https"), "{e}");
    assert!(server.seen().is_empty());
}

#[test]
fn an_oversized_archive_is_refused() {
    let server = Server::start();
    let name = publish(&server, NEXT, b"x");
    let release = Client::new(false).check(&server.url("/latest")).unwrap();
    let huge = vec![0u8; (update::MAX_BUNDLE + 1) as usize];
    let sums = format!("{}  {name}\n", hex(&sha256(&huge)));
    server.put(&format!("/dl/{name}"), huge);
    server.put(&format!("/dl/{SUMS}"), sums);
    let dir = scratch("huge");
    let e = Client::new(false)
        .download(&release, &dir.join("dl"))
        .unwrap_err();
    assert!(e.contains("cannot read"), "{e}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(target_os = "linux")]
mod relay {
    use super::*;
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc::Receiver;
    use synergy_middle::update::URL_ENV;

    /// A running relay whose stderr lines arrive on `lines`; killed when dropped.
    struct Proc {
        child: Child,
        lines: Receiver<String>,
        seen: Vec<String>,
    }

    impl Proc {
        fn wait_line(&mut self, text: &str, wait: Duration) -> String {
            let end = Instant::now() + wait;
            while Instant::now() < end {
                if let Ok(line) = self.lines.recv_timeout(Duration::from_millis(100)) {
                    self.seen.push(line.clone());
                    if line.contains(text) {
                        return line;
                    }
                }
            }
            panic!("no line with {text:?} in {:#?}", self.seen);
        }
    }

    impl Drop for Proc {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn free_port() -> u16 {
        TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    /// A copy of the binary updates itself to a release holding a script that
    /// starts the built binary (the debug binary is larger than
    /// `update::MAX_BUNDLE`), ends like Quit does and is started again with its
    /// arguments.
    #[test]
    fn the_relay_installs_the_update_and_starts_it() {
        use std::os::unix::fs::MetadataExt;
        let home = scratch("relay");
        let bin = home.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join("synergy-middle");
        let built = std::fs::read(env!("CARGO_BIN_EXE_synergy-middle")).unwrap();
        std::fs::write(&exe, &built).unwrap();
        let mut perms = std::fs::metadata(&exe).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&exe, perms).unwrap();
        let inode = std::fs::metadata(&exe).unwrap().ino();

        let script = format!(
            "#!/bin/sh\nexec '{}' \"$@\"\n",
            env!("CARGO_BIN_EXE_synergy-middle")
        );
        let server = Server::start();
        publish(&server, NEXT, script.as_bytes());
        let state = home.join("state").join("synergy-middle");
        let listen = format!("127.0.0.1:{}", free_port());
        let mut child = Command::new(&exe)
            .args([
                "--no-tray",
                "--clipboard",
                "false",
                "--mode",
                "fixed",
                "--upstream",
                "127.0.0.1:9",
                "--listen",
                &listen,
            ])
            .env("XDG_CONFIG_HOME", &home)
            .env("XDG_STATE_HOME", home.join("state"))
            .env(URL_ENV, server.url("/latest"))
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id();
        let stderr = child.stderr.take().unwrap();
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut relay = Proc {
            child,
            lines,
            seen: Vec::new(),
        };
        let wait = Duration::from_secs(20);
        relay.wait_line("listening on", wait);
        update::write_request(&state.join(update::REQUEST_FILE), update::Request::Install).unwrap();
        relay.wait_line("update: 99.1.0 is out", wait);
        relay.wait_line("update: installing 99.1.0", wait);
        relay.wait_line("update: in place, starting", wait);
        relay.wait_line("started after an update", wait);
        relay.wait_line("listening on", wait);
        assert!(
            std::fs::metadata(format!("/proc/{pid}")).is_ok(),
            "the same process goes on"
        );
        assert_ne!(
            std::fs::metadata(&exe).unwrap().ino(),
            inode,
            "the file was replaced"
        );
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), script);
        assert!(!state.join(update::REQUEST_FILE).exists());
        assert!(!state.join(update::DOWNLOAD_DIR).exists());
        let leftovers: Vec<_> = std::fs::read_dir(&bin)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(leftovers, ["synergy-middle"]);
        let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap();
        let args: Vec<&[u8]> = cmdline.split(|b| *b == 0).collect();
        assert_eq!(
            args.iter().filter(|a| **a == b"--after-update").count(),
            1,
            "{args:?}"
        );
        drop(relay);
        std::fs::remove_dir_all(&home).unwrap();
    }
}

/// Run by hand: `cargo test --test update -- --ignored`. Asks the real
/// GitHub once, through the system's certificates.
#[test]
#[ignore]
fn the_real_latest_release_reads() {
    let release = Client::new(true).check(LATEST_URL).unwrap();
    eprintln!("latest: {} {}", release.version, release.page);
    for a in &release.assets {
        eprintln!("  {} {}", a.name, a.url);
    }
    assert!(release.asset(SUMS).is_some());
}

/// Polls `u` until it is no longer checking or installing.
fn settle(u: &mut update::Updater, now: Instant) -> update::Status {
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        u.poll(now);
        let s = u.status();
        if !matches!(s.phase, update::Phase::Checking | update::Phase::Installing) {
            return s;
        }
        assert!(Instant::now() < end, "still busy: {s:?}");
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn checks_run_a_minute_after_start_then_daily_and_when_asked() {
    use update::{Phase, Policy, Updater};
    let server = Server::start();
    let state = scratch("updater");
    let (tx, woken) = mpsc::channel();
    let wake = Arc::new(Mutex::new(tx));
    let t0 = Instant::now();
    let mut u = Updater::new(
        Client::new(false),
        server.url("/latest"),
        Policy::Notify,
        t0,
        Some(&state),
        Arc::new(move || {
            let _ = wake.lock().unwrap().send(());
        }),
    );
    assert_eq!(u.status().phase, Phase::NotChecked);
    assert_eq!(u.poll(t0 + Duration::from_secs(59)), None);
    assert!(server.seen().is_empty(), "nothing before a minute");

    // Nothing published yet: GitHub answers 404 for a repository without
    // releases.
    u.poll(t0 + update::FIRST_CHECK_AFTER);
    let s = settle(&mut u, t0 + update::FIRST_CHECK_AFTER);
    assert!(
        matches!(&s.phase, Phase::Failed(why) if why.contains("404")),
        "{s:?}"
    );
    assert!(woken.try_recv().is_ok(), "the main loop is woken");

    let current = Version::current();
    publish(&server, current, b"same");
    update::write_request(&state.join(update::REQUEST_FILE), update::Request::Check).unwrap();
    let s = settle(&mut u, t0 + Duration::from_secs(61));
    assert_eq!(
        s,
        update::Status {
            phase: Phase::UpToDate,
            available: None
        }
    );
    assert!(!state.join(update::REQUEST_FILE).exists());
    let asked = server.seen().len();
    assert_eq!(asked, 2);

    // Not again until a day after the first check.
    settle(&mut u, t0 + Duration::from_secs(3600));
    assert_eq!(server.seen().len(), asked);
    publish(&server, NEXT, b"new");
    u.poll(t0 + update::FIRST_CHECK_AFTER + update::CHECK_EVERY);
    let s = settle(&mut u, t0 + update::FIRST_CHECK_AFTER + update::CHECK_EVERY);
    assert_eq!(s.phase, Phase::Available);
    let a = s.available.unwrap();
    assert_eq!((a.latest.as_str(), a.url), ("99.1.0", own_page(NEXT)));

    // Off: the daily check is skipped, asking still works.
    u.set_policy(Policy::Off);
    let day2 = t0 + update::FIRST_CHECK_AFTER + update::CHECK_EVERY * 2;
    settle(&mut u, day2);
    assert_eq!(server.seen().len(), asked + 1);
    update::write_request(&state.join(update::REQUEST_FILE), update::Request::Check).unwrap();
    settle(&mut u, day2);
    assert_eq!(server.seen().len(), asked + 2);
    std::fs::remove_dir_all(&state).unwrap();
}

#[test]
fn off_shows_as_off_until_a_check_is_asked_for() {
    use update::{Phase, Policy, Updater};
    let server = Server::start();
    let mut u = Updater::new(
        Client::new(false),
        server.url("/latest"),
        Policy::Off,
        Instant::now(),
        None,
        Arc::new(|| {}),
    );
    assert_eq!(u.status().phase, Phase::Off);
    settle(&mut u, Instant::now() + update::FIRST_CHECK_AFTER);
    assert!(server.seen().is_empty());
    publish(&server, NEXT, b"new");
    u.check_now();
    let s = settle(&mut u, Instant::now());
    assert_eq!(s.phase, Phase::Available);
}
