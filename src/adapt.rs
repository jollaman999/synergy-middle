//! Adjusts the move interval to what the desktop keeps up with.
//!
//! The Synergy client hands cursor moves to the display server over a unix
//! socket: the libei socket on Wayland, the X connection on X11. When the
//! display server falls behind, unread bytes pile up on its end of that
//! socket. `detect` finds that socket from the connection to our listen
//! port; after that the queue (Recv-Q) is read through NETLINK_SOCK_DIAG,
//! which needs no extra privileges. Where no such socket is found (Windows,
//! macOS, or a Linux desktop `detect` does not know), the backlog is how
//! late the client answers the probes `roundtrip` sends it instead.
//!
//! The rate is any whole number of Hz between the configured bounds. The
//! backlog is sampled every `TICK`; once `VERDICT_SAMPLES` samples were taken
//! while the cursor was moving, they are judged. A sample counts as busy only
//! when the one before it saw a backlog too: a moving cursor keeps events in
//! flight, and a sample may catch one on its way at any rate, while a display
//! server that falls behind keeps a backlog for longer than a `TICK`. Steady motion is therefore
//! judged often and a resting cursor not at all. A busy verdict lowers the
//! rate by `MIN_DROP` to `MAX_DROP`, more when more samples saw a backlog; a
//! clean one raises it by `RAISE`. Small steps keep a change from showing as
//! a sudden change of pace. After a drop the rate waits for
//! `CLEAN_AFTER_DROP` clean verdicts before it rises, and stays below the
//! rate that was busy for `CEILING_VERDICTS` verdicts, so it does not swing
//! back and forth around the limit.
//!
//! One thread owns the rate. In fixed mode it only stores the rate it is
//! given and waits for the next `Command`. While the cursor rests it samples
//! every `IDLE_TICK` instead of every `TICK`, and goes back to `TICK` on the
//! first sample that sees a move.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::config::interval_us;
use crate::detect::{self, Channel, Process, Signal};
use crate::diag::SockDiag;
use crate::roundtrip::RoundTrips;
use crate::trace::{Event, TRACE};

/// How often the backlog is sampled.
pub const TICK: Duration = Duration::from_millis(25);
/// Samples in a row without a move after which the backlog is sampled every
/// `IDLE_TICK` instead.
pub const IDLE_AFTER: u32 = 40;
/// How often the backlog is sampled while the cursor rests.
pub const IDLE_TICK: Duration = Duration::from_secs(1);
/// Moving samples per verdict.
pub const VERDICT_SAMPLES: u32 = 40;
/// The shortest time between verdicts: `VERDICT_SAMPLES` of steady motion.
pub const VERDICT_EVERY: Duration =
    Duration::from_millis(TICK.as_millis() as u64 * VERDICT_SAMPLES as u64);
/// A verdict is busy when this share of its moving samples saw a backlog.
pub const DOWN_RATIO: f64 = 0.10;
/// A busy verdict below this share lowers the rate only when the verdict
/// before it was busy too; one short stall does not cost rate.
pub const STRONG_RATIO: f64 = 0.30;
/// Busy verdicts in a row that lower the rate below `STRONG_RATIO`.
pub const BUSY_RUN_DOWN: u32 = 2;
/// The smallest and largest share of the rate one drop takes away. In
/// between the drop is half the share of busy samples.
pub const MIN_DROP: f64 = 0.10;
pub const MAX_DROP: f64 = 0.25;
/// The share of the rate one clean verdict adds.
pub const RAISE: f64 = 0.10;
/// Clean verdicts in a row needed for the first raise after a drop.
pub const CLEAN_AFTER_DROP: u32 = 3;
/// After a drop the rate stays below the busy one for this many verdicts.
pub const CEILING_VERDICTS: u32 = 10;
/// How long to wait before looking for the client and display server again.
pub const REDISCOVER: Duration = Duration::from_secs(10);
/// Rate changes are logged at most this often; the changes in between are
/// summed up in the next line.
pub const RATE_LOG_EVERY: Duration = Duration::from_secs(5);
const LOG_EVERY: Duration = Duration::from_secs(60);

#[derive(Debug, PartialEq, Eq)]
pub struct Change {
    pub from_hz: u32,
    pub to_hz: u32,
    pub busy: u32,
    pub active: u32,
}

/// What a verdict found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// At least `DOWN_RATIO` of the moving samples saw a backlog.
    Busy,
    /// No moving sample saw a backlog.
    Clean,
    /// Some backlog, below `DOWN_RATIO`: the rate stays.
    Mixed,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Busy => "busy",
            Verdict::Clean => "clean",
            Verdict::Mixed => "mixed",
        }
    }
}

/// A verdict and the samples it was taken from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowEnd {
    pub verdict: Verdict,
    pub busy: u32,
    pub active: u32,
    /// Ticks since the verdict before, moving or not.
    pub ticks: u32,
}

/// The highest rate allowed for a while after a drop.
#[derive(Debug, Clone, Copy)]
struct Ceiling {
    hz: u32,
    verdicts_left: u32,
}

pub struct Controller {
    min_hz: u32,
    max_hz: u32,
    hz: u32,
    ticks: u32,
    active: u32,
    busy: u32,
    busy_run: u32,
    clean_run: u32,
    /// The moving sample before saw a backlog; `Some(true)` once it was
    /// counted busy, `Some(false)` while it is not.
    backlog_before: Option<bool>,
    /// Clean verdicts in a row the next raise needs.
    clean_needed: u32,
    ceiling: Option<Ceiling>,
    ended: Option<WindowEnd>,
}

