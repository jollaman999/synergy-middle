//! The trace: a timing record of what passes through the relay, for telling
//! apart why the cursor feels uneven - moves arriving from the server in
//! clumps, the desktop falling behind, or the relay's own clock.
//!
//! It is off until `--trace FILE` or the tray turns it on. While off, every
//! place that could record costs one atomic load. While on, the relay only
//! hands events to a bounded queue; a writer thread formats them and writes
//! the file, so no file I/O happens on the relay thread. When the queue is
//! full the event is dropped and the writer records how many were. The
//! trace ends by itself at `MAX_BYTES`.
//!
//! Only timing goes in: no cursor positions, and of messages other than
//! moves only their 4-letter code, so clipboard contents stay out of the
//! file. Key presses are left out entirely, their times included: they are
//! not counted in a read, and a read that carried nothing else is not
//! recorded.
//!
//! The file is tab separated, one event per line. Lines starting with `#`
//! are comments; `FIELDS` lists the fields of each kind. Times are
//! microseconds on the monotonic clock since the trace started.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// A trace stops by itself once its file reaches this size.
pub const MAX_BYTES: u64 = 50 * 1024 * 1024;
/// Events waiting for the writer; more than this are dropped.
pub const QUEUE: usize = 16 * 1024;
/// The writer empties the queue this often. It does not wait on the queue
/// itself, so a send never has to wake it: waking a thread per event
/// doubled the context switches of a busy relay.
const DRAIN_EVERY: Duration = Duration::from_millis(20);
/// The writer flushes at least this often.
const FLUSH_EVERY: Duration = Duration::from_millis(500);

/// The fields of each kind of line, after the time and the kind.
pub const FIELDS: &[(&str, &str)] = &[
    ("open", "conn"),
    ("close", "conn"),
    ("recv", "conn bytes moves other"),
    ("send", "conn how late_us interval_us"),
    ("hold", "conn unread_bytes late_us"),
    ("msg", "conn code"),
    ("sample", "backlog_bytes moving"),
    ("window", "verdict busy active hz"),
    ("rate", "from_hz to_hz reason"),
    ("dropped", "events"),
    ("stop", "reason"),
];

/// How a move left for the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendKind {
    /// On its tick; `late_us` is how long after the tick.
    Tick,
    /// At once, the first move after a pause.
    Fresh,
    /// Early, because another message had to follow it.
    Flush,
}

impl SendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SendKind::Tick => "tick",
            SendKind::Fresh => "fresh",
            SendKind::Flush => "flush",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// A client was connected to the server; `conn` numbers it.
    Open {
        conn: u64,
    },
    Close {
        conn: u64,
    },
    /// One read from the server: its size and the frames in it.
    Recv {
        conn: u64,
        bytes: usize,
        moves: u32,
        other: u32,
    },
    /// A move written to the client.
    Send {
        conn: u64,
        kind: SendKind,
        late_us: i64,
        interval_us: u64,
    },
    /// A due move kept back because the client has not read what it got.
    Hold {
        conn: u64,
        unread: u32,
        late_us: i64,
    },
    /// A message from the server other than a move: only its code.
    Msg {
        conn: u64,
        code: [u8; 4],
    },
    /// An adaptive backlog sample; `None` when it could not be read.
    Sample {
        backlog: Option<u64>,
        moving: bool,
    },
    /// The end of an adaptive window.
    Window {
        verdict: &'static str,
        busy: u32,
        active: u32,
        hz: u32,
    },
    Rate {
        from_hz: u32,
        to_hz: u32,
        reason: &'static str,
    },
    /// Events lost because the queue was full.
    Dropped {
        events: u64,
    },
}

/// The message code of a frame, with anything but letters and digits
/// shown as `?`.
pub fn code_of(frame: &[u8]) -> [u8; 4] {
    let Some(code) = frame.get(4..8) else {
        return *b"----";
    };
    let mut out = [0u8; 4];
    for (o, &c) in out.iter_mut().zip(code) {
        *o = if c.is_ascii_alphanumeric() { c } else { b'?' };
    }
    out
}

/// Keyboard messages (`DK..`: key down, up, repeat). They are left out of a
/// trace entirely: even their timing alone shows the rhythm of typing.
pub fn is_key(frame: &[u8]) -> bool {
    frame.get(4..6) == Some(b"DK")
}

