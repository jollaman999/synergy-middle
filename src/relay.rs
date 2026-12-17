//! One client connection: relays it to the upstream server.
//!
//! Server to client goes through the coalescer, which smooths the moves
//! while `smoothing` is set. Client to server is copied unchanged, except
//! that with a clipboard hub the clipboard frames are sorted out as
//! `clipboard` describes, and that the answers to the probes `roundtrip`
//! puts behind the moves are taken out.

use std::io::{self, Read};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::clipboard::{ClipLink, Down, DownRoute, Hub, ServerEnd, UpFilter};
use crate::coalesce::Coalescer;
use crate::frame::{FrameBuf, is_abs_move, trim};
use crate::roundtrip::{self, Conn, RoundTrips};
use crate::rt::Breather;
use crate::trace::{self, Event, SendKind, TRACE};
use crate::wait::{self, ClientQueue};

const STATS_EVERY: Duration = Duration::from_secs(60);
/// Longest the server may take none of what the client sends before the
/// connection is taken for gone and cut off, as the clipboard hub allows
/// for its own frames.
pub const SEND_WAIT: Duration = Duration::from_secs(5);

pub struct Stats {
    pub received: u64,
    pub sent: u64,
}

/// Opens the connection to the upstream server.
pub fn connect(upstream: SocketAddr) -> io::Result<TcpStream> {
    TcpStream::connect_timeout(&upstream, Duration::from_secs(5))
}

/// `interval_us` is the tick in microseconds and `rate_hz` the polling rate
/// it was made from, for the log: an interval in whole microseconds can
/// stand for more than one rate.
pub fn serve(
    client: TcpStream,
    server: TcpStream,
    interval_us: Arc<AtomicU64>,
    rate_hz: Arc<AtomicU32>,
    moves_in: Arc<AtomicU64>,
    smoothing: Arc<AtomicBool>,
) -> io::Result<Stats> {
    serve_with(
        client,
        server,
        interval_us,
        rate_hz,
        moves_in,
        smoothing,
        None,
        None,
    )
}

/// Like `serve`, sharing the clipboard through `clip` and timing the
/// client through `trips` when given.
#[allow(clippy::too_many_arguments)]
pub fn serve_with(
    client: TcpStream,
    server: TcpStream,
    interval_us: Arc<AtomicU64>,
    rate_hz: Arc<AtomicU32>,
    moves_in: Arc<AtomicU64>,
    smoothing: Arc<AtomicBool>,
    clip: Option<&Hub>,
    trips: Option<&Arc<RoundTrips>>,
) -> io::Result<Stats> {
    client.set_nodelay(true)?;
    server.set_nodelay(true)?;

    let trip = trips.map(|t| Arc::new(t.connection()));
    let filter = || match &trip {
        Some(c) => UpFilter::with_round_trips(Arc::clone(c)),
        None => UpFilter::new(),
    };
    let up_client = client.try_clone()?;
    let up_server = server.try_clone()?;
    let (upward, link) = match clip {
        None => (
            {
                let filter = trip.is_some().then(filter);
                thread::spawn(move || {
                    crate::rt::raise_this_thread();
                    let (mut from, mut to) = (up_client, up_server);
                    let _ = match filter {
                        Some(f) => copy_filtered(&mut from, &mut to, f),
                        None => copy(&mut from, &mut to),
                    };
                    let _ = to.shutdown(Shutdown::Both);
                    let _ = from.shutdown(Shutdown::Both);
                })
            },
            None,
        ),
        Some(hub) => {
            let to_close = server.try_clone()?;
            let to = Arc::new(Mutex::new(up_server));
            let link = Arc::new(hub.link(Arc::clone(&to) as crate::clipboard::Uplink));
            let up_link = Arc::clone(&link);
            let filter = filter();
            (
                thread::spawn(move || {
                    crate::rt::raise_this_thread();
                    upward_frames(&up_client, &to, &up_link, filter);
                    let _ = to_close.shutdown(Shutdown::Both);
                    let _ = up_client.shutdown(Shutdown::Both);
                }),
                Some(link),
            )
        }
    };

    wait::precise_timers();
    let conn = TRACE.next_conn();
    TRACE.record(Instant::now(), Event::Open { conn });
    let rate = (&*interval_us, &*rate_hz);
    let result = downward(
        conn,
        &server,
        &client,
        rate,
        &moves_in,
        &smoothing,
        link.as_deref(),
        trip.as_deref(),
    );
    TRACE.record(Instant::now(), Event::Close { conn });
    let _ = server.shutdown(Shutdown::Both);
    let _ = client.shutdown(Shutdown::Both);
    let _ = upward.join();
    result
}

