//! The relay with a clipboard hub between a fake server and a fake client,
//! the desktop clipboard replaced by a fake.

use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use synergy_middle::clipboard::{Desktop, DesktopEvent, EventSink, Hub, Opener, ServerEnd};
use synergy_middle::frame::{FrameBuf, abs_move, encode};
use synergy_middle::relay;
use synergy_middle::synergy_clip::{
    self as sc, Clipboard, Format, ID_CLIPBOARD, clipboard_frames, encode_cclp,
};

const WAIT: Duration = Duration::from_secs(3);

#[derive(Debug, PartialEq)]
enum Call {
    Set(Vec<(String, Vec<u8>)>),
    /// Id and MIME type.
    Read(u64, String),
}

/// The calls, and the reads made so far.
struct Fake(Sender<Call>, u64);

impl Desktop for Fake {
    fn set_selection(&mut self, items: Vec<(String, Vec<u8>)>) {
        let _ = self.0.send(Call::Set(items));
    }
    fn read(&mut self, mime: &str) -> u64 {
        self.1 += 1;
        let _ = self.0.send(Call::Read(self.1, mime.into()));
        self.1
    }
    fn reopen(&mut self) {}
}

struct Rig {
    hub: Arc<Hub>,
    calls: Receiver<Call>,
    sink: Option<EventSink>,
    client: TcpStream,
    server: TcpStream,
    relay: thread::JoinHandle<()>,
}

impl Rig {
    fn new(enabled: bool) -> Rig {
        let (calls_tx, calls) = mpsc::channel();
        let (sinks_tx, sinks) = mpsc::channel();
        let opener: Opener = Box::new(move |sink| {
            sinks_tx.send(sink).unwrap();
            Ok(Box::new(Fake(calls_tx.clone(), 0)) as Box<dyn Desktop>)
        });
        let hub = Arc::new(Hub::start(opener, enabled, Box::new(|| {})).unwrap());
        let sink = enabled.then(|| {
            let sink = sinks.recv_timeout(WAIT).unwrap();
            sink.send(DesktopEvent::Ready);
            let t0 = Instant::now();
            while !hub.active() {
                assert!(t0.elapsed() < WAIT);
                thread::sleep(Duration::from_millis(1));
            }
            sink
        });

        let server_l = TcpListener::bind("127.0.0.1:0").unwrap();
        let relay_l = TcpListener::bind("127.0.0.1:0").unwrap();
        let upstream = server_l.local_addr().unwrap();
        let relay_addr = relay_l.local_addr().unwrap();
        let h = Arc::clone(&hub);
        let relay = thread::spawn(move || {
            let (c, _) = relay_l.accept().unwrap();
            let s = relay::connect(upstream).unwrap();
            let _ = relay::serve_with(
                c,
                s,
                Arc::new(AtomicU64::new(1000)),
                Arc::new(AtomicU32::new(1000)),
                Arc::new(AtomicU64::new(0)),
                Arc::new(AtomicBool::new(false)),
                Some(&h),
                None,
            );
        });
        let client = TcpStream::connect(relay_addr).unwrap();
        let (server, _) = server_l.accept().unwrap();
        for s in [&client, &server] {
            s.set_nodelay(true).unwrap();
            s.set_read_timeout(Some(WAIT)).unwrap();
        }
        Rig {
            hub,
            calls,
            sink,
            client,
            server,
            relay,
        }
    }

    fn call(&self) -> Call {
        self.calls.recv_timeout(WAIT).expect("a desktop call")
    }

    fn desktop(&self, e: DesktopEvent) {
        self.sink.as_ref().unwrap().send(e);
    }

    /// The desktop clipboard changes to `text` and the hub reads it.
    fn copy_on_desktop(&self, text: &[u8]) {
        self.desktop(DesktopEvent::OwnerChanged {
            mime_types: vec![sc::MIME_TEXT_UTF8.into()],
        });
        let Call::Read(id, mime) = self.call() else {
            panic!("no read");
        };
        assert_eq!(mime, sc::MIME_TEXT_UTF8);
        self.desktop(DesktopEvent::Read {
            id,
            mime: sc::MIME_TEXT_UTF8.into(),
            data: Ok(text.to_vec()),
        });
    }

