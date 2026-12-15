//! Keeps only the newest absolute move per tick, or with smoothing sends the
//! position read off a timeline of the moves one tick late.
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
//!
//! With smoothing each tick sends the position one interval before the tick
//! on the timeline kept by `resample`, so moves that the network delivered
//! bunched up go out spread over the ticks they belong to. A position equal
//! to the one sent last is not sent again. The ticks go on until the newest
//! move has gone out, at most one tick later than without smoothing. Another
//! message first releases the newest move itself, not a position on the way
//! to it, and the timeline starts over after it.

use std::time::{Duration, Instant};

use crate::frame::abs_move;
use crate::resample::{Pos, Timeline};

#[derive(Default)]
pub struct Coalescer {
    /// The move waiting without smoothing.
    pending: Option<Vec<u8>>,
    /// The moves with smoothing; `None` without.
    smooth: Option<Timeline>,
    /// Next tick; `None` while idle.
    due: Option<Instant>,
    newest: Option<Pos>,
    last_sent: Option<Pos>,
    pub received: u64,
    pub sent: u64,
}

fn pos_of(frame: &[u8]) -> Pos {
    (
        i16::from_be_bytes([frame[8], frame[9]]),
        i16::from_be_bytes([frame[10], frame[11]]),
    )
}

impl Coalescer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Turns smoothing on or off. Off, a move still to be sent waits for
    /// the next tick as the newest move. On, a waiting move goes out on the
    /// next tick and smoothing starts with the next read.
    pub fn set_smoothing(&mut self, on: bool, now: Instant) {
        if on == self.smooth.is_some() {
            return;
        }
        if on {
            let mut t = Timeline::new();
            if let Some(frame) = self.pending.take() {
                t.restart(now, pos_of(&frame), true);
            } else if let Some(pos) = self.newest {
                t.restart(now, pos, false);
            }
            self.smooth = Some(t);
        } else if let Some(t) = self.smooth.take()
            && t.pending()
            && self.newest != self.last_sent
        {
            self.pending = self.newest.map(|(x, y)| abs_move(x, y));
        }
    }

    pub fn smoothing(&self) -> bool {
        self.smooth.is_some()
    }

    fn has_pending(&self) -> bool {
        match &self.smooth {
            Some(t) => t.pending(),
            None => self.pending.is_some(),
        }
    }

    /// Stores a move; without smoothing it replaces any move still
    /// waiting. Moves passed with the same `now` came in one read.
    pub fn on_move(&mut self, frame: Vec<u8>, now: Instant) {
        self.received += 1;
        if !self.has_pending() && self.due.is_some_and(|d| d <= now) {
            self.due = None;
        }
        let pos = pos_of(&frame);
        self.newest = Some(pos);
        match &mut self.smooth {
            Some(t) => t.push(pos, now),
            None => self.pending = Some(frame),
        }
    }

    /// Releases the newest move regardless of timing, unless it was the
    /// last one sent. The clock is kept.
    pub fn flush(&mut self, now: Instant) -> Option<Vec<u8>> {
        let Some(t) = self.smooth.as_mut() else {
            let frame = self.pending.take()?;
            self.last_sent = Some(pos_of(&frame));
            self.sent += 1;
            return Some(frame);
        };
        let pos = self.newest?;
        t.restart(now, pos, false);
        self.send(pos)
    }

    fn send(&mut self, pos: Pos) -> Option<Vec<u8>> {
        if self.last_sent == Some(pos) {
            return None;
        }
        self.last_sent = Some(pos);
        self.sent += 1;
        Some(abs_move(pos.0, pos.1))
    }

    /// Whether a move is waiting and its tick has come.
    pub fn is_due(&self, now: Instant) -> bool {
        self.has_pending() && self.due.is_none_or(|d| d <= now)
    }

    /// Sends what the tick calls for if the tick has come. With smoothing
    /// that may be nothing although the tick passed.
    pub fn on_tick(&mut self, now: Instant, interval: Duration) -> Option<Vec<u8>> {
        if !self.is_due(now) {
            return None;
        }
        let tick = match self.due {
            Some(d) if d + interval > now => d,
            _ => now,
        };
        self.advance(now, interval);
        let Some(t) = self.smooth.as_mut() else {
            return self.flush(now);
        };
        let pos = t.at(tick.checked_sub(interval).unwrap_or(tick))?;
        self.send(pos)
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
        if !self.has_pending() {
            return None;
        }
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
        assert_eq!(c.flush(ms(t0, 1.0)), Some(abs_move(9, 9)));
        assert_eq!(c.flush(ms(t0, 1.0)), None);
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

    /// Runs `c` the way the relay does: each read at its time in
    /// microseconds, then the tick if one is due, waking at the deadline in
    /// between. Returns the x of every move sent and when.
    fn drive(c: &mut Coalescer, iv: Duration, reads: &[(u64, &[i16])]) -> Vec<(u64, i16)> {
        let t0 = Instant::now();
        let mut out = Vec::new();
        let mut next = 0;
        let mut now = t0;
        loop {
            let read_at = reads.get(next).map(|r| t0 + Duration::from_micros(r.0));
            now = match (read_at, c.deadline(now)) {
                (None, None) => return out,
                (Some(r), None) => r,
                (None, Some(d)) => d,
                (Some(r), Some(d)) => r.min(d),
            }
            .max(now);
            if read_at.is_some_and(|r| r <= now) {
                for &x in reads[next].1 {
                    c.on_move(abs_move(x, 0), now);
                }
                next += 1;
            }
            if c.is_due(now)
                && let Some(m) = c.on_tick(now, iv)
            {
                out.push(((now - t0).as_micros() as u64, pos_of(&m).0));
            }
        }
    }

    fn smoothing() -> Coalescer {
        let mut c = Coalescer::new();
        c.set_smoothing(true, Instant::now());
        c
    }

    /// A mouse moving 10 a millisecond whose moves the network delivers
    /// four at a time every 4 ms, relayed at 500 Hz.
    const BUNCHED: [(u64, &[i16]); 4] = [
        (0, &[0]),
        (4000, &[10, 20, 30, 40]),
        (8000, &[50, 60, 70, 80]),
        (12000, &[90, 100, 110, 120]),
    ];

    #[test]
    fn a_bunched_read_goes_out_over_the_following_ticks() {
        let iv = Duration::from_millis(2);
        let sent = drive(&mut smoothing(), iv, &BUNCHED);
        assert_eq!(
            sent,
            [
                (0, 0),
                (4000, 20),
                (6000, 40),
                (8000, 60),
                (10000, 80),
                (12000, 100),
                (14000, 120)
            ]
        );
    }

    #[test]
    fn smoothing_off_sends_the_newest_move_per_tick() {
        let iv = Duration::from_millis(2);
        let sent = drive(&mut Coalescer::new(), iv, &BUNCHED);
        assert_eq!(sent, [(0, 0), (4000, 40), (8000, 80), (12000, 120)]);
    }

    #[test]
    fn the_newest_move_goes_out_at_most_one_tick_late() {
        let reads: [(u64, &[i16]); 3] = [(0, &[0]), (1000, &[10]), (1500, &[20])];
        let mut c = smoothing();
        assert_eq!(drive(&mut c, IV, &reads), [(0, 0), (8000, 20)]);
        assert_eq!(c.deadline(Instant::now()), None, "idle once it is out");
        let off = drive(&mut Coalescer::new(), IV, &reads);
        assert_eq!(off, [(0, 0), (4000, 20)]);
    }

    #[test]
    fn a_steady_stream_with_late_reads_keeps_the_clock() {
        // A move every millisecond, every other read 0.4 ms late.
        let reads: Vec<(u64, Vec<i16>)> = (0..10u64)
            .map(|i| {
                let late = if i >= 2 && i % 2 == 0 { 400 } else { 0 };
                (i * 1000 + late, vec![i as i16 * 10])
            })
            .collect();
        let reads: Vec<(u64, &[i16])> = reads.iter().map(|(t, m)| (*t, &m[..])).collect();
        let sent = drive(&mut smoothing(), Duration::from_millis(1), &reads);
        assert_eq!(
            sent,
            [
                (0, 0),
                (2000, 10),
                (3000, 17),
                (4000, 30),
                (5000, 37),
                (6000, 50),
                (7000, 57),
                (8000, 70),
                (9000, 77),
                (10000, 90)
            ]
        );
    }

    #[test]
    fn another_message_gets_the_newest_move_not_a_position_on_the_way() {
        let t0 = Instant::now();
        let iv = Duration::from_millis(2);
        let at = |us: u64| t0 + Duration::from_micros(us);
        let start = |c: &mut Coalescer| {
            c.on_move(abs_move(0, 0), at(0));
            c.on_tick(at(0), iv).unwrap();
            for x in [10, 20, 30, 40] {
                c.on_move(abs_move(x, 0), at(4000));
            }
        };
        let mut plain = smoothing();
        start(&mut plain);
        assert_eq!(plain.on_tick(at(4000), iv), Some(abs_move(20, 0)));

        let mut c = smoothing();
        start(&mut c);
        assert_eq!(c.flush(at(4000)), Some(abs_move(40, 0)));
        assert!(!c.is_due(at(4000)));
        assert_eq!(c.deadline(at(4000)), None);
        c.on_move(abs_move(50, 0), at(5000));
        assert_eq!(c.on_tick(at(5000), iv), None, "still at 40 a tick ago");
        assert_eq!(c.on_tick(at(7000), iv), Some(abs_move(50, 0)));
        assert_eq!((c.received, c.sent), (6, 3));
    }

    #[test]
    fn moves_after_another_message_in_the_same_read_start_from_it() {
        let t0 = Instant::now();
        let iv = Duration::from_millis(2);
        let at = |us: u64| t0 + Duration::from_micros(us);
        let mut c = smoothing();
        c.on_move(abs_move(0, 0), at(0));
        c.on_tick(at(0), iv).unwrap();
        c.on_move(abs_move(10, 0), at(4000));
        c.on_move(abs_move(20, 0), at(4000));
        assert_eq!(c.flush(at(4000)), Some(abs_move(20, 0)));
        c.on_move(abs_move(30, 0), at(4000));
        c.on_move(abs_move(40, 0), at(4000));
        assert_eq!(c.on_tick(at(4000), iv), None);
        assert_eq!(c.on_tick(at(6000), iv), Some(abs_move(40, 0)));
    }

    #[test]
    fn a_position_already_sent_is_not_sent_again() {
        let t0 = Instant::now();
        let iv = Duration::from_millis(1);
        let at = |us: u64| t0 + Duration::from_micros(us);
        let mut c = smoothing();
        c.on_move(abs_move(0, 0), at(0));
        c.on_tick(at(0), iv).unwrap();
        c.on_move(abs_move(5, 0), at(500));
        c.on_move(abs_move(0, 0), at(900));
        assert_eq!(c.on_tick(at(1000), iv), None);
        assert_eq!(c.on_tick(at(2000), iv), None);
        assert_eq!(c.flush(at(2100)), None);
        assert_eq!(c.sent, 1);
    }

    #[test]
    fn turning_smoothing_off_sends_the_newest_move_on_the_next_tick() {
        let t0 = Instant::now();
        let iv = Duration::from_millis(2);
        let at = |us: u64| t0 + Duration::from_micros(us);
        let mut c = smoothing();
        c.on_move(abs_move(0, 0), at(0));
        c.on_tick(at(0), iv).unwrap();
        for x in [10, 20, 30, 40] {
            c.on_move(abs_move(x, 0), at(4000));
        }
        assert_eq!(c.on_tick(at(4000), iv), Some(abs_move(20, 0)));
        c.set_smoothing(false, at(4500));
        assert!(!c.smoothing());
        assert_eq!(c.deadline(at(4500)), Some(at(6000)));
        assert_eq!(c.on_tick(at(6000), iv), Some(abs_move(40, 0)));
        assert_eq!(c.deadline(at(6000)), None);
    }

    #[test]
    fn turning_smoothing_on_sends_the_waiting_move_on_its_tick() {
        let t0 = Instant::now();
        let iv = Duration::from_millis(2);
        let at = |us: u64| t0 + Duration::from_micros(us);
        let mut c = Coalescer::new();
        c.on_move(abs_move(0, 0), at(0));
        c.on_tick(at(0), iv).unwrap();
        c.on_move(abs_move(10, 0), at(500));
        c.on_move(abs_move(20, 0), at(900));
        c.set_smoothing(true, at(1000));
        assert!(c.smoothing());
        assert_eq!(c.deadline(at(1000)), Some(at(2000)));
        assert_eq!(c.on_tick(at(2000), iv), Some(abs_move(20, 0)));
        assert_eq!(c.deadline(at(2000)), None);
        c.on_move(abs_move(30, 0), at(3000));
        c.on_move(abs_move(40, 0), at(3000));
        assert_eq!(c.on_tick(at(4000), iv), Some(abs_move(30, 0)));
        assert_eq!(c.on_tick(at(6000), iv), Some(abs_move(40, 0)));
    }

    #[test]
    fn no_deadline_without_pending() {
        let c = Coalescer::new();
        assert_eq!(c.deadline(Instant::now()), None);
    }
}