/// `hz` times `factor`, to the nearest whole Hz.
fn scaled(hz: u32, factor: f64) -> u32 {
    (f64::from(hz) * factor).round() as u32
}

impl Controller {
    /// Moves within `min_hz..=max_hz` and starts at `start_hz`, or the
    /// nearest bound when it lies outside.
    pub fn new(min_hz: u32, max_hz: u32, start_hz: u32) -> Self {
        let (min_hz, max_hz) = (min_hz.min(max_hz).max(1), max_hz.max(min_hz).max(1));
        Self {
            min_hz,
            max_hz,
            hz: start_hz.clamp(min_hz, max_hz),
            ticks: 0,
            active: 0,
            busy: 0,
            busy_run: 0,
            clean_run: 0,
            backlog_before: None,
            clean_needed: 1,
            ceiling: None,
            ended: None,
        }
    }

    pub fn current_hz(&self) -> u32 {
        self.hz
    }

    pub fn current_us(&self) -> u64 {
        interval_us(self.hz)
    }

    /// Feeds one sample. `moving` says whether cursor moves arrived since
    /// the last tick; `backlog` is `None` when it could not be read.
    /// Returns the change a verdict made, if any.
    pub fn tick(&mut self, moving: bool, backlog: Option<u64>) -> Option<Change> {
        self.ticks = self.ticks.saturating_add(1);
        match backlog {
            Some(b) if moving => {
                self.active += 1;
                self.backlog_before = match (b > 0, self.backlog_before) {
                    (false, _) => None,
                    (true, None) => Some(false),
                    (true, Some(counted)) => {
                        // The first of a run is counted with the second.
                        self.busy += if counted { 1 } else { 2 };
                        Some(true)
                    }
                };
            }
            _ => self.backlog_before = None,
        }
        if self.active < VERDICT_SAMPLES {
            return None;
        }
        let (active, busy, ticks) = (self.active, self.busy.min(self.active), self.ticks);
        (self.ticks, self.active, self.busy) = (0, 0, 0);
        let share = f64::from(busy) / f64::from(active);
        let verdict = if share >= DOWN_RATIO {
            Verdict::Busy
        } else if busy == 0 {
            Verdict::Clean
        } else {
            Verdict::Mixed
        };
        self.ended = Some(WindowEnd {
            verdict,
            busy,
            active,
            ticks,
        });

        let from_hz = self.hz;
        match verdict {
            Verdict::Busy => {
                self.clean_run = 0;
                self.busy_run += 1;
                if share >= STRONG_RATIO || self.busy_run >= BUSY_RUN_DOWN {
                    self.lower(share);
                }
            }
            Verdict::Clean => {
                self.busy_run = 0;
                self.clean_run += 1;
                self.count_down_ceiling();
                if self.clean_run >= self.clean_needed {
                    self.raise();
                }
            }
            Verdict::Mixed => {
                (self.busy_run, self.clean_run) = (0, 0);
                self.count_down_ceiling();
            }
        }
        (self.hz != from_hz).then_some(Change {
            from_hz,
            to_hz: self.hz,
            busy,
            active,
        })
    }

    fn lower(&mut self, share: f64) {
        let cut = (share / 2.0).clamp(MIN_DROP, MAX_DROP);
        let to = scaled(self.hz, 1.0 - cut).max(self.min_hz);
        if to < self.hz {
            self.ceiling = Some(Ceiling {
                hz: scaled(self.hz, 1.0 - MIN_DROP).max(self.min_hz),
                verdicts_left: CEILING_VERDICTS,
            });
            self.clean_needed = CLEAN_AFTER_DROP;
        }
        self.hz = to;
        (self.busy_run, self.clean_run) = (0, 0);
    }

    fn raise(&mut self) {
        let mut to = scaled(self.hz, 1.0 + RAISE)
            .max(self.hz + 1)
            .min(self.max_hz);
        if let Some(c) = self.ceiling {
            to = to.min(c.hz);
        }
        if to > self.hz {
            self.hz = to;
            self.clean_run = 0;
            self.clean_needed = 1;
        }
    }

    fn count_down_ceiling(&mut self) {
        if let Some(c) = self.ceiling.as_mut() {
            c.verdicts_left -= 1;
            if c.verdicts_left == 0 {
                self.ceiling = None;
            }
        }
    }

    /// The verdict taken on the last `tick`, once.
    pub fn take_window_end(&mut self) -> Option<WindowEnd> {
        self.ended.take()
    }
}

/// Keeps the log of rate changes to one line per `RATE_LOG_EVERY`. The
/// first change after a quiet spell is logged at once; changes that follow
/// within `RATE_LOG_EVERY` are summed up when it has passed.
#[derive(Debug, Default)]
struct RateLog {
    next: Option<Instant>,
    pending: Option<Pending>,
}

#[derive(Debug)]
struct Pending {
    from_hz: u32,
    to_hz: u32,
    low_hz: u32,
    high_hz: u32,
    changes: u32,
    busy: u32,
    active: u32,
}

impl RateLog {
    /// Notes `c`; returns the line to log now, if any.
    fn changed(&mut self, c: &Change, now: Instant) -> Option<String> {
        let p = self.pending.get_or_insert(Pending {
            from_hz: c.from_hz,
            to_hz: c.from_hz,
            low_hz: c.from_hz,
            high_hz: c.from_hz,
            changes: 0,
            busy: 0,
            active: 0,
        });
        p.to_hz = c.to_hz;
        p.low_hz = p.low_hz.min(c.to_hz);
        p.high_hz = p.high_hz.max(c.to_hz);
        p.changes += 1;
        (p.busy, p.active) = (c.busy, c.active);
        self.flush(now)
    }

