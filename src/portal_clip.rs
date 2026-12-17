//! The desktop clipboard through the xdg desktop portal, for GNOME on
//! Wayland, where a program without a window has no other way to it.
//!
//! The Clipboard portal opens no session of its own; it is added to a
//! RemoteDesktop session. Opening one goes:
//!
//! 1. `RemoteDesktop.CreateSession`.
//! 2. `RemoteDesktop.SelectDevices` with the keyboard only, `persist_mode` 2
//!    and the restore token saved last time, if any. GNOME hands out no
//!    restore token for a session without devices, so one device type is
//!    asked for. The session never sends input.
//! 3. `Clipboard.RequestClipboard`, which must come before `Start`.
//! 4. `RemoteDesktop.Start`. Without a usable restore token GNOME shows a
//!    dialog the user has to accept. The answer says whether the clipboard
//!    was granted and carries the next restore token; each token works once.
//!
//! Steps 1, 2 and 4 return the path of a Request object whose `Response`
//! signal carries the result. All portal signals are subscribed to before
//! the first call, so a `Response` that comes quickly is not missed.
//!
//! Everything runs on a thread of its own. The caller sends commands and
//! receives [`Event`]s through channels and is never blocked by the bus.

use std::collections::HashMap;
use std::ffi::{c_int, c_ulong};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use zbus::blocking::{Connection, MessageIterator, connection};
use zbus::message::Type;
use zbus::zvariant::{self, OwnedObjectPath, OwnedValue, Value};
use zbus::{MatchRule, Message};

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const REMOTE_DESKTOP: &str = "org.freedesktop.portal.RemoteDesktop";
const CLIPBOARD: &str = "org.freedesktop.portal.Clipboard";
const REQUEST: &str = "org.freedesktop.portal.Request";
const SESSION: &str = "org.freedesktop.portal.Session";
const DBUS: &str = "org.freedesktop.DBus";

const DEVICE_KEYBOARD: u32 = 1;
const PERSIST_UNTIL_REVOKED: u32 = 2;

/// Longest wait for a portal call, or for a `Response` that needs no user.
const CALL_WAIT: Duration = Duration::from_secs(10);
/// Longest wait for the other end of a clipboard pipe to take or give more.
const PIPE_WAIT: Duration = Duration::from_secs(5);
const FIRST_RETRY: Duration = Duration::from_secs(1);
const LAST_RETRY: Duration = Duration::from_secs(60);
const LONGEST_TOKEN: usize = 256;

/// UTF-8 text as GNOME names it.
pub const TEXT: &str = "text/plain;charset=utf-8";

type Dict = HashMap<String, OwnedValue>;

pub struct Options {
    /// Where the restore token is kept between runs; `None` keeps none, so
    /// GNOME asks every time.
    pub token_file: Option<PathBuf>,
    /// How long GNOME's dialog may wait for the user before the attempt is
    /// given up.
    pub dialog_wait: Duration,
    /// Clipboard contents larger than this are not read.
    pub read_limit: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            token_file: default_token_file(),
            dialog_wait: Duration::from_secs(300),
            read_limit: 64 << 20,
        }
    }
}

