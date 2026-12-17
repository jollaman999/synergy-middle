use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use synergy_middle::frame::{FrameBuf, abs_move, encode, is_abs_move};
use synergy_middle::{relay, wait};

/// Starts a relay without smoothing in front of a fake server and returns
/// (client, server).
fn setup(interval_us: u64) -> (TcpStream, TcpStream) {
    setup_with(interval_us, Arc::new(AtomicBool::new(false)))
}

/// Same as `setup`, smoothing while `smoothing` is set.
fn setup_with(interval_us: u64, smoothing: Arc<AtomicBool>) -> (TcpStream, TcpStream) {
    let server_l = TcpListener::bind("127.0.0.1:0").unwrap();
    let relay_l = TcpListener::bind("127.0.0.1:0").unwrap();
    let upstream = server_l.local_addr().unwrap();
    let relay_addr = relay_l.local_addr().unwrap();
    thread::spawn(move || {
        let (c, _) = relay_l.accept().unwrap();
        let s = relay::connect(upstream).unwrap();
        let _ = relay::serve(
            c,
            s,
            Arc::new(AtomicU64::new(interval_us)),
            Arc::new(AtomicU32::new(0)),
            Arc::new(AtomicU64::new(0)),
            smoothing,
        );
    });
    let client = TcpStream::connect(relay_addr).unwrap();
    let (server, _) = server_l.accept().unwrap();
    server.set_nodelay(true).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    (client, server)
}

fn read_frames(client: &mut TcpStream, want_last: &[u8]) -> Vec<Vec<u8>> {
    let mut fb = FrameBuf::new();
    let mut frames = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = client.read(&mut buf).expect("relay stalled");
        assert!(n > 0, "relay closed early");
        fb.extend(&buf[..n]);
        while let Some(f) = fb.next_frame().unwrap() {
            let done = f == want_last;
            frames.push(f);
            if done {
                return frames;
            }
        }
    }
}

#[test]
fn moves_are_thinned_and_order_is_kept() {
    let (mut client, mut server) = setup(4000);
    let hello = encode(b"Synergy\x00\x01\x00\x08");
    let click = encode(b"DMDN\x01");
    let tail = encode(b"CALV");

    let mut burst = hello.clone();
    for i in 0..200 {
        burst.extend(abs_move(i, i));
    }
    burst.extend(&click);
    burst.extend(abs_move(500, 500));
    burst.extend(&tail);
    server.write_all(&burst).unwrap();

    let frames = read_frames(&mut client, &tail);
    assert_eq!(frames[0], hello);

    let click_at = frames.iter().position(|f| *f == click).unwrap();
    assert_eq!(
        frames[click_at - 1],
        abs_move(199, 199),
        "click must follow the newest move"
    );
    assert_eq!(frames[click_at + 1], abs_move(500, 500));

    let moves = frames.iter().filter(|f| is_abs_move(f)).count();
    assert!(moves < 20, "expected thinning, got {moves} moves");
}

#[test]
fn trailing_move_is_delivered_without_new_traffic() {
    let (mut client, mut server) = setup(20_000);
    server.write_all(&abs_move(1, 1)).unwrap();
    server.write_all(&abs_move(2, 2)).unwrap();
    let frames = read_frames(&mut client, &abs_move(2, 2));
    assert_eq!(frames.last().unwrap(), &abs_move(2, 2));
}

#[test]
fn client_bytes_reach_server_unchanged() {
    let (mut client, mut server) = setup(4000);
    let msg = encode(b"DINF\x00\x00\x00\x00\x07\x80\x04\x38\x00\x00\x00\x00\x00\x00");
    client.write_all(&msg).unwrap();
    let mut got = vec![0u8; msg.len()];
    server
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    server.read_exact(&mut got).unwrap();
    assert_eq!(got, msg);
}

