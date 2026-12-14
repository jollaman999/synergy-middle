//! One client connection: relays it to the upstream server.
//!
//! Server to client goes through the coalescer. Client to server is copied
//! unchanged.

use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::coalesce::Coalescer;
use crate::frame::{FrameBuf, is_abs_move};

/// Shortest read timeout; std rejects a zero timeout.
const MIN_WAIT: Duration = Duration::from_micros(50);
const STATS_EVERY: Duration = Duration::from_secs(60);

pub struct Stats {
    pub received: u64,
    pub sent: u64,
}

pub fn serve(
    client: TcpStream,
    upstream: SocketAddr,
    interval_us: Arc<AtomicU64>,
    moves_in: Arc<AtomicU64>,
) -> io::Result<Stats> {
    let server = TcpStream::connect_timeout(&upstream, Duration::from_secs(5))?;
    client.set_nodelay(true)?;
    server.set_nodelay(true)?;

    let up_client = client.try_clone()?;
    let up_server = server.try_clone()?;
    let upward = thread::spawn(move || {
        let (mut from, mut to) = (up_client, up_server);
        let _ = io::copy(&mut from, &mut to);
        let _ = to.shutdown(Shutdown::Both);
        let _ = from.shutdown(Shutdown::Both);
    });

    let result = downward(&server, &client, &interval_us, &moves_in);
    let _ = server.shutdown(Shutdown::Both);
    let _ = client.shutdown(Shutdown::Both);
    let _ = upward.join();
    result
}

fn downward(
    mut server: &TcpStream,
    mut client: &TcpStream,
    interval_us: &AtomicU64,
    moves_in: &AtomicU64,
) -> io::Result<Stats> {
    let mut frames = FrameBuf::new();
    let mut moves = Coalescer::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut out = Vec::with_capacity(64 * 1024);
    let mut next_stats = Instant::now() + STATS_EVERY;
    let (mut last_received, mut last_sent) = (0, 0);

    loop {
        let interval = Duration::from_micros(interval_us.load(Ordering::Relaxed));
        let now = Instant::now();
        let wait = moves
            .deadline(now, interval)
            .map(|due| due.saturating_duration_since(now).max(MIN_WAIT));
        server.set_read_timeout(wait)?;

        match server.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                frames.extend(&buf[..n]);
                while let Some(frame) = frames
                    .next_frame()
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
                {
                    if is_abs_move(&frame) {
                        moves_in.fetch_add(1, Ordering::Relaxed);
                        moves.on_move(frame);
                    } else {
                        if let Some(m) = moves.flush(Instant::now()) {
                            out.extend_from_slice(&m);
                        }
                        out.extend_from_slice(&frame);
                    }
                }
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }

        if let Some(m) = moves.on_tick(Instant::now(), interval) {
            out.extend_from_slice(&m);
        }
        if !out.is_empty() {
            client.write_all(&out)?;
            out.clear();
        }

        if Instant::now() >= next_stats {
            eprintln!(
                "moves last {}s: received {} sent {} interval {:.2}ms",
                STATS_EVERY.as_secs(),
                moves.received - last_received,
                moves.sent - last_sent,
                interval.as_secs_f64() * 1000.0
            );
            (last_received, last_sent) = (moves.received, moves.sent);
            next_stats += STATS_EVERY;
        }
    }

    if let Some(m) = moves.flush(Instant::now()) {
        let _ = client.write_all(&m);
    }
    Ok(Stats {
        received: moves.received,
        sent: moves.sent,
    })
}
