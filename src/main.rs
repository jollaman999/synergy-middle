use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::process::ExitCode;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use std::path::PathBuf;

use synergy_middle::adapt::{self, Controller, Probe};
use synergy_middle::config::{self, Mode, RawConfig};
use synergy_middle::relay;

const USAGE: &str = "\
usage: synergy-middle [--config FILE] [options]

Settings come from the config file (default ~/.config/synergy-middle/config.yaml,
on Windows %APPDATA%\\synergy-middle\\config.yaml) and the options below; an
option given here wins over the file. Each option may be given once.
Rates are in Hz: 125, 250, 500, 1000, 2000, 4000 or 8000.

  --config FILE              YAML config file to read
  --listen IP:PORT           where the local Synergy client connects (default 127.0.0.1:24800)
  --upstream HOST:PORT       the real Synergy server (required, here or in the file)
  --mode adaptive|fixed      follow the desktop backlog, or keep one rate
                             (default adaptive; Windows has fixed only)
  --polling-rate HZ          most cursor moves per second sent to the client;
                             the starting rate in adaptive mode (default 1000)
  --min-polling-rate HZ      lowest rate adaptive mode may pick (default 250)
  --max-polling-rate HZ      highest rate adaptive mode may pick (default 2000)
  --no-tray                  run without a tray icon
  --settings                 open the settings window
  --version                  print the version
  --help                     print this help";

#[derive(Debug, Default, PartialEq)]
struct Args {
    cli: RawConfig,
    config: Option<PathBuf>,
    settings: bool,
}

#[derive(Debug, PartialEq)]
enum Exit {
    Usage(String),
    Help,
    Version,
}

fn rate(flag: &str, v: String) -> Result<u32, Exit> {
    config::parse_rate(flag, &v).map_err(Exit::Usage)
}

fn parse_args(argv: impl IntoIterator<Item = String>) -> Result<Args, Exit> {
    let mut out = Args::default();
    let mut seen: Vec<String> = Vec::new();
    let mut args = argv.into_iter();
    while let Some(flag) = args.next() {
        if seen.contains(&flag) {
            return Err(Exit::Usage(format!("{flag} is given more than once")));
        }
        seen.push(flag.clone());
        let mut value = || {
            args.next()
                .ok_or_else(|| Exit::Usage(format!("{flag} needs a value")))
        };
        match flag.as_str() {
            "--config" => out.config = Some(PathBuf::from(value()?)),
            "--listen" => out.cli.listen = Some(value()?),
            "--upstream" => out.cli.upstream = Some(value()?),
            "--mode" => out.cli.mode = Some(value()?),
            "--polling-rate" => out.cli.polling_rate = Some(rate(&flag, value()?)?),
            "--min-polling-rate" => out.cli.min_polling_rate = Some(rate(&flag, value()?)?),
            "--max-polling-rate" => out.cli.max_polling_rate = Some(rate(&flag, value()?)?),
            "--no-tray" => {}
            "--settings" => out.settings = true,
            "-V" | "--version" => return Err(Exit::Version),
            "-h" | "--help" => return Err(Exit::Help),
            _ => return Err(Exit::Usage(format!("unknown option {flag}"))),
        }
    }
    Ok(out)
}

/// How often a run of identical upstream failures is summed up in the log.
const FAILURE_SUMMARY_EVERY: Duration = Duration::from_secs(60);

/// Keeps the log short while the upstream server cannot be reached: the
/// first failure and every change are logged, a run of the same failure is
/// summed up once a minute.
#[derive(Default)]
struct Attempts {
    failing: Option<String>,
    repeats: u64,
    since: Option<Instant>,
}

impl Attempts {
    /// Lines to log for a failed attempt by the client at `peer`.
    fn failed(&mut self, peer: &str, error: String, now: Instant) -> Vec<String> {
        if self.failing.as_ref() == Some(&error) {
            self.repeats += 1;
            let since = *self.since.get_or_insert(now);
            if now.duration_since(since) < FAILURE_SUMMARY_EVERY {
                return Vec::new();
            }
            return self.summary(now).into_iter().collect();
        }
        let mut lines: Vec<String> = self.summary(now).into_iter().collect();
        lines.push(format!(
            "client {peer} connected but the upstream server is unreachable: {error}"
        ));
        self.failing = Some(error);
        lines
    }

