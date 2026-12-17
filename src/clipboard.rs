//! Clipboard sharing between the Synergy server and a desktop whose
//! clipboard the Synergy client cannot reach (GNOME on Wayland, where a
//! program without a window has only the portal).
//!
//! The relay threads run at realtime priority and must not block, so they
//! only sort frames: [`DownRoute`] says which server frames the clipboard
//! needs and [`UpFilter`] which client frames go on to the server. One
//! thread of ordinary priority, the hub, does everything else: it assembles
//! the server's `DCLP` chunks, converts formats, talks to the desktop
//! through a [`Desktop`] and writes its own `CCLP` and `DCLP` frames to the
//! server between the client's frames.
//!
//! While the desktop clipboard is ready the relay takes over clipboard
//! traffic both ways: the server's `DCLP` chunks go to the hub instead of
//! the Synergy client, which could not use them, and the client's own
//! `CCLP` and `DCLP` are dropped, because on such a desktop it cannot read
//! the clipboard and would announce empty or stale contents. While the
//! desktop clipboard is off or not ready every byte passes unchanged.
//!
//! Server to desktop: the `DCLP` chunks sent when the cursor enters are
//! assembled and offered on the desktop as MIME types. Desktop to server:
//! when another program takes the desktop clipboard, it is read; unless it
//! holds what the server last gave or was last sent (a remote desktop tool
//! taking a copy of it does that), the relay sends `CCLP` with the latest
//! `CINN` sequence number, and the data as `DCLP` chunks with that number
//! when the cursor leaves (`COUT`), or at once while the cursor is
//! elsewhere. A `CCLP` from the server means another screen took the
//! clipboard; the desktop keeps what it has until the server sends the new
//! contents on the next enter.

use std::collections::BTreeMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::io::{self, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::frame::MAX_FRAME;
use crate::roundtrip;
use crate::synergy_clip::{
    self as sc, Assembler, Clipboard, DEFAULT_MAX_BYTES, Format, ID_CLIPBOARD, ID_COUNT,
    MARK_START, MAX_LIMIT, Progress,
};

/// `DSOP` option: clipboard sharing on (non-zero) or off.
const OPTION_SHARING: u32 = u32::from_be_bytes(*b"CLPS");
/// `DSOP` option: largest clipboard to share, in KiB.
const OPTION_SIZE: u32 = u32::from_be_bytes(*b"CLSZ");

/// Bytes of a frame needed to route it: length and code, and for `DCLP`
/// also the id, sequence number and mark.
const ROUTE_HEAD: usize = 8;
const ROUTE_HEAD_DCLP: usize = 14;

/// Longest the hub stands aside between its frames for the relay's upward
/// thread, which takes the server end as soon as it is woken.
const GIVE_WAY_MAX: Duration = Duration::from_millis(50);
/// How long the hub then leaves the server end to the upward thread, for
/// the client's frames that came in while it waited.
const GIVE_WAY_AFTER: Duration = Duration::from_millis(1);
/// Longest the server may take none of a frame the hub writes before the
/// connection is taken for gone and cut off.
const SEND_WAIT: Duration = Duration::from_secs(5);

/// What the desktop clipboard is doing, as the tray shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipState {
    /// `clipboard: false`.
    Off,
    /// A session is being opened with a saved permission.
    Opening,
    /// The desktop asks the user for permission.
    WaitingForPermission,
    Ready,
    /// The session ended; another is opened by itself.
    Reconnecting(String),
    /// The session ended and stays closed until the user reconnects.
    Stopped(String),
}

impl ClipState {
    /// "Clipboard: ready" and so on.
    pub fn line(&self) -> String {
        match self {
            ClipState::Off => "Clipboard: off".into(),
            ClipState::Opening => "Clipboard: opening".into(),
            ClipState::WaitingForPermission => "Clipboard: waiting for permission".into(),
            ClipState::Ready => "Clipboard: ready".into(),
            ClipState::Reconnecting(why) => format!("Clipboard: reconnecting: {why}"),
            ClipState::Stopped(why) => format!("Clipboard: stopped: {why}"),
        }
    }

    /// True when "Reconnect clipboard" has something to do.
    pub fn can_reconnect(&self) -> bool {
        matches!(self, ClipState::Reconnecting(_) | ClipState::Stopped(_))
    }
}

/// What a [`Desktop`] reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopEvent {
    /// A session is being opened; without a saved permission the desktop
    /// asks the user.
    Opening {
        with_token: bool,
    },
    Ready,
    /// Another program took the clipboard and offers these types.
    OwnerChanged {
        mime_types: Vec<String>,
    },
    /// Answer to [`Desktop::read`], with the id it returned.
    Read {
        id: u64,
        mime: String,
        data: Result<Vec<u8>, String>,
    },
    /// [`Desktop::set_selection`] failed.
    OfferFailed(String),
    /// Another program read what was offered: bytes written, or why not.
    Served {
        mime: String,
        result: Result<usize, String>,
    },
    /// No session; with `retry` one is opened again by itself.
    Lost {
        reason: String,
        retry: Option<Duration>,
    },
}

/// The desktop clipboard. Dropping it closes the session.
pub trait Desktop: Send {
    /// Offers `items` (MIME type, contents) as the clipboard.
    fn set_selection(&mut self, items: Vec<(String, Vec<u8>)>);
    /// Reads the clipboard as `mime`; the answer comes as
    /// [`DesktopEvent::Read`] with the id returned, maybe after answers
    /// to later reads.
    fn read(&mut self, mime: &str) -> u64;
    /// Opens a session again after one that is not retried by itself.
    fn reopen(&mut self);
}

/// Where a [`Desktop`] sends its events.
pub struct EventSink {
    tx: Sender<Input>,
    generation: u64,
}

impl EventSink {
    /// False once the hub is gone.
    pub fn send(&self, event: DesktopEvent) -> bool {
        self.tx
            .send(Input::Desktop {
                generation: self.generation,
                event,
            })
            .is_ok()
    }
}

/// Opens the desktop clipboard; called on the hub thread each time the
/// clipboard is turned on.
pub type Opener = Box<dyn FnMut(EventSink) -> io::Result<Box<dyn Desktop>> + Send>;

/// The server end of a connection. The relay's upward thread and the hub
/// write whole frames to it, each holding the lock for the frame.
pub type Uplink = Arc<Mutex<dyn ServerEnd>>;

/// What the hub needs of the server end besides writing.
pub trait ServerEnd: Write + Send {
    /// Writes all of `data`, failing when the server takes none of it for
    /// `wait`.
    fn write_within(&mut self, data: &[u8], wait: Duration) -> io::Result<()> {
        let _ = wait;
        self.write_all(data)
    }

    /// Ends the connection both ways, so the relay ends it too.
    fn cut(&mut self) {}
}

/// Writes all of `data` to `stream`, failing when it is not all taken
/// within `wait` in all: the limit is one deadline for the whole write, not
/// one per piece the system takes. The socket's own time limit is kept for
/// the writes after it.
pub fn write_by(stream: &TcpStream, data: &[u8], wait: Duration) -> io::Result<()> {
    let before = stream.write_timeout()?;
    let deadline = Instant::now() + wait;
    let mut rest = data;
    let mut result = Ok(());
    while !rest.is_empty() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            result = Err(io::ErrorKind::TimedOut.into());
            break;
        }
        if let Err(e) = stream.set_write_timeout(Some(left)) {
            result = Err(e);
            break;
        }
        match (&*stream).write(rest) {
            Ok(0) => {
                result = Err(io::ErrorKind::WriteZero.into());
                break;
            }
            Ok(n) => rest = &rest[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => {
                result = Err(e);
                break;
            }
        }
    }
    let restored = stream.set_write_timeout(before);
    result.and(restored)
}

/// The time limit holds for this write only: the relay's own writes, made
/// under the same lock, keep the socket's setting.
impl ServerEnd for TcpStream {
    fn write_within(&mut self, data: &[u8], wait: Duration) -> io::Result<()> {
        write_by(self, data, wait)
    }

    fn cut(&mut self) {
        let _ = self.shutdown(Shutdown::Both);
    }
}

enum Input {
    Attach {
        conn: u64,
        uplink: Uplink,
        up_waiting: Arc<AtomicBool>,
    },
    Detach {
        conn: u64,
    },
    Down {
        conn: u64,
        frame: Vec<u8>,
    },
    Desktop {
        generation: u64,
        event: DesktopEvent,
    },
    Enable(bool),
    Reconnect,
    /// A desktop closed on a thread of its own has closed.
    Closed,
    Stop,
}

struct HubShared {
    /// The desktop clipboard is ready: the relay routes clipboard frames
    /// to the hub. Read by the relay threads.
    active: AtomicBool,
    state: Mutex<ClipState>,
}

