//! Keeps only the newest absolute move per tick.
//!
//! Moves are absolute, so dropping the ones in between still lands the
//! cursor on the right spot. While moves keep coming they go out on a fixed
//! clock: each tick is the previous tick plus the interval, not the moment
//! the last move happened to leave, so the client sees evenly spaced moves.
//! A move that arrives after a tick passed with nothing to send goes out at
//! once and starts a new clock from there, so a fresh move is never delayed.
//! A tick that is late by more than a whole interval restarts the clock from
//! now instead of firing a run of catch-up ticks. Any other message first
//! releases the waiting move so that clicks and keys happen at the position
//! the user saw.

use std::time::{Duration, Instant};

#[derive(Default)]
pub struct Coalescer {
    pending: Option<Vec<u8>>,
    /// Next tick; `None` while idle.
    due: Option<Instant>,
    pub received: u64,
    pub sent: u64,
}

impl Coalescer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Stores a move; it replaces any move still waiting.
    pub fn on_move(&mut self, frame: Vec<u8>, now: Instant) {
        self.received += 1;
        if self.pending.is_none() && self.due.is_some_and(|d| d <= now) {
            self.due = None;
        }
        self.pending = Some(frame);
    }

    /// Releases the waiting move regardless of timing. The clock is kept.
    pub fn flush(&mut self) -> Option<Vec<u8>> {
        let frame = self.pending.take()?;
        self.sent += 1;
        Some(frame)
    }

    /// Whether a move is waiting and its tick has come.
    pub fn is_due(&self, now: Instant) -> bool {
        self.pending.is_some() && self.due.is_none_or(|d| d <= now)
    }

    /// Releases the waiting move if its tick has come.
    pub fn on_tick(&mut self, now: Instant, interval: Duration) -> Option<Vec<u8>> {
        if !self.is_due(now) {
            return None;
        }
        self.advance(now, interval);
        self.flush()
    }

    /// Keeps the waiting move past a due tick, for a client that has not
    /// read what it got. It is looked at again on the next tick.
    pub fn hold(&mut self, now: Instant, interval: Duration) {
        if self.is_due(now) {
            self.advance(now, interval);
        }
    }

    fn advance(&mut self, now: Instant, interval: Duration) {
        let next = match self.due {
            Some(d) => d + interval,
            None => now + interval,
        };
        self.due = Some(if next <= now { now + interval } else { next });
    }

    /// The tick the clock is on, `None` while idle. Unlike `deadline` it
    /// may lie in the past, which tells how late a due move is.
    pub fn tick_at(&self) -> Option<Instant> {
        self.due
    }

    /// When the waiting move becomes due, if there is one. A move that may
    /// go out right away reports `now`.
    pub fn deadline(&self, now: Instant) -> Option<Instant> {
        self.pending.as_ref()?;
        Some(self.due.map_or(now, |d| d.max(now)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::abs_move;

    const IV: Duration = Duration::from_millis(4);

    fn ms(t0: Instant, x: f64) -> Instant {
        t0 + Duration::from_secs_f64(x / 1000.0)
    }

    #[test]
    fn first_move_goes_out_immediately() {
        let mut c = Coalescer::new();
        let t0 = Instant::now();
        c.on_move(abs_move(1, 1), t0);
        assert_eq!(c.deadline(t0), Some(t0));
        assert_eq!(c.on_tick(t0, IV), Some(abs_move(1, 1)));
    }

    #[test]
    fn burst_collapses_to_newest() {
        let mut c = Coalescer::new();
        let t0 = Instant::now();
        c.on_move(abs_move(0, 0), t0);
        c.on_tick(t0, IV).unwrap();
        for i in 1..=50 {
            c.on_move(abs_move(i, i), ms(t0, 1.0));
        }
        assert_eq!(c.on_tick(ms(t0, 2.0), IV), None);
        assert_eq!(c.deadline(ms(t0, 2.0)), Some(t0 + IV));
        assert_eq!(c.on_tick(t0 + IV, IV), Some(abs_move(50, 50)));
        assert_eq!((c.received, c.sent), (51, 2));
    }

    #[test]
    fn ticks_stay_on_the_clock_when_woken_late() {
        let mut c = Coalescer::new();
        let t0 = Instant::now();
        c.on_move(abs_move(0, 0), t0);
        c.on_tick(t0, IV).unwrap();
        // Woken 0.7 ms after every other tick: the ticks are still
        // t0 + k * 4 ms, not the last send + 4 ms.
        for k in 1..=6 {
            let tick = 4.0 * k as f64;
            c.on_move(abs_move(k, k), ms(t0, tick - 1.0));
            assert_eq!(c.deadline(ms(t0, tick - 1.0)), Some(ms(t0, tick)));
            assert_eq!(c.on_tick(ms(t0, tick - 0.05), IV), None);
            let woke = if k % 2 == 1 { tick + 0.7 } else { tick };
            assert!(c.on_tick(ms(t0, woke), IV).is_some(), "tick {k}");
        }
    }

    #[test]
    fn a_tick_late_by_more_than_an_interval_restarts_the_clock() {
        let mut c = Coalescer::new();
        let t0 = Instant::now();
        c.on_move(abs_move(0, 0), t0);
        c.on_tick(t0, IV).unwrap();
        c.on_move(abs_move(1, 1), ms(t0, 1.0));
        let late = ms(t0, 9.0);
        assert!(c.on_tick(late, IV).is_some());
        c.on_move(abs_move(2, 2), ms(t0, 9.5));
        assert_eq!(c.deadline(ms(t0, 9.5)), Some(late + IV));
    }

    #[test]
    fn a_move_after_an_empty_tick_goes_out_at_once_and_starts_a_new_clock() {
        let mut c = Coalescer::new();
        let t0 = Instant::now();
        c.on_move(abs_move(0, 0), t0);
        c.on_tick(t0, IV).unwrap();
        let back = ms(t0, 5.5);
        c.on_move(abs_move(1, 1), back);
        assert_eq!(c.on_tick(back, IV), Some(abs_move(1, 1)));
        c.on_move(abs_move(2, 2), ms(t0, 6.0));
        assert_eq!(c.deadline(ms(t0, 6.0)), Some(back + IV));
    }

    #[test]
    fn a_move_before_the_tick_waits_for_it() {
        let mut c = Coalescer::new();
        let t0 = Instant::now();
        c.on_move(abs_move(0, 0), t0);
        c.on_tick(t0, IV).unwrap();
        c.on_move(abs_move(1, 1), ms(t0, 3.9));
        assert_eq!(c.on_tick(ms(t0, 3.9), IV), None);
        assert_eq!(c.deadline(ms(t0, 3.9)), Some(t0 + IV));
    }

    #[test]
    fn a_new_interval_applies_from_the_next_tick() {
        let mut c = Coalescer::new();
        let t0 = Instant::now();
        c.on_move(abs_move(0, 0), t0);
        c.on_tick(t0, IV).unwrap();
        c.on_move(abs_move(1, 1), ms(t0, 1.0));
        let short = Duration::from_millis(1);
        assert_eq!(c.on_tick(ms(t0, 2.0), short), None);
        assert!(c.on_tick(t0 + IV, short).is_some());
        c.on_move(abs_move(2, 2), ms(t0, 4.5));
        assert_eq!(c.deadline(ms(t0, 4.5)), Some(ms(t0, 5.0)));
    }

    #[test]
    fn hold_keeps_the_move_and_moves_the_tick() {
        let mut c = Coalescer::new();
        let t0 = Instant::now();
        c.on_move(abs_move(0, 0), t0);
        c.hold(t0, IV);
        assert_eq!(c.sent, 0);
        assert_eq!(c.deadline(t0), Some(t0 + IV));
        c.on_move(abs_move(1, 1), ms(t0, 1.0));
        c.hold(ms(t0, 2.0), IV);
        assert_eq!(c.deadline(t0), Some(t0 + IV), "hold before the tick");
        c.hold(t0 + IV, IV);
        assert_eq!(c.deadline(t0), Some(ms(t0, 8.0)));
        assert_eq!(c.on_tick(ms(t0, 8.0), IV), Some(abs_move(1, 1)));
        assert_eq!((c.received, c.sent), (2, 1));
    }

    #[test]
    fn flush_releases_before_the_tick() {
        let mut c = Coalescer::new();
        let t0 = Instant::now();
        c.on_move(abs_move(0, 0), t0);
        c.on_tick(t0, IV).unwrap();
        c.on_move(abs_move(9, 9), ms(t0, 1.0));
        assert_eq!(c.flush(), Some(abs_move(9, 9)));
        assert_eq!(c.flush(), None);
        c.on_move(abs_move(10, 10), ms(t0, 2.0));
        assert_eq!(
            c.deadline(ms(t0, 2.0)),
            Some(t0 + IV),
            "flush keeps the clock"
        );
    }

    #[test]
    fn tick_at_shows_a_passed_tick() {
        let mut c = Coalescer::new();
        let t0 = Instant::now();
        assert_eq!(c.tick_at(), None);
        c.on_move(abs_move(0, 0), t0);
        assert_eq!(c.tick_at(), None, "a fresh move has no tick");
        c.on_tick(t0, IV).unwrap();
        c.on_move(abs_move(1, 1), ms(t0, 1.0));
        let late = ms(t0, 4.3);
        assert_eq!(c.tick_at(), Some(t0 + IV));
        assert_eq!(c.deadline(late), Some(late), "deadline hides the lateness");
    }

    #[test]
    fn no_deadline_without_pending() {
        let c = Coalescer::new();
        assert_eq!(c.deadline(Instant::now()), None);
    }
}