/// `$XDG_STATE_HOME/synergy-middle/portal-token`.
pub fn default_token_file() -> Option<PathBuf> {
    crate::trace::default_dir().map(|d| d.join("portal-token"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A session is being opened. Without a token GNOME asks the user.
    Opening { with_token: bool },
    /// The session runs with clipboard access.
    Ready,
    /// Something other than this session took the clipboard and offers
    /// these types.
    OwnerChanged { mime_types: Vec<String> },
    /// Answer to [`Portal::read`], with the id it returned.
    Read {
        id: u64,
        mime: String,
        data: Result<Vec<u8>, String>,
    },
    /// [`Portal::set_selection`] could not offer its contents.
    OfferFailed(String),
    /// Another program took what [`Portal::set_selection`] offered: bytes
    /// written, or why not.
    Served {
        mime: String,
        result: Result<usize, String>,
    },
    /// No session. With `retry` one is opened again after that long;
    /// without, only [`Portal::reopen`] opens one.
    Lost {
        reason: String,
        retry: Option<Duration>,
    },
}

enum Command {
    Set(Vec<(String, Arc<[u8]>)>),
    Read(u64, String),
    Reopen,
    Shutdown,
}

/// The caller's end of the portal thread.
pub struct Portal {
    tx: Sender<Msg>,
    events: Receiver<Event>,
    worker: Option<JoinHandle<()>>,
    next_read: AtomicU64,
}

impl Portal {
    /// Starts the portal thread, which opens a session right away.
    pub fn start(opts: Options) -> io::Result<Self> {
        Self::start_on(opts, None)
    }

    /// Like `start`, on the bus at `address`; `None` is the session bus.
    fn start_on(opts: Options, address: Option<String>) -> io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let (events_tx, events) = mpsc::channel();
        let back = tx.clone();
        let worker = thread::Builder::new()
            .name("portal-clipboard".into())
            .spawn(move || Worker::new(opts, address, rx, back, events_tx).run())?;
        Ok(Self {
            tx,
            events,
            worker: Some(worker),
            next_read: AtomicU64::new(1),
        })
    }

    /// Offers `items` (MIME type, contents) as the clipboard.
    pub fn set_selection(&self, items: Vec<(String, Vec<u8>)>) {
        let items = items.into_iter().map(|(m, d)| (m, d.into())).collect();
        let _ = self.tx.send(Msg::Cmd(Command::Set(items)));
    }

    /// Reads the clipboard as `mime`; the answer comes as [`Event::Read`]
    /// with the id returned. Answers come in the order the reads finish.
    pub fn read(&self, mime: &str) -> u64 {
        let id = self.next_read.fetch_add(1, Ordering::Relaxed);
        let _ = self.tx.send(Msg::Cmd(Command::Read(id, mime.to_owned())));
        id
    }

    /// Opens a session again after one that is not retried by itself.
    pub fn reopen(&self) {
        let _ = self.tx.send(Msg::Cmd(Command::Reopen));
    }

    pub fn events(&self) -> &Receiver<Event> {
        &self.events
    }

    /// Hands the events to the caller, for a thread of its own; after this
    /// [`Portal::events`] is a closed channel.
    pub fn take_events(&mut self) -> Receiver<Event> {
        let (_, closed) = mpsc::channel();
        std::mem::replace(&mut self.events, closed)
    }

    /// Closes the session and waits for the thread to end.
    pub fn shutdown(mut self) {
        let _ = self.tx.send(Msg::Cmd(Command::Shutdown));
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

impl Drop for Portal {
    fn drop(&mut self) {
        let _ = self.tx.send(Msg::Cmd(Command::Shutdown));
    }
}

// ---- restore token file ----

/// The token kept in `path`, if it holds a plausible one.
pub fn load_token(path: &Path) -> Option<String> {
    parse_token(&fs::read_to_string(path).ok()?)
}

fn parse_token(s: &str) -> Option<String> {
    let t = s.trim();
    let plausible =
        !t.is_empty() && t.len() <= LONGEST_TOKEN && t.bytes().all(|b| b.is_ascii_graphic());
    plausible.then(|| t.to_owned())
}

/// Writes `token` to `path`, readable by the user only.
pub fn save_token(path: &Path, token: &str) -> io::Result<()> {
    if parse_token(token).is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a restore token",
        ));
    }
    if let Some(dir) = path.parent() {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    f.set_permissions(fs::Permissions::from_mode(0o600))?;
    f.write_all(format!("{token}\n").as_bytes())?;
    f.sync_all()?;
    fs::rename(&tmp, path)
}

/// Removes the token; a missing file is not an error.
pub fn forget_token(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

// ---- reading portal answers ----

fn dict_str(d: &Dict, key: &str) -> Option<String> {
    match &**d.get(key)? {
        Value::Str(s) => Some(s.to_string()),
        Value::ObjectPath(p) => Some(p.to_string()),
        _ => None,
    }
}

fn dict_bool(d: &Dict, key: &str) -> Option<bool> {
    match &**d.get(key)? {
        Value::Bool(b) => Some(*b),
        _ => None,
    }
}

fn dict_strs(d: &Dict, key: &str) -> Vec<String> {
    let Some(v) = d.get(key) else {
        return Vec::new();
    };
    let Value::Array(a) = &**v else {
        return Vec::new();
    };
    a.iter()
        .filter_map(|v| match v {
            Value::Str(s) => Some(s.to_string()),
            _ => None,
        })
        .collect()
}

/// What `Start` answered.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Started {
    clipboard: bool,
    restore_token: Option<String>,
}

/// A `Response` code: 0 carried out, 1 cancelled by the user, else ended
/// some other way.
fn response_failure(code: u32) -> Option<Failure> {
    match code {
        0 => None,
        1 => Some(Failure::Cancelled),
        _ => Some(Failure::Ended),
    }
}

fn parse_create(code: u32, results: &Dict) -> Result<String, Failure> {
    if let Some(f) = response_failure(code) {
        return Err(f);
    }
    dict_str(results, "session_handle")
        .ok_or_else(|| Failure::Call("CreateSession: no session_handle".into()))
}

fn parse_start(code: u32, results: &Dict) -> Result<Started, Failure> {
    if let Some(f) = response_failure(code) {
        return Err(f);
    }
    Ok(Started {
        clipboard: dict_bool(results, "clipboard_enabled").unwrap_or(false),
        restore_token: dict_str(results, "restore_token").and_then(|t| parse_token(&t)),
    })
}

/// `SelectionOwnerChanged` options: offered types, and whether this
/// session is the owner.
fn parse_owner(options: &Dict) -> (Vec<String>, bool) {
    (
        dict_strs(options, "mime_types"),
        dict_bool(options, "session_is_owner").unwrap_or(false),
    )
}

// ---- what to do after a session ends or fails to open ----

#[derive(Debug, Clone, PartialEq, Eq)]
enum Failure {
    /// The bus or the portal is not there, or went away.
    Bus(String),
    /// A portal call answered with an error.
    Call(String),
    /// The user pressed Cancel.
    Cancelled,
    /// The portal ended the request some other way.
    Ended,
    /// Nobody answered GNOME's dialog in time.
    NoAnswer,
    /// The session started without clipboard access.
    NoClipboard,
    /// A running session was closed by the portal.
    Closed,
    Shutdown,
}

impl Failure {
    fn reason(&self) -> String {
        match self {
            Failure::Bus(e) => format!("session bus: {e}"),
            Failure::Call(e) => format!("portal: {e}"),
            Failure::Cancelled => "the clipboard request was cancelled".into(),
            Failure::Ended => "the portal ended the request".into(),
            Failure::NoAnswer => "the permission dialog was not answered in time".into(),
            Failure::NoClipboard => "clipboard access was not granted".into(),
            Failure::Closed => "the portal closed the session".into(),
            Failure::Shutdown => "shut down".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Next {
    Retry { after: Duration, drop_token: bool },
    Stop { drop_token: bool },
    Exit,
}

/// Wait before attempt number `failures` + 1: 1 s, doubling, at most 60 s.
fn backoff(failures: u32) -> Duration {
    FIRST_RETRY
        .saturating_mul(1 << failures.min(16))
        .min(LAST_RETRY)
}

/// What follows `f`. `with_token` is whether the attempt used a restore
/// token; `failures` counts the attempts that failed since the last session
/// that ran. A choice of the user (Cancel, no clipboard, no answer, closing
/// the running session from the top bar) is not acted against until
/// [`Portal::reopen`].
fn plan(f: &Failure, with_token: bool, failures: u32) -> Next {
    match f {
        Failure::Shutdown => Next::Exit,
        Failure::Bus(_) | Failure::Call(_) | Failure::Ended => Next::Retry {
            after: backoff(failures),
            drop_token: false,
        },
        Failure::Closed => Next::Stop { drop_token: false },
        // A restored session can lack the clipboard when the token was
        // saved without it; ask the user once.
        Failure::NoClipboard if with_token => Next::Retry {
            after: FIRST_RETRY,
            drop_token: true,
        },
        Failure::NoClipboard | Failure::Cancelled => Next::Stop { drop_token: true },
        Failure::NoAnswer => Next::Stop { drop_token: false },
    }
}

// ---- the portal thread ----

enum Msg {
    Cmd(Command),
    Signal { generation: u64, signal: Signal },
    BusLost { generation: u64, reason: String },
}

#[derive(Debug)]
enum Signal {
    Response {
        sender: Option<String>,
        path: String,
        code: u32,
        results: Dict,
    },
    Closed {
        sender: Option<String>,
        path: String,
    },
    OwnerChanged {
        sender: Option<String>,
        session: String,
        mime_types: Vec<String>,
        is_owner: bool,
    },
    Transfer {
        sender: Option<String>,
        session: String,
        mime: String,
        serial: u32,
    },
    PortalOwner {
        new_owner: String,
    },
}

fn signal_of(msg: &Message) -> Option<Signal> {
    let h = msg.header();
    let iface = h.interface()?.as_str();
    let member = h.member()?.as_str();
    let path = h.path()?.to_string();
    let sender = h.sender().map(|s| s.to_string());
    let body = msg.body();
    Some(match (iface, member) {
        (REQUEST, "Response") => {
            let (code, results): (u32, Dict) = body.deserialize().ok()?;
            Signal::Response {
                sender,
                path,
                code,
                results,
            }
        }
        (SESSION, "Closed") => Signal::Closed { sender, path },
        (CLIPBOARD, "SelectionOwnerChanged") => {
            let (session, options): (OwnedObjectPath, Dict) = body.deserialize().ok()?;
            let (mime_types, is_owner) = parse_owner(&options);
            Signal::OwnerChanged {
                sender,
                session: session.to_string(),
                mime_types,
                is_owner,
            }
        }
        (CLIPBOARD, "SelectionTransfer") => {
            let (session, mime, serial): (OwnedObjectPath, String, u32) =
                body.deserialize().ok()?;
            Signal::Transfer {
                sender,
                session: session.to_string(),
                mime,
                serial,
            }
        }
        (DBUS, "NameOwnerChanged") => {
            let (name, _old, new_owner): (String, String, String) = body.deserialize().ok()?;
            if name != PORTAL {
                return None;
            }
            Signal::PortalOwner { new_owner }
        }
        _ => return None,
    })
}

struct Bus {
    conn: Connection,
    /// Unique name of the portal; signals from anyone else are dropped.
    portal: String,
}

/// Connects to the bus at `address`, or the session bus, and subscribes
/// to the portal's signals before any call.
fn connect(generation: u64, tx: &Sender<Msg>, address: Option<&str>) -> Result<Bus, Failure> {
    let builder = match address {
        Some(a) => connection::Builder::address(a),
        None => connection::Builder::session(),
    };
    let conn = builder
        .and_then(|b| b.method_timeout(CALL_WAIT).build())
        .map_err(|e| Failure::Bus(e.to_string()))?;
    match find_portal(&conn, generation, tx) {
        Ok(portal) => Ok(Bus { conn, portal }),
        Err(f) => {
            // The signal threads hold the connection; closing it ends them.
            let _ = conn.close();
            Err(f)
        }
    }
}

/// Subscribes to the portal's signals and returns the portal's unique name.
fn find_portal(conn: &Connection, generation: u64, tx: &Sender<Msg>) -> Result<String, Failure> {
    let bus = |e: zbus::Error| Failure::Bus(e.to_string());
    let portal_signals = MatchRule::builder()
        .msg_type(Type::Signal)
        .path_namespace(PORTAL_PATH)
        .map_err(bus)?
        .build();
    let owner_signals = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender(DBUS)
        .and_then(|b| b.interface(DBUS))
        .and_then(|b| b.member("NameOwnerChanged"))
        .and_then(|b| b.arg(0, PORTAL))
        .map_err(bus)?
        .build();
    for rule in [portal_signals, owner_signals] {
        let iter = MessageIterator::for_match_rule(rule, conn, Some(64)).map_err(bus)?;
        let tx = tx.clone();
        thread::Builder::new()
            .name("portal-signals".into())
            .spawn(move || forward(iter, generation, tx))
            .map_err(|e| Failure::Bus(e.to_string()))?;
    }
    // The portal is started on demand; it has no owner before.
    conn.call_method(
        Some(DBUS),
        "/org/freedesktop/DBus",
        Some(DBUS),
        "StartServiceByName",
        &(PORTAL, 0u32),
    )
    .map_err(bus)?;
    let reply = conn
        .call_method(
            Some(DBUS),
            "/org/freedesktop/DBus",
            Some(DBUS),
            "GetNameOwner",
            &(PORTAL,),
        )
        .map_err(bus)?;
    reply.body().deserialize().map_err(bus)
}

fn forward(iter: MessageIterator, generation: u64, tx: Sender<Msg>) {
    for m in iter {
        let msg = match m {
            Ok(m) => m,
            Err(e) => {
                let _ = tx.send(Msg::BusLost {
                    generation,
                    reason: e.to_string(),
                });
                return;
            }
        };
        if let Some(signal) = signal_of(&msg)
            && tx.send(Msg::Signal { generation, signal }).is_err()
        {
            return;
        }
    }
    let _ = tx.send(Msg::BusLost {
        generation,
        reason: "connection closed".into(),
    });
}

fn new_token(n: u64) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    format!("synergy_middle_{}_{n}_{nanos}", std::process::id())
}

struct Worker {
    opts: Options,
    /// The bus to use; `None` is the session bus.
    address: Option<String>,
    rx: Receiver<Msg>,
    tx: Sender<Msg>,
    events: Sender<Event>,
    generation: u64,
    tokens: u64,
    bus: Option<Bus>,
    session: Option<String>,
    /// What this session offers as the clipboard.
    offered: HashMap<String, Arc<[u8]>>,
    /// Offered while no session ran; offered once one does.
    pending: Option<Vec<(String, Arc<[u8]>)>>,
    failures: u32,
    /// When to try to open a session; `None` waits for `reopen`.
    open_at: Option<Instant>,
}

impl Worker {
    fn new(
        opts: Options,
        address: Option<String>,
        rx: Receiver<Msg>,
        tx: Sender<Msg>,
        events: Sender<Event>,
    ) -> Self {
        Self {
            opts,
            address,
            rx,
            tx,
            events,
            generation: 0,
            tokens: 0,
            bus: None,
            session: None,
            offered: HashMap::new(),
            pending: None,
            failures: 0,
            open_at: Some(Instant::now()),
        }
    }

    fn emit(&self, e: Event) {
        let _ = self.events.send(e);
    }

    fn run(mut self) {
        loop {
            if self.session.is_none() && self.open_at.is_some_and(|t| t <= Instant::now()) {
                self.open_at = None;
                let with_token = self.token().is_some();
                match self.open() {
                    Ok(()) => {
                        self.failures = 0;
                        self.emit(Event::Ready);
                        if let Some(items) = self.pending.take() {
                            self.offer(items);
                        }
                    }
                    Err(f) => {
                        if !self.after(&f, with_token) {
                            return;
                        }
                    }
                }
                continue;
            }
            let msg = match self.open_at {
                Some(t) if self.session.is_none() => {
                    match self
                        .rx
                        .recv_timeout(t.saturating_duration_since(Instant::now()))
                    {
                        Ok(m) => m,
                        Err(RecvTimeoutError::Timeout) => continue,
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
                _ => match self.rx.recv() {
                    Ok(m) => m,
                    Err(_) => return,
                },
            };
            if !self.handle(msg) {
                return;
            }
        }
    }

    /// Acts on a failure; false when the thread should end.
    fn after(&mut self, f: &Failure, with_token: bool) -> bool {
        self.offered.clear();
        if matches!(f, Failure::Bus(_)) {
            self.session = None;
            self.drop_bus();
        } else if !matches!(f, Failure::Shutdown) {
            self.close_session();
        }
        let next = plan(f, with_token, self.failures);
        self.failures = self.failures.saturating_add(1);
        match next {
            Next::Exit => {
                self.close_session_and_bus();
                false
            }
            Next::Retry { after, drop_token } => {
                if drop_token {
                    self.forget();
                }
                self.open_at = Some(Instant::now() + after);
                self.emit(Event::Lost {
                    reason: f.reason(),
                    retry: Some(after),
                });
                true
            }
            Next::Stop { drop_token } => {
                if drop_token {
                    self.forget();
                }
                self.emit(Event::Lost {
                    reason: f.reason(),
                    retry: None,
                });
                true
            }
        }
    }

    fn token(&self) -> Option<String> {
        load_token(self.opts.token_file.as_deref()?)
    }

    fn forget(&self) {
        if let Some(p) = &self.opts.token_file {
            let _ = forget_token(p);
        }
    }

    fn drop_bus(&mut self) {
        if let Some(b) = self.bus.take() {
            let _ = b.conn.close();
        }
        self.generation += 1;
    }

    /// Closes the session, if any. The portal answers an error for one it
    /// has closed itself, which changes nothing.
    fn close_session(&mut self) {
        if let (Some(b), Some(s)) = (&self.bus, self.session.take()) {
            let _ = b
                .conn
                .call_method(Some(PORTAL), s.as_str(), Some(SESSION), "Close", &());
        }
    }

    fn close_session_and_bus(&mut self) {
        self.close_session();
        self.drop_bus();
    }

    fn next_token(&mut self) -> String {
        self.tokens += 1;
        new_token(self.tokens)
    }

    /// Runs steps 1 to 4 of the module comment.
    fn open(&mut self) -> Result<(), Failure> {
        if self.bus.is_none() {
            self.generation += 1;
            self.bus = Some(connect(self.generation, &self.tx, self.address.as_deref())?);
        }
        let conn = self.bus.as_ref().expect("set above").conn.clone();
        let call = |e: zbus::Error| match e {
            zbus::Error::MethodError(name, text, _) => {
                Failure::Call(format!("{name}: {}", text.unwrap_or_default()))
            }
            e => Failure::Bus(e.to_string()),
        };

        let (handle, session_token) = (self.next_token(), self.next_token());
        let options: HashMap<&str, Value> = HashMap::from([
            ("handle_token", handle.as_str().into()),
            ("session_handle_token", session_token.as_str().into()),
        ]);
        let request = request_of(
            conn.call_method(
                Some(PORTAL),
                PORTAL_PATH,
                Some(REMOTE_DESKTOP),
                "CreateSession",
                &(options,),
            )
            .map_err(call)?,
        )?;
        let (code, results) = self.wait_response(
            &request,
            CALL_WAIT,
            Failure::Call("no response from the portal".into()),
        )?;
        let session = parse_create(code, &results)?;
        self.session = Some(session.clone());

        let restore = self.token();
        self.emit(Event::Opening {
            with_token: restore.is_some(),
        });
        let handle = self.next_token();
        let mut options: HashMap<&str, Value> = HashMap::from([
            ("handle_token", handle.as_str().into()),
            ("types", DEVICE_KEYBOARD.into()),
            ("persist_mode", PERSIST_UNTIL_REVOKED.into()),
        ]);
        if let Some(t) = &restore {
            options.insert("restore_token", t.as_str().into());
        }
        let session_path = zvariant::ObjectPath::try_from(session.as_str())
            .map_err(|e| Failure::Call(format!("session handle: {e}")))?;
        let request = request_of(
            conn.call_method(
                Some(PORTAL),
                PORTAL_PATH,
                Some(REMOTE_DESKTOP),
                "SelectDevices",
                &(&session_path, options),
            )
            .map_err(call)?,
        )?;
        let (code, _) = self.wait_response(
            &request,
            CALL_WAIT,
            Failure::Call("no response from the portal".into()),
        )?;
        if let Some(f) = response_failure(code) {
            return Err(f);
        }

        let none: HashMap<&str, Value> = HashMap::new();
        conn.call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(CLIPBOARD),
            "RequestClipboard",
            &(&session_path, none),
        )
        .map_err(call)?;

        let handle = self.next_token();
        let options: HashMap<&str, Value> =
            HashMap::from([("handle_token", handle.as_str().into())]);
        let request = request_of(
            conn.call_method(
                Some(PORTAL),
                PORTAL_PATH,
                Some(REMOTE_DESKTOP),
                "Start",
                &(&session_path, "", options),
            )
            .map_err(call)?,
        )?;
        let (code, results) =
            match self.wait_response(&request, self.opts.dialog_wait, Failure::NoAnswer) {
                Err(Failure::NoAnswer) => {
                    let _ = conn.call_method(
                        Some(PORTAL),
                        request.as_str(),
                        Some(REQUEST),
                        "Close",
                        &(),
                    );
                    return Err(Failure::NoAnswer);
                }
                r => r?,
            };
        let started = parse_start(code, &results)?;
        if let Some(p) = &self.opts.token_file {
            let _ = match &started.restore_token {
                Some(t) => save_token(p, t),
                None => forget_token(p),
            };
        }
        if !started.clipboard {
            return Err(Failure::NoClipboard);
        }
        Ok(())
    }

    /// Waits for the `Response` on `request`, handling commands meanwhile;
    /// `late` when none comes within `wait`.
    fn wait_response(
        &mut self,
        request: &str,
        wait: Duration,
        late: Failure,
    ) -> Result<(u32, Dict), Failure> {
        let deadline = Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let msg = match self.rx.recv_timeout(left) {
                Ok(m) => m,
                Err(RecvTimeoutError::Timeout) => return Err(late),
                Err(RecvTimeoutError::Disconnected) => return Err(Failure::Shutdown),
            };
            match msg {
                Msg::Cmd(Command::Shutdown) => return Err(Failure::Shutdown),
                Msg::Cmd(Command::Set(items)) => self.pending = Some(items),
                Msg::Cmd(Command::Read(id, mime)) => self.emit(Event::Read {
                    id,
                    mime,
                    data: Err("no clipboard session".into()),
                }),
                Msg::Cmd(Command::Reopen) => {}
                Msg::BusLost { generation, reason } if generation == self.generation => {
                    return Err(Failure::Bus(reason));
                }
                Msg::BusLost { .. } => {}
                Msg::Signal { generation, signal } if generation == self.generation => match signal
                {
                    Signal::Response {
                        sender,
                        path,
                        code,
                        results,
                    } if path == request && self.from_portal(sender.as_deref()) => {
                        return Ok((code, results));
                    }
                    Signal::Closed { sender, path }
                        if self.session.as_deref() == Some(path.as_str())
                            && self.from_portal(sender.as_deref()) =>
                    {
                        return Err(Failure::Ended);
                    }
                    Signal::PortalOwner { new_owner }
                        if !self.from_portal(Some(new_owner.as_str())) =>
                    {
                        return Err(Failure::Bus("the portal restarted".into()));
                    }
                    _ => {}
                },
                Msg::Signal { .. } => {}
            }
        }
    }

    fn from_portal(&self, sender: Option<&str>) -> bool {
        self.bus
            .as_ref()
            .is_some_and(|b| sender == Some(b.portal.as_str()))
    }

    fn ours(&self, sender: &Option<String>, session: &str) -> bool {
        self.from_portal(sender.as_deref()) && self.session.as_deref() == Some(session)
    }

    /// Handles a message while not opening; false when the thread should end.
    fn handle(&mut self, msg: Msg) -> bool {
        match msg {
            Msg::Cmd(Command::Shutdown) => {
                self.close_session_and_bus();
                false
            }
            Msg::Cmd(Command::Set(items)) => {
                if self.session.is_some() {
                    self.offer(items);
                } else {
                    self.pending = Some(items);
                }
                true
            }
            Msg::Cmd(Command::Read(id, mime)) => {
                self.read(id, mime);
                true
            }
            Msg::Cmd(Command::Reopen) => {
                if self.session.is_none() {
                    self.failures = 0;
                    self.open_at = Some(Instant::now());
                }
                true
            }
            Msg::BusLost { generation, reason } if generation == self.generation => {
                self.after(&Failure::Bus(reason), false)
            }
            Msg::BusLost { .. } => true,
            Msg::Signal { generation, signal } if generation == self.generation => {
                self.on_signal(signal)
            }
            Msg::Signal { .. } => true,
        }
    }

    fn on_signal(&mut self, signal: Signal) -> bool {
        match signal {
            Signal::Transfer {
                sender,
                session,
                mime,
                serial,
            } if self.ours(&sender, &session) => {
                self.serve(session, mime, serial);
                true
            }
            Signal::OwnerChanged {
                sender,
                session,
                mime_types,
                is_owner,
            } if self.ours(&sender, &session) => {
                if !is_owner {
                    self.offered.clear();
                    self.emit(Event::OwnerChanged { mime_types });
                }
                true
            }
            Signal::Closed { sender, path } if self.ours(&sender, &path) => {
                self.after(&Failure::Closed, true)
            }
            // Sessions die with the portal; start over on a new connection.
            Signal::PortalOwner { new_owner } if !self.from_portal(Some(new_owner.as_str())) => {
                self.after(&Failure::Bus("the portal restarted".into()), true)
            }
            _ => true,
        }
    }

    fn offer(&mut self, items: Vec<(String, Arc<[u8]>)>) {
        let (Some(b), Some(s)) = (&self.bus, &self.session) else {
            self.pending = Some(items);
            return;
        };
        let options = selection_options(&items);
        let Ok(path) = zvariant::ObjectPath::try_from(s.as_str()) else {
            return;
        };
        match b.conn.call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(CLIPBOARD),
            "SetSelection",
            &(&path, options),
        ) {
            Ok(_) => self.offered = items.into_iter().collect(),
            Err(e) => self.emit(Event::OfferFailed(format!("SetSelection: {e}"))),
        }
    }

    /// Answers a `SelectionTransfer` on a thread of its own, so a slow
    /// reader does not hold up the portal thread.
    fn serve(&self, session: String, mime: String, serial: u32) {
        let Some(b) = &self.bus else {
            return;
        };
        let conn = b.conn.clone();
        let data = self.offered.get(&mime).cloned();
        let events = self.events.clone();
        let _ = thread::Builder::new()
            .name("portal-write".into())
            .spawn(move || {
                let result = match data {
                    None => Err("not offered".to_owned()),
                    Some(d) => write_selection(&conn, &session, serial, &d),
                };
                let path = zvariant::ObjectPath::try_from(session.as_str());
                if let Ok(path) = path {
                    let _ = conn.call_method(
                        Some(PORTAL),
                        PORTAL_PATH,
                        Some(CLIPBOARD),
                        "SelectionWriteDone",
                        &(&path, serial, result.is_ok()),
                    );
                }
                let _ = events.send(Event::Served { mime, result });
            });
    }

    fn read(&self, id: u64, mime: String) {
        let (Some(b), Some(s)) = (&self.bus, &self.session) else {
            self.emit(Event::Read {
                id,
                mime,
                data: Err("no clipboard session".into()),
            });
            return;
        };
        let (conn, session, limit) = (b.conn.clone(), s.clone(), self.opts.read_limit);
        let events = self.events.clone();
        let _ = thread::Builder::new()
            .name("portal-read".into())
            .spawn(move || {
                let data = read_selection(&conn, &session, &mime, limit);
                let _ = events.send(Event::Read { id, mime, data });
            });
    }
}

/// `SetSelection` options offering the types of `items`, in their order.
fn selection_options(items: &[(String, Arc<[u8]>)]) -> HashMap<&'static str, Value<'_>> {
    let mimes: Vec<&str> = items.iter().map(|(m, _)| m.as_str()).collect();
    HashMap::from([("mime_types", mimes.into())])
}

fn request_of(reply: Message) -> Result<String, Failure> {
    let path: OwnedObjectPath = reply
        .body()
        .deserialize()
        .map_err(|e| Failure::Call(format!("request handle: {e}")))?;
    Ok(path.to_string())
}

fn write_selection(
    conn: &Connection,
    session: &str,
    serial: u32,
    data: &[u8],
) -> Result<usize, String> {
    let path = zvariant::ObjectPath::try_from(session).map_err(|e| e.to_string())?;
    let reply = conn
        .call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(CLIPBOARD),
            "SelectionWrite",
            &(&path, serial),
        )
        .map_err(|e| format!("SelectionWrite: {e}"))?;
    let fd: zvariant::OwnedFd = reply.body().deserialize().map_err(|e| e.to_string())?;
    write_all(OwnedFd::from(fd), data, PIPE_WAIT).map_err(|e| e.to_string())
}

fn read_selection(
    conn: &Connection,
    session: &str,
    mime: &str,
    limit: usize,
) -> Result<Vec<u8>, String> {
    let path = zvariant::ObjectPath::try_from(session).map_err(|e| e.to_string())?;
    let reply = conn
        .call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(CLIPBOARD),
            "SelectionRead",
            &(&path, mime),
        )
        .map_err(|e| format!("SelectionRead: {e}"))?;
    let fd: zvariant::OwnedFd = reply.body().deserialize().map_err(|e| e.to_string())?;
    read_all(OwnedFd::from(fd), limit, PIPE_WAIT).map_err(|e| e.to_string())
}