/// The clipboard thread. Start it from a thread of ordinary priority: the
/// threads it starts inherit that.
pub struct Hub {
    tx: Sender<Input>,
    shared: Arc<HubShared>,
    next_conn: AtomicU64,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Hub {
    /// Starts the hub; with `enabled` it opens the desktop clipboard right
    /// away. `notify` is called on every change of [`Hub::state`].
    pub fn start(opener: Opener, enabled: bool, notify: Box<dyn Fn() + Send>) -> io::Result<Hub> {
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(HubShared {
            active: AtomicBool::new(false),
            state: Mutex::new(ClipState::Off),
        });
        let mut core = Core::new(opener, Arc::clone(&shared), notify, tx.clone());
        let thread = thread::Builder::new()
            .name("clipboard".into())
            .spawn(move || {
                if enabled {
                    core.enable(true);
                }
                core.run(rx);
            })?;
        Ok(Hub {
            tx,
            shared,
            next_conn: AtomicU64::new(1),
            thread: Mutex::new(Some(thread)),
        })
    }

    /// Joins a new connection whose server end is `uplink`. It replaces the
    /// connection joined before, if that is still open.
    pub fn link(&self, uplink: Uplink) -> ClipLink {
        let conn = self.next_conn.fetch_add(1, Ordering::Relaxed);
        let up_waiting = Arc::new(AtomicBool::new(false));
        let _ = self.tx.send(Input::Attach {
            conn,
            uplink,
            up_waiting: Arc::clone(&up_waiting),
        });
        ClipLink {
            conn,
            tx: self.tx.clone(),
            shared: Arc::clone(&self.shared),
            up_waiting,
        }
    }

    /// Turns the desktop clipboard on or off. Off closes the session and
    /// lets every byte through again.
    pub fn set_enabled(&self, on: bool) {
        let _ = self.tx.send(Input::Enable(on));
    }

    /// Opens the desktop clipboard again after it stopped.
    pub fn reconnect(&self) {
        let _ = self.tx.send(Input::Reconnect);
    }

    pub fn state(&self) -> ClipState {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn active(&self) -> bool {
        self.shared.active.load(Ordering::Relaxed)
    }

    /// Closes the desktop clipboard and ends the thread.
    pub fn stop(&self) {
        let _ = self.tx.send(Input::Stop);
        let thread = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(t) = thread {
            let _ = t.join();
        }
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        self.stop();
    }
}

/// One connection's end of the hub, used by the relay threads. Sending
/// never blocks.
pub struct ClipLink {
    conn: u64,
    tx: Sender<Input>,
    shared: Arc<HubShared>,
    /// The upward thread waits for the server end.
    up_waiting: Arc<AtomicBool>,
}

impl ClipLink {
    /// True while clipboard frames go to the hub.
    pub fn active(&self) -> bool {
        self.shared.active.load(Ordering::Relaxed)
    }

    /// Hands a frame from the server to the hub.
    pub fn send_down(&self, frame: Vec<u8>) {
        let _ = self.tx.send(Input::Down {
            conn: self.conn,
            frame,
        });
    }

    /// Locks `uplink`, the server end this link was made with. While it
    /// waits the hub stands aside between its frames, so a large transfer
    /// from the desktop holds it up by one frame at most.
    pub fn lock_uplink<'a, W: ?Sized>(&self, uplink: &'a Mutex<W>) -> MutexGuard<'a, W> {
        match uplink.try_lock() {
            Ok(guard) => return guard,
            Err(TryLockError::Poisoned(e)) => return e.into_inner(),
            Err(TryLockError::WouldBlock) => {}
        }
        self.up_waiting.store(true, Ordering::Relaxed);
        let guard = uplink.lock().unwrap_or_else(|e| e.into_inner());
        self.up_waiting.store(false, Ordering::Relaxed);
        guard
    }
}

impl Drop for ClipLink {
    fn drop(&mut self) {
        let _ = self.tx.send(Input::Detach { conn: self.conn });
    }
}

/// What the relay does with a frame from the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Down {
    /// To the client only.
    Pass,
    /// To the client and a copy to the hub.
    Copy,
    /// To the hub only.
    Take,
}

/// Routes the server's frames. A `DCLP` transfer goes where its start
/// chunk went, so a change of [`ClipLink::active`] never splits one.
#[derive(Debug, Default)]
pub struct DownRoute {
    take: [bool; ID_COUNT as usize],
}

impl DownRoute {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn route(&mut self, frame: &[u8], active: bool) -> Down {
        match frame.get(4..8) {
            Some(b"CINN" | b"COUT" | b"CCLP" | b"DSOP" | b"CROP") => Down::Copy,
            Some(b"DCLP") => {
                let take = dclp_route(&mut self.take, frame, active);
                if take { Down::Take } else { Down::Pass }
            }
            _ => Down::Pass,
        }
    }
}

/// True when the `DCLP` in `head` belongs to a transfer started while
/// `active`. Records the choice at a start chunk.
fn dclp_route(latched: &mut [bool; ID_COUNT as usize], head: &[u8], active: bool) -> bool {
    let (Some(&id), Some(&mark)) = (head.get(8), head.get(13)) else {
        return active;
    };
    let Some(slot) = latched.get_mut(id as usize) else {
        return active;
    };
    if mark == MARK_START {
        *slot = active;
    }
    *slot
}

/// Sorts the client's byte stream into what goes on to the server, frame
/// by frame, without holding back a frame until it is complete. While
/// active, the client's own `CCLP` and `DCLP` are dropped. With a
/// connection to time (`with_round_trips`), the `DINF`s that answer its
/// probes are dropped too.
#[derive(Debug, Default)]
pub struct UpFilter {
    /// The start of a frame not yet routed.
    head: Vec<u8>,
    /// Bytes left of the current frame, and whether they go on.
    body: Option<(usize, bool)>,
    /// Dropping each `DCLP` transfer, by id.
    dropping: [bool; ID_COUNT as usize],
    /// The stream is not Synergy framing; everything goes on.
    raw: bool,
    /// Decides which `DINF`s go on (see `roundtrip`).
    trips: Option<Arc<roundtrip::Conn>>,
}

impl UpFilter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Like `new`, dropping the answers to `conn`'s probes.
    pub fn with_round_trips(conn: Arc<roundtrip::Conn>) -> Self {
        Self {
            trips: Some(conn),
            ..Self::default()
        }
    }

    /// Appends to `out` what of `data` goes on to the server. True when
    /// `out` ends inside a frame, so nothing else may be written to the
    /// server until the frame's next bytes are.
    pub fn feed(&mut self, data: &[u8], active: bool, out: &mut Vec<u8>) -> bool {
        if self.raw {
            out.extend_from_slice(data);
            return false;
        }
        let mut at = 0;
        while at < data.len() {
            if let Some((left, pass)) = &mut self.body {
                let n = (*left).min(data.len() - at);
                if *pass {
                    out.extend_from_slice(&data[at..at + n]);
                }
                *left -= n;
                at += n;
                if *left == 0 {
                    self.body = None;
                }
                continue;
            }
            let need = self.head_need();
            let n = need.saturating_sub(self.head.len()).min(data.len() - at);
            self.head.extend_from_slice(&data[at..at + n]);
            at += n;
            if self.head.len() < self.head_need() {
                continue;
            }
            let len = frame_len(&self.head);
            if len > MAX_FRAME {
                self.raw = true;
                out.append(&mut self.head);
                out.extend_from_slice(&data[at..]);
                return false;
            }
            let pass = self.pass(active);
            if pass {
                out.extend_from_slice(&self.head);
            }
            let left = 4 + len - self.head.len();
            self.head.clear();
            if left > 0 {
                self.body = Some((left, pass));
            }
        }
        matches!(self.body, Some((_, true)))
    }

    fn head_need(&self) -> usize {
        if self.head.len() < 4 {
            return 4;
        }
        let route = match self.head.get(4..8) {
            Some(b"DCLP") => ROUTE_HEAD_DCLP,
            _ => ROUTE_HEAD,
        };
        (4 + frame_len(&self.head)).min(route)
    }

    fn pass(&mut self, active: bool) -> bool {
        match self.head.get(4..8) {
            Some(b"CCLP") => !active,
            Some(b"DCLP") => !dclp_route(&mut self.dropping, &self.head, active),
            Some(b"DINF") => self.trips.as_ref().is_none_or(|c| c.answer(Instant::now())),
            _ => true,
        }
    }
}

fn frame_len(head: &[u8]) -> usize {
    u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize
}

/// Clipboard options of a `DSOP` (count, then option and value pairs) or
/// a `CROP`, which resets them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerOptions {
    pub sharing: bool,
    pub max_bytes: usize,
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            sharing: true,
            max_bytes: DEFAULT_MAX_BYTES,
        }
    }
}