/// Reads moves as they come and stamps each with its arrival time.
fn stamped_moves(client: &mut TcpStream, want_last: &[u8]) -> Vec<(Vec<u8>, Instant)> {
    let mut fb = FrameBuf::new();
    let mut moves = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = client.read(&mut buf).expect("relay stalled");
        assert!(n > 0, "relay closed early");
        let now = Instant::now();
        fb.extend(&buf[..n]);
        while let Some(f) = fb.next_frame().unwrap() {
            if is_abs_move(&f) {
                let done = f == want_last;
                moves.push((f, now));
                if done {
                    return moves;
                }
            }
        }
    }
}

fn spin_until(t: Instant) {
    while Instant::now() < t {
        std::hint::spin_loop();
    }
}

/// How late this machine wakes threads, measured on two side threads while
/// a timing test runs, the same two ways the relay and the test client are
/// woken: a timer (1 ms sleeps) and bytes arriving on a loopback socket
/// (one write after each sleep). A loaded machine wakes the relay and the
/// test threads late as well; the timing checks allow for that.
struct WakeNoise {
    stop: Arc<AtomicBool>,
    timer: thread::JoinHandle<Vec<Duration>>,
    socket: thread::JoinHandle<Vec<Duration>>,
}

/// Wake-up delays seen by `WakeNoise`.
struct Noise {
    p50: Duration,
    p75: Duration,
    p90: Duration,
    max: Duration,
}

impl WakeNoise {
    fn start() -> Self {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut tx = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (mut rx, _) = l.accept().unwrap();
        tx.set_nodelay(true).unwrap();
        let base = Instant::now();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let timer = thread::spawn(move || {
            wait::precise_timers();
            let nap = Duration::from_millis(1);
            let mut late = Vec::new();
            while !flag.load(Ordering::Relaxed) {
                let t = Instant::now();
                thread::sleep(nap);
                late.push(t.elapsed().saturating_sub(nap));
                let sent = (Instant::now() - base).as_nanos() as u64;
                tx.write_all(&sent.to_be_bytes()).unwrap();
            }
            late
        });
        let socket = thread::spawn(move || {
            let mut late = Vec::new();
            let mut stamp = [0u8; 8];
            while rx.read_exact(&mut stamp).is_ok() {
                let sent = base + Duration::from_nanos(u64::from_be_bytes(stamp));
                late.push(Instant::now() - sent);
            }
            late
        });
        Self {
            stop,
            timer,
            socket,
        }
    }

    fn finish(self) -> Noise {
        self.stop.store(true, Ordering::Relaxed);
        let mut late = self.timer.join().unwrap();
        late.extend(self.socket.join().unwrap());
        late.sort();
        let at = |q: usize| late[late.len() * q / 100];
        Noise {
            p50: at(50),
            p75: at(75),
            p90: at(90),
            max: late[late.len() - 1],
        }
    }
}

/// True when the allowance a check needs on this machine, or twice the p90
/// wake-up delay, is half the interval or more: the check could no longer
/// tell a late relay from a busy machine. Says so on stderr.
fn skip(check: &str, allowance: Duration, noise: &Noise, interval: Duration) -> bool {
    let need = allowance.max(noise.p90 * 2);
    if need < interval / 2 {
        return false;
    }
    eprintln!(
        "{check}: skipped, it would need {need:?} of slack on this machine \
         against a {interval:?} interval"
    );
    true
}

