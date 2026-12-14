use std::net::{SocketAddr, TcpListener, ToSocketAddrs};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::thread;

use synergy_middle::adapt::{self, Controller, Probe};
use synergy_middle::relay;

const USAGE: &str = "\
usage: synergy-middle --upstream HOST:PORT [options]

  --listen ADDR:PORT     where the local Synergy client connects (default 127.0.0.1:24800)
  --upstream HOST:PORT   the real Synergy server
  --mode adaptive|fixed  adapt the interval to the compositor backlog, or keep it (default adaptive)
  --interval-ms MS       starting interval, or the interval in fixed mode (default 4)
  --min-ms MS            shortest adaptive interval (default 1)
  --max-ms MS            longest adaptive interval (default 16)
  --client-process NAME  local Synergy client process (default synergy-core)
  --compositor NAME      compositor process that reads the libei socket (default gnome-shell)";

struct Config {
    listen: String,
    upstream: SocketAddr,
    adaptive: bool,
    interval_us: u64,
    min_us: u64,
    max_us: u64,
    client_process: String,
    compositor: String,
}

fn parse_ms(v: &str) -> Result<u64, String> {
    let ms: f64 = v.parse().map_err(|_| format!("not a number: {v}"))?;
    if !(0.0..=1000.0).contains(&ms) {
        return Err(format!("out of range: {v}"));
    }
    Ok((ms * 1000.0).round() as u64)
}

fn parse_args() -> Result<Config, String> {
    let mut listen = "127.0.0.1:24800".to_string();
    let mut upstream = None;
    let mut adaptive = true;
    let mut interval_us = 4000;
    let mut min_us = 1000;
    let mut max_us = 16000;
    let mut client_process = "synergy-core".to_string();
    let mut compositor = "gnome-shell".to_string();
    let mut args = std::env::args().skip(1);
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--listen" => listen = value()?,
            "--upstream" => upstream = Some(value()?),
            "--mode" => {
                adaptive = match value()?.as_str() {
                    "adaptive" => true,
                    "fixed" => false,
                    other => return Err(format!("unknown mode {other}")),
                }
            }
            "--interval-ms" => interval_us = parse_ms(&value()?)?,
            "--min-ms" => min_us = parse_ms(&value()?)?,
            "--max-ms" => max_us = parse_ms(&value()?)?,
            "--client-process" => client_process = value()?,
            "--compositor" => compositor = value()?,
            "-h" | "--help" => return Err(String::new()),
            _ => return Err(format!("unknown option {flag}")),
        }
    }
    if min_us > max_us {
        return Err("--min-ms is larger than --max-ms".into());
    }
    if adaptive {
        interval_us = interval_us.clamp(min_us, max_us);
    }
    let upstream = upstream.ok_or("--upstream is required")?;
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
        client_process,
        compositor,
    })
}

fn main() -> ExitCode {
    let cfg = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            if !e.is_empty() {
                eprintln!("{e}");
            }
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
        let peer = client.peer_addr().map(|a| a.to_string()).unwrap_or_default();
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
