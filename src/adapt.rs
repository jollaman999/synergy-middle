//! Adjusts the move interval to what the desktop keeps up with.
//!
//! The Synergy client hands cursor moves to the display server over a unix
//! socket: the libei socket on Wayland, the X connection on X11. When the
//! display server falls behind, unread bytes pile up on its end of that
//! socket. `detect` finds that socket from the connection to our listen
//! port; after that the queue (Recv-Q) is read through NETLINK_SOCK_DIAG,
//! which needs no extra privileges.
//!
//! A changing rate is itself visible as uneven motion, so the rate moves
//! rarely and in fixed steps (`config::RATES_HZ`): the backlog is sampled
//! every `TICK`, a verdict is taken once per `WINDOW` from the samples taken
//! while the cursor was moving, the rate drops one step after
//! `BUSY_WINDOWS_DOWN` busy verdicts in a row, rises one step after
//! `CLEAN_WINDOWS_UP` clean verdicts in a row, and then holds for `HOLD`.
//!
//! One thread owns the rate. In fixed mode it only stores the rate it is
//! given and waits for the next `Command`.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::config::{RATES_HZ, interval_us};
use crate::detect::{self, Signal};
use crate::diag::SockDiag;
use crate::trace::{Event, TRACE};

/// How often the backlog is sampled.
pub const TICK: Duration = Duration::from_millis(100);
/// Samples per verdict.
pub const WINDOW_TICKS: u32 = 50;
/// How often a verdict is taken.
pub const WINDOW: Duration = Duration::from_millis(TICK.as_millis() as u64 * WINDOW_TICKS as u64);
/// A window counts only if the cursor moved in at least this many samples.
pub const MIN_ACTIVE_TICKS: u32 = 30;
/// `MIN_ACTIVE_TICKS` as time.
pub const MIN_ACTIVE: Duration =
    Duration::from_millis(TICK.as_millis() as u64 * MIN_ACTIVE_TICKS as u64);
/// A window is busy when this share of its moving samples saw a backlog.
pub const DOWN_RATIO: f64 = 0.10;
/// Step down after this many busy windows in a row.
pub const BUSY_WINDOWS_DOWN: u32 = 2;
/// Step up after this many windows in a row without any backlog.
pub const CLEAN_WINDOWS_UP: u32 = 3;
/// After a change the rate stays put for this long.
pub const HOLD: Duration = Duration::from_secs(30);
const HOLD_TICKS: u32 = (HOLD.as_millis() / TICK.as_millis()) as u32;
/// How long to wait before looking for the client and display server again.
pub const REDISCOVER: Duration = Duration::from_secs(10);
const LOG_EVERY: Duration = Duration::from_secs(60);

#[derive(Debug, PartialEq, Eq)]
pub struct Change {
    pub from_hz: u32,
    pub to_hz: u32,
    pub busy: u32,
    pub active: u32,
}

/// What a window of samples was taken for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Fewer than `MIN_ACTIVE_TICKS` moving samples: no verdict.
    Idle,
    /// At least `DOWN_RATIO` of the moving samples saw a backlog.
    Busy,
    /// No moving sample saw a backlog.
    Clean,
    /// Some backlog, below `DOWN_RATIO`.
    Mixed,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Idle => "idle",
            Verdict::Busy => "busy",
            Verdict::Clean => "clean",
            Verdict::Mixed => "mixed",
        }
    }
}

/// A finished window: its verdict and counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowEnd {
    pub verdict: Verdict,
    pub busy: u32,
    pub active: u32,
}

pub struct Controller {
    /// Rates in Hz, lowest first.
    levels: Vec<u32>,
    idx: usize,
    ticks: u32,
    active: u32,
    busy: u32,
    busy_windows: u32,
    clean_windows: u32,
    /// Ticks left before the rate may change again.
    hold: u32,
    ended: Option<WindowEnd>,
}

impl Controller {
    /// Uses the rates in `RATES_HZ` within `min_hz..=max_hz` and starts at
    /// the one closest to `start_hz`.
    pub fn new(min_hz: u32, max_hz: u32, start_hz: u32) -> Self {
        let mut levels: Vec<u32> = RATES_HZ
            .iter()
            .copied()
            .filter(|l| (min_hz..=max_hz).contains(l))
            .collect();
        if levels.is_empty() {
            levels.push(start_hz.clamp(min_hz.min(max_hz), max_hz.max(min_hz)));
        }
        let idx = (0..levels.len())
            .min_by_key(|&i| levels[i].abs_diff(start_hz))
            .unwrap_or(0);
        Self {
            levels,
            idx,
            ticks: 0,
            active: 0,
            busy: 0,
            busy_windows: 0,
            clean_windows: 0,
            hold: 0,
            ended: None,
        }
    }