// ---- pipes ----

const POLLIN: i16 = 1;
const POLLOUT: i16 = 4;
/// Writes of at most this many bytes to a pipe that polls writable do not
/// block.
const PIPE_BUF: usize = 4096;

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: i16,
    revents: i16,
}

unsafe extern "C" {
    fn poll(fds: *mut PollFd, nfds: c_ulong, timeout: c_int) -> c_int;
}

/// Waits for `fd` to be ready for `events`; false on timeout.
fn ready(fd: &impl AsRawFd, events: i16, wait: Duration) -> io::Result<bool> {
    let mut pfd = PollFd {
        fd: fd.as_raw_fd(),
        events,
        revents: 0,
    };
    let ms = wait.as_millis().min(c_int::MAX as u128) as c_int;
    loop {
        // SAFETY: pfd lives across the call.
        let n = unsafe { poll(&mut pfd, 1, ms) };
        if n >= 0 {
            return Ok(n > 0);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

fn timed_out() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "the other end stopped")
}

/// Writes all of `data` to `fd`, giving up when no progress is possible
/// for `wait`.
fn write_all(fd: OwnedFd, data: &[u8], wait: Duration) -> io::Result<usize> {
    let mut file = File::from(fd);
    let mut done = 0;
    while done < data.len() {
        if !ready(&file, POLLOUT, wait)? {
            return Err(timed_out());
        }
        let end = data.len().min(done + PIPE_BUF);
        match file.write(&data[done..end]) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => done += n,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(done)
}

/// Reads `fd` to its end, failing past `limit` bytes or when nothing comes
/// for `wait`.
fn read_all(fd: OwnedFd, limit: usize, wait: Duration) -> io::Result<Vec<u8>> {
    let mut file = File::from(fd);
    let mut out = Vec::new();
    let mut buf = vec![0u8; 64 << 10];
    loop {
        if !ready(&file, POLLIN, wait)? {
            return Err(timed_out());
        }
        match file.read(&mut buf) {
            Ok(0) => return Ok(out),
            Ok(n) if out.len() + n > limit => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("larger than {limit} bytes"),
                ));
            }
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixStream;
    use std::process::{Child, Command, Stdio};

    fn dict(items: &[(&str, Value)]) -> Dict {
        items
            .iter()
            .map(|(k, v)| ((*k).to_owned(), OwnedValue::try_from(v.clone()).unwrap()))
            .collect()
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "synergy-middle-portal-{}-{name}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn tokens_are_trimmed_and_odd_ones_refused() {
        assert_eq!(parse_token(" ab-12\n").as_deref(), Some("ab-12"));
        assert_eq!(parse_token(""), None);
        assert_eq!(parse_token("\n"), None);
        assert_eq!(parse_token("a b"), None);
        assert_eq!(parse_token("a\u{e9}"), None);
        assert_eq!(
            parse_token(&"x".repeat(LONGEST_TOKEN)).map(|t| t.len()),
            Some(LONGEST_TOKEN)
        );
        assert_eq!(parse_token(&"x".repeat(LONGEST_TOKEN + 1)), None);
    }

    #[test]
    fn token_file_is_written_private_and_read_back() {
        let dir = temp_dir("token");
        let path = dir.join("state").join("portal-token");
        assert_eq!(load_token(&path), None);
        save_token(&path, "first").unwrap();
        save_token(&path, "second").unwrap();
        assert_eq!(load_token(&path).as_deref(), Some("second"));
        assert_eq!(fs::read_to_string(&path).unwrap(), "second\n");
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(!dir.join("state").join("portal-token.tmp").exists());
        assert!(save_token(&path, "not one").is_err());
        assert_eq!(load_token(&path).as_deref(), Some("second"));
        forget_token(&path).unwrap();
        assert_eq!(load_token(&path), None);
        forget_token(&path).unwrap();
        fs::write(&path, "two words\n").unwrap();
        assert_eq!(load_token(&path), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn create_session_answer() {
        let ok = dict(&[("session_handle", Value::from("/org/x/session/1_2/t"))]);
        assert_eq!(parse_create(0, &ok).as_deref(), Ok("/org/x/session/1_2/t"));
        let path = zvariant::ObjectPath::try_from("/org/x/session/1_2/t").unwrap();
        let as_path = dict(&[("session_handle", Value::from(path))]);
        assert_eq!(
            parse_create(0, &as_path).as_deref(),
            Ok("/org/x/session/1_2/t")
        );
        assert_eq!(parse_create(1, &ok), Err(Failure::Cancelled));
        assert_eq!(parse_create(2, &ok), Err(Failure::Ended));
        assert!(matches!(parse_create(0, &dict(&[])), Err(Failure::Call(_))));
    }

    #[test]
    fn start_answer() {
        let full = dict(&[
            ("devices", Value::from(1u32)),
            ("clipboard_enabled", Value::from(true)),
            ("restore_token", Value::from("a1b2")),
        ]);
        assert_eq!(
            parse_start(0, &full),
            Ok(Started {
                clipboard: true,
                restore_token: Some("a1b2".into()),
            })
        );
        let bare = dict(&[("devices", Value::from(1u32))]);
        assert_eq!(
            parse_start(0, &bare),
            Ok(Started {
                clipboard: false,
                restore_token: None,
            })
        );
        let odd = dict(&[
            ("clipboard_enabled", Value::from(1u32)),
            ("restore_token", Value::from("a b")),
        ]);
        assert_eq!(
            parse_start(0, &odd),
            Ok(Started {
                clipboard: false,
                restore_token: None,
            })
        );
        assert_eq!(parse_start(1, &full), Err(Failure::Cancelled));
        assert_eq!(parse_start(7, &full), Err(Failure::Ended));
    }

    #[test]
    fn owner_changed_options() {
        let o = dict(&[
            ("mime_types", Value::from(vec![TEXT, "text/html"])),
            ("session_is_owner", Value::from(true)),
        ]);
        assert_eq!(
            parse_owner(&o),
            (vec![TEXT.to_owned(), "text/html".to_owned()], true)
        );
        assert_eq!(parse_owner(&dict(&[])), (Vec::new(), false));
        let wrong = dict(&[("mime_types", Value::from(TEXT))]);
        assert_eq!(parse_owner(&wrong), (Vec::new(), false));
    }

    #[test]
    fn an_offer_names_every_type_in_order() {
        let items: Vec<(String, Arc<[u8]>)> = vec![
            ("text/html".into(), b"<b>x</b>".to_vec().into()),
            ("image/png".into(), b"\x89PNG".to_vec().into()),
            (TEXT.into(), b"x".to_vec().into()),
        ];
        let o = selection_options(&items);
        assert_eq!(o.len(), 1);
        let v = &o["mime_types"];
        assert_eq!(v.value_signature().to_string(), "as");
        let owned: Dict = o
            .iter()
            .map(|(k, v)| ((*k).to_owned(), OwnedValue::try_from(v.clone()).unwrap()))
            .collect();
        assert_eq!(
            dict_strs(&owned, "mime_types"),
            ["text/html", "image/png", TEXT]
        );
    }

    #[test]
    fn retries_double_up_to_a_minute() {
        let got: Vec<u64> = (0..9).map(|n| backoff(n).as_secs()).collect();
        assert_eq!(got, [1, 2, 4, 8, 16, 32, 60, 60, 60]);
        assert_eq!(backoff(u32::MAX), LAST_RETRY);
    }

    #[test]
    fn what_follows_each_failure() {
        let retry = |s, drop_token| Next::Retry {
            after: Duration::from_secs(s),
            drop_token,
        };
        assert_eq!(plan(&Failure::Bus("x".into()), true, 0), retry(1, false));
        assert_eq!(plan(&Failure::Call("x".into()), false, 2), retry(4, false));
        assert_eq!(plan(&Failure::Ended, true, 1), retry(2, false));
        assert_eq!(
            plan(&Failure::Closed, true, 0),
            Next::Stop { drop_token: false }
        );
        assert_eq!(plan(&Failure::NoClipboard, true, 5), retry(1, true));
        assert_eq!(
            plan(&Failure::NoClipboard, false, 0),
            Next::Stop { drop_token: true }
        );
        assert_eq!(
            plan(&Failure::Cancelled, true, 0),
            Next::Stop { drop_token: true }
        );
        assert_eq!(
            plan(&Failure::NoAnswer, false, 0),
            Next::Stop { drop_token: false }
        );
        assert_eq!(plan(&Failure::Shutdown, true, 0), Next::Exit);
    }

    #[test]
    fn request_tokens_are_object_path_elements() {
        let t = new_token(3);
        assert!(t.starts_with("synergy_middle_"));
        assert!(
            t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
            "{t}"
        );
        assert!(zvariant::ObjectPath::try_from(format!("/a/{t}")).is_ok());
        assert_ne!(new_token(3), new_token(4));
    }

    #[test]
    fn a_pipe_is_read_to_its_end_within_the_limit() {
        let (mut w, r) = UnixStream::pair().unwrap();
        w.write_all(b"hello").unwrap();
        drop(w);
        let got = read_all(OwnedFd::from(r), 5, Duration::from_secs(1)).unwrap();
        assert_eq!(got, b"hello");

        let (mut w, r) = UnixStream::pair().unwrap();
        w.write_all(b"hello!").unwrap();
        drop(w);
        let e = read_all(OwnedFd::from(r), 5, Duration::from_secs(1)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);

        let (w, r) = UnixStream::pair().unwrap();
        let e = read_all(OwnedFd::from(r), 5, Duration::from_millis(50)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        drop(w);
    }

    #[test]
    fn a_pipe_gets_everything_or_a_timeout() {
        let (w, mut r) = UnixStream::pair().unwrap();
        let data: Vec<u8> = (0..300_000u32).map(|i| i as u8).collect();
        let reader = thread::spawn(move || {
            let mut got = Vec::new();
            r.read_to_end(&mut got).unwrap();
            got
        });
        let n = write_all(OwnedFd::from(w), &data, Duration::from_secs(1)).unwrap();
        assert_eq!(n, data.len());
        assert_eq!(reader.join().unwrap(), data);

        let (w, r) = UnixStream::pair().unwrap();
        let e = write_all(OwnedFd::from(w), &data, Duration::from_millis(50)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        drop(r);
    }

    /// A bus of its own, for as long as it lives.
    struct PrivateBus {
        daemon: Child,
        dir: PathBuf,
        address: String,
    }

    impl PrivateBus {
        /// A bus with no services to start, or with `portal_file` one
        /// naming the portal that cannot start (the bus refuses
        /// `StartServiceByName` for a name no file names, even when the
        /// name has an owner). `None` when there is no `dbus-daemon`.
        fn start(name: &str, portal_file: bool) -> Option<PrivateBus> {
            let dir = temp_dir(name);
            let mut services = String::new();
            if portal_file {
                let sd = dir.join("services");
                fs::create_dir_all(&sd).unwrap();
                fs::write(
                    sd.join("portal.service"),
                    format!("[D-BUS Service]\nName={PORTAL}\nExec=/bin/false\n"),
                )
                .unwrap();
                services = format!("<servicedir>{}</servicedir>", sd.display());
            }
            let config = dir.join("bus.conf");
            fs::write(
                &config,
                format!(
                    "<busconfig><type>session</type>\
                     <listen>unix:dir={}</listen><auth>EXTERNAL</auth>{services}\
                     <policy context=\"default\"><allow send_destination=\"*\"/>\
                     <allow receive_sender=\"*\"/><allow own=\"*\"/></policy></busconfig>",
                    dir.display()
                ),
            )
            .unwrap();
            let mut daemon = Command::new("dbus-daemon")
                .arg(format!("--config-file={}", config.display()))
                .args(["--nofork", "--print-address=1"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .ok()?;
            let mut address = String::new();
            BufReader::new(daemon.stdout.take().unwrap())
                .read_line(&mut address)
                .unwrap();
            let address = address.trim().to_owned();
            assert!(address.starts_with("unix:"), "{address:?}");
            Some(PrivateBus {
                daemon,
                dir,
                address,
            })
        }
    }

    impl Drop for PrivateBus {
        fn drop(&mut self) {
            let _ = self.daemon.kill();
            let _ = self.daemon.wait();
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn threads_named(name: &str) -> usize {
        fs::read_dir("/proc/self/task")
            .unwrap()
            .filter_map(|t| fs::read_to_string(t.ok()?.path().join("comm")).ok())
            .filter(|comm| comm.trim_end() == name)
            .count()
    }

    fn open_fds() -> usize {
        fs::read_dir("/proc/self/fd").unwrap().count()
    }

    fn until(what: &str, ok: impl Fn() -> bool) {
        let t0 = Instant::now();
        while !ok() {
            assert!(t0.elapsed() < Duration::from_secs(3), "timed out: {what}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    const SIGNALS: &str = "portal-signals";

    #[test]
    fn signal_threads_end_with_their_connection() {
        let Some(bus) = PrivateBus::start("signals", false) else {
            eprintln!("no dbus-daemon; skipped");
            return;
        };
        let fds = open_fds();
        // Nothing on the bus is the portal: each attempt fails once it has
        // subscribed to the portal's signals.
        let opts = Options {
            token_file: None,
            ..Options::default()
        };
        let portal = Portal::start_on(opts, Some(bus.address.clone())).unwrap();
        for _ in 0..3 {
            match portal.events().recv_timeout(Duration::from_secs(10)) {
                Ok(Event::Lost { retry: Some(_), .. }) => {}
                other => panic!("expected a retry, got {other:?}"),
            }
        }
        eprintln!(
            "after 3 failed attempts: {} {SIGNALS} threads, fds {fds} -> {}",
            threads_named(SIGNALS),
            open_fds()
        );
        until("threads of failed attempts", || threads_named(SIGNALS) == 0);
        portal.shutdown();

        drop(bus);
        eprintln!("after shutdown: fds {fds} -> {}", open_fds());

        // A connection that found the portal: closing it as `drop_bus`
        // does ends its threads.
        let bus = PrivateBus::start("found", true).unwrap();
        let owner = zbus::blocking::connection::Builder::address(bus.address.as_str())
            .and_then(|b| b.name(PORTAL))
            .and_then(|b| b.build())
            .unwrap();
        let (tx, rx) = mpsc::channel();
        let found = connect(7, &tx, Some(&bus.address)).unwrap();
        assert_eq!(
            Some(found.portal.as_str()),
            owner.unique_name().map(|n| n.as_str())
        );
        // Its two signal threads start on their own; they may not be
        // running yet when `connect` returns.
        until("the signal threads of a found connection", || {
            threads_named(SIGNALS) == 2
        });
        let _ = found.conn.close();
        until("threads of a closed connection", || {
            threads_named(SIGNALS) == 0
        });
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(1)),
            Ok(Msg::BusLost { generation: 7, .. })
        ));
        eprintln!("at the end: fds {fds} -> {}", open_fds());
    }
}