/// Appends the line for `event` at `t_us`, newline included.
pub fn format_line(out: &mut String, t_us: u64, event: &Event) {
    use std::fmt::Write as _;
    let _ = match *event {
        Event::Open { conn } => write!(out, "{t_us}\topen\t{conn}"),
        Event::Close { conn } => write!(out, "{t_us}\tclose\t{conn}"),
        Event::Recv {
            conn,
            bytes,
            moves,
            other,
        } => write!(out, "{t_us}\trecv\t{conn}\t{bytes}\t{moves}\t{other}"),
        Event::Send {
            conn,
            kind,
            late_us,
            interval_us,
        } => write!(
            out,
            "{t_us}\tsend\t{conn}\t{}\t{late_us}\t{interval_us}",
            kind.as_str()
        ),
        Event::Hold {
            conn,
            unread,
            late_us,
        } => write!(out, "{t_us}\thold\t{conn}\t{unread}\t{late_us}"),
        Event::Msg { conn, code } => {
            let code: String = code.iter().map(|&c| c as char).collect();
            write!(out, "{t_us}\tmsg\t{conn}\t{code}")
        }
        Event::Sample { backlog, moving } => match backlog {
            Some(b) => write!(out, "{t_us}\tsample\t{b}\t{}", u8::from(moving)),
            None => write!(out, "{t_us}\tsample\t-\t{}", u8::from(moving)),
        },
        Event::Window {
            verdict,
            busy,
            active,
            hz,
        } => write!(out, "{t_us}\twindow\t{verdict}\t{busy}\t{active}\t{hz}"),
        Event::Rate {
            from_hz,
            to_hz,
            reason,
        } => write!(out, "{t_us}\trate\t{from_hz}\t{to_hz}\t{reason}"),
        Event::Dropped { events } => write!(out, "{t_us}\tdropped\t{events}"),
    };
    out.push('\n');
}

/// Signed microseconds from `due` to `now`; negative when `now` is early.
pub fn late_us(now: Instant, due: Instant) -> i64 {
    match now.checked_duration_since(due) {
        Some(d) => d.as_micros() as i64,
        None => -(due.duration_since(now).as_micros() as i64),
    }
}

/// `YYYYMMDDTHHMMSSZ` for a time in seconds since 1970, UTC.
pub fn utc_stamp(unix_s: u64) -> String {
    let days = (unix_s / 86_400) as i64;
    let secs = unix_s % 86_400;
    // Days to a civil date (proleptic Gregorian), after H. Hinnant.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    )
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// `%LOCALAPPDATA%\synergy-middle`.
#[cfg(windows)]
pub fn default_dir() -> Option<PathBuf> {
    match std::env::var_os("LOCALAPPDATA") {
        Some(dir) if !dir.is_empty() => Some(PathBuf::from(dir).join("synergy-middle")),
        _ => None,
    }
}

/// `$XDG_STATE_HOME/synergy-middle` when that is set, else
/// `~/Library/Application Support/synergy-middle`, next to the config file.
#[cfg(target_os = "macos")]
pub fn default_dir() -> Option<PathBuf> {
    crate::config::macos_dir(
        std::env::var_os("XDG_STATE_HOME"),
        std::env::var_os("HOME"),
        "Application Support",
    )
}

/// `$XDG_STATE_HOME/synergy-middle`, or the same under `~/.local/state`.
#[cfg(not(any(windows, target_os = "macos")))]
pub fn default_dir() -> Option<PathBuf> {
    let base = match std::env::var_os("XDG_STATE_HOME") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => PathBuf::from(std::env::var_os("HOME")?)
            .join(".local")
            .join("state"),
    };
    Some(base.join("synergy-middle"))
}

/// `trace-<UTC time>.tsv` in `dir`, with `-2`, `-3`, ... added when that
/// name is taken.
pub fn new_file_in(dir: &Path, unix_s: u64) -> PathBuf {
    let stem = format!("trace-{}", utc_stamp(unix_s));
    let mut path = dir.join(format!("{stem}.tsv"));
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{stem}-{n}.tsv"));
        n += 1;
    }
    path
}

/// A new file name in `default_dir`.
pub fn default_file() -> Option<PathBuf> {
    Some(new_file_in(&default_dir()?, unix_now()))
}