/// Copies `from` to `to` until `from` ends, sleeping a moment now and then
/// if it never has to wait (see `rt::Breather`).
fn copy(from: &mut TcpStream, to: &mut TcpStream) -> io::Result<()> {
    let mut buf = vec![0u8; 64 * 1024];
    let mut breather = Breather::new();
    loop {
        breather.breathe();
        let n = match from.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        send_up(to, &buf[..n])?;
    }
}

/// Like `copy`, passing on what `filter` lets through.
fn copy_filtered(from: &mut TcpStream, to: &mut TcpStream, mut filter: UpFilter) -> io::Result<()> {
    let mut buf = vec![0u8; 64 * 1024];
    let mut out = Vec::new();
    let mut breather = Breather::new();
    loop {
        breather.breathe();
        let n = match from.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        filter.feed(&buf[..n], false, &mut out);
        if !out.is_empty() {
            send_up(to, &out)?;
            trim(&mut out);
        }
    }
}

/// Client to server, frame by frame, with the hub's frames written in
/// between. Reads block; a frame that goes on keeps the server end locked
/// until its last byte is written. The hub lets this thread in between its
/// frames (see `ClipLink::lock_uplink`).
fn upward_frames(
    mut from: &TcpStream,
    to: &Mutex<TcpStream>,
    link: &ClipLink,
    mut filter: UpFilter,
) {
    let mut buf = vec![0u8; 64 * 1024];
    let mut out = Vec::new();
    let mut held = None;
    let mut breather = Breather::new();
    loop {
        breather.breathe();
        let n = match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let mid_frame = filter.feed(&buf[..n], link.active(), &mut out);
        if !out.is_empty() {
            let server = held.get_or_insert_with(|| link.lock_uplink(to));
            if send_up(&mut **server, &out).is_err() {
                break;
            }
            trim(&mut out);
        }
        if !mid_frame {
            held = None;
        }
    }
}

/// Writes `data` to the server, failing when it takes none of it for
/// `SEND_WAIT`, and says so then: such a server is gone without saying so.
/// The caller cuts the connection off on any error.
/// Writes to the client with the same limit: a client that takes nothing
/// for `SEND_WAIT` (stopped, or reading nothing) ends the connection
/// instead of holding the relay's thread for good.
fn send_down(client: &TcpStream, data: &[u8]) -> io::Result<()> {
    let result = crate::clipboard::write_by(client, data, SEND_WAIT);
    if let Err(e) = &result
        && matches!(
            e.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        )
    {
        eprintln!(
            "relay: the client took nothing for {}s; connection closed",
            SEND_WAIT.as_secs()
        );
    }
    result
}

fn send_up<W: ServerEnd + ?Sized>(server: &mut W, data: &[u8]) -> io::Result<()> {
    let result = server.write_within(data, SEND_WAIT);
    if let Err(e) = &result
        && matches!(
            e.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        )
    {
        eprintln!(
            "relay: the server took nothing for {}s; connection closed",
            SEND_WAIT.as_secs()
        );
    }
    result
}

