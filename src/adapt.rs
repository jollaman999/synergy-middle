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

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::config::{RATES_HZ, interval_us};
use crate::detect::{self, Signal};
use crate::diag::SockDiag;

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
        if active < MIN_ACTIVE_TICKS {
            return None;
        }

        let from_hz = self.current_hz();
        let free = self.hold == 0;
        if busy as f64 >= active as f64 * DOWN_RATIO {
            self.clean_windows = 0;
            self.busy_windows += 1;
            if free && self.busy_windows >= BUSY_WINDOWS_DOWN {
                self.idx = self.idx.saturating_sub(1);
            }
        } else if busy == 0 {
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

pub struct Probe {
    listen: SocketAddr,
    inodes: Vec<u32>,
    schedule: Rediscover,
    found: Option<Result<Signal, String>>,
    diag: Option<SockDiag>,
}

impl Probe {
    /// Watches the client connected to `listen`.
    pub fn new(listen: SocketAddr) -> Self {
        Self {
            listen,
            inodes: Vec::new(),
            schedule: Rediscover::default(),
            found: None,
            diag: None,
        }
    }

    fn discover(&mut self) {
        let found = detect::detect(self.listen);
        if self.found.as_ref() != Some(&found) {
            match &found {
                Ok(s) => eprintln!("adaptive signal: {s}"),
                Err(why) => eprintln!("adaptive signal: none ({why})"),
            }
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

/// Runs the controller loop on its own thread. `moves_in` counts cursor
/// moves received from the server across all connections.
pub fn spawn(
    interval_us: Arc<AtomicU64>,
    moves_in: Arc<AtomicU64>,
    mut ctl: Controller,
    mut probe: Probe,
) {
    interval_us.store(ctl.current_us(), Ordering::Relaxed);
    thread::spawn(move || {
        let mut next_log = Instant::now() + LOG_EVERY;
        let mut last_moves = moves_in.load(Ordering::Relaxed);
        let (mut ticks, mut active, mut busy, mut blind, mut max_backlog) =
            (0u32, 0u32, 0u32, 0u32, 0u64);
        loop {
            thread::sleep(TICK);
            let backlog = probe.sample();
            let moves = moves_in.load(Ordering::Relaxed);
            let moving = moves != last_moves;
            last_moves = moves;

            if let Some(c) = ctl.tick(moving, backlog) {
                interval_us.store(ctl.current_us(), Ordering::Relaxed);
                eprintln!(
                    "polling rate {}Hz -> {}Hz (backlog in {}/{} moving samples)",
                    c.from_hz, c.to_hz, c.busy, c.active
                );
            }

            ticks += 1;
            match backlog {
                None => blind += 1,
                Some(b) if moving => {
                    active += 1;
                    if b > 0 {
                        busy += 1;
                        max_backlog = max_backlog.max(b);
                    }
                }
                _ => {}
            }
            if Instant::now() >= next_log {
                eprintln!(
                    "adapt last {}s: polling rate {}Hz, backlog in {busy}/{active} moving samples max {max_backlog}B, unreadable {blind}/{ticks}",
                    LOG_EVERY.as_secs(),
                    ctl.current_hz()
                );
                (ticks, active, busy, blind, max_backlog) = (0, 0, 0, 0, 0);
                next_log += LOG_EVERY;
            }
        }
    });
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