#[test]
fn the_last_move_waits_no_longer_than_the_interval() {
    // 4 ms interval. After a quiet spell a move goes out at once and starts
    // the clock. A second move, written only once the client has the first,
    // is held until the next tick, one interval after the first went out.
    // Held: the second arrives at least one interval after the first was
    // written, since the relay can only send the first after that; this does
    // not depend on timing. On time: the two arrivals are apart by less than
    // interval + 0.2 ms plus the p75 wake-up delay in the median round (the
    // test client wakes for both moves, so in the median only the relay's
    // wake-up for the tick adds), and by less than interval + 1 ms plus twice
    // the worst wake-up delay in 18 of 20 rounds.
    let interval = Duration::from_millis(4);
    let (mut client, mut server) = setup(interval.as_micros() as u64);
    let noise = WakeNoise::start();
    let mut gaps = Vec::new();
    for i in 0..20i16 {
        thread::sleep(Duration::from_millis(15));
        let written = Instant::now();
        server.write_all(&abs_move(i, 0)).unwrap();
        let first = stamped_moves(&mut client, &abs_move(i, 0))
            .last()
            .unwrap()
            .1;
        server.write_all(&abs_move(i, 1)).unwrap();
        let second = stamped_moves(&mut client, &abs_move(i, 1))
            .last()
            .unwrap()
            .1;
        assert!(
            second - written >= interval,
            "round {i}: second move not held, {:?} after the first was written",
            second - written
        );
        gaps.push(second - first);
    }
    let noise = noise.finish();
    gaps.sort();
    let why = format!(
        "{gaps:?}, wake-up delay p50 {:?} p75 {:?} p90 {:?} max {:?}",
        noise.p50, noise.p75, noise.p90, noise.max
    );
    let slack = noise.p75;
    if !skip("median round", slack, &noise, interval) {
        assert!(
            gaps[10] < interval + Duration::from_micros(200) + slack,
            "{why}"
        );
    }
    let slack = noise.max * 2;
    if !skip("18th of 20 rounds", slack, &noise, interval) {
        assert!(
            gaps[17] < interval + Duration::from_millis(1) + slack,
            "{why}"
        );
    }
}

#[test]
fn moves_leave_on_a_fixed_clock() {
    // Moves every 0.3 ms for 0.6 s through a 2 ms interval. On a fixed clock
    // a late tick is followed by an early one, so 20 gaps in a row add up to
    // 20 intervals no matter how late single ticks were; only the two
    // arrival stamps at the ends differ. Timed from the last send instead,
    // every gap would carry its own delay and 20 gaps would be about 2 ms
    // too long. A tick with no new move, or a relay woken more than a whole
    // interval late, restarts the clock by design; a busy machine does both
    // by stopping the feeding thread or the relay for milliseconds. Runs that
    // overlap a pause of the feeding thread or hold a gap longer than 1.5
    // intervals (a restart, or a late test client) are left out. Timing from
    // the last send would move every remaining run, so the check is on the
    // lower quartile of the runs, allowing twice the p90 wake-up delay. The
    // median single gap away from feeder pauses is checked too. A check with
    // less than a third of its runs or gaps left is skipped.
    let interval = Duration::from_millis(2);
    let (mut client, mut server) = setup(interval.as_micros() as u64);
    let noise = WakeNoise::start();
    let last = abs_move(i16::MAX, 0);
    let feeder = thread::spawn(move || {
        let t0 = Instant::now();
        let mut written = Vec::with_capacity(2000);
        for i in 0..2000u32 {
            spin_until(t0 + Duration::from_micros(300) * i);
            server.write_all(&abs_move(i as i16, 0)).unwrap();
            written.push(Instant::now());
        }
        server.write_all(&last).unwrap();
        (server, written)
    });
    let got = stamped_moves(&mut client, &abs_move(i16::MAX, 0));
    let (_server, written) = feeder.join().unwrap();
    let noise = noise.finish();

    let pauses: Vec<(Instant, Instant)> = written
        .windows(2)
        .filter(|w| w[1] - w[0] > interval / 2)
        .map(|w| (w[0], w[1] + interval))
        .collect();
    let times: Vec<Instant> = got[..got.len() - 1].iter().map(|(_, t)| *t).collect();
    let want = interval.as_secs_f64();
    const RUN: usize = 20;
    let fed = |w: &&[Instant]| {
        !pauses
            .iter()
            .any(|(from, to)| *from < w[w.len() - 1] && *to > w[0] - interval)
    };
    let mut run_off: Vec<f64> = times
        .windows(RUN + 1)
        .filter(fed)
        .filter(|w| w.windows(2).all(|g| g[1] - g[0] <= interval * 3 / 2))
        .map(|w| ((w[RUN] - w[0]).as_secs_f64() - RUN as f64 * want).abs())
        .collect();
    let mut gap_off: Vec<f64> = times
        .windows(2)
        .filter(fed)
        .map(|w| ((w[1] - w[0]).as_secs_f64() - want).abs())
        .collect();
    run_off.sort_by(f64::total_cmp);
    gap_off.sort_by(f64::total_cmp);
    let runs = times.len().saturating_sub(RUN);
    let gaps = times.len().saturating_sub(1);
    let why = format!(
        "{} moves, {} feeder pauses, {} of {runs} runs and {} of {gaps} gaps kept, \
         wake-up delay p50 {:?} p90 {:?} max {:?}",
        times.len(),
        pauses.len(),
        run_off.len(),
        gap_off.len(),
        noise.p50,
        noise.p90,
        noise.max
    );
    let slack = noise.p90 * 2;
    if run_off.len() * 3 < runs {
        eprintln!("runs of {RUN} gaps: skipped, too few runs without a pause; {why}");
    } else if !skip("runs of 20 gaps", slack, &noise, interval) {
        let off = run_off[run_off.len() / 4];
        assert!(
            off < 0.000_25 + slack.as_secs_f64(),
            "{RUN} gaps off by {:.3} ms in the lower quartile of runs; {why}",
            off * 1000.0
        );
    }
    let slack = noise.p50 * 2;
    if gap_off.len() * 3 < gaps {
        eprintln!("median gap: skipped, too few gaps without a pause; {why}");
    } else if !skip("median gap", slack, &noise, interval) {
        let off = gap_off[gap_off.len() / 2];
        assert!(
            off < 0.000_25 + slack.as_secs_f64(),
            "median gap off by {:.3} ms; {why}",
            off * 1000.0
        );
    }
}