    /// Lines to log for a successful attempt, before the line that names
    /// the new connection.
    fn succeeded(&mut self, now: Instant) -> Vec<String> {
        let line = self.summary(now);
        self.failing = None;
        line.into_iter().collect()
    }

    fn summary(&mut self, now: Instant) -> Option<String> {
        let since = self.since.replace(now)?;
        let repeats = std::mem::take(&mut self.repeats);
        let error = self.failing.as_ref()?;
        (repeats > 0).then(|| {
            format!(
                "{repeats} connection attempts failed in the last {:.0} s: {error}",
                now.duration_since(since).as_secs_f64()
            )
        })
    }
}

/// Resolves and connects to the upstream server for one client.
fn open_upstream(upstream: &str, listen: SocketAddr) -> Result<(TcpStream, SocketAddr), String> {
    let addr = match upstream.to_socket_addrs().map(|mut a| a.next()) {
        Ok(Some(a)) => a,
        Ok(None) => return Err(format!("no address for {upstream}")),
        Err(e) => return Err(format!("cannot resolve {upstream}: {e}")),
    };
    if config::reaches_listen(listen, addr) {
        return Err(format!(
            "upstream resolves to our own listen address ({upstream} is {addr})"
        ));
    }
    match relay::connect(addr) {
        Ok(s) => Ok((s, addr)),
        Err(e) => Err(format!("cannot connect to {upstream} ({addr}): {e}")),
    }
}

