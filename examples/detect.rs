//! Shows what adaptive mode would watch for a relay listening on PORT,
//! without touching the relay. Only reads socket lists and /proc.
//!
//! detect PORT|IP:PORT [SECONDS]
//!
//! With SECONDS it keeps looking, every 100 ms, until something is found or
//! the time is up; a client that reconnects often may be between connections
//! at any one moment.

use std::net::SocketAddr;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use synergy_middle::detect::detect;
use synergy_middle::diag::SockDiag;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let listen: Option<SocketAddr> = match args.first() {
        Some(a) if a.contains(':') => a.parse().ok(),
        Some(a) => a
            .parse::<u16>()
            .ok()
            .map(|p| SocketAddr::from(([127, 0, 0, 1], p))),
        None => None,
    };
    let (Some(listen), true) = (listen, args.len() <= 2) else {
        eprintln!("usage: detect PORT|IP:PORT [SECONDS]");
        return ExitCode::FAILURE;
    };
    let wait = Duration::from_secs_f64(args.get(1).and_then(|s| s.parse().ok()).unwrap_or(0.0));
    let started = Instant::now();
    let found = loop {
        let t = Instant::now();
        let found = detect(listen);
        let took = t.elapsed();
        if found.is_ok() || started.elapsed() >= wait {
            break (found, took);
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let (found, took) = found;
    match found {
        Ok(s) => {
            println!("adaptive signal: {s} (lookup took {took:?})");
            let mut diag = SockDiag::open().ok();
            for ino in &s.inodes {
                let q = diag.as_mut().map(|d| d.recv_queue(*ino));
                println!("  socket {ino}: Recv-Q {q:?}");
            }
            ExitCode::SUCCESS
        }
        Err(why) => {
            println!("adaptive signal: none ({why}) (lookup took {took:?})");
            ExitCode::FAILURE
        }
    }
}