/// Writes moves 1 a millisecond apart in position, `per_write` in one write
/// every `per_write` ms, then `last`. Returns the server and how late each
/// write went out, with the time it did.
fn bunched(
    mut server: TcpStream,
    from: i16,
    writes: u32,
    per_write: u32,
    last: Vec<u8>,
) -> thread::JoinHandle<(TcpStream, Vec<(Duration, Instant)>)> {
    thread::spawn(move || {
        let t0 = Instant::now();
        let mut written = Vec::new();
        for w in 0..writes {
            let due = t0 + Duration::from_millis(u64::from(per_write)) * w;
            spin_until(due);
            let mut out = Vec::new();
            for i in 0..per_write {
                out.extend(abs_move(from + (w * per_write + i) as i16, 0));
            }
            server.write_all(&out).unwrap();
            let now = Instant::now();
            written.push((now - due, now));
        }
        server.write_all(&last).unwrap();
        (server, written)
    })
}

#[test]
fn smoothing_spreads_bunched_moves_over_the_ticks() {
    // A mouse moving 1 a millisecond whose moves arrive 4 at a time every
    // 4 ms, through a 2 ms interval. Without smoothing every other tick has
    // nothing new and the next one jumps 4: one move per 4 ms. With
    // smoothing the second bunched read raises the lag to two ticks, the
    // spread of a read, so a move goes out on every tick wherever the ticks
    // fall between the reads; after the first 20 ms the median gap between
    // arrivals is one interval and the median step 2, as long as the
    // wake-up delays on this machine stay under a quarter of the interval.
    // Positions only go forward in any case.
    //
    // Then one move every millisecond for 0.8 s: the lag is kept for half a
    // second after the last bunched read and then shrinks to zero. Positions
    // still only go forward. A single move after a 20 ms rest then goes out
    // at once, as without smoothing, instead of two ticks later.
    //
    // Turned off on the same connection, the relay is back to one move per
    // write, the newest of it: every move is the last of a write, 3 past a
    // multiple of 4, and positions only go forward. A busy machine wakes the
    // relay or the test client late now and then, and two writes go out as
    // one move 8 or more apart (the median step was 8 to 16 at load 28 to
    // 42), so the steps are not held to 4; a smoothed move between the ends
    // of two writes would still show. The first move may be smoothed: the
    // relay looks at the switch before it waits, so it reads the first write
    // with smoothing still on. The final move arrives exactly in all cases:
    // `stamped_moves` waits for it.
    let interval = Duration::from_millis(2);
    let smoothing = Arc::new(AtomicBool::new(true));
    let (mut client, server) = setup_with(interval.as_micros() as u64, Arc::clone(&smoothing));
    let noise = WakeNoise::start();
    let last = abs_move(i16::MAX, 0);
    let feeder = bunched(server, 0, 150, 4, last.clone());
    let got = stamped_moves(&mut client, &last);
    let (server, written) = feeder.join().unwrap();
    assert_eq!(got.last().unwrap().0, last);

    let start = written[0].1 + Duration::from_millis(20);
    let moves: Vec<(i16, Instant)> = got[..got.len() - 1]
        .iter()
        .map(|(f, t)| (i16::from_be_bytes([f[8], f[9]]), *t))
        .collect();
    let steady = || moves.windows(2).filter(|w| w[0].1 >= start);
    let mut steps: Vec<i16> = steady().map(|w| w[1].0 - w[0].0).collect();
    let mut gaps: Vec<Duration> = steady().map(|w| w[1].1 - w[0].1).collect();
    let back = moves.windows(2).filter(|w| w[1].0 < w[0].0).count();
    gaps.sort();
    steps.sort();
    let late = written
        .iter()
        .filter(|(late, _)| *late > Duration::from_micros(250))
        .count();

    let mut server = server;
    let even_ms: u32 = 800;
    let even = thread::spawn(move || {
        let t0 = Instant::now();
        let mut late = Duration::ZERO;
        for i in 0..even_ms {
            let due = t0 + Duration::from_millis(u64::from(i));
            spin_until(due);
            server.write_all(&abs_move(2000 + i as i16, 0)).unwrap();
            if i >= 250 {
                late = late.max(Instant::now() - due);
            }
        }
        server.write_all(&abs_move(i16::MAX, 1)).unwrap();
        (server, late)
    });
    let got_even = stamped_moves(&mut client, &abs_move(i16::MAX, 1));
    let (mut server, even_late) = even.join().unwrap();
    let even_x: Vec<i16> = got_even[..got_even.len() - 1]
        .iter()
        .map(|(f, _)| i16::from_be_bytes([f[8], f[9]]))
        .skip_while(|x| *x > 2000 + even_ms as i16)
        .collect();
    let even_back = even_x.windows(2).filter(|w| w[1] < w[0]).count();
    thread::sleep(Duration::from_millis(20));
    let written_at = Instant::now();
    server.write_all(&abs_move(3000, 0)).unwrap();
    let rested = stamped_moves(&mut client, &abs_move(3000, 0))
        .last()
        .unwrap()
        .1
        - written_at;
    let noise = noise.finish();

    let why = format!(
        "{} moves, {late} of {} writes over 0.25 ms late, gaps p10 {:?} p50 {:?} p90 {:?}, \
         steps p10 {} p50 {} p90 {}, back {back} then {even_back}, after a rest {rested:?} \
         (writes from 0.25 s on up to {even_late:?} late), wake-up delay p50 {:?} p90 {:?} max {:?}",
        moves.len(),
        written.len(),
        gaps[gaps.len() / 10],
        gaps[gaps.len() / 2],
        gaps[gaps.len() * 9 / 10],
        steps[steps.len() / 10],
        steps[steps.len() / 2],
        steps[steps.len() * 9 / 10],
        noise.p50,
        noise.p90,
        noise.max
    );
    eprintln!("smoothing: {why}");
    assert_eq!(back, 0, "positions must only go forward; {why}");
    assert_eq!(even_back, 0, "positions must only go forward; {why}");
    if !skip("smoothing median gap", noise.max * 2, &noise, interval) {
        let gap = gaps[gaps.len() / 2];
        let slack = noise.p50 * 2;
        assert!(
            gap.abs_diff(interval) < Duration::from_micros(250) + slack,
            "median gap {gap:?}; {why}"
        );
        assert_eq!(steps[steps.len() / 2], 2, "median step; {why}");
    }
    if even_late > interval / 2 {
        eprintln!("smoothing after a rest: skipped, late writes looked bunched; {why}");
    } else if !skip("smoothing after a rest", noise.max * 2, &noise, interval) {
        assert!(
            rested < interval / 2 + noise.max * 2,
            "lag not back to zero; {why}"
        );
    }

    smoothing.store(false, Ordering::Relaxed);
    let last = abs_move(i16::MAX, 2);
    let feeder = bunched(server, 1000, 50, 4, last.clone());
    let got = stamped_moves(&mut client, &last);
    let _server = feeder.join().unwrap();
    let off: Vec<i16> = got[..got.len() - 1]
        .iter()
        .map(|(f, _)| i16::from_be_bytes([f[8], f[9]]))
        .collect();
    assert!(off.len() >= 2, "without smoothing: {off:?}");
    let after_first = &off[1..];
    assert!(
        after_first.iter().all(|x| x % 4 == 3) && after_first.windows(2).all(|w| w[1] > w[0]),
        "without smoothing: {off:?}"
    );
}