impl ServerOptions {
    /// Applies a `DSOP` or `CROP` frame; other frames change nothing.
    pub fn apply(&mut self, frame: &[u8]) {
        match frame.get(4..8) {
            Some(b"CROP") => *self = ServerOptions::default(),
            Some(b"DSOP") => {
                let p = &frame[8..];
                let word = |i: usize| {
                    p.get(i * 4..i * 4 + 4)
                        .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
                };
                let Some(count) = word(0) else {
                    return;
                };
                if p.len() != 4 + count as usize * 4 {
                    return;
                }
                for pair in 0..count as usize / 2 {
                    let (Some(option), Some(value)) = (word(1 + pair * 2), word(2 + pair * 2))
                    else {
                        return;
                    };
                    match option {
                        OPTION_SHARING => self.sharing = value != 0,
                        // A size of 0 turns sharing off.
                        OPTION_SIZE if value == 0 => self.sharing = false,
                        OPTION_SIZE => {
                            self.max_bytes = (value as usize).saturating_mul(1024).min(MAX_LIMIT)
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
}

fn digest(bytes: &[u8]) -> u64 {
    let mut h = DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

/// Digest per format of `clip`, in Synergy's encoding.
fn digests(clip: &Clipboard) -> BTreeMap<Format, u64> {
    clip.formats.iter().map(|(&f, d)| (f, digest(d))).collect()
}

fn format_names(formats: impl Iterator<Item = Format>) -> String {
    formats
        .map(|f| match f {
            Format::Text => "text",
            Format::Html => "html",
            Format::Bitmap | Format::Png => "image",
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn lock(uplink: &Uplink) -> MutexGuard<'_, dyn ServerEnd + 'static> {
    uplink.lock().unwrap_or_else(|e| e.into_inner())
}

struct Conn {
    id: u64,
    uplink: Uplink,
    up_waiting: Arc<AtomicBool>,
    /// Sequence number of the latest `CINN`.
    seq: u32,
    /// The cursor is on this screen.
    inside: bool,
    options: ServerOptions,
    assembler: Assembler,
}

impl Conn {
    fn new(id: u64, uplink: Uplink, up_waiting: Arc<AtomicBool>) -> Self {
        Conn {
            id,
            uplink,
            up_waiting,
            seq: 0,
            inside: false,
            options: ServerOptions::default(),
            assembler: Assembler::new(DEFAULT_MAX_BYTES),
        }
    }

    /// Writes `frames` to the server. A failed write may leave a frame
    /// half written, and a server that takes nothing for `SEND_WAIT` is
    /// gone without saying so; either way the connection is cut off, so
    /// the hub does not hold the server end while TCP gives up.
    fn send(&self, frames: &[Vec<u8>]) {
        for f in frames {
            self.give_way();
            let mut server = lock(&self.uplink);
            if let Err(e) = server.write_within(f, SEND_WAIT) {
                server.cut();
                eprintln!("clipboard: sending to the server failed: {e}; connection closed");
                return;
            }
        }
    }

    /// Lets the relay's upward thread, if it waits, take the server end
    /// first: a mutex just let go goes back to the thread that takes it
    /// again at once.
    fn give_way(&self) {
        if !self.up_waiting.load(Ordering::Relaxed) {
            return;
        }
        let t0 = Instant::now();
        while self.up_waiting.load(Ordering::Relaxed) && t0.elapsed() < GIVE_WAY_MAX {
            thread::yield_now();
        }
        thread::sleep(GIVE_WAY_AFTER);
    }
}

/// The desktop's clipboard as this screen owns it towards the server.
struct Local {
    marshalled: Vec<u8>,
    sent: bool,
}

struct Reading {
    picks: Vec<(Format, String)>,
    next: usize,
    /// Id of the read whose answer is awaited.
    waiting: Option<u64>,
    got: BTreeMap<Format, Vec<u8>>,
}

struct Core {
    opener: Opener,
    shared: Arc<HubShared>,
    notify: Box<dyn Fn() + Send>,
    tx: Sender<Input>,
    enabled: bool,
    generation: u64,
    desktop: Option<Box<dyn Desktop>>,
    /// Desktops being closed on threads of their own.
    closing: usize,
    /// A desktop is to be opened once none is closing.
    open_waiting: bool,
    conn: Option<Conn>,
    /// Digest per format of what the desktop clipboard last got from the
    /// server or last sent to it, in Synergy's encoding as read back from
    /// the desktop.
    last: BTreeMap<Format, u64>,
    local: Option<Local>,
    reading: Option<Reading>,
}

impl Core {
    fn new(
        opener: Opener,
        shared: Arc<HubShared>,
        notify: Box<dyn Fn() + Send>,
        tx: Sender<Input>,
    ) -> Self {
        Core {
            opener,
            shared,
            notify,
            tx,
            enabled: false,
            generation: 0,
            desktop: None,
            closing: 0,
            open_waiting: false,
            conn: None,
            last: BTreeMap::new(),
            local: None,
            reading: None,
        }
    }

    fn run(mut self, rx: Receiver<Input>) {
        for input in rx {
            match input {
                Input::Stop => break,
                Input::Enable(on) => self.enable(on),
                Input::Reconnect => self.reconnect(),
                Input::Closed => {
                    self.closing = self.closing.saturating_sub(1);
                    if self.closing == 0 && std::mem::take(&mut self.open_waiting) {
                        self.open();
                    }
                }
                Input::Attach {
                    conn,
                    uplink,
                    up_waiting,
                } => {
                    self.conn = Some(Conn::new(conn, uplink, up_waiting));
                    self.local = None;
                    self.last.clear();
                }
                Input::Detach { conn } => {
                    if self.conn.as_ref().is_some_and(|c| c.id == conn) {
                        self.conn = None;
                    }
                }
                Input::Down { conn, frame } => {
                    if self.conn.as_ref().is_some_and(|c| c.id == conn) {
                        self.down(&frame);
                    }
                }
                Input::Desktop { generation, event } => {
                    if generation == self.generation && self.desktop.is_some() {
                        self.desktop_event(event);
                    }
                }
            }
        }
        self.close(true);
    }

    fn set_state(&self, state: ClipState) {
        self.shared
            .active
            .store(state == ClipState::Ready, Ordering::Relaxed);
        let mut s = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if *s != state {
            *s = state;
            drop(s);
            (self.notify)();
        }
    }

    fn enable(&mut self, on: bool) {
        if on == self.enabled {
            return;
        }
        self.enabled = on;
        if on {
            self.open();
        } else {
            self.close(false);
            eprintln!("clipboard: off");
        }
    }

    /// Opens the desktop, or once the one closing has closed: a portal
    /// session that has not ended may still use the restore token, which
    /// works once, and a second session at the same time makes the desktop
    /// ask the user again.
    fn open(&mut self) {
        self.generation += 1;
        self.reading = None;
        self.set_state(ClipState::Opening);
        if self.closing > 0 {
            self.open_waiting = true;
            return;
        }
        let sink = EventSink {
            tx: self.tx.clone(),
            generation: self.generation,
        };
        match (self.opener)(sink) {
            Ok(d) => self.desktop = Some(d),
            Err(e) => {
                eprintln!("clipboard: cannot start: {e}");
                self.set_state(ClipState::Stopped(format!("cannot start: {e}")));
            }
        }
    }

    /// Turns the clipboard off, then closes the desktop: closing a portal
    /// session can take seconds, so unless `wait` it is closed on a thread
    /// of its own.
    fn close(&mut self, wait: bool) {
        self.generation += 1;
        self.reading = None;
        self.open_waiting = false;
        let desktop = self.desktop.take();
        self.set_state(ClipState::Off);
        let Some(desktop) = desktop else {
            return;
        };
        if wait {
            drop(desktop);
            return;
        }
        let tx = self.tx.clone();
        let closer = thread::Builder::new()
            .name("clipboard-close".into())
            .spawn(move || {
                drop(desktop);
                let _ = tx.send(Input::Closed);
            });
        // A thread that did not start dropped the desktop already.
        if closer.is_ok() {
            self.closing += 1;
        }
    }

    fn reconnect(&mut self) {
        if !self.enabled {
            return;
        }
        match &mut self.desktop {
            Some(d) => d.reopen(),
            None => self.open(),
        }
    }

    fn desktop_event(&mut self, event: DesktopEvent) {
        match event {
            DesktopEvent::Opening { with_token } => self.set_state(if with_token {
                ClipState::Opening
            } else {
                ClipState::WaitingForPermission
            }),
            DesktopEvent::Ready => {
                eprintln!("clipboard: ready");
                self.set_state(ClipState::Ready);
            }
            DesktopEvent::Lost { reason, retry } => {
                self.reading = None;
                match retry {
                    Some(after) => {
                        eprintln!("clipboard: {reason}; trying again in {} s", after.as_secs());
                        self.set_state(ClipState::Reconnecting(reason));
                    }
                    None => {
                        eprintln!(
                            "clipboard: {reason}; choose Reconnect clipboard in the tray to try again"
                        );
                        self.set_state(ClipState::Stopped(reason));
                    }
                }
            }
            DesktopEvent::OwnerChanged { mime_types } => self.start_read(&mime_types),
            DesktopEvent::Read { id, mime, data } => self.on_read(id, &mime, data),
            DesktopEvent::OfferFailed(e) => eprintln!("clipboard: {e}"),
            DesktopEvent::Served { mime, result } => {
                if let Err(e) = result {
                    eprintln!("clipboard: handing over {mime} failed: {e}");
                }
            }
        }
    }

    fn down(&mut self, frame: &[u8]) {
        let active = self.shared.active.load(Ordering::Relaxed);
        let Some(conn) = self.conn.as_mut() else {
            return;
        };
        if let Some(seq) = sc::cinn_seq(frame) {
            conn.seq = seq;
            conn.inside = true;
        } else if sc::is_cout(frame) {
            conn.inside = false;
            self.send_local();
        } else if let Some((id, _)) = sc::parse_cclp(frame) {
            if id == ID_CLIPBOARD {
                self.local = None;
            }
        } else if sc::is_dclp(frame) {
            match conn.assembler.push(frame) {
                Ok(Progress::Finished { id, clipboard, .. }) if id == ID_CLIPBOARD => {
                    self.local = None;
                    if active {
                        self.offer(&clipboard);
                    }
                }
                Ok(Progress::Oversize {
                    id: ID_CLIPBOARD,
                    size,
                    done: false,
                }) => eprintln!(
                    "clipboard: {size} bytes from the server are over the limit of {} bytes; not taken",
                    conn.assembler.max_bytes()
                ),
                Ok(_) => {}
                Err(e) => eprintln!("clipboard: from the server: {e}"),
            }
        } else {
            conn.options.apply(frame);
            conn.assembler.set_max_bytes(conn.options.max_bytes);
        }
    }

    /// Offers what the server sent on the desktop.
    fn offer(&mut self, clip: &Clipboard) {
        let mut items = Vec::new();
        let mut offered = Vec::new();
        let mut held = Clipboard::default();
        for (&format, data) in &clip.formats {
            // A server that sends a PNG may send the bitmap as well; the
            // PNG goes out as it is, without converting the bitmap.
            if format == Format::Bitmap && clip.formats.contains_key(&Format::Png) {
                continue;
            }
            match sc::to_mime_data(format, data) {
                Ok(bytes) => {
                    // What reading the desktop back will make of it: a PNG
                    // comes back as a bitmap, so it is held as one.
                    let read_as = if format == Format::Png {
                        Format::Bitmap
                    } else {
                        format
                    };
                    if let Ok(back) = sc::from_mime_data(read_as, &bytes, usize::MAX) {
                        held.formats.insert(read_as, back);
                    }
                    offered.push(format);
                    for mime in format.mimes() {
                        items.push((mime.to_string(), bytes.clone()));
                    }
                }
                Err(e) => eprintln!("clipboard: from the server: {e}"),
            }
        }
        if items.is_empty() {
            eprintln!(
                "clipboard: from the server: nothing this computer can take ({} bytes in formats {:?})",
                clip.formats.values().map(Vec::len).sum::<usize>(),
                clip.formats.keys().map(|f| f.id()).collect::<Vec<_>>()
            );
            return;
        }
        if self.desktop.is_none() {
            return;
        }
        self.reading = None;
        let size: usize = clip.formats.values().map(Vec::len).sum();
        eprintln!(
            "clipboard: server -> desktop ({}; {size} bytes)",
            format_names(offered.into_iter())
        );
        if let Some(d) = self.desktop.as_mut() {
            d.set_selection(items);
        }
        self.last = digests(&held);
    }

    fn start_read(&mut self, mime_types: &[String]) {
        self.reading = None;
        let offered: Vec<&str> = mime_types.iter().map(String::as_str).collect();
        let picks: Vec<(Format, String)> = sc::pick_mimes(&offered)
            .into_iter()
            .map(|(f, m)| (f, m.to_owned()))
            .collect();
        if picks.is_empty() {
            return;
        }
        self.reading = Some(Reading {
            picks,
            next: 0,
            waiting: None,
            got: BTreeMap::new(),
        });
        self.read_next();
    }

    fn read_next(&mut self) {
        let Some(r) = self.reading.as_mut() else {
            return;
        };
        if let Some((_, mime)) = r.picks.get(r.next) {
            if let Some(d) = self.desktop.as_mut() {
                r.waiting = Some(d.read(mime));
            }
            return;
        }
        let got = std::mem::take(&mut r.got);
        self.reading = None;
        self.took(got);
    }

    /// An answer to a read: taken if it is the one awaited, else it is for
    /// a read given up.
    fn on_read(&mut self, id: u64, mime: &str, data: Result<Vec<u8>, String>) {
        let Some(r) = self.reading.as_mut() else {
            return;
        };
        if r.waiting != Some(id) || r.picks[r.next].1 != mime {
            return;
        }
        r.waiting = None;
        let format = r.picks[r.next].0;
        r.next += 1;
        match data {
            Ok(bytes) => {
                r.got.insert(format, bytes);
            }
            Err(e) => eprintln!("clipboard: reading {mime} failed: {e}"),
        }
        self.read_next();
    }

    /// Another program took the desktop clipboard and it holds `got`.
    fn took(&mut self, got: BTreeMap<Format, Vec<u8>>) {
        if got.is_empty() {
            return;
        }
        let max = self
            .conn
            .as_ref()
            .map_or(DEFAULT_MAX_BYTES, |c| c.options.max_bytes);
        let floor = 4 + got
            .iter()
            .map(|(&f, b)| 8 + sc::converted_size_floor(f, b))
            .sum::<usize>();
        if floor >= max {
            eprintln!(
                "clipboard: {} bytes copied on this computer are over the server's limit of {max} bytes; not sent",
                got.values().map(Vec::len).sum::<usize>()
            );
            return;
        }
        let mut clip = Clipboard::default();
        for (format, bytes) in got {
            match sc::from_mime_data(format, &bytes, max) {
                Ok(data) => {
                    clip.formats.insert(format, data);
                }
                Err(e) => eprintln!("clipboard: copied on this computer: {e}"),
            }
        }
        if clip.is_empty() {
            return;
        }
        let digests = digests(&clip);
        if digests.iter().all(|(f, d)| self.last.get(f) == Some(d)) {
            return;
        }
        let marshalled = clip.marshall();
        if marshalled.len() >= max {
            eprintln!(
                "clipboard: {} bytes copied on this computer are over the server's limit of {max} bytes; not sent",
                marshalled.len()
            );
            return;
        }
        let Some(conn) = self.conn.as_ref() else {
            return;
        };
        if !conn.options.sharing {
            return;
        }
        eprintln!(
            "clipboard: desktop -> server ({}; {} bytes)",
            format_names(clip.formats.keys().copied()),
            marshalled.len()
        );
        conn.send(&[sc::encode_cclp(ID_CLIPBOARD, conn.seq)]);
        self.last = digests;
        self.local = Some(Local {
            marshalled,
            sent: false,
        });
        if !conn.inside {
            self.send_local();
        }
    }

    /// Sends the desktop's clipboard data if this screen owns it and has not
    /// sent it yet.
    fn send_local(&mut self) {
        let (Some(conn), Some(local)) = (self.conn.as_ref(), self.local.as_mut()) else {
            return;
        };
        if local.sent || !conn.options.sharing {
            return;
        }
        local.sent = true;
        conn.send(&sc::chunk_frames(ID_CLIPBOARD, conn.seq, &local.marshalled));
    }
}

/// The desktop clipboard through the xdg desktop portal.
#[cfg(target_os = "linux")]
pub mod portal {
    use std::path::PathBuf;
    use std::thread;

    use super::{Desktop, DesktopEvent, EventSink, Opener};
    use crate::portal_clip::{Event, Options, Portal};

    struct PortalDesktop(Option<Portal>);

    impl Desktop for PortalDesktop {
        fn set_selection(&mut self, items: Vec<(String, Vec<u8>)>) {
            if let Some(p) = &self.0 {
                p.set_selection(items);
            }
        }

        fn read(&mut self, mime: &str) -> u64 {
            self.0.as_ref().map_or(0, |p| p.read(mime))
        }

        fn reopen(&mut self) {
            if let Some(p) = &self.0 {
                p.reopen();
            }
        }
    }

    impl Drop for PortalDesktop {
        fn drop(&mut self) {
            if let Some(p) = self.0.take() {
                p.shutdown();
            }
        }
    }

    fn event(e: Event) -> DesktopEvent {
        match e {
            Event::Opening { with_token } => DesktopEvent::Opening { with_token },
            Event::Ready => DesktopEvent::Ready,
            Event::OwnerChanged { mime_types } => DesktopEvent::OwnerChanged { mime_types },
            Event::Read { id, mime, data } => DesktopEvent::Read { id, mime, data },
            Event::OfferFailed(e) => DesktopEvent::OfferFailed(e),
            Event::Served { mime, result } => DesktopEvent::Served { mime, result },
            Event::Lost { reason, retry } => DesktopEvent::Lost { reason, retry },
        }
    }

    /// Opens portal sessions keeping the restore token in `token_file`.
    pub fn opener(token_file: Option<PathBuf>) -> Opener {
        Box::new(move |sink: EventSink| {
            let mut portal = Portal::start(Options {
                token_file: token_file.clone(),
                ..Options::default()
            })?;
            let events = portal.take_events();
            thread::Builder::new()
                .name("portal-events".into())
                .spawn(move || {
                    for e in events {
                        if !sink.send(event(e)) {
                            break;
                        }
                    }
                })?;
            Ok(Box::new(PortalDesktop(Some(portal))) as Box<dyn Desktop>)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{FrameBuf, abs_move, encode};
    use crate::synergy_clip::{MARK_DATA, chunk_frames, encode_cclp, encode_dclp};
    use std::io::Read;
    use std::net::TcpListener;

    fn frames_of(bytes: &[u8]) -> Vec<Vec<u8>> {
        let mut fb = FrameBuf::new();
        fb.extend(bytes);
        let mut out = Vec::new();
        while let Some(f) = fb.next_frame().unwrap() {
            out.push(f);
        }
        out
    }

    fn dsop(pairs: &[(&[u8; 4], u32)]) -> Vec<u8> {
        let mut p = b"DSOP".to_vec();
        p.extend_from_slice(&((pairs.len() * 2) as u32).to_be_bytes());
        for (k, v) in pairs {
            p.extend_from_slice(*k);
            p.extend_from_slice(&v.to_be_bytes());
        }
        encode(&p)
    }

    #[test]
    fn server_frames_are_routed_by_code_and_transfer() {
        let mut r = DownRoute::new();
        assert_eq!(r.route(&abs_move(1, 2), true), Down::Pass);
        assert_eq!(r.route(&encode(b"DKDN\x00\x01"), true), Down::Pass);
        for code in [&b"COUT"[..], b"CROP", b"CCLP\x00\x00\x00\x00\x00"] {
            assert_eq!(r.route(&encode(code), false), Down::Copy, "{code:?}");
        }
        assert_eq!(
            r.route(
                &encode(b"CINN\x00\x00\x00\x00\x00\x00\x00\x01\x00\x00"),
                false
            ),
            Down::Copy
        );
        assert_eq!(r.route(&dsop(&[(b"CLSZ", 1)]), true), Down::Copy);

        let text = chunk_frames(0, 0, b"hello");
        let image = chunk_frames(1, 0, b"world");
        assert_eq!(r.route(&text[0], true), Down::Take);
        assert_eq!(r.route(&image[0], false), Down::Pass);
        // The clipboard turns off mid transfer: id 0 keeps going to the hub,
        // id 1 keeps going to the client.
        assert_eq!(r.route(&text[1], false), Down::Take);
        assert_eq!(r.route(&image[1], true), Down::Pass);
        assert_eq!(r.route(&text[2], false), Down::Take);
        assert_eq!(r.route(&image[2], true), Down::Pass);
        assert_eq!(r.route(&text[0], false), Down::Pass);
        assert_eq!(r.route(&encode(b"DCLP\x07"), true), Down::Take);
        assert_eq!(r.route(&encode(b"DCLP\x07"), false), Down::Pass);
    }

    fn filter_all(stream: &[u8], active: bool, split: usize) -> (Vec<u8>, Vec<bool>) {
        let mut f = UpFilter::new();
        let mut out = Vec::new();
        let mut mids = Vec::new();
        for piece in stream.chunks(split) {
            mids.push(f.feed(piece, active, &mut out));
        }
        (out, mids)
    }

    #[test]
    fn inactive_filter_passes_every_byte() {
        let mut stream = encode(b"Synergy\x00\x01\x00\x08\x00\x00\x00\x04name");
        stream.extend(encode(b"CNOP"));
        stream.extend(encode_cclp(0, 3));
        for f in chunk_frames(0, 3, &vec![9u8; 1500]) {
            stream.extend(f);
        }
        stream.extend(encode(b"CALV"));
        for split in [1, 3, 7, 13, 64, 4096] {
            let (out, _) = filter_all(&stream, false, split);
            assert_eq!(out, stream, "split {split}");
        }
    }

    #[test]
    fn active_filter_drops_the_clients_clipboard_frames_only() {
        let hello = encode(b"Synergy\x00\x01\x00\x08\x00\x00\x00\x04name");
        let mut stream = hello.clone();
        stream.extend(encode_cclp(0, 3));
        stream.extend(encode(b"CNOP"));
        for f in chunk_frames(0, 3, &vec![9u8; 1500]) {
            stream.extend(f);
        }
        stream.extend(encode(b"CALV"));
        let mut want = hello;
        want.extend(encode(b"CNOP"));
        want.extend(encode(b"CALV"));
        for split in [1, 2, 5, 14, 15, 100, 4096] {
            let (out, _) = filter_all(&stream, true, split);
            assert_eq!(out, want, "split {split}");
        }
    }

    #[test]
    fn answers_to_probes_are_dropped_in_pieces_too() {
        let trips = crate::roundtrip::RoundTrips::new();
        trips.set_probing(true);
        let conn = Arc::new(trips.connection());
        let info = encode(b"DINF\x00\x00\x00\x00\x07\x80\x04\x38\x00\x00\x00\x10\x00\x20");
        let mut stream = encode(b"CALV");
        stream.extend(&info);
        stream.extend(encode(b"CNOP"));
        stream.extend(&info);
        let mut want = encode(b"CALV");
        want.extend(encode(b"CNOP"));
        want.extend(&info);
        for split in [1, 3, 7, 100] {
            assert!(conn.probe_due(Instant::now() + Duration::from_secs(split as u64)));
            let mut f = UpFilter::with_round_trips(Arc::clone(&conn));
            let mut out = Vec::new();
            for piece in stream.chunks(split) {
                f.feed(piece, false, &mut out);
            }
            assert_eq!(out, want, "split {split}: the second one was not asked for");
        }
    }

    #[test]
    fn a_dropped_transfer_stays_dropped_when_the_clipboard_turns_off() {
        let chunks = chunk_frames(0, 3, b"abc");
        let mut f = UpFilter::new();
        let mut out = Vec::new();
        f.feed(&chunks[0], true, &mut out);
        f.feed(&chunks[1], false, &mut out);
        f.feed(&chunks[2], false, &mut out);
        assert!(out.is_empty());
        f.feed(&encode_cclp(0, 3), false, &mut out);
        assert_eq!(out, encode_cclp(0, 3));
    }

    #[test]
    fn mid_frame_is_reported_only_for_a_frame_going_on() {
        let info = encode(b"DINF\x00\x00\x00\x00\x07\x80\x04\x38");
        let mut f = UpFilter::new();
        let mut out = Vec::new();
        assert!(!f.feed(&info[..7], false, &mut out), "code not seen yet");
        assert!(out.is_empty());
        assert!(f.feed(&info[7..9], false, &mut out));
        assert_eq!(out, info[..9]);
        assert!(!f.feed(&info[9..], false, &mut out));
        assert_eq!(out, info);

        let mut out = Vec::new();
        let mut f = UpFilter::new();
        let chunk = encode_dclp(0, 1, MARK_DATA, b"abc");
        assert!(!f.feed(&chunk[..13], false, &mut out), "mark not seen yet");
        assert!(out.is_empty());
        assert!(f.feed(&chunk[13..14], false, &mut out));
        assert_eq!(out, chunk[..14]);

        let big = encode_dclp(0, 1, MARK_START, &[b'5'; 100]);
        let mut out = Vec::new();
        let mut f = UpFilter::new();
        assert!(!f.feed(&big[..50], true, &mut out), "dropped frame");
        assert!(out.is_empty());
        let mut f = UpFilter::new();
        assert!(f.feed(&big[..50], false, &mut out), "passed frame");
        assert_eq!(out, big[..50]);
    }

    #[test]
    fn a_stream_that_is_not_synergy_passes_raw() {
        let mut stream = u32::MAX.to_be_bytes().to_vec();
        stream.extend_from_slice(b"CCLPgarbage");
        let (out, mids) = filter_all(&stream, true, 5);
        assert_eq!(out, stream);
        assert!(mids.iter().all(|m| !m));
    }

    #[test]
    fn server_options_set_the_limit_and_sharing() {
        let mut o = ServerOptions::default();
        assert_eq!(o.max_bytes, 3 * 1024 * 1024);
        o.apply(&dsop(&[(b"HDCL", 1), (b"CLSZ", 100)]));
        assert_eq!(
            o,
            ServerOptions {
                sharing: true,
                max_bytes: 100 * 1024
            }
        );
        o.apply(&dsop(&[(b"CLPS", 0)]));
        assert!(!o.sharing);
        o.apply(&encode(b"CROP"));
        assert_eq!(o, ServerOptions::default());
        o.apply(&dsop(&[(b"CLSZ", 0)]));
        assert!(!o.sharing);
        let mut o = ServerOptions::default();
        o.apply(&encode(b"DSOP\x00\x00\x00\x02CLSZ"));
        assert_eq!(o, ServerOptions::default(), "truncated");
        o.apply(&dsop(&[(b"CLSZ", u32::MAX)]));
        assert_eq!(o.max_bytes, MAX_LIMIT);
    }

    // ---- the hub with a fake desktop ----

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Call {
        Set(Vec<(String, Vec<u8>)>),
        /// Id and MIME type.
        Read(u64, String),
        Reopen,
        Closed,
    }

    struct Fake {
        calls: Sender<Call>,
        close_wait: Duration,
        reads: u64,
    }

    impl Desktop for Fake {
        fn set_selection(&mut self, items: Vec<(String, Vec<u8>)>) {
            let _ = self.calls.send(Call::Set(items));
        }
        fn read(&mut self, mime: &str) -> u64 {
            self.reads += 1;
            let _ = self.calls.send(Call::Read(self.reads, mime.into()));
            self.reads
        }
        fn reopen(&mut self) {
            let _ = self.calls.send(Call::Reopen);
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            thread::sleep(self.close_wait);
            let _ = self.calls.send(Call::Closed);
        }
    }

    #[derive(Clone, Default)]
    struct Wire(Arc<Mutex<Vec<u8>>>);

    impl Write for Wire {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl ServerEnd for Wire {}

    struct Rig {
        hub: Hub,
        calls: Receiver<Call>,
        sinks: Receiver<EventSink>,
    }

    const WAIT: Duration = Duration::from_secs(2);

    impl Rig {
        fn new(enabled: bool) -> Rig {
            Rig::closing_in(enabled, Duration::ZERO)
        }

        /// A desktop that takes `close_wait` to close.
        fn closing_in(enabled: bool, close_wait: Duration) -> Rig {
            let (calls_tx, calls) = mpsc::channel();
            let (sinks_tx, sinks) = mpsc::channel();
            let opener: Opener = Box::new(move |sink| {
                sinks_tx.send(sink).unwrap();
                Ok(Box::new(Fake {
                    calls: calls_tx.clone(),
                    close_wait,
                    reads: 0,
                }) as Box<dyn Desktop>)
            });
            let hub = Hub::start(opener, enabled, Box::new(|| {})).unwrap();
            Rig { hub, calls, sinks }
        }

        fn sink(&self) -> EventSink {
            self.sinks.recv_timeout(WAIT).expect("desktop opened")
        }

        fn ready(&self) -> EventSink {
            let sink = self.sink();
            sink.send(DesktopEvent::Ready);
            self.until(|| self.hub.active());
            sink
        }

        fn call(&self) -> Call {
            self.calls.recv_timeout(WAIT).expect("a desktop call")
        }

        /// The next call, a read of `mime`; returns its id.
        fn read_call(&self, mime: &str) -> u64 {
            match self.call() {
                Call::Read(id, m) if m == mime => id,
                other => panic!("expected a read of {mime}, got {other:?}"),
            }
        }

        fn no_call(&self) {
            assert_eq!(
                self.calls.recv_timeout(Duration::from_millis(100)),
                Err(mpsc::RecvTimeoutError::Timeout)
            );
        }

        fn until(&self, ok: impl Fn() -> bool) {
            let t0 = Instant::now();
            while !ok() {
                assert!(t0.elapsed() < WAIT, "timed out");
                thread::sleep(Duration::from_millis(1));
            }
        }
    }

    fn wire_frames(w: &Wire) -> Vec<Vec<u8>> {
        frames_of(&w.0.lock().unwrap())
    }

    fn text_clip(text: &[u8]) -> Clipboard {
        let mut c = Clipboard::default();
        c.formats.insert(Format::Text, text.to_vec());
        c
    }

    fn cinn(seq: u32) -> Vec<u8> {
        let mut p = b"CINN\x00\x00\x00\x00".to_vec();
        p.extend_from_slice(&seq.to_be_bytes());
        p.extend_from_slice(&[0, 0]);
        encode(&p)
    }

    #[test]
    fn server_clipboard_is_offered_as_mime_types() {
        let rig = Rig::new(true);
        let _sink = rig.ready();
        let wire = Wire::default();
        let link = rig.hub.link(Arc::new(Mutex::new(wire.clone())));
        link.send_down(cinn(4));
        let mut clip = text_clip(b"hi\n");
        clip.formats.insert(Format::Html, b"<b>hi</b>".to_vec());
        for f in sc::clipboard_frames(0, 0, &clip) {
            link.send_down(f);
        }
        assert_eq!(
            rig.call(),
            Call::Set(vec![
                (sc::MIME_TEXT_UTF8.into(), b"hi\n".to_vec()),
                (sc::MIME_TEXT.into(), b"hi\n".to_vec()),
                (sc::MIME_HTML.into(), b"<b>hi</b>".to_vec()),
            ])
        );
        // The primary selection has no place on the desktop.
        for f in sc::clipboard_frames(1, 0, &text_clip(b"sel")) {
            link.send_down(f);
        }
        rig.no_call();
        assert!(wire.0.lock().unwrap().is_empty());
    }

    #[test]
    fn a_png_from_the_server_is_offered_as_it_is() {
        let rig = Rig::new(true);
        let _sink = rig.ready();
        let wire = Wire::default();
        let link = rig.hub.link(Arc::new(Mutex::new(wire.clone())));
        link.send_down(cinn(4));
        let mut png = Vec::new();
        image::RgbaImage::from_pixel(3, 2, image::Rgba([10, 20, 30, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        // Synergy 1.22 sends images as format 5, a PNG; a bitmap sent along
        // is not converted again.
        let mut clip = Clipboard::default();
        clip.formats.insert(Format::Png, png.clone());
        clip.formats.insert(Format::Bitmap, vec![9; 70]);
        for f in sc::clipboard_frames(0, 0, &clip) {
            link.send_down(f);
        }
        assert_eq!(rig.call(), Call::Set(vec![(sc::MIME_PNG.into(), png)]));
        assert!(wire.0.lock().unwrap().is_empty());
    }

    #[test]
    fn a_clipboard_over_the_servers_limit_is_not_taken() {
        let rig = Rig::new(true);
        let _sink = rig.ready();
        let link = rig.hub.link(Arc::new(Mutex::new(Wire::default())));
        link.send_down(dsop(&[(b"CLSZ", 1)]));
        let fits = text_clip(&[b'a'; 1024 - 12]);
        assert_eq!(fits.marshall().len(), 1024);
        let over = text_clip(&[b'a'; 1024 - 11]);
        for f in sc::clipboard_frames(0, 0, &over) {
            link.send_down(f);
        }
        rig.no_call();
        for f in sc::clipboard_frames(0, 0, &fits) {
            link.send_down(f);
        }
        assert!(matches!(rig.call(), Call::Set(_)));
    }

    #[test]
    fn a_desktop_copy_is_announced_and_sent_on_leaving() {
        let rig = Rig::new(true);
        let sink = rig.ready();
        let wire = Wire::default();
        let link = rig.hub.link(Arc::new(Mutex::new(wire.clone())));
        link.send_down(cinn(9));
        sink.send(DesktopEvent::OwnerChanged {
            mime_types: vec!["TARGETS".into(), "text/plain;charset=UTF-8".into()],
        });
        let id = rig.read_call("text/plain;charset=UTF-8");
        sink.send(DesktopEvent::Read {
            id,
            mime: "text/plain;charset=UTF-8".into(),
            data: Ok(b"copied\r\n\0".to_vec()),
        });
        rig.until(|| !wire.0.lock().unwrap().is_empty());
        assert_eq!(wire_frames(&wire), [encode_cclp(0, 9)]);

        link.send_down(encode(b"COUT"));
        let want_data = sc::clipboard_frames(0, 9, &text_clip(b"copied\n"));
        rig.until(|| wire_frames(&wire).len() == 4);
        assert_eq!(wire_frames(&wire)[1..], want_data[..]);
        // Leaving again sends nothing new.
        link.send_down(cinn(10));
        link.send_down(encode(b"COUT"));
        thread::sleep(Duration::from_millis(100));
        assert_eq!(wire_frames(&wire).len(), 4);
    }

    #[test]
    fn a_copy_while_the_cursor_is_elsewhere_is_sent_at_once() {
        let rig = Rig::new(true);
        let sink = rig.ready();
        let wire = Wire::default();
        let link = rig.hub.link(Arc::new(Mutex::new(wire.clone())));
        link.send_down(cinn(2));
        link.send_down(encode(b"COUT"));
        sink.send(DesktopEvent::OwnerChanged {
            mime_types: vec![sc::MIME_HTML.into(), sc::MIME_TEXT.into()],
        });
        let id = rig.read_call(sc::MIME_TEXT);
        sink.send(DesktopEvent::Read {
            id,
            mime: sc::MIME_TEXT.into(),
            data: Ok(b"t".to_vec()),
        });
        let id = rig.read_call(sc::MIME_HTML);
        sink.send(DesktopEvent::Read {
            id,
            mime: sc::MIME_HTML.into(),
            data: Err("gone".into()),
        });
        let mut want = vec![encode_cclp(0, 2)];
        want.extend(sc::clipboard_frames(0, 2, &text_clip(b"t")));
        rig.until(|| wire_frames(&wire).len() == want.len());
        assert_eq!(wire_frames(&wire), want);
    }

    #[test]
    fn the_servers_own_contents_coming_back_are_not_sent_again() {
        let rig = Rig::new(true);
        let sink = rig.ready();
        let wire = Wire::default();
        let link = rig.hub.link(Arc::new(Mutex::new(wire.clone())));
        link.send_down(cinn(1));
        let mut clip = text_clip(b"from server");
        clip.formats.insert(Format::Html, b"<i>x</i>".to_vec());
        for f in sc::clipboard_frames(0, 0, &clip) {
            link.send_down(f);
        }
        assert!(matches!(rig.call(), Call::Set(_)));
        // A remote desktop tool takes the same text (without the HTML).
        sink.send(DesktopEvent::OwnerChanged {
            mime_types: vec!["UTF8_STRING".into(), sc::MIME_TEXT_UTF8.into()],
        });
        let id = rig.read_call(sc::MIME_TEXT_UTF8);
        sink.send(DesktopEvent::Read {
            id,
            mime: sc::MIME_TEXT_UTF8.into(),
            data: Ok(b"from server".to_vec()),
        });
        // A real copy afterwards goes out, once.
        sink.send(DesktopEvent::OwnerChanged {
            mime_types: vec![sc::MIME_TEXT_UTF8.into()],
        });
        let id = rig.read_call(sc::MIME_TEXT_UTF8);
        sink.send(DesktopEvent::Read {
            id,
            mime: sc::MIME_TEXT_UTF8.into(),
            data: Ok(b"new".to_vec()),
        });
        rig.until(|| !wire.0.lock().unwrap().is_empty());
        sink.send(DesktopEvent::OwnerChanged {
            mime_types: vec![sc::MIME_TEXT_UTF8.into()],
        });
        let id = rig.read_call(sc::MIME_TEXT_UTF8);
        sink.send(DesktopEvent::Read {
            id,
            mime: sc::MIME_TEXT_UTF8.into(),
            data: Ok(b"new".to_vec()),
        });
        thread::sleep(Duration::from_millis(100));
        assert_eq!(wire_frames(&wire), [encode_cclp(0, 1)]);
    }

    #[test]
    fn another_screen_taking_the_clipboard_cancels_sending_on_leave() {
        let rig = Rig::new(true);
        let sink = rig.ready();
        let wire = Wire::default();
        let link = rig.hub.link(Arc::new(Mutex::new(wire.clone())));
        link.send_down(cinn(5));
        sink.send(DesktopEvent::OwnerChanged {
            mime_types: vec![sc::MIME_TEXT.into()],
        });
        let id = rig.read_call(sc::MIME_TEXT);
        sink.send(DesktopEvent::Read {
            id,
            mime: sc::MIME_TEXT.into(),
            data: Ok(b"mine".to_vec()),
        });
        rig.until(|| !wire.0.lock().unwrap().is_empty());
        link.send_down(encode_cclp(0, 0));
        link.send_down(encode(b"COUT"));
        thread::sleep(Duration::from_millis(100));
        assert_eq!(wire_frames(&wire), [encode_cclp(0, 5)]);
        rig.no_call();
    }

    #[test]
    fn a_read_answer_for_an_older_change_is_dropped() {
        let rig = Rig::new(true);
        let sink = rig.ready();
        let wire = Wire::default();
        let link = rig.hub.link(Arc::new(Mutex::new(wire.clone())));
        link.send_down(cinn(1));
        link.send_down(encode(b"COUT"));
        let text = || DesktopEvent::OwnerChanged {
            mime_types: vec![sc::MIME_TEXT.into()],
        };
        sink.send(text());
        let old = rig.read_call(sc::MIME_TEXT);
        sink.send(text());
        let new = rig.read_call(sc::MIME_TEXT);
        let read = |id, b: &[u8]| DesktopEvent::Read {
            id,
            mime: sc::MIME_TEXT.into(),
            data: Ok(b.to_vec()),
        };
        sink.send(read(old, b"old"));
        sink.send(read(new, b"new"));
        let mut want = vec![encode_cclp(0, 1)];
        want.extend(sc::clipboard_frames(0, 1, &text_clip(b"new")));
        rig.until(|| wire_frames(&wire).len() == want.len());
        thread::sleep(Duration::from_millis(50));
        assert_eq!(wire_frames(&wire), want);
    }

    #[test]
    fn a_copy_over_the_limit_or_with_sharing_off_is_not_sent() {
        let rig = Rig::new(true);
        let sink = rig.ready();
        let wire = Wire::default();
        let link = rig.hub.link(Arc::new(Mutex::new(wire.clone())));
        link.send_down(dsop(&[(b"CLSZ", 1)]));
        let copy = |b: &[u8]| {
            sink.send(DesktopEvent::OwnerChanged {
                mime_types: vec![sc::MIME_TEXT.into()],
            });
            let id = rig.read_call(sc::MIME_TEXT);
            sink.send(DesktopEvent::Read {
                id,
                mime: sc::MIME_TEXT.into(),
                data: Ok(b.to_vec()),
            });
        };
        // 12 bytes of framing: 1024 marshalled bytes reach the limit.
        copy(&[b'a'; 1024 - 12]);
        copy(&[b'b'; 1024 - 13]);
        let mut want = vec![encode_cclp(0, 0)];
        want.extend(sc::clipboard_frames(0, 0, &text_clip(&[b'b'; 1024 - 13])));
        rig.until(|| wire_frames(&wire).len() == want.len());
        assert_eq!(wire_frames(&wire), want);
        link.send_down(dsop(&[(b"CLPS", 0)]));
        copy(b"c");
        thread::sleep(Duration::from_millis(100));
        assert_eq!(wire_frames(&wire).len(), want.len());
    }

    #[test]
    fn turning_off_closes_the_desktop_and_lets_frames_through() {
        let rig = Rig::new(true);
        let _sink = rig.ready();
        assert_eq!(rig.hub.state(), ClipState::Ready);
        rig.hub.set_enabled(false);
        assert_eq!(rig.call(), Call::Closed);
        rig.until(|| rig.hub.state() == ClipState::Off);
        assert!(!rig.hub.active());
        rig.hub.set_enabled(true);
        let sink = rig.sink();
        assert_eq!(rig.hub.state(), ClipState::Opening);
        sink.send(DesktopEvent::Opening { with_token: false });
        rig.until(|| rig.hub.state() == ClipState::WaitingForPermission);
        sink.send(DesktopEvent::Ready);
        rig.until(|| rig.hub.active());
    }

    #[test]
    fn a_closed_session_waits_for_reconnect() {
        let rig = Rig::new(true);
        let sink = rig.ready();
        sink.send(DesktopEvent::Lost {
            reason: "the portal closed the session".into(),
            retry: None,
        });
        rig.until(|| !rig.hub.active());
        let state = rig.hub.state();
        assert_eq!(
            state.line(),
            "Clipboard: stopped: the portal closed the session"
        );
        assert!(state.can_reconnect());
        rig.no_call();
        rig.hub.reconnect();
        assert_eq!(rig.call(), Call::Reopen);
        sink.send(DesktopEvent::Ready);
        rig.until(|| rig.hub.active());
        assert!(!rig.hub.state().can_reconnect());
    }

    #[test]
    fn off_at_start_opens_nothing() {
        let rig = Rig::new(false);
        rig.hub.reconnect();
        assert!(rig.sinks.recv_timeout(Duration::from_millis(100)).is_err());
        assert_eq!(rig.hub.state(), ClipState::Off);
        assert_eq!(rig.hub.state().line(), "Clipboard: off");
    }

    #[test]
    fn events_of_a_closed_desktop_are_ignored() {
        let rig = Rig::new(true);
        let old = rig.ready();
        rig.hub.set_enabled(false);
        rig.hub.set_enabled(true);
        let _new = rig.sink();
        old.send(DesktopEvent::Ready);
        thread::sleep(Duration::from_millis(50));
        assert!(!rig.hub.active());
    }

    /// The desktop clipboard changes to `bytes` as `mime` and the hub reads it.
    fn copy(rig: &Rig, sink: &EventSink, mime: &str, bytes: &[u8]) {
        sink.send(DesktopEvent::OwnerChanged {
            mime_types: vec![mime.into()],
        });
        let id = rig.read_call(mime);
        sink.send(DesktopEvent::Read {
            id,
            mime: mime.into(),
            data: Ok(bytes.to_vec()),
        });
    }

    #[test]
    fn an_answer_for_a_given_up_read_is_not_taken_for_a_newer_one() {
        let rig = Rig::new(true);
        let sink = rig.ready();
        let wire = Wire::default();
        let link = rig.hub.link(Arc::new(Mutex::new(wire.clone())));
        link.send_down(cinn(1));
        link.send_down(encode(b"COUT"));
        // A large image is being read when a text is copied.
        sink.send(DesktopEvent::OwnerChanged {
            mime_types: vec![sc::MIME_PNG.into()],
        });
        let image = rig.read_call(sc::MIME_PNG);
        sink.send(DesktopEvent::OwnerChanged {
            mime_types: vec![sc::MIME_TEXT.into()],
        });
        let text = rig.read_call(sc::MIME_TEXT);
        // The text's answer comes first, the image's after it.
        sink.send(DesktopEvent::Read {
            id: text,
            mime: sc::MIME_TEXT.into(),
            data: Ok(b"new text".to_vec()),
        });
        sink.send(DesktopEvent::Read {
            id: image,
            mime: sc::MIME_PNG.into(),
            data: Ok(b"\x89PNG old image".to_vec()),
        });
        let mut want = vec![encode_cclp(0, 1)];
        want.extend(sc::clipboard_frames(0, 1, &text_clip(b"new text")));
        rig.until(|| wire_frames(&wire).len() >= want.len());
        thread::sleep(Duration::from_millis(50));
        assert_eq!(wire_frames(&wire), want);
    }

    #[test]
    fn answers_coming_back_in_the_other_order_keep_the_newest_copy() {
        let rig = Rig::new(true);
        let sink = rig.ready();
        let wire = Wire::default();
        let link = rig.hub.link(Arc::new(Mutex::new(wire.clone())));
        link.send_down(cinn(1));
        link.send_down(encode(b"COUT"));
        let mut ids = Vec::new();
        for _ in 0..2 {
            sink.send(DesktopEvent::OwnerChanged {
                mime_types: vec![sc::MIME_TEXT.into()],
            });
            ids.push(rig.read_call(sc::MIME_TEXT));
        }
        sink.send(DesktopEvent::Read {
            id: ids[1],
            mime: sc::MIME_TEXT.into(),
            data: Ok(b"new".to_vec()),
        });
        sink.send(DesktopEvent::Read {
            id: ids[0],
            mime: sc::MIME_TEXT.into(),
            data: Ok(b"old".to_vec()),
        });
        let mut want = vec![encode_cclp(0, 1)];
        want.extend(sc::clipboard_frames(0, 1, &text_clip(b"new")));
        rig.until(|| wire_frames(&wire).len() >= want.len());
        thread::sleep(Duration::from_millis(50));
        assert_eq!(wire_frames(&wire), want);
    }

    #[test]
    fn a_copy_that_was_not_sent_goes_out_when_copied_again() {
        let rig = Rig::new(true);
        let sink = rig.ready();
        // No server yet.
        copy(&rig, &sink, sc::MIME_TEXT, b"one");
        let wire = Wire::default();
        let link = rig.hub.link(Arc::new(Mutex::new(wire.clone())));
        link.send_down(cinn(3));
        link.send_down(encode(b"COUT"));
        link.send_down(dsop(&[(b"CLPS", 0)]));
        copy(&rig, &sink, sc::MIME_TEXT, b"one");
        link.send_down(dsop(&[(b"CLPS", 1)]));
        copy(&rig, &sink, sc::MIME_TEXT, b"one");
        let big = [b'b'; 2000];
        link.send_down(dsop(&[(b"CLSZ", 1)]));
        copy(&rig, &sink, sc::MIME_TEXT, &big);
        link.send_down(dsop(&[(b"CLSZ", 4)]));
        copy(&rig, &sink, sc::MIME_TEXT, &big);
        let mut want = vec![encode_cclp(0, 3)];
        want.extend(sc::clipboard_frames(0, 3, &text_clip(b"one")));
        want.push(encode_cclp(0, 3));
        want.extend(sc::clipboard_frames(0, 3, &text_clip(&big)));
        rig.until(|| wire_frames(&wire).len() >= want.len());
        thread::sleep(Duration::from_millis(50));
        assert_eq!(wire_frames(&wire), want);
    }

    #[test]
    fn a_new_connection_gets_a_copy_the_one_before_got() {
        let rig = Rig::new(true);
        let sink = rig.ready();
        let first = Wire::default();
        let link = rig.hub.link(Arc::new(Mutex::new(first.clone())));
        link.send_down(cinn(1));
        link.send_down(encode(b"COUT"));
        copy(&rig, &sink, sc::MIME_TEXT, b"same");
        rig.until(|| wire_frames(&first).len() == 4);
        drop(link);
        let second = Wire::default();
        let link = rig.hub.link(Arc::new(Mutex::new(second.clone())));
        link.send_down(cinn(2));
        link.send_down(encode(b"COUT"));
        copy(&rig, &sink, sc::MIME_TEXT, b"same");
        let mut want = vec![encode_cclp(0, 2)];
        want.extend(sc::clipboard_frames(0, 2, &text_clip(b"same")));
        rig.until(|| wire_frames(&second).len() >= want.len());
        assert_eq!(wire_frames(&second), want);
    }

    #[test]
    fn turning_off_takes_effect_before_the_desktop_has_closed() {
        let rig = Rig::closing_in(true, Duration::from_secs(1));
        let _sink = rig.ready();
        let t0 = Instant::now();
        rig.hub.set_enabled(false);
        rig.until(|| rig.hub.state() == ClipState::Off);
        assert!(!rig.hub.active());
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "off took {:?}",
            t0.elapsed()
        );
        // The old session may still use the portal's one-time restore
        // token: the new one opens after it has closed.
        rig.hub.set_enabled(true);
        rig.until(|| rig.hub.state() == ClipState::Opening);
        assert!(
            rig.sinks.recv_timeout(Duration::from_millis(300)).is_err(),
            "opened while the old desktop was closing"
        );
        assert_eq!(rig.call(), Call::Closed);
        let _new = rig.sink();
        assert_eq!(rig.hub.state(), ClipState::Opening);
    }

    #[test]
    fn turning_off_again_while_the_old_desktop_closes_opens_nothing() {
        let rig = Rig::closing_in(true, Duration::from_millis(300));
        let _sink = rig.ready();
        rig.hub.set_enabled(false);
        rig.hub.set_enabled(true);
        rig.hub.set_enabled(false);
        rig.until(|| rig.hub.state() == ClipState::Off);
        assert_eq!(rig.call(), Call::Closed);
        assert!(rig.sinks.recv_timeout(Duration::from_millis(300)).is_err());
        assert_eq!(rig.hub.state(), ClipState::Off);
        rig.hub.set_enabled(true);
        let _new = rig.sink();
    }

    #[test]
    fn a_huge_size_from_the_server_is_not_taken() {
        let rig = Rig::new(true);
        let _sink = rig.ready();
        let link = rig.hub.link(Arc::new(Mutex::new(Wire::default())));
        link.send_down(dsop(&[(b"CLSZ", u32::MAX)]));
        link.send_down(encode_dclp(0, 0, MARK_START, b"4000000000000"));
        link.send_down(encode_dclp(0, 0, sc::MARK_END, b""));
        for f in sc::clipboard_frames(0, 0, &text_clip(b"after")) {
            link.send_down(f);
        }
        assert!(matches!(rig.call(), Call::Set(_)));
    }

    #[test]
    fn the_servers_contents_in_another_form_are_not_sent_back() {
        let rig = Rig::new(true);
        let sink = rig.ready();
        let wire = Wire::default();
        let link = rig.hub.link(Arc::new(Mutex::new(wire.clone())));
        link.send_down(cinn(1));
        link.send_down(encode(b"COUT"));
        let mut clip = text_clip(b"a\nb");
        clip.formats
            .insert(Format::Html, "<p>\u{e9}</p>".as_bytes().to_vec());
        for f in sc::clipboard_frames(0, 0, &clip) {
            link.send_down(f);
        }
        assert!(matches!(rig.call(), Call::Set(_)));
        // A program takes it and offers it back with CRLF, a trailing NUL
        // and the HTML as UTF-16.
        sink.send(DesktopEvent::OwnerChanged {
            mime_types: vec![sc::MIME_TEXT_UTF8.into(), sc::MIME_HTML.into()],
        });
        let id = rig.read_call(sc::MIME_TEXT_UTF8);
        sink.send(DesktopEvent::Read {
            id,
            mime: sc::MIME_TEXT_UTF8.into(),
            data: Ok(b"a\r\nb\0".to_vec()),
        });
        let id = rig.read_call(sc::MIME_HTML);
        let mut utf16 = vec![0xff, 0xfe];
        for u in "<p>\u{e9}</p>\0".encode_utf16() {
            utf16.extend_from_slice(&u.to_le_bytes());
        }
        sink.send(DesktopEvent::Read {
            id,
            mime: sc::MIME_HTML.into(),
            data: Ok(utf16),
        });
        thread::sleep(Duration::from_millis(100));
        assert!(wire_frames(&wire).is_empty(), "{:?}", wire_frames(&wire));
    }

    #[test]
    fn a_copy_far_over_the_limit_is_refused_before_it_is_converted() {
        let rig = Rig::new(true);
        let sink = rig.ready();
        let wire = Wire::default();
        let link = rig.hub.link(Arc::new(Mutex::new(wire.clone())));
        link.send_down(cinn(1));
        link.send_down(encode(b"COUT"));
        link.send_down(dsop(&[(b"CLSZ", 1)]));
        // 32 MiB of UTF-16 HTML, which takes a while to convert.
        let mut html = vec![0xff, 0xfe];
        html.extend(std::iter::repeat_n([b'a', 0], 16 << 20).flatten());
        sink.send(DesktopEvent::OwnerChanged {
            mime_types: vec![sc::MIME_HTML.into()],
        });
        let id = rig.read_call(sc::MIME_HTML);
        let t0 = Instant::now();
        sink.send(DesktopEvent::Read {
            id,
            mime: sc::MIME_HTML.into(),
            data: Ok(html),
        });
        for f in sc::clipboard_frames(0, 0, &text_clip(b"after")) {
            link.send_down(f);
        }
        assert!(matches!(rig.call(), Call::Set(_)));
        let took = t0.elapsed();
        assert!(wire_frames(&wire).is_empty());
        assert!(
            took < Duration::from_millis(500),
            "the hub was busy for {took:?}"
        );
        // Line ends that make a copy look over the limit still let it through.
        let crlf = b"a\r\n".repeat(400);
        copy(&rig, &sink, sc::MIME_TEXT, &crlf);
        let mut want = vec![encode_cclp(0, 1)];
        want.extend(sc::clipboard_frames(0, 1, &text_clip(&b"a\n".repeat(400))));
        rig.until(|| wire_frames(&wire).len() >= want.len());
        assert_eq!(wire_frames(&wire), want);
    }

    /// The server end of a connection that is slow to take the hub's data
    /// chunks. Says when it starts on the first.
    struct SlowWire {
        wire: Wire,
        started: Sender<()>,
    }

    impl Write for SlowWire {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            if b.len() > 1000 {
                let _ = self.started.send(());
                thread::sleep(Duration::from_millis(30));
            }
            self.wire.write(b)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl ServerEnd for SlowWire {}

    #[test]
    fn the_relay_gets_the_server_end_between_the_hubs_chunks() {
        let rig = Rig::new(true);
        let sink = rig.ready();
        let wire = Wire::default();
        let (started_tx, started) = mpsc::channel();
        let uplink = Arc::new(Mutex::new(SlowWire {
            wire: wire.clone(),
            started: started_tx,
        }));
        let link = rig.hub.link(Arc::clone(&uplink) as Uplink);
        link.send_down(cinn(1));
        link.send_down(encode(b"COUT"));
        // CCLP, start, 4 data chunks and end.
        copy(&rig, &sink, sc::MIME_TEXT, &[b'x'; 2_000_000]);
        started.recv_timeout(WAIT).expect("the first chunk");
        let held = link.lock_uplink(&uplink);
        let written = wire_frames(&wire).len();
        drop(held);
        assert!(written <= 4, "waited for {written} of 7 frames");
        rig.until(|| wire_frames(&wire).len() == 7);
    }

    #[test]
    fn a_timed_write_leaves_the_sockets_own_limit() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut end = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        end.write_within(b"abc", SEND_WAIT).unwrap();
        assert_eq!(end.write_timeout().unwrap(), None);
        end.set_write_timeout(Some(Duration::from_secs(9))).unwrap();
        end.write_within(b"def", SEND_WAIT).unwrap();
        assert_eq!(end.write_timeout().unwrap(), Some(Duration::from_secs(9)));
        let mut got = [0u8; 6];
        peer.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"abcdef");
    }

    /// A server that stops taking clipboard data. The clipboard runs on
    /// Linux only, and there the kernel keeps a filled connection full;
    /// on macOS it took another write after being filled.
    #[cfg(target_os = "linux")]
    mod stuck_server {
        use super::*;

        /// Shuts a connection down when dropped.
        struct ShutOnDrop(TcpStream);

        impl Drop for ShutOnDrop {
            fn drop(&mut self) {
                let _ = self.0.shutdown(Shutdown::Both);
            }
        }

        /// Writes to `end` until the kernel has taken nothing for a while,
        /// in smaller pieces when a large one is refused: a system may refuse
        /// a write larger than the room left while a small one still fits.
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

        #[derive(Debug, PartialEq)]
        enum Seen {
            Wrote(usize),
            /// The error, and how long the write waited.
            Failed(io::ErrorKind, Duration),
            Cut,
        }

        /// A server end that tells how the hub's writes to it went.
        struct Watched {
            stream: TcpStream,
            seen: Sender<Seen>,
        }

        impl Write for Watched {
            fn write(&mut self, b: &[u8]) -> io::Result<usize> {
                self.stream.write(b)
            }
            fn flush(&mut self) -> io::Result<()> {
                self.stream.flush()
            }
        }

        impl ServerEnd for Watched {
            fn write_within(&mut self, data: &[u8], wait: Duration) -> io::Result<()> {
                let t0 = Instant::now();
                let result = self.stream.write_within(data, wait);
                let _ = self.seen.send(match &result {
                    Ok(()) => Seen::Wrote(data.len()),
                    Err(e) => Seen::Failed(e.kind(), t0.elapsed()),
                });
                result
            }
            fn cut(&mut self) {
                self.stream.cut();
                let _ = self.seen.send(Seen::Cut);
            }
        }

        #[test]
        fn a_server_that_takes_nothing_is_cut_off_and_the_next_one_served() {
            let rig = Rig::new(true);
            let sink = rig.ready();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let server_end = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (mut server, _) = listener.accept().unwrap();
            // The server stops reading: fill what the kernel buffers.
            let filler = server_end.try_clone().unwrap();
            let filled = fill(&filler);
            let _unstick = ShutOnDrop(filler);
            let (seen_tx, seen) = mpsc::channel();
            let link = rig.hub.link(Arc::new(Mutex::new(Watched {
                stream: server_end,
                seen: seen_tx,
            })));
            link.send_down(cinn(1));
            link.send_down(encode(b"COUT"));
            copy(&rig, &sink, sc::MIME_TEXT, b"stuck");
            // The client connects again; the new connection's clipboard works.
            let next = rig.hub.link(Arc::new(Mutex::new(Wire::default())));
            for f in sc::clipboard_frames(0, 0, &text_clip(b"next")) {
                next.send_down(f);
            }
            match seen.recv_timeout(SEND_WAIT + WAIT) {
                Ok(Seen::Failed(_, waited)) => assert!(
                    waited >= SEND_WAIT / 2,
                    "failed after {waited:?}, before its time limit"
                ),
                other => panic!("the hub's first write: {other:?}, after {filled} bytes filled"),
            }
            assert_eq!(seen.recv_timeout(WAIT), Ok(Seen::Cut));
            match rig.calls.recv_timeout(WAIT) {
                Ok(Call::Set(_)) => {}
                other => panic!("expected an offer, got {other:?}"),
            }
            // The server gets what was buffered, then the end.
            server.set_read_timeout(Some(WAIT)).unwrap();
            let mut got = Vec::new();
            server.read_to_end(&mut got).expect("the connection ends");
            assert!(got.len() >= filled, "{} of {filled} bytes", got.len());
        }
    }
}