fn downward(
    conn: u64,
    server: &TcpStream,
    client: &TcpStream,
    (interval_us, rate_hz): (&AtomicU64, &AtomicU32),
    moves_in: &AtomicU64,
    smoothing: &AtomicBool,
    clip: Option<&ClipLink>,
    trips: Option<&Conn>,
) -> io::Result<Stats> {
    let mut clip_route = DownRoute::new();
    let mut frames = FrameBuf::new();
    let mut moves = Coalescer::new();
    let mut queue = ClientQueue::new(client);
    let mut buf = vec![0u8; 64 * 1024];
    let mut out = Vec::new();
    let mut stats_from = Instant::now();
    let (mut last_received, mut last_sent) = (0, 0);
    let mut breather = Breather::new();

    loop {
        breather.breathe();
        let us = interval_us.load(Ordering::Relaxed).max(1);
        let interval = Duration::from_micros(us);
        moves.set_smoothing(smoothing.load(Ordering::Relaxed), Instant::now());

        match wait::read_until(server, &mut buf, moves.deadline(Instant::now())) {
            Ok(Some(0)) => break,
            Ok(Some(n)) => {
                let now = Instant::now();
                let (mut n_moves, mut n_other, mut key_bytes) = (0, 0, 0);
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
                        if let Some(link) = clip {
                            match clip_route.route(&frame, link.active()) {
                                Down::Take => {
                                    link.send_down(frame);
                                    continue;
                                }
                                Down::Copy => link.send_down(frame.clone()),
                                Down::Pass => {}
                            }
                        }
                        let traced = TRACE.on() && !trace::is_key(&frame);
                        n_other += u32::from(traced);
                        if !traced {
                            key_bytes += frame.len();
                        }
                        if let Some(c) = trips
                            && roundtrip::is_query(&frame)
                        {
                            c.server_asked();
                        }
                        let tick = moves.tick_at();
                        if let Some(m) = moves.on_other(&frame, now) {
                            out.extend_from_slice(&m);
                            if traced {
                                trace_send(conn, now, tick, SendKind::Flush, us);
                            }
                        }
                        if traced {
                            let code = trace::code_of(&frame);
                            TRACE.record(now, Event::Msg { conn, code });
                        }
                        out.extend_from_slice(&frame);
                    }
                }
                if n_moves + n_other > 0 {
                    TRACE.record(
                        now,
                        Event::Recv {
                            conn,
                            bytes: n.saturating_sub(key_bytes),
                            moves: n_moves,
                            other: n_other,
                        },
                    );
                }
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
                if trips.is_some_and(|c| c.probe_due(now)) {
                    out.extend_from_slice(&roundtrip::QINF);
                }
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
            send_down(client, &out)?;
            trim(&mut out);
        }

        let elapsed = now.saturating_duration_since(stats_from);
        if elapsed >= STATS_EVERY {
            let (received, sent) = (moves.received - last_received, moves.sent - last_sent);
            // A minute without moves says nothing; leave it out of the log.
            if received > 0 || sent > 0 {
                eprintln!(
                    "{}",
                    stats_line(elapsed, received, sent, rate_hz.load(Ordering::Relaxed), us)
                );
            }
            (last_received, last_sent) = (moves.received, moves.sent);
            stats_from = now;
        }
    }

    if let Some(m) = moves.flush(Instant::now()) {
        let _ = send_down(client, &m);
    }
    Ok(Stats {
        received: moves.received,
        sent: moves.sent,
    })
}

/// The once a minute line. `hz` is the polling rate in use; 0, from a
/// caller that does not know it, gives the one `interval_us` stands for.
pub fn stats_line(
    elapsed: Duration,
    received: u64,
    sent: u64,
    hz: u32,
    interval_us: u64,
) -> String {
    let hz = if hz == 0 {
        1_000_000 / interval_us.max(1)
    } else {
        u64::from(hz)
    };
    format!(
        "moves last {:.0}s: received {received} sent {sent} polling rate {hz}Hz",
        elapsed.as_secs_f64()
    )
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_minute_line_shows_the_rate_in_use() {
        let min = Duration::from_secs(60);
        let us = crate::config::interval_us(1318);
        assert_eq!(us, 758);
        assert_eq!(
            stats_line(min, 9, 8, 1318, us),
            "moves last 60s: received 9 sent 8 polling rate 1318Hz"
        );
        assert_eq!(
            stats_line(min, 9, 8, 0, us),
            "moves last 60s: received 9 sent 8 polling rate 1319Hz"
        );
        assert_eq!(
            stats_line(min, 0, 0, 7999, crate::config::interval_us(7999)),
            "moves last 60s: received 0 sent 0 polling rate 7999Hz"
        );
    }
}