/// Holding moves needs the client's receive queue, which only Linux exposes.
#[test]
#[cfg(target_os = "linux")]
fn moves_do_not_pile_up_while_the_client_is_not_reading() {
    let (mut client, mut server) = setup(1000);
    let click = encode(b"DMDN\x01");
    let t0 = Instant::now();
    for i in 0..1000u32 {
        spin_until(t0 + Duration::from_micros(300) * i);
        server.write_all(&abs_move(i as i16, 0)).unwrap();
        if i == 500 {
            server.write_all(&click).unwrap();
        }
    }
    // Wait until the click has reached the client's queue, however slowly
    // the relay runs, without reading anything.
    let mut buf = vec![0u8; 256 * 1024];
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let n = client.peek(&mut buf).unwrap();
        if buf[..n].ends_with(&click) {
            break;
        }
        assert!(Instant::now() < deadline, "click never arrived");
        thread::sleep(Duration::from_millis(1));
    }
    thread::sleep(Duration::from_millis(20));

    let n = client.read(&mut buf).unwrap();
    let mut fb = FrameBuf::new();
    fb.extend(&buf[..n]);
    let mut queued = Vec::new();
    while let Some(f) = fb.next_frame().unwrap() {
        queued.push(f);
    }
    let moves = queued.iter().filter(|f| is_abs_move(f)).count();
    // One move sent before the stall was seen, and the newest move released
    // ahead of the click, which is never held back.
    assert!(moves <= 2, "{moves} moves queued: {}", queued.len());
    assert_eq!(
        queued.last(),
        Some(&click),
        "{} frames queued",
        queued.len()
    );

    let got = stamped_moves(&mut client, &abs_move(999, 0));
    assert_eq!(got.last().unwrap().0, abs_move(999, 0));
}