    /// The line for changes held back, once `RATE_LOG_EVERY` has passed.
    fn flush(&mut self, now: Instant) -> Option<String> {
        if self.next.is_some_and(|t| now < t) {
            return None;
        }
        let p = self.pending.take()?;
        self.next = Some(now + RATE_LOG_EVERY);
        Some(if p.changes == 1 {
            format!(
                "polling rate {}Hz -> {}Hz (backlog in {}/{} moving samples)",
                p.from_hz, p.to_hz, p.busy, p.active
            )
        } else {
            format!(
                "polling rate {}Hz -> {}Hz in {} changes between {}Hz and {}Hz \
                 (last: backlog in {}/{} moving samples)",
                p.from_hz, p.to_hz, p.changes, p.low_hz, p.high_hz, p.busy, p.active
            )
        })
    }
}

/// How long the rate thread waits between samples: `TICK`, or `IDLE_TICK`
/// once `IDLE_AFTER` samples in a row saw no move.
#[derive(Debug, Default)]
struct Pace {
    still: u32,
    idle: bool,
}

impl Pace {
    /// Notes a sample; `moved` says whether moves arrived since the sample
    /// before. Returns whether it counts as a moving sample: the first one
    /// after an idle wait covers more than a `TICK`, so it does not, and the
    /// next one comes a `TICK` later.
    fn sampled(&mut self, moved: bool) -> bool {
        let was_idle = self.idle;
        if moved {
            (self.still, self.idle) = (0, false);
        } else {
            self.still = self.still.saturating_add(1);
            self.idle = self.still >= IDLE_AFTER;
        }
        moved && !was_idle
    }

    fn wait(&self) -> Duration {
        if self.idle { IDLE_TICK } else { TICK }
    }
}

/// When to look for the signal again. After a failed lookup it waits
/// `REDISCOVER`. When a known socket stops being readable (the client
/// reconnected) it looks again on the next tick, once; if that does not give
/// a readable socket either, it waits again.
#[derive(Debug, Default)]
struct Rediscover {
    last: Option<Instant>,
    retry_next: bool,
    retried: bool,
}

impl Rediscover {
    fn due(&self, now: Instant) -> bool {
        self.retry_next
            || self
                .last
                .is_none_or(|t| now.saturating_duration_since(t) >= REDISCOVER)
    }

    fn started(&mut self, now: Instant) {
        self.retried = self.retry_next;
        self.retry_next = false;
        self.last = Some(now);
    }

    fn read_ok(&mut self) {
        self.retried = false;
    }

    fn read_failed(&mut self) {
        self.retry_next = !self.retried;
    }
}

/// The signal adaptive mode measures, as text, for the tray.
pub type SharedSignal = Arc<Mutex<Option<String>>>;

const ROUND_TRIP_START: &str = "round trip to the Synergy client (no display server socket: ";
const ROUND_TRIP_END: &str = ")";

/// The signal used when no display server socket is found.
pub fn round_trip_signal(why: &str) -> String {
    format!("{ROUND_TRIP_START}{why}{ROUND_TRIP_END}")
}

/// The signal as its text in `SharedSignal` gives it, read back so that a
/// window can draw it in its own language. The text stays in English for
/// the log and `status.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShownSignal {
    /// The display server's socket, as `Signal` writes it.
    Socket {
        client: Process,
        display: Process,
        channel: Channel,
        sockets: u16,
    },
    /// Round trips to the client, as `round_trip_signal` writes them; `why`
    /// (in English) no display server socket was found.
    RoundTrip { why: String },
}

impl ShownSignal {
    /// Reads `text`; `None` when neither `Signal` nor `round_trip_signal`
    /// wrote it.
    pub fn parse(text: &str) -> Option<Self> {
        if let Some(why) = text
            .strip_prefix(ROUND_TRIP_START)
            .and_then(|t| t.strip_suffix(ROUND_TRIP_END))
        {
            return Some(ShownSignal::RoundTrip { why: why.into() });
        }
        let process = |s: &str| {
            let (name, pid) = s.strip_suffix(']')?.rsplit_once('[')?;
            Some(Process {
                pid: pid.parse().ok()?,
                name: name.into(),
            })
        };
        let (rest, count) = text.rsplit_once(", ")?;
        let sockets: u16 = count.split_once(' ')?.0.parse().ok()?;
        let (rest, channel) = rest.rsplit_once(" via ")?;
        let channel = [Channel::Libei, Channel::X11]
            .into_iter()
            .find(|c| c.as_str() == channel)?;
        let (client, display) = rest.rsplit_once(" -> ")?;
        let signal = Signal {
            client: process(client)?,
            display: process(display)?,
            channel,
            inodes: vec![0; usize::from(sockets)],
        };
        (signal.to_string() == text).then_some(ShownSignal::Socket {
            client: signal.client,
            display: signal.display,
            channel,
            sockets,
        })
    }
}

/// What a backlog sample counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    /// Unread bytes on the display server's socket.
    Bytes,
    /// Microseconds the client was late answering a probe.
    Micros,
}

impl Unit {
    pub fn suffix(self) -> &'static str {
        match self {
            Unit::Bytes => "B",
            Unit::Micros => "us",
        }
    }
}

pub struct Probe {
    listen: SocketAddr,
    inodes: Vec<u32>,
    schedule: Rediscover,
    found: Option<Result<Signal, String>>,
    diag: Option<SockDiag>,
    shown: SharedSignal,
    trips: Arc<RoundTrips>,
    unit: Unit,
}