/// How a trace ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ended {
    pub path: PathBuf,
    /// Event lines written, comments not counted.
    pub lines: u64,
    pub bytes: u64,
    pub dropped: u64,
    /// "stopped", "size limit of N MB reached" or "write failed: ...".
    pub reason: String,
}

impl std::fmt::Display for Ended {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "trace {}: {} events, {} bytes, {} dropped in {}",
            self.reason,
            self.lines,
            self.bytes,
            self.dropped,
            self.path.display()
        )
    }
}

struct Record {
    at: Instant,
    event: Event,
}

struct Writer {
    out: BufWriter<File>,
    epoch: Instant,
    limit: u64,
    bytes: u64,
    lines: u64,
    dropped: Arc<AtomicU64>,
    dropped_total: u64,
    line: String,
}

impl Writer {
    fn put(&mut self, text: &str) -> std::io::Result<()> {
        self.out.write_all(text.as_bytes())?;
        self.bytes += text.len() as u64;
        Ok(())
    }

    /// Writes one event. `Ok(false)` when it would go past the limit.
    fn event(&mut self, at: Instant, event: &Event) -> std::io::Result<bool> {
        self.line.clear();
        let t_us = at.saturating_duration_since(self.epoch).as_micros() as u64;
        format_line(&mut self.line, t_us, event);
        if self.bytes + self.line.len() as u64 > self.limit {
            return Ok(false);
        }
        let line = std::mem::take(&mut self.line);
        let r = self.put(&line);
        self.line = line;
        r?;
        self.lines += 1;
        Ok(true)
    }

    fn take_dropped(&mut self) -> std::io::Result<bool> {
        let n = self.dropped.swap(0, Ordering::Relaxed);
        if n == 0 {
            return Ok(true);
        }
        self.dropped_total += n;
        self.event(Instant::now(), &Event::Dropped { events: n })
    }

    /// Writes until the queue closes, the limit is reached or a write
    /// fails, and says which.
    fn run(&mut self, rx: Receiver<Record>) -> String {
        let limit_reason = format!("size limit of {} MB reached", self.limit / (1024 * 1024));
        let mut last_flush = Instant::now();
        let ended = 'run: loop {
            let closed = loop {
                match rx.try_recv() {
                    Ok(r) => match self.event(r.at, &r.event) {
                        Ok(true) => {}
                        Ok(false) => break 'run Ok(limit_reason),
                        Err(e) => break 'run Err(e),
                    },
                    Err(TryRecvError::Empty) => break false,
                    Err(TryRecvError::Disconnected) => break true,
                }
            };
            match self.take_dropped() {
                Ok(true) => {}
                Ok(false) => break Ok(limit_reason),
                Err(e) => break Err(e),
            }
            if closed {
                break Ok("stopped".to_string());
            }
            if last_flush.elapsed() >= FLUSH_EVERY {
                if let Err(e) = self.out.flush() {
                    break Err(e);
                }
                last_flush = Instant::now();
            }
            thread::sleep(DRAIN_EVERY);
        };
        drop(rx);
        let reason = match ended {
            Ok(reason) => reason,
            Err(e) => return format!("write failed: {e}"),
        };
        let t_us = self.epoch.elapsed().as_micros();
        let line = format!("{t_us}\tstop\t{reason}\n");
        match self.put(&line).and_then(|_| self.out.flush()) {
            Ok(()) => reason,
            Err(e) => format!("write failed: {e}"),
        }
    }
}

fn header(unix_s: u64) -> String {
    let mut h = format!(
        "# synergy-middle {} trace\n# started {} (wall clock); t_us is microseconds on the monotonic clock since then\n# fields after t_us and kind:\n",
        env!("CARGO_PKG_VERSION"),
        utc_stamp(unix_s)
    );
    for (kind, fields) in FIELDS {
        h.push_str(&format!("#   {kind}\t{}\n", fields.replace(' ', "\t")));
    }
    h
}

struct Sink {
    tx: SyncSender<Record>,
    path: PathBuf,
    dropped: Arc<AtomicU64>,
    writer: JoinHandle<Ended>,
}

impl Sink {
    fn end(self) -> Ended {
        drop(self.tx);
        match self.writer.join() {
            Ok(e) => e,
            Err(_) => Ended {
                path: self.path,
                lines: 0,
                bytes: 0,
                dropped: 0,
                reason: "write failed: the writer thread panicked".into(),
            },
        }
    }
}