/// A server that stops reading what the client sends. Linux only, where the
/// time to the cut below was measured: on macOS a filled loopback connection
/// took more writes after it was filled (see the clipboard's `stuck_server`
/// test), so how long the relay's writes still go through is not known there.
#[cfg(target_os = "linux")]
mod stuck_server {
    use super::*;
    use std::io;
    use synergy_middle::clipboard::Hub;
    use synergy_middle::roundtrip::RoundTrips;

    /// The three ways the relay writes to the server: a plain copy, a copy
    /// that takes out the answers to its probes, and frame by frame with a
    /// clipboard hub (turned off; its desktop is never opened).
    #[derive(Clone, Copy)]
    enum Upward {
        Copy,
        RoundTrips,
        Hub,
    }

    /// Like `setup`, writing upward the way `up` says.
    fn setup_up(up: Upward) -> (TcpStream, TcpStream) {
        let server_l = TcpListener::bind("127.0.0.1:0").unwrap();
        let relay_l = TcpListener::bind("127.0.0.1:0").unwrap();
        let upstream = server_l.local_addr().unwrap();
        let relay_addr = relay_l.local_addr().unwrap();
        thread::spawn(move || {
            let (c, _) = relay_l.accept().unwrap();
            let s = relay::connect(upstream).unwrap();
            let trips = matches!(up, Upward::RoundTrips).then(RoundTrips::new);
            let hub = matches!(up, Upward::Hub).then(|| {
                let opener = Box::new(|_| Err(io::Error::other("no desktop")));
                Hub::start(opener, false, Box::new(|| {})).unwrap()
            });
            let _ = relay::serve_with(
                c,
                s,
                Arc::new(AtomicU64::new(4000)),
                Arc::new(AtomicU32::new(0)),
                Arc::new(AtomicU64::new(0)),
                Arc::new(AtomicBool::new(false)),
                hub.as_ref(),
                trips.as_ref(),
            );
        });
        let client = TcpStream::connect(relay_addr).unwrap();
        let (server, _) = server_l.accept().unwrap();
        (client, server)
    }

