use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::thread;
use std::time::Duration;

use synergy_middle::frame::{FrameBuf, abs_move, encode, is_abs_move};
use synergy_middle::relay;

/// Starts a relay in front of a fake server and returns (client, server).
fn setup(interval_us: u64) -> (TcpStream, TcpStream) {
    let server_l = TcpListener::bind("127.0.0.1:0").unwrap();
    let relay_l = TcpListener::bind("127.0.0.1:0").unwrap();
    let upstream = server_l.local_addr().unwrap();
    let relay_addr = relay_l.local_addr().unwrap();
    thread::spawn(move || {
        let (c, _) = relay_l.accept().unwrap();
        let _ = relay::serve(
            c,
            upstream,
            Arc::new(AtomicU64::new(interval_us)),
            Arc::new(AtomicU64::new(0)),
        );
    });
    let client = TcpStream::connect(relay_addr).unwrap();
    let (server, _) = server_l.accept().unwrap();
    client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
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
    assert_eq!(frames[click_at - 1], abs_move(199, 199), "click must follow the newest move");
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
    server.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    server.read_exact(&mut got).unwrap();
    assert_eq!(got, msg);
}