/// Turns tracing on and off and takes events. `TRACE` is the one the relay
/// uses.
pub struct Tracer {
    on: AtomicBool,
    sink: Mutex<Option<Sink>>,
    conns: AtomicU64,
}

pub static TRACE: Tracer = Tracer::new();

impl Default for Tracer {
    fn default() -> Self {
        Self::new()
    }
}

impl Tracer {
    pub const fn new() -> Self {
        Self {
            on: AtomicBool::new(false),
            sink: Mutex::new(None),
            conns: AtomicU64::new(0),
        }
    }

    /// Whether events are being recorded. The only cost while off.
    #[inline]
    pub fn on(&self) -> bool {
        self.on.load(Ordering::Relaxed)
    }

    /// Records `event` at `at` if tracing is on.
    #[inline]
    pub fn record(&self, at: Instant, event: Event) {
        if self.on() {
            self.push(Record { at, event });
        }
    }

    #[cold]
    fn push(&self, record: Record) {
        let sink = self.sink.lock().unwrap_or_else(|e| e.into_inner());
        let Some(s) = sink.as_ref() else {
            return;
        };
        match s.tx.try_send(record) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                s.dropped.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Disconnected(_)) => self.on.store(false, Ordering::Relaxed),
        }
    }

    /// A number for a new connection, to tell connections apart.
    pub fn next_conn(&self) -> u64 {
        self.conns.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Starts recording to `path`, replacing the file.
    pub fn start(&self, path: &Path) -> Result<(), String> {
        self.start_with(path, MAX_BYTES, QUEUE)
    }

    /// `start` with a size limit and queue length of its own, for tests.
    pub fn start_with(&self, path: &Path, limit: u64, queue: usize) -> Result<(), String> {
        let mut sink = self.sink.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = sink.as_ref() {
            return Err(format!(
                "a trace is already being recorded to {}",
                s.path.display()
            ));
        }
        let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        }
        let file =
            File::create(&path).map_err(|e| format!("cannot create {}: {e}", path.display()))?;
        let epoch = Instant::now();
        let mut writer = Writer {
            out: BufWriter::with_capacity(64 * 1024, file),
            epoch,
            limit,
            bytes: 0,
            lines: 0,
            dropped: Arc::new(AtomicU64::new(0)),
            dropped_total: 0,
            line: String::new(),
        };
        writer
            .put(&header(unix_now()))
            .and_then(|_| writer.out.flush())
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        let dropped = Arc::clone(&writer.dropped);
        let (tx, rx) = mpsc::sync_channel(queue);
        let written = path.clone();
        let handle = thread::Builder::new()
            .name("trace-writer".into())
            .spawn(move || {
                let reason = writer.run(rx);
                Ended {
                    path: written,
                    lines: writer.lines,
                    bytes: writer.bytes,
                    dropped: writer.dropped_total,
                    reason,
                }
            })
            .map_err(|e| format!("cannot start the trace writer: {e}"))?;
        *sink = Some(Sink {
            tx,
            path,
            dropped,
            writer: handle,
        });
        self.on.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// Stops recording and waits for the file to be written out.
    pub fn stop(&self) -> Option<Ended> {
        self.on.store(false, Ordering::Relaxed);
        let sink = self.sink.lock().unwrap_or_else(|e| e.into_inner()).take()?;
        Some(sink.end())
    }

    /// The file being written, while a trace runs.
    pub fn path(&self) -> Option<PathBuf> {
        self.sink
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|s| s.path.clone())
    }

    /// Returns how the trace ended when it stopped by itself (size limit or
    /// a failed write) since the last call.
    pub fn ended(&self) -> Option<Ended> {
        let sink = {
            let mut guard = self.sink.lock().unwrap_or_else(|e| e.into_inner());
            if !guard.as_ref()?.writer.is_finished() {
                return None;
            }
            self.on.store(false, Ordering::Relaxed);
            guard.take()?
        };
        Some(sink.end())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "synergy-middle-trace-{}-{name}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn line(t: u64, e: Event) -> String {
        let mut s = String::new();
        format_line(&mut s, t, &e);
        s
    }

    #[test]
    fn each_kind_has_its_fields() {
        let cases = [
            (Event::Open { conn: 1 }, "5\topen\t1\n"),
            (Event::Close { conn: 1 }, "5\tclose\t1\n"),
            (
                Event::Recv {
                    conn: 2,
                    bytes: 36,
                    moves: 3,
                    other: 0,
                },
                "5\trecv\t2\t36\t3\t0\n",
            ),
            (
                Event::Send {
                    conn: 2,
                    kind: SendKind::Tick,
                    late_us: 61,
                    interval_us: 1000,
                },
                "5\tsend\t2\ttick\t61\t1000\n",
            ),
            (
                Event::Send {
                    conn: 2,
                    kind: SendKind::Flush,
                    late_us: -300,
                    interval_us: 500,
                },
                "5\tsend\t2\tflush\t-300\t500\n",
            ),
            (
                Event::Hold {
                    conn: 2,
                    unread: 24,
                    late_us: 3,
                },
                "5\thold\t2\t24\t3\n",
            ),
            (
                Event::Msg {
                    conn: 2,
                    code: *b"DKDN",
                },
                "5\tmsg\t2\tDKDN\n",
            ),
            (
                Event::Sample {
                    backlog: Some(52),
                    moving: true,
                },
                "5\tsample\t52\t1\n",
            ),
            (
                Event::Sample {
                    backlog: None,
                    moving: false,
                },
                "5\tsample\t-\t0\n",
            ),
            (
                Event::Window {
                    verdict: "busy",
                    busy: 4,
                    active: 40,
                    hz: 1000,
                },
                "5\twindow\tbusy\t4\t40\t1000\n",
            ),
            (
                Event::Rate {
                    from_hz: 1000,
                    to_hz: 500,
                    reason: "adaptive",
                },
                "5\trate\t1000\t500\tadaptive\n",
            ),
            (Event::Dropped { events: 7 }, "5\tdropped\t7\n"),
        ];
        for (event, want) in cases {
            let got = line(5, event);
            assert_eq!(got, want);
            let kind = got.split('\t').nth(1).unwrap();
            let fields = FIELDS.iter().find(|(k, _)| *k == kind).unwrap().1;
            assert_eq!(
                got.trim_end().split('\t').count(),
                2 + fields.split(' ').count(),
                "{kind}"
            );
        }
    }

    #[test]
    fn only_the_code_of_a_message_is_kept() {
        assert_eq!(&code_of(b"\0\0\0\x0cDKDN\x00\x61\x00\x00\x00\x1e"), b"DKDN");
        assert_eq!(&code_of(b"\0\0\0\x0bSynergy\x00\x01"), b"Syne");
        assert_eq!(&code_of(b"\0\0\0\x04D\tM\n"), b"D?M?");
        assert_eq!(&code_of(b"\0\0\0\x02DC"), b"----");
    }

    #[test]
    fn lateness_is_signed() {
        let t0 = Instant::now();
        assert_eq!(late_us(t0 + Duration::from_micros(250), t0), 250);
        assert_eq!(late_us(t0, t0 + Duration::from_micros(250)), -250);
        assert_eq!(late_us(t0, t0), 0);
    }

    #[test]
    fn stamps_are_utc_calendar_times() {
        assert_eq!(utc_stamp(0), "19700101T000000Z");
        assert_eq!(utc_stamp(1_797_323_412), "20261215T083012Z");
        assert_eq!(utc_stamp(951_868_799), "20000229T235959Z");
        assert_eq!(utc_stamp(4_107_542_400), "21000301T000000Z");
    }

    #[test]
    fn a_taken_name_gets_a_number() {
        let dir = temp_dir("names");
        let first = new_file_in(&dir, 0);
        assert_eq!(first, dir.join("trace-19700101T000000Z.tsv"));
        std::fs::write(&first, "").unwrap();
        let second = new_file_in(&dir, 0);
        assert_eq!(second, dir.join("trace-19700101T000000Z-2.tsv"));
        std::fs::remove_file(&first).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }

    fn events(text: &str) -> Vec<&str> {
        text.lines().filter(|l| !l.starts_with('#')).collect()
    }

    #[test]
    fn records_while_on_and_nothing_while_off() {
        let dir = temp_dir("onoff");
        let path = dir.join("t.tsv");
        let t = Tracer::new();
        let t0 = Instant::now();
        t.record(t0, Event::Open { conn: 9 });
        assert!(!t.on());
        assert!(t.path().is_none());
        assert!(t.stop().is_none());

        t.start(&path).unwrap();
        assert!(t.on());
        assert_eq!(t.path().unwrap(), path);
        assert!(t.start(&path).unwrap_err().contains("already"));
        let t1 = Instant::now();
        t.record(t1, Event::Open { conn: 1 });
        t.record(
            t1 + Duration::from_micros(1500),
            Event::Recv {
                conn: 1,
                bytes: 24,
                moves: 2,
                other: 0,
            },
        );
        assert!(t.ended().is_none(), "still running");
        let ended = t.stop().unwrap();
        assert!(!t.on());
        assert_eq!((ended.lines, ended.dropped), (2, 0));
        assert_eq!(ended.reason, "stopped");
        t.record(Instant::now(), Event::Close { conn: 1 });

        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(ended.bytes, text.len() as u64);
        assert!(text.starts_with("# synergy-middle "));
        assert!(text.contains("#   recv\tconn\tbytes\tmoves\tother\n"));
        let ev = events(&text);
        assert_eq!(ev.len(), 3, "{text}");
        let open: Vec<&str> = ev[0].split('\t').collect();
        let recv: Vec<&str> = ev[1].split('\t').collect();
        assert_eq!(open[1..], ["open", "1"]);
        assert_eq!(recv[1..], ["recv", "1", "24", "2", "0"]);
        let (a, b): (u64, u64) = (open[0].parse().unwrap(), recv[0].parse().unwrap());
        assert_eq!(b - a, 1500);
        assert!(ev[2].ends_with("\tstop\tstopped"));
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn stops_by_itself_at_the_size_limit() {
        let dir = temp_dir("limit");
        let path = dir.join("t.tsv");
        let t = Tracer::new();
        let limit = header(0).len() as u64 + 200;
        t.start_with(&path, limit, 1024).unwrap();
        let t0 = Instant::now();
        for i in 0..100 {
            t.record(t0, Event::Open { conn: i });
        }
        let until = Instant::now() + Duration::from_secs(5);
        let ended = loop {
            if let Some(e) = t.ended() {
                break e;
            }
            assert!(Instant::now() < until, "did not stop");
            thread::sleep(Duration::from_millis(10));
        };
        assert!(!t.on());
        assert!(t.path().is_none());
        assert_eq!(ended.reason, "size limit of 0 MB reached");
        let text = std::fs::read_to_string(&path).unwrap();
        let ev = events(&text);
        assert!(
            ev.last()
                .unwrap()
                .ends_with("\tstop\tsize limit of 0 MB reached")
        );
        let body = text.len() - ev.last().unwrap().len() - 1;
        assert!(body as u64 <= limit, "{body} > {limit}");
        assert!(ended.lines < 100 && ended.lines > 0, "{}", ended.lines);
        assert_eq!(ended.lines as usize, ev.len() - 1);
        t.record(t0, Event::Open { conn: 1 });
        assert!(t.stop().is_none());
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn every_event_is_written_or_counted_as_dropped() {
        let dir = temp_dir("drops");
        let path = dir.join("t.tsv");
        let t = Tracer::new();
        t.start_with(&path, MAX_BYTES, 4).unwrap();
        let sent = 20_000u64;
        let t0 = Instant::now();
        for i in 0..sent {
            t.record(t0, Event::Open { conn: i });
        }
        let ended = t.stop().unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let ev = events(&text);
        let opens = ev.iter().filter(|l| l.contains("\topen\t")).count() as u64;
        let dropped: u64 = ev
            .iter()
            .filter_map(|l| l.split_once("\tdropped\t"))
            .map(|(_, n)| n.parse::<u64>().unwrap())
            .sum();
        assert_eq!(opens + dropped, sent);
        assert_eq!(dropped, ended.dropped);
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn keyboard_messages_are_keys_and_mouse_buttons_are_not() {
        use crate::frame::encode;
        assert!(is_key(&encode(b"DKDN\x00\x41\x00\x00\x00\x1e")));
        assert!(is_key(&encode(b"DKUP\x00\x41\x00\x00\x00\x1e")));
        assert!(is_key(&encode(b"DKRP\x00\x41\x00\x00\x00\x01\x00\x1e")));
        assert!(!is_key(&encode(b"DMDN\x01")));
        assert!(!is_key(&encode(b"DMWM\x00\x00\x00\x78")));
        assert!(!is_key(&encode(b"CALV")));
        assert!(!is_key(&[0, 0]));
    }
}