    /// Writes to `end` until the kernel has taken nothing for a while, in
    /// smaller pieces when a large one is refused: a system may refuse a
    /// write larger than the room left while a small one still fits.
    fn fill(end: &TcpStream) -> usize {
        let data = [0u8; 64 << 10];
        let mut piece = data.len();
        let mut filled = 0;
        let mut last_taken = Instant::now();
        end.set_nonblocking(true).unwrap();
        while last_taken.elapsed() < Duration::from_millis(300) {
            match (&*end).write(&data[..piece]) {
                Ok(n) => {
                    filled += n;
                    last_taken = Instant::now();
                    piece = (piece * 2).min(data.len());
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if piece > 1 {
                        piece /= 2;
                    } else {
                        thread::sleep(Duration::from_millis(10));
                    }
                }
                Err(e) => panic!("{e}"),
            }
        }
        end.set_nonblocking(false).unwrap();
        filled
    }

    #[test]
    fn a_server_that_takes_nothing_is_cut_off() {
        cut_off(Upward::Copy);
    }

    #[test]
    fn a_server_that_takes_nothing_is_cut_off_with_round_trips() {
        cut_off(Upward::RoundTrips);
    }

    #[test]
    fn a_server_that_takes_nothing_is_cut_off_with_a_clipboard() {
        cut_off(Upward::Hub);
    }

    fn cut_off(up: Upward) {
        // The relay's write to the server stops once the server's queue is
        // full; it last went through after `start`, so the relay may not cut
        // the connection before `start + SEND_WAIT`. The limit is one
        // deadline for the whole write; three limits are allowed, against a
        // relay that never cuts.
        let (client, mut server) = setup_up(up);
        let start = Instant::now();
        let filled = fill(&client);
        let mut client = client;
        client.set_read_timeout(Some(relay::SEND_WAIT * 3)).unwrap();
        let mut buf = [0u8; 64];
        match client.read(&mut buf) {
            Ok(0) => {}
            Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {}
            other => panic!(
                "client end not closed after {:?}: {other:?}, {filled} bytes sent",
                start.elapsed()
            ),
        }
        let waited = start.elapsed();
        assert!(
            waited >= relay::SEND_WAIT,
            "cut off after {waited:?}, before its time limit"
        );
        // The server gets what was buffered, then the end.
        server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut got = Vec::new();
        server.read_to_end(&mut got).expect("the connection ends");
        assert!(!got.is_empty(), "{filled} bytes sent, none arrived");
    }