    pub fn current_hz(&self) -> u32 {
        self.levels[self.idx]
    }

    pub fn current_us(&self) -> u64 {
        interval_us(self.current_hz())
    }

    /// Feeds one sample. `moving` says whether cursor moves arrived since
    /// the last tick; `backlog` is `None` when it could not be read.
    /// Returns the change made at the end of a window, if any.
    pub fn tick(&mut self, moving: bool, backlog: Option<u64>) -> Option<Change> {
        self.ticks += 1;
        self.hold = self.hold.saturating_sub(1);
        if moving && let Some(b) = backlog {
            self.active += 1;
            if b > 0 {
                self.busy += 1;
            }
        }
        if self.ticks < WINDOW_TICKS {
            return None;
        }
        let (active, busy) = (self.active, self.busy);
        (self.ticks, self.active, self.busy) = (0, 0, 0);
        let verdict = if active < MIN_ACTIVE_TICKS {
            Verdict::Idle
        } else if busy as f64 >= active as f64 * DOWN_RATIO {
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
        });
        if verdict == Verdict::Idle {
            return None;
        }

        let from_hz = self.current_hz();
        let free = self.hold == 0;
        if verdict == Verdict::Busy {
            self.clean_windows = 0;
            self.busy_windows += 1;
            if free && self.busy_windows >= BUSY_WINDOWS_DOWN {
                self.idx = self.idx.saturating_sub(1);
            }
        } else if verdict == Verdict::Clean {
            self.busy_windows = 0;
            self.clean_windows += 1;
            if free && self.clean_windows >= CLEAN_WINDOWS_UP && self.idx + 1 < self.levels.len() {
                self.idx += 1;
            }
        } else {
            (self.busy_windows, self.clean_windows) = (0, 0);
        }
        let to_hz = self.current_hz();
        if to_hz == from_hz {
            return None;
        }
        (self.busy_windows, self.clean_windows) = (0, 0);
        self.hold = HOLD_TICKS;
        Some(Change {
            from_hz,
            to_hz,
            busy,
            active,
        })
    }

    /// The window that ended on the last `tick`, once.
    pub fn take_window_end(&mut self) -> Option<WindowEnd> {
        self.ended.take()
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

pub struct Probe {
    listen: SocketAddr,
    inodes: Vec<u32>,
    schedule: Rediscover,
    found: Option<Result<Signal, String>>,
    diag: Option<SockDiag>,
    shown: SharedSignal,
}

impl Probe {
    /// Watches the client connected to `listen`.
    pub fn new(listen: SocketAddr) -> Self {
        Self::showing(listen, SharedSignal::default())
    }

    /// Like `new`, and keeps `shown` set to the signal found last.
    pub fn showing(listen: SocketAddr, shown: SharedSignal) -> Self {
        Self {
            listen,
            inodes: Vec::new(),
            schedule: Rediscover::default(),
            found: None,
            diag: None,
            shown,
        }
    }

    fn discover(&mut self) {
        let found = detect::detect(self.listen);
        if self.found.as_ref() != Some(&found) {
            match &found {
                Ok(s) => eprintln!("adaptive signal: {s}"),
                Err(why) => eprintln!("adaptive signal: none ({why})"),
            }
            let text = found.as_ref().ok().map(|s| s.to_string());
            *self.shown.lock().unwrap_or_else(|e| e.into_inner()) = text;
        }
        self.inodes = found.as_ref().map(|s| s.inodes.clone()).unwrap_or_default();
        self.found = Some(found);
    }

    pub fn sample(&mut self) -> Option<u64> {
        let now = Instant::now();
        if self.inodes.is_empty() && self.schedule.due(now) {
            self.schedule.started(now);
            self.discover();
        }
        if self.inodes.is_empty() {
            return None;
        }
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
}

impl Rates {
    pub fn send(&self, command: Command) {
        let _ = self.commands.send(command);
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
    let _ = commands.send(first);
    thread::spawn(move || {
        let mut listen = listen;
        let mut running: Option<(Controller, Probe)> = None;
        let mut next_tick = Instant::now() + TICK;
        let mut next_log = Instant::now() + LOG_EVERY;
        let mut last_moves = moves_in.load(Ordering::Relaxed);
        let mut sum = Summary::default();
        loop {
            let command = if running.is_some() {
                rx.recv_timeout(next_tick.saturating_duration_since(Instant::now()))
            } else {
                rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
            };
            match command {
                Ok(Command::Adaptive(ctl)) => {
                    let from = interval_us.swap(ctl.current_us(), Ordering::Relaxed);
                    trace_rate(from, ctl.current_hz(), "adaptive-start");
                    let probe = match running.take() {
                        Some((_, probe)) => probe,
                        None => Probe::showing(listen, Arc::clone(&shown)),
                    };
                    running = Some((ctl, probe));
                    let now = Instant::now();
                    (next_tick, next_log) = (now + TICK, now + LOG_EVERY);
                    last_moves = moves_in.load(Ordering::Relaxed);
                    sum = Summary::default();
                    continue;
                }
                Ok(Command::Fixed(hz)) => {
                    let from = interval_us.swap(crate::config::interval_us(hz), Ordering::Relaxed);
                    trace_rate(from, hz, "fixed");
                    running = None;
                    *shown.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    continue;
                }
                Ok(Command::Listen(addr)) => {
                    listen = addr;
                    if let Some((_, probe)) = running.as_mut() {
                        *shown.lock().unwrap_or_else(|e| e.into_inner()) = None;
                        *probe = Probe::showing(listen, Arc::clone(&shown));
                    }
                    continue;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            let Some((ctl, probe)) = running.as_mut() else {
                continue;
            };
            next_tick += TICK;
            let now = Instant::now();
            if next_tick < now {
                next_tick = now + TICK;
            }

            let backlog = probe.sample();
            let moves = moves_in.load(Ordering::Relaxed);
            let moving = moves != last_moves;
            last_moves = moves;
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
            if let Some(c) = change {
                interval_us.store(ctl.current_us(), Ordering::Relaxed);
                TRACE.record(
                    Instant::now(),
                    Event::Rate {
                        from_hz: c.from_hz,
                        to_hz: c.to_hz,
                        reason: "adaptive",
                    },
                );
                eprintln!(
                    "polling rate {}Hz -> {}Hz (backlog in {}/{} moving samples)",
                    c.from_hz, c.to_hz, c.busy, c.active
                );
            }

            sum.ticks += 1;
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
            if Instant::now() >= next_log {
                eprintln!(
                    "adapt last {}s: polling rate {}Hz, backlog in {}/{} moving samples max {}B, unreadable {}/{}",
                    LOG_EVERY.as_secs(),
                    ctl.current_hz(),
                    sum.busy,
                    sum.active,
                    sum.max_backlog,
                    sum.blind,
                    sum.ticks
                );
                sum = Summary::default();
                next_log += LOG_EVERY;
            }
        }
    });
    Rates { commands, signal }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeds one full window; `busy` of the moving ticks see a backlog.
    fn window(c: &mut Controller, moving: u32, busy: u32) -> Option<Change> {
        let mut last = None;
        for i in 0..WINDOW_TICKS {
            let mv = i < moving;
            let b = if mv && i < busy { 52 } else { 0 };
            last = c.tick(mv, Some(b));
        }
        last
    }

    #[test]
    fn starts_at_closest_step_within_bounds() {
        assert_eq!(Controller::new(125, 1000, 250).current_hz(), 250);
        assert_eq!(Controller::new(125, 1000, 250).current_us(), 4000);
        assert_eq!(Controller::new(125, 1000, 300).current_hz(), 250);
        assert_eq!(Controller::new(500, 2000, 8000).current_hz(), 2000);
        assert_eq!(Controller::new(125, 8000, 8000).current_us(), 125);
    }

    /// Windows the rate stays put after a change.
    const HOLD_WINDOWS: u32 = HOLD_TICKS / WINDOW_TICKS;

    #[test]
    fn hold_is_six_windows() {
        assert_eq!(HOLD_WINDOWS, 6);
        assert_eq!(WINDOW, Duration::from_secs(5));
        assert_eq!(MIN_ACTIVE, Duration::from_secs(3));
    }

    #[test]
    fn steps_down_after_two_busy_windows_in_a_row() {
        let mut c = Controller::new(125, 1000, 500);
        assert_eq!(window(&mut c, 40, 4), None, "one busy window is not enough");
        let change = window(&mut c, 40, 4).unwrap();
        assert_eq!(
            change,
            Change {
                from_hz: 500,
                to_hz: 250,
                busy: 4,
                active: 40
            }
        );
        assert_eq!(c.current_us(), 4000);
    }

    #[test]
    fn a_clean_or_mixed_window_breaks_the_busy_run() {
        for between in [0, 3] {
            let mut c = Controller::new(125, 1000, 500);
            assert_eq!(window(&mut c, 40, 40), None);
            assert_eq!(window(&mut c, 40, between), None);
            assert_eq!(window(&mut c, 40, 40), None);
            assert_eq!(c.current_hz(), 500, "between {between}");
            assert!(window(&mut c, 40, 40).is_some());
        }
        // An idle window is no verdict and keeps the run.
        let mut c = Controller::new(125, 1000, 500);
        window(&mut c, 40, 40);
        window(&mut c, 5, 5);
        assert!(window(&mut c, 40, 40).is_some());
    }

    #[test]
    fn needs_thirty_moving_samples() {
        let mut c = Controller::new(125, 1000, 500);
        for _ in 0..4 {
            assert_eq!(window(&mut c, MIN_ACTIVE_TICKS - 1, 29), None);
        }
        // The journal case: 2 busy samples out of 11 moving ones.
        for _ in 0..4 {
            assert_eq!(window(&mut c, 11, 2), None);
        }
        assert_eq!(window(&mut c, MIN_ACTIVE_TICKS, 3), None);
        assert!(window(&mut c, MIN_ACTIVE_TICKS, 3).is_some());
    }

    #[test]
    fn holds_thirty_seconds_after_a_change() {
        let mut c = Controller::new(125, 1000, 1000);
        window(&mut c, 40, 40);
        assert_eq!(window(&mut c, 40, 40).unwrap().to_hz, 500);
        for i in 1..HOLD_WINDOWS {
            assert_eq!(window(&mut c, 40, 40), None, "window {i} after the change");
        }
        assert_eq!(window(&mut c, 40, 40).unwrap().to_hz, 250);

        let mut c = Controller::new(125, 1000, 500);
        window(&mut c, 40, 40);
        window(&mut c, 40, 40);
        for i in 1..HOLD_WINDOWS {
            assert_eq!(window(&mut c, 40, 0), None, "window {i} after the change");
        }
        let change = window(&mut c, 40, 0).unwrap();
        assert_eq!((change.from_hz, change.to_hz), (250, 500));
    }

    #[test]
    fn steps_up_only_after_three_clean_windows() {
        let mut c = Controller::new(125, 1000, 250);
        assert_eq!(window(&mut c, 40, 0), None);
        assert_eq!(window(&mut c, 40, 0), None);
        assert_eq!(
            window(&mut c, 40, 1),
            None,
            "one stray sample resets the run"
        );
        window(&mut c, 40, 0);
        window(&mut c, 40, 0);
        assert_eq!(c.current_hz(), 250);
        let change = window(&mut c, 40, 0).unwrap();
        assert_eq!((change.from_hz, change.to_hz), (250, 500));
        assert_eq!(c.current_us(), 2000);
    }

    #[test]
    fn idle_and_unreadable_windows_change_nothing() {
        let mut c = Controller::new(125, 1000, 250);
        for _ in 0..5 {
            assert_eq!(window(&mut c, MIN_ACTIVE_TICKS - 1, 20), None);
        }
        for _ in 0..WINDOW_TICKS * 3 {
            c.tick(true, None);
        }
        assert_eq!(c.current_hz(), 250);
    }

    #[test]
    fn stays_within_bounds() {
        let mut c = Controller::new(125, 1000, 125);
        for _ in 0..4 {
            assert_eq!(window(&mut c, 50, 50), None);
        }
        assert_eq!(c.current_hz(), 125);
        let mut c = Controller::new(125, 1000, 1000);
        for _ in 0..6 {
            assert_eq!(window(&mut c, 50, 0), None);
        }
        assert_eq!(c.current_hz(), 1000);
    }

    #[test]
    fn a_single_step_range_never_moves() {
        let mut c = Controller::new(500, 500, 500);
        for _ in 0..4 {
            assert_eq!(window(&mut c, 50, 50), None);
        }
        for _ in 0..6 {
            assert_eq!(window(&mut c, 50, 0), None);
        }
        assert_eq!(c.current_hz(), 500);
    }

    #[test]
    fn each_window_end_is_reported_once_with_its_verdict() {
        let mut c = Controller::new(125, 1000, 500);
        assert_eq!(c.take_window_end(), None);
        let cases = [
            (MIN_ACTIVE_TICKS - 1, 29, Verdict::Idle),
            (40, 4, Verdict::Busy),
            (40, 0, Verdict::Clean),
            (40, 3, Verdict::Mixed),
        ];
        for (moving, busy, verdict) in cases {
            window(&mut c, moving, busy);
            assert_eq!(
                c.take_window_end(),
                Some(WindowEnd {
                    verdict,
                    busy,
                    active: moving
                })
            );
            assert_eq!(c.take_window_end(), None);
        }
        c.tick(true, Some(0));
        assert_eq!(c.take_window_end(), None, "mid-window");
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
