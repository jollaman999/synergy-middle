//! The relay times the client with `QINF` probes behind the moves and keeps
//! the answers from the server.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64};
use std::thread;
use std::time::{Duration, Instant};

use synergy_middle::frame::{FrameBuf, abs_move, encode};
use synergy_middle::relay;
use synergy_middle::roundtrip::{QINF, RTT_BUSY, RoundTrips};

const INFO: &[u8] = b"DINF\x00\x00\x00\x00\x07\x80\x04\x38\x00\x00\x00\x10\x00\x20";

/// A relay at 1000 Hz timing its client through `trips`; (client, server).
fn setup(trips: &Arc<RoundTrips>) -> (TcpStream, TcpStream) {
    let server_l = TcpListener::bind("127.0.0.1:0").unwrap();
    let relay_l = TcpListener::bind("127.0.0.1:0").unwrap();
    let upstream = server_l.local_addr().unwrap();
    let relay_addr = relay_l.local_addr().unwrap();
    let trips = Arc::clone(trips);
    thread::spawn(move || {
        let (c, _) = relay_l.accept().unwrap();
        let s = relay::connect(upstream).unwrap();
        let _ = relay::serve_with(
            c,
            s,
            Arc::new(AtomicU64::new(1000)),
            Arc::new(AtomicU32::new(1000)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicBool::new(false)),
            None,
            Some(&trips),
        );
    });
    let client = TcpStream::connect(relay_addr).unwrap();
    let (server, _) = server_l.accept().unwrap();
    for s in [&client, &server] {
        s.set_nodelay(true).unwrap();
    }
    (client, server)
}

/// A client that answers every `QINF` after `delay`; returns how many it
/// answered once the relay closes.
fn answer_queries(mut client: TcpStream, delay: Duration) -> thread::JoinHandle<usize> {
    thread::spawn(move || {
        let mut fb = FrameBuf::new();
        let mut buf = [0u8; 4096];
        let mut answered = 0;
        loop {
            let n = match client.read(&mut buf) {
                Ok(0) | Err(_) => return answered,
                Ok(n) => n,
            };
            fb.extend(&buf[..n]);
            while let Some(f) = fb.next_frame().unwrap() {
                if f == QINF {
                    thread::sleep(delay);
                    if client.write_all(&encode(INFO)).is_err() {
                        return answered;
                    }
                    answered += 1;
                }
            }
        }
    })
}

/// Moves the cursor for `secs` at 1 kHz, sampling `trips` every 25 ms like
/// the rate thread; returns the samples.
fn move_for(server: &mut TcpStream, trips: &RoundTrips, secs: f64) -> Vec<Option<u64>> {
    let start = Instant::now();
    let mut samples = Vec::new();
    let mut next_sample = start + Duration::from_millis(25);
    let mut i = 0i16;
    while start.elapsed().as_secs_f64() < secs {
        server.write_all(&abs_move(i % 1000, i % 700)).unwrap();
        i = i.wrapping_add(1);
        if Instant::now() >= next_sample {
            samples.push(trips.sample(Instant::now()));
            next_sample += Duration::from_millis(25);
        }
        thread::sleep(Duration::from_millis(1));
    }
    samples
}

/// The `DINF`s the server got before `wait` passed without one.
fn infos_at_server(server: &mut TcpStream, wait: Duration) -> usize {
    server.set_read_timeout(Some(wait)).unwrap();
    let mut fb = FrameBuf::new();
    let mut buf = [0u8; 4096];
    let mut infos = 0;
    while let Ok(n) = server.read(&mut buf) {
        if n == 0 {
            break;
        }
        fb.extend(&buf[..n]);
        while let Some(f) = fb.next_frame().unwrap() {
            if f.get(4..8) == Some(b"DINF") {
                infos += 1;
            }
        }
    }
    infos
}

#[test]
fn quick_answers_stay_with_the_relay_and_show_no_backlog() {
    let trips = RoundTrips::new();
    trips.set_probing(true);
    let (client, mut server) = setup(&trips);
    let answers = answer_queries(client, Duration::from_millis(1));

    server.write_all(&QINF).unwrap();
    let samples = move_for(&mut server, &trips, 0.8);
    server.write_all(&QINF).unwrap();
    assert_eq!(
        infos_at_server(&mut server, Duration::from_millis(300)),
        2,
        "only the answers to the server's own queries"
    );
    server.shutdown(std::net::Shutdown::Both).unwrap();
    let answered = answers.join().unwrap();
    assert!(answered >= 2 + 10, "probes answered: {}", answered - 2);
    let known: Vec<u64> = samples.into_iter().flatten().collect();
    assert!(!known.is_empty());
    // `adapt` counts a sample as busy only when the one before was late
    // too; a single late answer (a busy CI machine) changes nothing.
    assert!(
        !known.windows(2).any(|w| w[0] > 0 && w[1] > 0),
        "late twice in a row: {known:?}"
    );
}

#[test]
fn slow_answers_show_as_a_backlog() {
    let trips = RoundTrips::new();
    trips.set_probing(true);
    let (client, mut server) = setup(&trips);
    let answers = answer_queries(client, RTT_BUSY + Duration::from_millis(12));

    let samples = move_for(&mut server, &trips, 0.8);
    assert_eq!(infos_at_server(&mut server, Duration::from_millis(300)), 0);
    server.shutdown(std::net::Shutdown::Both).unwrap();
    answers.join().unwrap();
    let busy = samples.iter().filter(|s| s.is_some_and(|b| b > 0)).count();
    assert!(
        busy * 2 >= samples.len(),
        "busy in {busy} of {} samples: {samples:?}",
        samples.len()
    );
}

#[test]
fn nothing_is_put_in_unless_probing() {
    let trips = RoundTrips::new();
    let (client, mut server) = setup(&trips);
    let answers = answer_queries(client, Duration::ZERO);
    move_for(&mut server, &trips, 0.3);
    server.shutdown(std::net::Shutdown::Both).unwrap();
    assert_eq!(answers.join().unwrap(), 0);
}