    #[test]
    fn a_client_that_takes_nothing_is_cut_off() {
        // The client reads nothing. The server sends large messages, which
        // the relay passes on as they come, until the relay's write to the
        // client is stuck; it may not cut before its time limit, and must
        // cut well before a relay that never cuts would.
        let (_client, server) = setup_up(Upward::Copy);
        let ended = {
            let mut reader = server.try_clone().unwrap();
            thread::spawn(move || {
                let mut buf = [0u8; 4096];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) | Err(_) => return Instant::now(),
                        Ok(_) => {}
                    }
                }
            })
        };
        let big = encode(&[b"XBIG".as_slice(), &[7u8; 60_000]].concat());
        let mut last_taken = Instant::now();
        server
            .set_write_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        while !ended.is_finished() && last_taken.elapsed() < relay::SEND_WAIT * 4 {
            match (&server).write_all(&big) {
                Ok(()) => last_taken = Instant::now(),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) if e.kind() == io::ErrorKind::TimedOut => {}
                Err(_) => break,
            }
        }
        let stuck_from = last_taken;
        assert!(
            ended.is_finished() || {
                thread::sleep(Duration::from_millis(500));
                ended.is_finished()
            },
            "the relay never ended the connection"
        );
        let at = ended.join().unwrap();
        let waited = at.saturating_duration_since(stuck_from);
        assert!(
            waited <= relay::SEND_WAIT * 3,
            "ended {waited:?} after the server's last message went through"
        );
    }
}

/// The beat at 1000 Hz as this machine keeps it, for a new platform or a
/// loaded machine: moves every 0.25 ms for 3 s through a 1 ms interval,
/// arrival gaps away from feeder pauses, how far they are from 1 ms. Run
/// with `cargo test --release --test relay -- --ignored --nocapture beat`.
/// Fails when the median gap is off by 250 us plus twice the median
/// wake-up delay, as `moves_leave_on_a_fixed_clock` allows.
#[test]
#[ignore = "a measurement; prints the beat at 1000 Hz"]
fn beat_at_1000_hz() {
    let interval = Duration::from_millis(1);
    let (mut client, mut server) = setup(interval.as_micros() as u64);
    let noise = WakeNoise::start();
    let last = abs_move(i16::MAX, 0);
    let feeder = thread::spawn(move || {
        let t0 = Instant::now();
        let mut written = Vec::with_capacity(12_000);
        for i in 0..12_000u32 {
            spin_until(t0 + Duration::from_micros(250) * i);
            server.write_all(&abs_move((i % 30_000) as i16, 0)).unwrap();
            written.push(Instant::now());
        }
        server.write_all(&last).unwrap();
        (server, written)
    });
    let got = stamped_moves(&mut client, &abs_move(i16::MAX, 0));
    let (_server, written) = feeder.join().unwrap();
    let noise = noise.finish();
    let pauses: Vec<(Instant, Instant)> = written
        .windows(2)
        .filter(|w| w[1] - w[0] > interval / 2)
        .map(|w| (w[0], w[1] + interval))
        .collect();
    let times: Vec<Instant> = got[..got.len() - 1].iter().map(|(_, t)| *t).collect();
    let mut off: Vec<Duration> = times
        .windows(2)
        .filter(|w| !pauses.iter().any(|(from, to)| *from < w[1] && *to > w[0]))
        .map(|w| (w[1] - w[0]).abs_diff(interval))
        .collect();
    off.sort();
    assert!(
        off.len() > 100,
        "{} gaps kept of {}",
        off.len(),
        times.len()
    );
    let at = |q: usize| off[(off.len() - 1) * q / 100];
    let within = |d: Duration| off.iter().filter(|&&o| o <= d).count() * 100 / off.len();
    println!(
        "beat 1000 Hz: {} moves out, {} gaps kept ({} feeder pauses); \
         gap off 1 ms: p50 {:?} p90 {:?} p99 {:?} max {:?}; \
         within 100 us {}%, within 250 us {}%; \
         wake-up delay p50 {:?} p90 {:?} max {:?}; relay thread priority: {}",
        times.len(),
        off.len(),
        pauses.len(),
        at(50),
        at(90),
        at(99),
        off[off.len() - 1],
        within(Duration::from_micros(100)),
        within(Duration::from_micros(250)),
        noise.p50,
        noise.p90,
        noise.max,
        synergy_middle::rt::last_outcome().map_or_else(|| "not raised".into(), |o| o.to_string())
    );
    assert!(
        at(50) < Duration::from_micros(250) + noise.p50 * 2,
        "median gap off by {:?}",
        at(50)
    );
}