fn main() -> ExitCode {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(a) => a,
        Err(Exit::Version) => {
            println!("synergy-middle {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Err(Exit::Help) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(Exit::Usage(e)) => {
            eprintln!("{e}");
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    if args.settings {
        eprintln!("--settings is not implemented yet");
        return ExitCode::FAILURE;
    }

    let (file, path) = match config::load_file(args.config.as_deref()) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    let source = match &path {
        Some(p) => p.display().to_string(),
        None => "command line only".to_string(),
    };
    let cfg = match config::resolve(args.cli, file) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("invalid settings ({source}): {e}");
            return ExitCode::from(2);
        }
    };

    let listener = match TcpListener::bind(cfg.listen) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("cannot listen on {}: {e}", cfg.listen);
            return ExitCode::FAILURE;
        }
    };
    let interval_us = Arc::new(AtomicU64::new(config::interval_us(cfg.polling_rate)));
    let moves_in = Arc::new(AtomicU64::new(0));
    eprintln!(
        "synergy-middle {} settings from {}",
        env!("CARGO_PKG_VERSION"),
        source
    );
    eprintln!(
        "listening on {} -> {} mode {} polling rate {}Hz",
        cfg.listen,
        cfg.upstream,
        cfg.mode.as_str(),
        cfg.polling_rate
    );
    if cfg.mode == Mode::Adaptive {
        eprintln!(
            "adapting in steps between {}Hz and {}Hz",
            cfg.min_polling_rate, cfg.max_polling_rate
        );
        adapt::spawn(
            Arc::clone(&interval_us),
            Arc::clone(&moves_in),
            Controller::new(cfg.min_polling_rate, cfg.max_polling_rate, cfg.polling_rate),
            Probe::new(cfg.listen),
        );
    }

    let attempts = Arc::new(Mutex::new(Attempts::default()));
    for conn in listener.incoming() {
        let client = match conn {
            Ok(c) => c,
            Err(e) => {
                eprintln!("accept failed: {e}");
                continue;
            }
        };
        let peer = client
            .peer_addr()
            .map(|a| a.to_string())
            .unwrap_or_default();
        let upstream = cfg.upstream.clone();
        let listen = cfg.listen;
        let interval_us = Arc::clone(&interval_us);
        let moves_in = Arc::clone(&moves_in);
        let attempts = Arc::clone(&attempts);
        thread::spawn(move || {
            let opened = open_upstream(&upstream, listen);
            let lines = {
                let mut a = attempts.lock().unwrap_or_else(|e| e.into_inner());
                match &opened {
                    Ok(_) => a.succeeded(Instant::now()),
                    Err(e) => a.failed(&peer, e.clone(), Instant::now()),
                }
            };
            for line in lines {
                eprintln!("{line}");
            }
            let Ok((server, addr)) = opened else {
                return;
            };
            eprintln!("client {peer} connected to upstream {upstream} ({addr})");
            match relay::serve(client, server, interval_us, moves_in) {
                Ok(s) => eprintln!(
                    "client {peer} closed: moves received {} sent {}",
                    s.received, s.sent
                ),
                Err(e) => eprintln!("client {peer} ended: {e}"),
            }
        });
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Args, Exit> {
        parse_args(args.iter().map(|s| s.to_string()))
    }

    #[test]
    fn reads_every_option() {
        let a = parse(&[
            "--config",
            "c.yaml",
            "--listen",
            "127.0.0.1:24801",
            "--upstream",
            "192.0.2.10:24800",
            "--mode",
            "adaptive",
            "--polling-rate",
            "500",
            "--min-polling-rate",
            "250",
            "--max-polling-rate",
            "2000",
            "--no-tray",
        ])
        .unwrap();
        assert_eq!(
            a,
            Args {
                cli: RawConfig {
                    listen: Some("127.0.0.1:24801".into()),
                    upstream: Some("192.0.2.10:24800".into()),
                    mode: Some("adaptive".into()),
                    polling_rate: Some(500),
                    min_polling_rate: Some(250),
                    max_polling_rate: Some(2000),
                },
                config: Some(PathBuf::from("c.yaml")),
                settings: false,
            }
        );
        assert!(parse(&["--settings"]).unwrap().settings);
    }

    #[test]
    fn the_same_option_twice_is_an_error() {
        for args in [
            &["--polling-rate", "250", "--polling-rate", "500"][..],
            &["--no-tray", "--no-tray"],
            &["--upstream", "a:1", "--upstream", "a:1"],
        ] {
            match parse(args) {
                Err(Exit::Usage(e)) => assert!(e.contains("more than once"), "{e}"),
                other => panic!("{args:?} -> {other:?}"),
            }
        }
    }

    #[test]
    fn repeated_upstream_failures_are_summed_up() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let refused = || "cannot connect to a:1: refused".to_string();
        let mut a = Attempts::default();
        assert!(a.succeeded(at(0)).is_empty(), "nothing failed before");
        assert_eq!(
            a.failed("p:1", refused(), at(0)),
            [
                "client p:1 connected but the upstream server is unreachable: cannot connect to a:1: refused"
            ]
        );
        for s in 1..60 {
            assert!(a.failed("p:1", refused(), at(s)).is_empty(), "second {s}");
        }
        assert_eq!(
            a.failed("p:1", refused(), at(61)),
            ["60 connection attempts failed in the last 61 s: cannot connect to a:1: refused"]
        );
        assert!(a.failed("p:1", refused(), at(62)).is_empty());
        assert_eq!(
            a.failed("p:2", "cannot resolve a:1: unknown".to_string(), at(70)),
            [
                "1 connection attempts failed in the last 9 s: cannot connect to a:1: refused",
                "client p:2 connected but the upstream server is unreachable: cannot resolve a:1: unknown",
            ]
        );
        assert!(a.succeeded(at(71)).is_empty());
        assert!(a.succeeded(at(72)).is_empty());
        assert_eq!(
            a.failed("p:1", refused(), at(80)),
            [
                "client p:1 connected but the upstream server is unreachable: cannot connect to a:1: refused"
            ]
        );
        assert!(a.failed("p:1", refused(), at(81)).is_empty());
        assert_eq!(
            a.succeeded(at(85)),
            ["1 connection attempts failed in the last 5 s: cannot connect to a:1: refused"]
        );
    }

    #[test]
    fn bad_rates_and_options_are_errors() {
        for bad in ["0", "124", "126", "250.0", "0x7D", "0o175", "-250", "8001"] {
            match parse(&["--polling-rate", bad]) {
                Err(Exit::Usage(e)) => {
                    assert!(e.contains("125, 250, 500, 1000, 2000, 4000, 8000"), "{e}")
                }
                other => panic!("{bad} -> {other:?}"),
            }
        }
        assert!(matches!(
            parse(&["--interval-ms", "4"]),
            Err(Exit::Usage(_))
        ));
        assert!(matches!(parse(&["--polling-rate"]), Err(Exit::Usage(_))));
        assert_eq!(parse(&["--help"]), Err(Exit::Help));
        assert_eq!(parse(&["-V"]), Err(Exit::Version));
    }
}