    fn finish(self) {
        drop(self.client);
        drop(self.server);
        self.relay.join().unwrap();
    }
}

/// Reads frames from `s` until `last` has been read.
fn read_until(s: &mut TcpStream, last: &[u8]) -> Vec<Vec<u8>> {
    let mut fb = FrameBuf::new();
    let mut frames = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = s.read(&mut buf).expect("stalled");
        assert!(n > 0, "closed early");
        fb.extend(&buf[..n]);
        while let Some(f) = fb.next_frame().unwrap() {
            let done = f == last;
            frames.push(f);
            if done {
                return frames;
            }
        }
    }
}

/// Reads exactly `len` bytes from `s`.
fn read_bytes(s: &mut TcpStream, len: usize) -> Vec<u8> {
    let mut got = vec![0u8; len];
    s.read_exact(&mut got).expect("bytes");
    got
}

fn cinn(seq: u32) -> Vec<u8> {
    let mut p = b"CINN\x00\x10\x00\x20".to_vec();
    p.extend_from_slice(&seq.to_be_bytes());
    p.extend_from_slice(&[0, 0]);
    encode(&p)
}

fn text(t: &[u8]) -> Clipboard {
    let mut c = Clipboard::default();
    c.formats.insert(Format::Text, t.to_vec());
    c
}

fn hello() -> Vec<u8> {
    encode(b"Synergy\x00\x01\x00\x08")
}

#[test]
fn the_servers_clipboard_goes_to_the_desktop_not_the_client() {
    let mut rig = Rig::new(true);
    let click = encode(b"DMDN\x01");
    let alive = encode(b"CALV");
    let mut stream = hello();
    stream.extend(cinn(3));
    let mut clip = text(b"from the server");
    clip.formats.insert(Format::Html, b"<b>x</b>".to_vec());
    for f in clipboard_frames(ID_CLIPBOARD, 0, &clip) {
        stream.extend(f);
    }
    stream.extend(&click);
    stream.extend(&alive);
    rig.server.write_all(&stream).unwrap();

    let got = read_until(&mut rig.client, &alive);
    assert_eq!(got, [hello(), cinn(3), click, alive]);
    assert_eq!(
        rig.call(),
        Call::Set(vec![
            (sc::MIME_TEXT_UTF8.into(), b"from the server".to_vec()),
            (sc::MIME_TEXT.into(), b"from the server".to_vec()),
            (sc::MIME_HTML.into(), b"<b>x</b>".to_vec()),
        ])
    );
    rig.finish();
}

#[test]
fn the_clients_clipboard_frames_give_way_to_the_desktops() {
    let mut rig = Rig::new(true);
    rig.server.write_all(&cinn(7)).unwrap();
    read_until(&mut rig.client, &cinn(7));
    let mut from_client = encode_cclp(ID_CLIPBOARD, 7);
    for f in clipboard_frames(ID_CLIPBOARD, 7, &text(b"stale")) {
        from_client.extend(f);
    }
    let nop = encode(b"CNOP");
    from_client.extend(&nop);
    rig.client.write_all(&from_client).unwrap();
    assert_eq!(read_until(&mut rig.server, &nop), [nop.clone()]);

    rig.copy_on_desktop(b"copied here");
    let announce = encode_cclp(ID_CLIPBOARD, 7);
    assert_eq!(read_until(&mut rig.server, &announce), [announce.clone()]);

    rig.server.write_all(&encode(b"COUT")).unwrap();
    let want = clipboard_frames(ID_CLIPBOARD, 7, &text(b"copied here"));
    let got = read_until(&mut rig.server, want.last().unwrap());
    assert_eq!(got, want);
    rig.finish();
}