impl Probe {
    /// Watches the client connected to `listen`.
    pub fn new(listen: SocketAddr) -> Self {
        Self::showing(listen, SharedSignal::default(), RoundTrips::new())
    }

    /// Like `new`, and keeps `shown` set to the signal found last; without
    /// a display server socket it turns on and reads `trips`.
    pub fn showing(listen: SocketAddr, shown: SharedSignal, trips: Arc<RoundTrips>) -> Self {
        Self {
            listen,
            inodes: Vec::new(),
            schedule: Rediscover::default(),
            found: None,
            diag: None,
            shown,
            trips,
            unit: Unit::Bytes,
        }
    }

    fn discover(&mut self) {
        let found = detect::detect(self.listen);
        if self.found.as_ref() != Some(&found) {
            let text = match &found {
                Ok(s) => s.to_string(),
                Err(why) => round_trip_signal(why),
            };
            eprintln!("adaptive signal: {text}");
            *self.shown.lock().unwrap_or_else(|e| e.into_inner()) = Some(text);
        }
        self.inodes = found.as_ref().map(|s| s.inodes.clone()).unwrap_or_default();
        self.found = Some(found);
    }

    /// What the last sample counted.
    pub fn unit(&self) -> Unit {
        self.unit
    }

    /// Stops the probes; the rate thread calls it when it stops adapting.
    pub fn stop(&self) {
        self.trips.set_probing(false);
    }

    pub fn sample(&mut self) -> Option<u64> {
        let now = Instant::now();
        if self.inodes.is_empty() && self.schedule.due(now) {
            self.schedule.started(now);
            self.discover();
        }
        if self.inodes.is_empty() {
            self.trips.set_probing(true);
            self.unit = Unit::Micros;
            return self.trips.sample(now);
        }
        self.trips.set_probing(false);
        self.unit = Unit::Bytes;
        let backlog = self.read_backlog();
        match backlog {
            Some(_) => self.schedule.read_ok(),
            None => {
                self.inodes.clear();
                self.schedule.read_failed();
            }
        }
        backlog
    }

    /// Sum of unread bytes over the known inodes, `None` if any is gone.
    fn read_backlog(&mut self) -> Option<u64> {
        if self.diag.is_none() {
            self.diag = SockDiag::open().ok();
        }
        let diag = self.diag.as_mut()?;
        let mut total = 0u64;
        for &ino in &self.inodes {
            match diag.recv_queue(ino) {
                Ok(Some(q)) => total += u64::from(q),
                Ok(None) => return None,
                Err(_) => {
                    self.diag = None;
                    return None;
                }
            }
        }
        (!self.inodes.is_empty()).then_some(total)
    }
}

/// What the rate thread does from now on.
pub enum Command {
    /// Adapt with this controller, starting at its current rate.
    Adaptive(Controller),
    /// Keep this rate in Hz and stop measuring.
    Fixed(u32),
    /// The relay now listens here; the client is looked for on it.
    Listen(SocketAddr),
}

/// Talks to the rate thread.
pub struct Rates {
    commands: Sender<Command>,
    signal: SharedSignal,
    hz: Arc<AtomicU32>,
    trips: Arc<RoundTrips>,
}

