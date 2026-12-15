//! One client connection: relays it to the upstream server.
//!
//! Server to client goes through the coalescer, which smooths the moves
//! while `smoothing` is set. Client to server is copied unchanged.

use std::io::{self, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::coalesce::Coalescer;
use crate::frame::{FrameBuf, is_abs_move, trim};
use crate::trace::{self, Event, SendKind, TRACE};
use crate::wait::{self, ClientQueue};

const STATS_EVERY: Duration = Duration::from_secs(60);

pub struct Stats {
    pub received: u64,
    pub sent: u64,
}

/// Opens the connection to the upstream server.
pub fn connect(upstream: SocketAddr) -> io::Result<TcpStream> {
    TcpStream::connect_timeout(&upstream, Duration::from_secs(5))
}

pub fn serve(
    client: TcpStream,
    server: TcpStream,
    interval_us: Arc<AtomicU64>,
    moves_in: Arc<AtomicU64>,
    smoothing: Arc<AtomicBool>,
) -> io::Result<Stats> {
    client.set_nodelay(true)?;
    server.set_nodelay(true)?;

    let up_client = client.try_clone()?;
    let up_server = server.try_clone()?;
    let upward = thread::spawn(move || {
        crate::rt::raise_this_thread();
        let (mut from, mut to) = (up_client, up_server);
        let _ = io::copy(&mut from, &mut to);
        let _ = to.shutdown(Shutdown::Both);
        let _ = from.shutdown(Shutdown::Both);
    });

    wait::precise_timers();
    let conn = TRACE.next_conn();
    TRACE.record(Instant::now(), Event::Open { conn });
    let result = downward(conn, &server, &client, &interval_us, &moves_in, &smoothing);
    TRACE.record(Instant::now(), Event::Close { conn });
    let _ = server.shutdown(Shutdown::Both);
    let _ = client.shutdown(Shutdown::Both);
    let _ = upward.join();
    result
}

fn downward(
    conn: u64,
    server: &TcpStream,
    mut client: &TcpStream,
    interval_us: &AtomicU64,
    moves_in: &AtomicU64,
    smoothing: &AtomicBool,
) -> io::Result<Stats> {
    let mut frames = FrameBuf::new();
    let mut moves = Coalescer::new();
    let mut queue = ClientQueue::new(client);
    let mut buf = vec![0u8; 64 * 1024];
    let mut out = Vec::new();
    let mut stats_from = Instant::now();
    let (mut last_received, mut last_sent) = (0, 0);

    loop {
        let us = interval_us.load(Ordering::Relaxed).max(1);
        let interval = Duration::from_micros(us);
        moves.set_smoothing(smoothing.load(Ordering::Relaxed), Instant::now());

        match wait::read_until(server, &mut buf, moves.deadline(Instant::now())) {
            Ok(Some(0)) => break,
            Ok(Some(n)) => {
                let now = Instant::now();
                let (mut n_moves, mut n_other) = (0, 0);
                frames.extend(&buf[..n]);
                while let Some(frame) = frames
                    .next_frame()
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
                {
                    if is_abs_move(&frame) {
                        n_moves += 1;
                        moves_in.fetch_add(1, Ordering::Relaxed);
                        moves.on_move(frame, now);
                    } else {
                        n_other += 1;
                        let tick = moves.tick_at();
                        if let Some(m) = moves.flush(now) {
                            out.extend_from_slice(&m);
                            if TRACE.on() {
                                trace_send(conn, now, tick, SendKind::Flush, us);
                            }
                        }
                        if TRACE.on() && !trace::is_key(&frame) {
                            let code = trace::code_of(&frame);
                            TRACE.record(now, Event::Msg { conn, code });
                        }
                        out.extend_from_slice(&frame);
                    }
                }
                TRACE.record(
                    now,
                    Event::Recv {
                        conn,
                        bytes: n,
                        moves: n_moves,
                        other: n_other,
                    },
                );
            }
            Ok(None) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }

        let now = Instant::now();
        if moves.is_due(now) {
            let tick = moves.tick_at();
            let unread = queue.unread();
            if unread > 0 {
                moves.hold(now, interval);
                if TRACE.on() {
                    let late_us = tick.map_or(0, |t| trace::late_us(now, t));
                    TRACE.record(
                        now,
                        Event::Hold {
                            conn,
                            unread,
                            late_us,
                        },
                    );
                }
            } else if let Some(m) = moves.on_tick(now, interval) {
                out.extend_from_slice(&m);
                if TRACE.on() {
                    let kind = if tick.is_some() {
                        SendKind::Tick
                    } else {
                        SendKind::Fresh
                    };
                    trace_send(conn, now, tick, kind, us);
                }
            }
        }
        if !out.is_empty() {
            client.write_all(&out)?;
            trim(&mut out);
        }

        let elapsed = now.saturating_duration_since(stats_from);
        if elapsed >= STATS_EVERY {
            eprintln!(
                "moves last {:.0}s: received {} sent {} polling rate {}Hz",
                elapsed.as_secs_f64(),
                moves.received - last_received,
                moves.sent - last_sent,
                1_000_000 / us
            );
            (last_received, last_sent) = (moves.received, moves.sent);
            stats_from = now;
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

/// Records a move sent at `now` for the tick at `tick`.
fn trace_send(conn: u64, now: Instant, tick: Option<Instant>, kind: SendKind, interval_us: u64) {
    TRACE.record(
        now,
        Event::Send {
            conn,
            kind,
            late_us: tick.map_or(0, |t| trace::late_us(now, t)),
            interval_us,
        },
    );
}