#[test]
fn the_hub_waits_for_a_client_frame_to_end() {
    let mut rig = Rig::new(true);
    rig.server.write_all(&cinn(2)).unwrap();
    rig.server.write_all(&encode(b"COUT")).unwrap();
    // Let the relay take both in before the copy below.
    let alive = encode(b"CALV");
    rig.server.write_all(&alive).unwrap();
    read_until(&mut rig.client, &alive);

    let info = encode(b"DINF\x00\x00\x00\x00\x07\x80\x04\x38\x00\x00\x01\x00\x02\x00");
    rig.client.write_all(&info[..9]).unwrap();
    assert_eq!(read_bytes(&mut rig.server, 9), info[..9]);

    rig.copy_on_desktop(b"while you type");
    thread::sleep(Duration::from_millis(150));
    rig.server.set_nonblocking(true).unwrap();
    let mut probe = [0u8; 1];
    let early = rig.server.read(&mut probe);
    assert!(
        matches!(&early, Err(e) if e.kind() == ErrorKind::WouldBlock),
        "the hub wrote inside the client's frame: {early:?}"
    );
    rig.server.set_nonblocking(false).unwrap();

    rig.client.write_all(&info[9..]).unwrap();
    assert_eq!(read_bytes(&mut rig.server, info.len() - 9), info[9..]);
    let mut want = vec![encode_cclp(ID_CLIPBOARD, 2)];
    want.extend(clipboard_frames(ID_CLIPBOARD, 2, &text(b"while you type")));
    assert_eq!(read_until(&mut rig.server, want.last().unwrap()), want);
    rig.finish();
}

#[test]
fn turned_off_every_byte_passes_both_ways() {
    let mut rig = Rig::new(false);
    assert!(!rig.hub.active());
    let alive = encode(b"CALV");
    let mut down = hello();
    down.extend(cinn(1));
    down.extend(encode_cclp(ID_CLIPBOARD, 0));
    for f in clipboard_frames(ID_CLIPBOARD, 0, &text(b"server text")) {
        down.extend(f);
    }
    down.extend(encode(b"COUT"));
    down.extend(&alive);
    rig.server.write_all(&down).unwrap();
    assert_eq!(read_bytes(&mut rig.client, down.len()), down);

    let mut up = encode(b"Synergy\x00\x01\x00\x08\x00\x00\x00\x06client");
    up.extend(encode_cclp(ID_CLIPBOARD, 1));
    for f in clipboard_frames(ID_CLIPBOARD, 1, &text(b"client text")) {
        up.extend(f);
    }
    up.extend(&alive);
    for piece in up.chunks(5) {
        rig.client.write_all(piece).unwrap();
    }
    assert_eq!(read_bytes(&mut rig.server, up.len()), up);
    assert!(rig.calls.try_recv().is_err(), "the desktop was used");
    rig.finish();
}

#[test]
fn a_large_clipboard_flows_beside_the_moves() {
    let mut rig = Rig::new(true);
    let big = text(&vec![b'x'; 2 * 1024 * 1024]);
    let frames = clipboard_frames(ID_CLIPBOARD, 0, &big);
    let writer = {
        let mut server = rig.server.try_clone().unwrap();
        thread::spawn(move || {
            server.write_all(&cinn(1)).unwrap();
            for (i, f) in frames.iter().enumerate() {
                for k in 0..50 {
                    server.write_all(&abs_move(i as i16, k)).unwrap();
                    thread::sleep(Duration::from_micros(500));
                }
                server.write_all(f).unwrap();
            }
            server.write_all(&encode(b"CALV")).unwrap();
        })
    };
    let got = read_until(&mut rig.client, &encode(b"CALV"));
    writer.join().unwrap();
    assert_eq!(got[0], cinn(1));
    assert!(got.len() > 20, "moves came through: {}", got.len());
    assert!(got.iter().all(|f| &f[4..8] != b"DCLP"));
    match rig.call() {
        Call::Set(items) => {
            assert_eq!(items[0].0, sc::MIME_TEXT_UTF8);
            assert_eq!(items[0].1.len(), 2 * 1024 * 1024);
        }
        other => panic!("{other:?}"),
    }
    rig.finish();
}