impl Rates {
    pub fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }

    /// The rate in use, in whole Hz.
    pub fn hz(&self) -> u32 {
        self.hz.load(Ordering::Relaxed)
    }

    /// The rate in use as it changes, set together with the interval.
    pub fn hz_shared(&self) -> Arc<AtomicU32> {
        Arc::clone(&self.hz)
    }

    /// The probes the relay sends while no display server socket is found.
    pub fn round_trips(&self) -> Arc<RoundTrips> {
        Arc::clone(&self.trips)
    }

    /// The signal adaptive mode measures, if one was found.
    pub fn signal(&self) -> Option<String> {
        self.signal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// Counts for the once a minute adapt log line.
#[derive(Default)]
struct Summary {
    ticks: u32,
    active: u32,
    busy: u32,
    blind: u32,
    max_backlog: u64,
    low_hz: Option<u32>,
    high_hz: u32,
}

impl Summary {
    fn rate(&mut self, hz: u32) {
        self.low_hz = Some(self.low_hz.map_or(hz, |l| l.min(hz)));
        self.high_hz = self.high_hz.max(hz);
    }
}

/// Records a rate set by a command; `from_us` is the interval before.
fn trace_rate(from_us: u64, to_hz: u32, reason: &'static str) {
    TRACE.record(
        Instant::now(),
        Event::Rate {
            from_hz: (1_000_000 / from_us.max(1)) as u32,
            to_hz,
            reason,
        },
    );
}

/// Starts the thread that owns `interval_us` and runs `first`. `moves_in`
/// counts cursor moves received from the server across all connections;
/// `listen` is where the client connects.
pub fn spawn(
    interval_us: Arc<AtomicU64>,
    moves_in: Arc<AtomicU64>,
    listen: SocketAddr,
    first: Command,
) -> Rates {
    let (commands, rx) = mpsc::channel();
    let signal = SharedSignal::default();
    let shown = Arc::clone(&signal);
    let start_hz = match &first {
        Command::Adaptive(ctl) => ctl.current_hz(),
        Command::Fixed(hz) => *hz,
        Command::Listen(_) => (1_000_000 / interval_us.load(Ordering::Relaxed).max(1)) as u32,
    };
    let hz = Arc::new(AtomicU32::new(start_hz));
    let current = Arc::clone(&hz);
    let trips = RoundTrips::new();
    let probe_trips = Arc::clone(&trips);
    let _ = commands.send(first);
    thread::spawn(move || {
        let mut listen = listen;
        let mut running: Option<(Controller, Probe)> = None;
        let mut next_tick = Instant::now() + TICK;
        let mut next_log = Instant::now() + LOG_EVERY;
        let mut last_moves = moves_in.load(Ordering::Relaxed);
        let mut sum = Summary::default();
        let mut rate_log = RateLog::default();
        let mut pace = Pace::default();
        loop {
            let command = if running.is_some() {
                rx.recv_timeout(next_tick.saturating_duration_since(Instant::now()))
            } else {
                rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
            };
            match command {
                Ok(Command::Adaptive(ctl)) => {
                    let from = interval_us.swap(ctl.current_us(), Ordering::Relaxed);
                    current.store(ctl.current_hz(), Ordering::Relaxed);
                    trace_rate(from, ctl.current_hz(), "adaptive-start");
                    let probe = match running.take() {
                        Some((_, probe)) => probe,
                        None => {
                            Probe::showing(listen, Arc::clone(&shown), Arc::clone(&probe_trips))
                        }
                    };
                    running = Some((ctl, probe));
                    let now = Instant::now();
                    (next_tick, next_log) = (now + TICK, now + LOG_EVERY);
                    last_moves = moves_in.load(Ordering::Relaxed);
                    sum = Summary::default();
                    rate_log = RateLog::default();
                    pace = Pace::default();
                    continue;
                }
                Ok(Command::Fixed(hz)) => {
                    let from = interval_us.swap(crate::config::interval_us(hz), Ordering::Relaxed);
                    current.store(hz, Ordering::Relaxed);
                    trace_rate(from, hz, "fixed");
                    if let Some((_, probe)) = running.take() {
                        probe.stop();
                    }
                    *shown.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    continue;
                }
                Ok(Command::Listen(addr)) => {
                    listen = addr;
                    if let Some((_, probe)) = running.as_mut() {
                        *shown.lock().unwrap_or_else(|e| e.into_inner()) = None;
                        probe.stop();
                        *probe =
                            Probe::showing(listen, Arc::clone(&shown), Arc::clone(&probe_trips));
                        pace = Pace::default();
                        next_tick = next_tick.min(Instant::now() + TICK);
                    }
                    continue;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    probe_trips.set_probing(false);
                    return;
                }
            }
            let Some((ctl, probe)) = running.as_mut() else {
                continue;
            };
            let backlog = probe.sample();
            let moves = moves_in.load(Ordering::Relaxed);
            let moving = pace.sampled(moves != last_moves);
            last_moves = moves;
            next_tick += pace.wait();
            let now = Instant::now();
            if next_tick < now {
                next_tick = now + pace.wait();
            }
            TRACE.record(Instant::now(), Event::Sample { backlog, moving });

            let change = ctl.tick(moving, backlog);
            if let Some(w) = ctl.take_window_end() {
                TRACE.record(
                    Instant::now(),
                    Event::Window {
                        verdict: w.verdict.as_str(),
                        busy: w.busy,
                        active: w.active,
                        hz: change.as_ref().map_or(ctl.current_hz(), |c| c.from_hz),
                    },
                );
            }
            let now = Instant::now();
            let line = match &change {
                Some(c) => {
                    interval_us.store(ctl.current_us(), Ordering::Relaxed);
                    current.store(ctl.current_hz(), Ordering::Relaxed);
                    TRACE.record(
                        now,
                        Event::Rate {
                            from_hz: c.from_hz,
                            to_hz: c.to_hz,
                            reason: "adaptive",
                        },
                    );
                    rate_log.changed(c, now)
                }
                None => rate_log.flush(now),
            };
            if let Some(line) = line {
                eprintln!("{line}");
            }

            sum.ticks += 1;
            sum.rate(ctl.current_hz());
            match backlog {
                None => sum.blind += 1,
                Some(b) if moving => {
                    sum.active += 1;
                    if b > 0 {
                        sum.busy += 1;
                        sum.max_backlog = sum.max_backlog.max(b);
                    }
                }
                _ => {}
            }
            // A minute without cursor motion or a rate change says nothing;
            // leave it out of the log.
            let eventful = sum.active > 0 || sum.low_hz.is_some_and(|l| l != sum.high_hz);
            if now >= next_log && eventful {
                eprintln!(
                    "adapt last {}s: polling rate {}Hz ({}..{}Hz), backlog in {}/{} moving samples max {}{}, unreadable {}/{}",
                    LOG_EVERY.as_secs(),
                    ctl.current_hz(),
                    sum.low_hz.unwrap_or(ctl.current_hz()),
                    sum.high_hz,
                    sum.busy,
                    sum.active,
                    sum.max_backlog,
                    probe.unit().suffix(),
                    sum.blind,
                    sum.ticks
                );
            }
            if now >= next_log {
                sum = Summary::default();
                next_log += LOG_EVERY;
            }
        }
    });
    Rates {
        commands,
        signal,
        hz,
        trips,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeds ticks until a verdict is taken; `busy` of the moving samples
    /// see a backlog. Every tick is a moving one.
    fn verdict(c: &mut Controller, busy: u32) -> Option<Change> {
        c.take_window_end();
        for i in 0..VERDICT_SAMPLES {
            let b = if i < busy { 52 } else { 0 };
            let change = c.tick(true, Some(b));
            if i + 1 < VERDICT_SAMPLES {
                assert_eq!(change, None, "no verdict before the last sample");
                assert_eq!(c.take_window_end(), None);
            } else {
                return change;
            }
        }
        unreachable!()
    }

    /// Busy samples that make a verdict busy enough to lower the rate on
    /// its own.
    const STRONG: u32 = VERDICT_SAMPLES;

    #[test]
    fn the_shown_signal_reads_back_what_was_written() {
        let p = |name: &str, pid| Process {
            pid,
            name: name.into(),
        };
        for (channel, inodes) in [(Channel::Libei, vec![7]), (Channel::X11, vec![7, 8, 9])] {
            let signal = Signal {
                client: p("synergy-core", 5407),
                display: p("gnome-shell", 2694),
                channel,
                inodes,
            };
            assert_eq!(
                ShownSignal::parse(&signal.to_string()),
                Some(ShownSignal::Socket {
                    client: p("synergy-core", 5407),
                    display: p("gnome-shell", 2694),
                    channel,
                    sockets: signal.inodes.len() as u16,
                }),
                "{signal}"
            );
        }
        let spaced = Signal {
            client: p("my client -> x", 1),
            display: p("Xorg", 2),
            channel: Channel::X11,
            inodes: vec![3, 4],
        };
        assert_eq!(
            ShownSignal::parse(&spaced.to_string()),
            Some(ShownSignal::Socket {
                client: p("my client -> x", 1),
                display: p("Xorg", 2),
                channel: Channel::X11,
                sockets: 2,
            })
        );
        let why = "cannot find the client process connected to 127.0.0.1:24800 (x)";
        assert_eq!(
            ShownSignal::parse(&round_trip_signal(why)),
            Some(ShownSignal::RoundTrip { why: why.into() })
        );
        for other in [
            "",
            "wayland backlog",
            "a[1] -> b[2] via libei, 2 socket",
            "a[1] -> b[2] via libei, 1 sockets",
            "a[1] -> b[2] via Wayland, 1 socket",
            "a[x] -> b[2] via libei, 1 socket",
            "a[1] -> b via libei, 1 socket",
            "a[1] b[2] via libei, 1 socket",
            "a[1] -> b[2] via libei, 70000 sockets",
            "round trip to the Synergy client (no display server socket: x",
        ] {
            assert_eq!(ShownSignal::parse(other), None, "{other:?}");
        }
    }

    #[test]
    fn starts_at_the_polling_rate_within_bounds() {
        assert_eq!(Controller::new(125, 1000, 250).current_hz(), 250);
        assert_eq!(Controller::new(125, 1000, 250).current_us(), 4000);
        assert_eq!(Controller::new(500, 2000, 8000).current_hz(), 2000);
        assert_eq!(Controller::new(500, 2000, 125).current_hz(), 500);
        assert_eq!(Controller::new(125, 8000, 8000).current_us(), 125);
    }

    #[test]
    fn a_verdict_takes_one_second_of_steady_motion() {
        assert_eq!(VERDICT_EVERY, Duration::from_secs(1));
        let mut c = Controller::new(250, 8000, 1000);
        assert!(verdict(&mut c, 0).is_some());
        assert_eq!(c.take_window_end().unwrap().ticks, VERDICT_SAMPLES);
    }

    #[test]
    fn keeps_dropping_to_min_by_at_most_max_drop_each_time() {
        let mut c = Controller::new(250, 8000, 8000);
        let mut seen = vec![8000];
        for _ in 0..40 {
            if let Some(ch) = verdict(&mut c, STRONG) {
                assert_eq!(ch.from_hz, *seen.last().unwrap());
                let cut = 1.0 - f64::from(ch.to_hz) / f64::from(ch.from_hz);
                assert!(
                    (0.0..=MAX_DROP + 0.001).contains(&cut),
                    "{} -> {} cuts {cut}",
                    ch.from_hz,
                    ch.to_hz
                );
                seen.push(ch.to_hz);
            }
        }
        assert_eq!(c.current_hz(), 250, "{seen:?}");
        assert!(seen.len() > 8, "many small steps: {seen:?}");
        assert!(
            seen.iter().any(|hz| !crate::config::RATES_HZ.contains(hz)),
            "rates in between the steps: {seen:?}"
        );
        let first = seen[1];
        assert_eq!(first, 6000, "fully busy takes MAX_DROP");
    }

    #[test]
    fn the_drop_grows_with_the_backlog() {
        let drop_for = |busy| {
            let mut c = Controller::new(125, 8000, 4000);
            let ch = verdict(&mut c, busy).unwrap();
            assert_eq!(ch.from_hz, 4000);
            ch.to_hz
        };
        assert_eq!(drop_for(12), 3400, "30% busy cuts 15%");
        assert_eq!(drop_for(16), 3200, "40% busy cuts 20%");
        assert_eq!(drop_for(40), 3000, "100% busy cuts MAX_DROP");
    }

    #[test]
    fn a_mild_backlog_lowers_the_rate_only_twice_in_a_row() {
        let mild = 4;
        let mut c = Controller::new(125, 8000, 4000);
        assert_eq!(verdict(&mut c, mild), None, "one mild busy verdict");
        assert_eq!(c.take_window_end().map(|w| w.verdict), Some(Verdict::Busy));
        let ch = verdict(&mut c, mild).unwrap();
        assert_eq!((ch.from_hz, ch.to_hz), (4000, 3600), "MIN_DROP");
        assert_eq!((ch.busy, ch.active), (mild, VERDICT_SAMPLES));

        let mut c = Controller::new(125, 8000, 4000);
        assert_eq!(verdict(&mut c, mild), None);
        assert_eq!(verdict(&mut c, 2), None, "a mixed verdict breaks the run");
        assert_eq!(verdict(&mut c, mild), None);
        assert_eq!(c.current_hz(), 4000);
    }

    #[test]
    fn clean_verdicts_raise_the_rate_to_max_in_small_steps() {
        let mut c = Controller::new(250, 8000, 1000);
        let mut prev = 1000;
        let mut steps = 0;
        while c.current_hz() < 8000 {
            let ch = verdict(&mut c, 0).expect("every clean verdict raises");
            assert_eq!(ch.from_hz, prev);
            assert!(
                f64::from(ch.to_hz) <= f64::from(ch.from_hz) * (1.0 + RAISE) + 1.0,
                "{} -> {}",
                ch.from_hz,
                ch.to_hz
            );
            prev = ch.to_hz;
            steps += 1;
            assert!(steps < 40);
        }
        assert_eq!(steps, 22);
        assert_eq!(verdict(&mut c, 0), None, "stays at max");
        assert_eq!(c.current_hz(), 8000);
        assert_eq!(c.current_us(), 125);
    }

    #[test]
    fn after_a_drop_it_waits_and_stays_below_the_busy_rate() {
        let mut c = Controller::new(125, 8000, 4000);
        assert_eq!(verdict(&mut c, STRONG).unwrap().to_hz, 3000);
        for i in 1..CLEAN_AFTER_DROP {
            assert_eq!(verdict(&mut c, 0), None, "clean verdict {i} after the drop");
        }
        assert_eq!(verdict(&mut c, 0).unwrap().to_hz, 3300);
        assert_eq!(verdict(&mut c, 0).unwrap().to_hz, 3600, "capped at 90%");
        let mut left = CEILING_VERDICTS - CLEAN_AFTER_DROP - 2;
        while left > 0 {
            assert_eq!(
                verdict(&mut c, 0),
                None,
                "{left} verdicts under the ceiling"
            );
            left -= 1;
        }
        assert_eq!(verdict(&mut c, 0).unwrap().to_hz, 3960, "ceiling lifted");
    }

    #[test]
    fn no_motion_and_unreadable_samples_change_nothing() {
        let mut c = Controller::new(250, 8000, 1000);
        for _ in 0..10_000 {
            assert_eq!(c.tick(false, Some(52)), None);
            assert_eq!(c.tick(true, None), None);
        }
        assert_eq!(c.take_window_end(), None);
        assert_eq!(c.current_hz(), 1000);
    }

    #[test]
    fn too_few_samples_take_no_verdict() {
        let mut c = Controller::new(250, 8000, 1000);
        // The journal case: a few busy samples among few moving ones.
        for i in 0..VERDICT_SAMPLES - 1 {
            assert_eq!(c.tick(true, Some(if i < 2 { 52 } else { 0 })), None);
            assert_eq!(c.take_window_end(), None);
        }
        let ch = c.tick(true, Some(0));
        assert_eq!(ch, None, "2 of 40 is mixed");
        assert_eq!(
            c.take_window_end().map(|w| (w.verdict, w.busy, w.active)),
            Some((Verdict::Mixed, 2, VERDICT_SAMPLES))
        );
    }

    #[test]
    fn steady_motion_is_judged_more_often_than_sparse_motion() {
        let gaps = |every: u32| {
            let mut c = Controller::new(250, 8000, 1000);
            let mut at = Vec::new();
            for t in 0..2000 {
                c.tick(t % every == 0, Some(0));
                if c.take_window_end().is_some() {
                    at.push(t);
                }
            }
            at.windows(2).map(|w| w[1] - w[0]).max().unwrap()
        };
        assert_eq!(gaps(1), VERDICT_SAMPLES);
        assert_eq!(gaps(4), VERDICT_SAMPLES * 4);
    }

    #[test]
    fn a_single_rate_range_never_moves() {
        let mut c = Controller::new(500, 500, 500);
        for _ in 0..4 {
            assert_eq!(verdict(&mut c, STRONG), None);
        }
        for _ in 0..30 {
            assert_eq!(verdict(&mut c, 0), None);
        }
        assert_eq!(c.current_hz(), 500);
    }

    #[test]
    fn each_verdict_is_reported_once() {
        let mut c = Controller::new(125, 1000, 500);
        assert_eq!(c.take_window_end(), None);
        for (busy, v) in [(4, Verdict::Busy), (0, Verdict::Clean), (3, Verdict::Mixed)] {
            verdict(&mut c, busy);
            assert_eq!(
                c.take_window_end(),
                Some(WindowEnd {
                    verdict: v,
                    busy,
                    active: VERDICT_SAMPLES,
                    ticks: VERDICT_SAMPLES
                })
            );
            assert_eq!(c.take_window_end(), None);
        }
    }

    /// A verdict over `samples`, each true when it saw a backlog.
    fn judged(c: &mut Controller, samples: impl IntoIterator<Item = bool>) -> WindowEnd {
        c.take_window_end();
        for b in samples {
            c.tick(true, Some(if b { 16 } else { 0 }));
        }
        c.take_window_end().expect("a verdict")
    }

    #[test]
    fn a_backlog_caught_by_one_sample_alone_is_not_busy() {
        // One sample in ten catches an event in flight: clean, not mixed.
        let mut c = Controller::new(250, 8000, 1000);
        let w = judged(&mut c, (0..VERDICT_SAMPLES).map(|i| i % 10 == 3));
        assert_eq!((w.verdict, w.busy), (Verdict::Clean, 0));
        assert_eq!(c.current_hz(), 1100, "clean raises");
    }

    #[test]
    fn a_backlog_seen_twice_in_a_row_counts_both_samples() {
        let mut c = Controller::new(250, 8000, 1000);
        // Runs of 2, 3 and 1 busy samples: 5 counted.
        let runs = [5, 6, 20, 21, 22, 30];
        let w = judged(&mut c, (0..VERDICT_SAMPLES).map(|i| runs.contains(&i)));
        assert_eq!((w.verdict, w.busy), (Verdict::Busy, 5));
        // A run that starts on the last sample of a verdict counts in the next.
        let mut c = Controller::new(250, 8000, 1000);
        let w = judged(&mut c, (0..VERDICT_SAMPLES).map(|i| i == 39));
        assert_eq!(w.busy, 0);
        let w = judged(&mut c, (0..VERDICT_SAMPLES).map(|i| i == 0));
        assert_eq!(w.busy, 2);
    }

    #[test]
    fn a_pause_or_an_unreadable_sample_ends_a_run() {
        let mut c = Controller::new(250, 8000, 1000);
        c.take_window_end();
        c.tick(true, Some(16));
        c.tick(false, Some(16));
        c.tick(true, Some(16));
        c.tick(true, None);
        c.tick(true, Some(16));
        for _ in 3..VERDICT_SAMPLES {
            c.tick(true, Some(0));
        }
        let w = c.take_window_end().unwrap();
        assert_eq!(
            (w.verdict, w.busy, w.active),
            (Verdict::Clean, 0, VERDICT_SAMPLES)
        );
    }

    #[test]
    fn rate_changes_are_logged_at_most_every_few_seconds() {
        let t0 = Instant::now();
        let ch = |from_hz, to_hz| Change {
            from_hz,
            to_hz,
            busy: 0,
            active: 40,
        };
        let mut log = RateLog::default();
        assert_eq!(log.flush(t0), None);
        assert_eq!(
            log.changed(&ch(1000, 1100), t0).as_deref(),
            Some("polling rate 1000Hz -> 1100Hz (backlog in 0/40 moving samples)")
        );
        let s = Duration::from_secs(1);
        assert_eq!(log.changed(&ch(1100, 1210), t0 + s), None);
        assert_eq!(log.changed(&ch(1210, 1089), t0 + s * 2), None);
        assert_eq!(log.flush(t0 + RATE_LOG_EVERY - s), None);
        assert_eq!(
            log.flush(t0 + RATE_LOG_EVERY).as_deref(),
            Some(
                "polling rate 1100Hz -> 1089Hz in 2 changes between 1089Hz and 1210Hz \
                 (last: backlog in 0/40 moving samples)"
            )
        );
        assert_eq!(log.flush(t0 + RATE_LOG_EVERY * 3), None, "nothing left");
        assert!(
            log.changed(&ch(1089, 1198), t0 + RATE_LOG_EVERY * 3)
                .is_some(),
            "after a quiet spell a change is logged at once"
        );
    }

    #[test]
    fn a_resting_cursor_is_sampled_seldom_until_it_moves() {
        let mut p = Pace::default();
        assert_eq!(p.wait(), TICK);
        assert!(p.sampled(true));
        for i in 1..IDLE_AFTER {
            assert!(!p.sampled(false));
            assert_eq!(p.wait(), TICK, "still {i}");
        }
        assert!(!p.sampled(false));
        assert_eq!(p.wait(), IDLE_TICK);
        assert!(!p.sampled(false));
        assert_eq!(p.wait(), IDLE_TICK);
        // The sample after an idle wait spans it: not a moving sample, but
        // the next one is a `TICK` later and counts.
        assert!(!p.sampled(true));
        assert_eq!(p.wait(), TICK);
        assert!(p.sampled(true));
        assert_eq!(p.wait(), TICK);
        // A pause shorter than `IDLE_AFTER` samples keeps the pace.
        for _ in 1..IDLE_AFTER {
            p.sampled(false);
        }
        assert!(p.sampled(true));
        assert_eq!(p.wait(), TICK);
    }

    #[test]
    fn rediscovery_waits_after_a_failed_lookup() {
        let t0 = Instant::now();
        let mut r = Rediscover::default();
        assert!(r.due(t0));
        r.started(t0);
        assert!(!r.due(t0 + TICK));
        assert!(!r.due(t0 + REDISCOVER - TICK));
        assert!(r.due(t0 + REDISCOVER));
    }

    #[test]
    fn a_lost_socket_is_looked_up_again_once_at_once() {
        let t0 = Instant::now();
        let mut r = Rediscover::default();
        r.started(t0);
        r.read_ok();
        r.read_failed();
        let t1 = t0 + TICK;
        assert!(r.due(t1), "the next tick looks again");
        r.started(t1);
        // The new socket cannot be read either: wait out the delay.
        r.read_failed();
        assert!(!r.due(t1 + TICK));
        assert!(!r.due(t1 + REDISCOVER - TICK));
        assert!(r.due(t1 + REDISCOVER));
        r.started(t1 + REDISCOVER);
        r.read_failed();
        assert!(
            r.due(t1 + REDISCOVER + TICK),
            "a fresh lookup may retry once"
        );
        // After a successful read a later loss retries at once again.
        r.started(t1 + REDISCOVER + TICK);
        r.read_ok();
        r.read_failed();
        assert!(r.due(t1 + REDISCOVER + TICK * 2));
    }
}
