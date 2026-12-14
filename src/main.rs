use std::net::{SocketAddr, TcpListener, ToSocketAddrs};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::thread;

use std::path::PathBuf;

use synergy_middle::adapt::{self, Controller, Probe};
use synergy_middle::config::{self, FileConfig};
use synergy_middle::relay;

const USAGE: &str = "\
usage: synergy-middle [--config FILE] [options]

Settings come from the config file (default ~/.config/synergy-middle/config.yaml)
and the options below; an option given here wins over the file.

  --config FILE          YAML config file to read
  --listen ADDR:PORT     where the local Synergy client connects (default 127.0.0.1:24800)
  --upstream HOST:PORT   the real Synergy server (required, here or in the file)
  --mode adaptive|fixed  adapt the interval to the compositor backlog, or keep it (default adaptive)
  --interval-ms MS       starting interval, or the interval in fixed mode (default 4)
  --min-ms MS            shortest adaptive interval (default 1)
  --max-ms MS            longest adaptive interval (default 16)
  --client-process NAME  local Synergy client process (default synergy-core)
  --compositor NAME      compositor process that reads the libei socket (default gnome-shell)
  --version              print the version";

struct Config {
    listen: String,
    upstream: SocketAddr,
    adaptive: bool,
    interval_us: u64,
    min_us: u64,
    max_us: u64,
    client_process: String,
    compositor: String,
    source: String,
}

enum Exit {
    Usage(String),
    Version,
}

fn ms_to_us(name: &str, ms: f64) -> Result<u64, String> {
    if !(0.0..=1000.0).contains(&ms) {
        return Err(format!("{name} out of range (0 to 1000 ms): {ms}"));
    }
    Ok((ms * 1000.0).round() as u64)
}

fn parse_ms(name: &str, v: &str) -> Result<f64, String> {
    v.parse()
        .map_err(|_| format!("{name} is not a number: {v}"))
}

fn parse_args() -> Result<Config, Exit> {
    let mut cli = FileConfig::default();
    let mut config_path: Option<PathBuf> = None;
    let mut args = std::env::args().skip(1);
    while let Some(flag) = args.next() {
        let mut value = || {
            args.next()
                .ok_or_else(|| Exit::Usage(format!("{flag} needs a value")))
        };
        match flag.as_str() {
            "--config" => config_path = Some(PathBuf::from(value()?)),
            "--listen" => cli.listen = Some(value()?),
            "--upstream" => cli.upstream = Some(value()?),
            "--mode" => cli.mode = Some(value()?),
            "--interval-ms" => {
                cli.interval_ms = Some(parse_ms(&flag, &value()?).map_err(Exit::Usage)?)
            }
            "--min-ms" => cli.min_ms = Some(parse_ms(&flag, &value()?).map_err(Exit::Usage)?),
            "--max-ms" => cli.max_ms = Some(parse_ms(&flag, &value()?).map_err(Exit::Usage)?),
            "--client-process" => cli.client_process = Some(value()?),
            "--compositor" => cli.compositor = Some(value()?),
            "-V" | "--version" => return Err(Exit::Version),
            "-h" | "--help" => return Err(Exit::Usage(String::new())),
            _ => return Err(Exit::Usage(format!("unknown option {flag}"))),
        }
    }

    // An explicit --config must exist; the default path is optional.
    let (file, source) = match config_path {
        Some(path) => (
            config::load(&path).map_err(Exit::Usage)?,
            path.display().to_string(),
        ),
        None => match config::default_path() {
            Some(path) if path.exists() => (
                config::load(&path).map_err(Exit::Usage)?,
                path.display().to_string(),
            ),
            _ => (FileConfig::default(), "command line only".to_string()),
        },
    };
    merge(cli, file, source).map_err(Exit::Usage)
}

fn merge(cli: FileConfig, file: FileConfig, source: String) -> Result<Config, String> {
    let listen = cli
        .listen
        .or(file.listen)
        .unwrap_or_else(|| "127.0.0.1:24800".into());
    let adaptive = match cli.mode.or(file.mode).as_deref() {
        None | Some("adaptive") => true,
        Some("fixed") => false,
        Some(other) => return Err(format!("unknown mode {other} (adaptive or fixed)")),
    };
    let mut interval_us = ms_to_us(
        "interval_ms",
        cli.interval_ms.or(file.interval_ms).unwrap_or(4.0),
    )?;
    let min_us = ms_to_us("min_ms", cli.min_ms.or(file.min_ms).unwrap_or(1.0))?;
    let max_us = ms_to_us("max_ms", cli.max_ms.or(file.max_ms).unwrap_or(16.0))?;
    if min_us > max_us {
        return Err("min_ms is larger than max_ms".into());
    }
    if adaptive {
        interval_us = interval_us.clamp(min_us, max_us);
    }
    let upstream = cli
        .upstream
        .or(file.upstream)
        .ok_or("upstream is required: set it in the config file or pass --upstream")?;
    let upstream = upstream
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve {upstream}: {e}"))?
        .next()
        .ok_or(format!("cannot resolve {upstream}"))?;
    Ok(Config {
        listen,
        upstream,
        adaptive,
        interval_us,
        min_us,
        max_us,
        client_process: cli
            .client_process
            .or(file.client_process)
            .unwrap_or_else(|| "synergy-core".into()),
        compositor: cli
            .compositor
            .or(file.compositor)
            .unwrap_or_else(|| "gnome-shell".into()),
        source,
    })
}

fn main() -> ExitCode {
    let cfg = match parse_args() {
        Ok(c) => c,
        Err(Exit::Version) => {
            println!("synergy-middle {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Err(Exit::Usage(e)) => {
            if e.is_empty() {
                println!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            eprintln!("{e}");
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    let listener = match TcpListener::bind(&cfg.listen) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("cannot listen on {}: {e}", cfg.listen);
            return ExitCode::FAILURE;
        }
    };
    let interval_us = Arc::new(AtomicU64::new(cfg.interval_us));
    let moves_in = Arc::new(AtomicU64::new(0));
    eprintln!(
        "synergy-middle {} settings from {}",
        env!("CARGO_PKG_VERSION"),
        cfg.source
    );
    eprintln!(
        "listening on {} -> {} mode {} interval {:.2}ms",
        cfg.listen,
        cfg.upstream,
        if cfg.adaptive { "adaptive" } else { "fixed" },
        cfg.interval_us as f64 / 1000.0
    );
    if cfg.adaptive {
        eprintln!(
            "adapting in steps between {:.2}ms and {:.2}ms from the {} backlog of {}",
            cfg.min_us as f64 / 1000.0,
            cfg.max_us as f64 / 1000.0,
            cfg.compositor,
            cfg.client_process
        );
        adapt::spawn(
            Arc::clone(&interval_us),
            Arc::clone(&moves_in),
            Controller::new(cfg.min_us, cfg.max_us, cfg.interval_us),
            Probe::new(&cfg.client_process, &cfg.compositor),
        );
    }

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
        let upstream = cfg.upstream;
        let interval_us = Arc::clone(&interval_us);
        let moves_in = Arc::clone(&moves_in);
        thread::spawn(move || {
            eprintln!("client {peer} connected");
            match relay::serve(client, upstream, interval_us, moves_in) {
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