#[test]
fn the_hub_follows_the_newest_connection() {
    let mut rig = Rig::new(true);
    // The relay's own connection has joined once a frame came through.
    rig.server.write_all(&encode(b"CALV")).unwrap();
    read_until(&mut rig.client, &encode(b"CALV"));
    let wire = Arc::new(Mutex::new(Vec::<u8>::new()));
    struct W(Arc<Mutex<Vec<u8>>>);
    impl Write for W {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl ServerEnd for W {}
    let newer = rig.hub.link(Arc::new(Mutex::new(W(Arc::clone(&wire)))));
    newer.send_down(cinn(42));
    rig.copy_on_desktop(b"to the newer one");
    let t0 = Instant::now();
    while wire.lock().unwrap().is_empty() {
        assert!(t0.elapsed() < WAIT);
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(*wire.lock().unwrap(), encode_cclp(ID_CLIPBOARD, 42));
    drop(newer);
    rig.finish();
}

#[test]
fn a_server_that_stops_reading_is_disconnected() {
    let mut rig = Rig::new(true);
    let mut options = b"DSOP\x00\x00\x00\x02CLSZ".to_vec();
    options.extend_from_slice(&(16u32 << 10).to_be_bytes());
    let mut stream = encode(&options);
    stream.extend(cinn(1));
    stream.extend(encode(b"COUT"));
    rig.server.write_all(&stream).unwrap();
    read_until(&mut rig.client, &encode(b"COUT"));
    // More than the kernel buffers; the server reads none of it. Over
    // loopback a little more gets in now and then, which puts off the cut.
    rig.copy_on_desktop(&vec![b'x'; 12 << 20]);
    rig.client
        .set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    let t0 = Instant::now();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match rig.client.read(&mut buf) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => panic!("still connected after {:?}: {e}", t0.elapsed()),
        }
    }
    rig.finish();
}

/// Opens a real portal session through the relay's adapter and closes it
/// again. It never offers anything, so the clipboard is left as it is. Needs
/// a restore token so GNOME shows no dialog; the token is used up and the
/// new one written back to the same file.
///
/// SYNERGY_MIDDLE_PORTAL_TOKEN=FILE cargo test --test clipboard -- --ignored --nocapture
#[cfg(target_os = "linux")]
#[test]
#[ignore = "talks to the desktop portal; needs SYNERGY_MIDDLE_PORTAL_TOKEN"]
fn a_real_portal_session_opens_and_closes() {
    use synergy_middle::clipboard::{ClipState, portal};
    let token = std::path::PathBuf::from(
        std::env::var_os("SYNERGY_MIDDLE_PORTAL_TOKEN").expect("SYNERGY_MIDDLE_PORTAL_TOKEN"),
    );
    assert!(token.exists(), "without a token GNOME shows its dialog");
    let hub = Hub::start(portal::opener(Some(token)), true, Box::new(|| {})).unwrap();
    let t0 = Instant::now();
    let mut seen = vec![hub.state()];
    while hub.state() != ClipState::Ready {
        assert!(t0.elapsed() < Duration::from_secs(10), "states {seen:?}");
        if seen.last() != Some(&hub.state()) {
            seen.push(hub.state());
        }
        thread::sleep(Duration::from_millis(5));
    }
    println!("ready after {:?} via {seen:?}", t0.elapsed());
    assert!(hub.active());
    let t1 = Instant::now();
    hub.set_enabled(false);
    while hub.state() != ClipState::Off {
        assert!(t1.elapsed() < Duration::from_secs(10));
        thread::sleep(Duration::from_millis(5));
    }
    println!("closed after {:?}", t1.elapsed());
    assert!(!hub.active());
}
