use std::net::{SocketAddr, TcpListener, ToSocketAddrs};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::thread;

use synergy_middle::relay;

const USAGE: &str = "\
usage: synergy-middle --upstream HOST:PORT [options]

  --listen ADDR:PORT   where the local Synergy client connects (default 127.0.0.1:24800)
  --upstream HOST:PORT the real Synergy server
  --interval-ms MS     minimum gap between cursor moves sent to the client (default 4)";

struct Config {
    listen: String,
    upstream: SocketAddr,
    interval_us: u64,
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
    let mut interval_us = 4000;
    let mut args = std::env::args().skip(1);
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--listen" => listen = value()?,
            "--upstream" => upstream = Some(value()?),
            "--interval-ms" => interval_us = parse_ms(&value()?)?,
            "-h" | "--help" => return Err(String::new()),
            _ => return Err(format!("unknown option {flag}")),
        }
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
        interval_us,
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
    eprintln!(
        "listening on {} -> {} interval {:.2}ms",
        cfg.listen,
        cfg.upstream,
        cfg.interval_us as f64 / 1000.0
    );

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
        thread::spawn(move || {
            eprintln!("client {peer} connected");
            match relay::serve(client, upstream, interval_us) {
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
