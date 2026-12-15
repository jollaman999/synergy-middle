//! Smoothing: puts the moves of one read back on a timeline and reads the
//! cursor position off it.
//!
//! The network can hold moves back and then deliver several in one read.
//! The moves of a read are spread evenly between the previous read and this
//! one, the newest at the time of the read, but over no more than
//! `SPREAD_PER_MOVE` per move, so that moves after a rest are not placed far
//! in the past. Until the spread starts the cursor is taken to have stayed
//! where it was. Positions between two moves are on the straight line between
//! them; nothing is guessed past the newest move.
//!
//! Positions are read off a lag behind the time of reading. The lag is zero,
//! which reads off the newest move, until reads come bunched: a read of two
//! or more moves spread over more than a tick, at most `CALM` after another
//! such read. Moves that arrive one per read, or several within a tick, are
//! not bunched; delaying them would add delay and even nothing out. A single
//! bunched read is not enough either: it may be the relay itself reading
//! late, and one uneven step does not pay for a lag kept for `CALM`. Bunched
//! reads call for a lag as long as their spread, at most `MAX_LAG_TICKS`
//! ticks: a read every two ticks is spread over two ticks, and only a lag
//! that long reads off inside the spread whichever way the ticks fall
//! between the reads. The lag grows no faster than time passes, so the point
//! read off stays put while it grows and never goes back. Once no bunched
//! read came for `CALM` it shrinks by at most a `SHRINK`th of the time
//! passed, so the cursor catches up at most that much faster than it moved.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// A cursor position, x and y as in `DMMV`.
pub type Pos = (i16, i16);

/// The most time one move of a read is spread over.
pub const SPREAD_PER_MOVE: Duration = Duration::from_micros(1500);

/// How long after a bunched read the lag is kept, and how soon after one
/// another bunched read has to come to raise it.
pub const CALM: Duration = Duration::from_millis(500);

/// The most ticks positions are read off behind.
pub const MAX_LAG_TICKS: u32 = 2;

/// A shrinking lag loses at most this part of the time passed.
pub const SHRINK: u32 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Sample {
    at: Instant,
    pos: Pos,
}

#[derive(Debug, Default)]
pub struct Timeline {
    /// Oldest first. The first is the latest one not after the point last
    /// read off.
    samples: VecDeque<Sample>,
    /// The read still coming in: its time and its moves, not placed yet.
    read: Option<(Instant, Vec<Pos>)>,
    /// When the last placed read came.
    prev_read: Option<Instant>,
    /// The newest move has not been read off yet.
    pending: bool,
    /// The interval last read off with; zero before that.
    interval: Duration,
    /// When the last bunched read came.
    bunched_at: Option<Instant>,
    /// The lag the bunched reads since the last calm spell call for.
    need: Duration,
    /// How far behind the time of reading positions are read off.
    lag: Duration,
    /// When `read_off` last ran.
    read_off_at: Option<Instant>,
}

impl Timeline {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a move. Moves passed with the same `now` came in one read.
    pub fn push(&mut self, pos: Pos, now: Instant) {
        match &mut self.read {
            Some((at, moves)) if *at == now => moves.push(pos),
            _ => {
                self.place();
                self.read = Some((now, vec![pos]));
            }
        }
        self.pending = true;
    }

    /// True while the newest move has not been read off.
    pub fn pending(&self) -> bool {
        self.pending
    }

    /// The newest move.
    pub fn newest(&self) -> Option<Pos> {
        match &self.read {
            Some((_, moves)) => moves.last().copied(),
            None => self.samples.back().map(|s| s.pos),
        }
    }

    /// Starts over from `pos` at `at`: nothing before it is read off again.
    /// `pending` tells whether `pos` still has to be read off.
    pub fn restart(&mut self, at: Instant, pos: Pos, pending: bool) {
        self.read = None;
        self.samples.clear();
        self.samples.push_back(Sample { at, pos });
        self.prev_read = Some(at);
        self.pending = pending;
    }

    /// Forgets every move: the next read is placed as if it were the first,
    /// its newest move alone. How bunched reads have come is kept.
    pub fn forget(&mut self) {
        self.read = None;
        self.samples.clear();
        self.prev_read = None;
        self.pending = false;
    }

    /// Places the moves of the read that came in last.
    fn place(&mut self) {
        let Some((now, moves)) = self.read.take() else {
            return;
        };
        let k = moves.len() as u32;
        let span = self.prev_read.map_or(Duration::ZERO, |p| {
            now.saturating_duration_since(p).min(SPREAD_PER_MOVE * k)
        });
        if k >= 2 && !self.interval.is_zero() && span > self.interval {
            if self
                .bunched_at
                .is_some_and(|b| now.saturating_duration_since(b) < CALM)
            {
                self.need = self.need.max(span);
            }
            self.bunched_at = Some(now);
        }
        let from = now.checked_sub(span).unwrap_or(now);
        if let Some(last) = self.samples.back().copied()
            && last.at < from
        {
            self.samples.push_back(Sample {
                at: from,
                pos: last.pos,
            });
        }
        if span.is_zero() {
            let pos = *moves.last().expect("a read has a move");
            self.samples.push_back(Sample { at: now, pos });
        } else {
            for (i, pos) in moves.into_iter().enumerate() {
                let at = from + span * (i as u32 + 1) / k;
                self.samples.push_back(Sample { at, pos });
            }
        }
        self.prev_read = Some(now);
    }

    /// How far behind positions are read off now.
    pub fn lag(&self) -> Duration {
        self.lag
    }

    /// Adjusts the lag for a tick at `now` of `interval` and returns the
    /// position that far behind `now`.
    pub fn read_off(&mut self, now: Instant, interval: Duration) -> Option<Pos> {
        self.interval = interval;
        self.place();
        if self
            .bunched_at
            .is_none_or(|b| now.saturating_duration_since(b) >= CALM)
        {
            self.need = Duration::ZERO;
        }
        let target = self.need.min(interval * MAX_LAG_TICKS);
        let passed = self
            .read_off_at
            .map_or(Duration::MAX, |r| now.saturating_duration_since(r));
        self.lag = if target > self.lag {
            target.min(self.lag.saturating_add(passed))
        } else {
            target.max(self.lag.saturating_sub(passed / SHRINK))
        };
        self.read_off_at = Some(now);
        self.at(now.checked_sub(self.lag).unwrap_or(now))
    }

    /// The position at `at`. Moves before it are dropped, except the one
    /// the position starts from.
    pub fn at(&mut self, at: Instant) -> Option<Pos> {
        self.place();
        if self.samples.len() <= 1 {
            self.pending = false;
            return self.samples.front().map(|s| s.pos);
        }
        let Some(i) = self.samples.iter().rposition(|s| s.at <= at) else {
            return Some(self.samples[0].pos);
        };
        self.samples.drain(..i);
        if self.samples.len() == 1 {
            self.pending = false;
            return Some(self.samples[0].pos);
        }
        let (a, b) = (self.samples[0], self.samples[1]);
        let f = (at - a.at).as_secs_f64() / (b.at - a.at).as_secs_f64();
        let lerp =
            |p: i16, q: i16| (f64::from(p) + (f64::from(q) - f64::from(p)) * f).round() as i16;
        Some((lerp(a.pos.0, b.pos.0), lerp(a.pos.1, b.pos.1)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(t0: Instant, x: f64) -> Instant {
        t0 + Duration::from_secs_f64(x / 1000.0)
    }

    #[test]
    fn a_read_is_spread_back_to_the_previous_one() {
        let t0 = Instant::now();
        let mut t = Timeline::new();
        t.push((0, 0), t0);
        assert_eq!(t.at(t0), Some((0, 0)));
        for x in [10, 20, 30, 40] {
            t.push((x, 0), ms(t0, 4.0));
        }
        assert!(t.pending());
        assert_eq!(t.at(ms(t0, 0.5)), Some((5, 0)));
        assert_eq!(t.at(ms(t0, 1.0)), Some((10, 0)));
        assert_eq!(t.at(ms(t0, 2.5)), Some((25, 0)));
        assert!(t.pending());
        assert_eq!(t.at(ms(t0, 4.0)), Some((40, 0)));
        assert!(!t.pending());
        assert_eq!(t.at(ms(t0, 9.0)), Some((40, 0)));
    }

    #[test]
    fn the_spread_is_capped_after_a_rest() {
        let t0 = Instant::now();
        let mut t = Timeline::new();
        t.push((0, 0), t0);
        t.at(t0);
        t.push((10, 0), ms(t0, 50.0));
        t.push((20, 0), ms(t0, 50.0));
        assert_eq!(t.at(ms(t0, 46.0)), Some((0, 0)), "still resting");
        assert_eq!(t.at(ms(t0, 47.0)), Some((0, 0)), "spread starts at 47");
        assert_eq!(t.at(ms(t0, 48.5)), Some((10, 0)));
        assert_eq!(t.at(ms(t0, 49.25)), Some((15, 0)));
        assert_eq!(t.at(ms(t0, 50.0)), Some((20, 0)));
    }

    #[test]
    fn one_move_after_a_rest_is_at_the_read() {
        let t0 = Instant::now();
        let mut t = Timeline::new();
        t.push((0, 0), t0);
        t.at(t0);
        t.push((30, -30), ms(t0, 20.0));
        assert_eq!(t.at(ms(t0, 18.5)), Some((0, 0)));
        assert_eq!(t.at(ms(t0, 19.5)), Some((20, -20)));
        assert_eq!(t.at(ms(t0, 20.0)), Some((30, -30)));
    }

    #[test]
    fn the_first_read_keeps_only_its_newest_move() {
        let t0 = Instant::now();
        let mut t = Timeline::new();
        for x in [1, 2, 3] {
            t.push((x, x), t0);
        }
        assert_eq!(t.newest(), Some((3, 3)));
        assert_eq!(t.at(t0 - Duration::from_millis(1)), Some((3, 3)));
        assert!(!t.pending());
    }

    /// Feeds reads of `per_read` moves, 10 apart, every `every` ms from
    /// `from` ms until `until` ms, reading off with a 1 ms interval every
    /// millisecond. Returns (time ms, lag, point read off, position, newest
    /// move) of each read-off.
    fn run(
        t: &mut Timeline,
        t0: Instant,
        x: &mut i16,
        (from, until): (u32, u32),
        every: u32,
        per_read: u32,
    ) -> Vec<(u32, Duration, Instant, Pos, Pos)> {
        let iv = Duration::from_millis(1);
        let mut out = Vec::new();
        for ms_at in from..until {
            let now = ms(t0, f64::from(ms_at));
            if (ms_at - from) % every == 0 {
                for _ in 0..per_read {
                    *x += 10;
                    t.push((*x, 0), now);
                }
            }
            let pos = t.read_off(now, iv).unwrap();
            out.push((ms_at, t.lag(), now - t.lag(), pos, t.newest().unwrap()));
        }
        out
    }

    fn started() -> (Timeline, Instant) {
        let t0 = Instant::now();
        let mut t = Timeline::new();
        t.push((0, 0), t0);
        t.read_off(t0, Duration::from_millis(1));
        (t, t0)
    }

    #[test]
    fn moves_one_per_read_or_within_a_tick_keep_no_lag() {
        let (mut t, t0) = started();
        let mut x = 0;
        for (from, every, per_read) in [(1, 1, 1), (51, 3, 1), (101, 1, 2)] {
            for (at, lag, _, pos, newest) in
                run(&mut t, t0, &mut x, (from, from + 50), every, per_read)
            {
                assert_eq!(
                    lag,
                    Duration::ZERO,
                    "{every} ms, {per_read} a read, at {at}"
                );
                assert_eq!(pos, newest, "{every} ms, {per_read} a read, at {at}");
            }
        }
    }

    #[test]
    fn a_lone_bunched_read_keeps_no_lag() {
        let (mut t, t0) = started();
        let mut x = 0;
        let once = run(&mut t, t0, &mut x, (4, 5), 1, 4);
        assert_eq!(once[0].1, Duration::ZERO);
        assert_eq!(once[0].3, (40, 0));
        for (at, lag, _, pos, newest) in run(&mut t, t0, &mut x, (5, 600), 1, 1) {
            assert_eq!(lag, Duration::ZERO, "at {at}");
            assert_eq!(pos, newest, "at {at}");
        }
    }

    #[test]
    fn bunched_reads_raise_the_lag_to_their_spread_without_going_back() {
        // Two moves every 2 ms through a 1 ms interval: the second bunched
        // read calls for 2 ms. The lag grows by at most the 1 ms between
        // read-offs, so the point read off stays put while it grows.
        let (mut t, t0) = started();
        let mut x = 0;
        let got = run(&mut t, t0, &mut x, (2, 40), 2, 2);
        let lags: Vec<u128> = got.iter().take(5).map(|g| g.1.as_micros()).collect();
        assert_eq!(lags, [0, 0, 1000, 2000, 2000]);
        assert!(got[4..].iter().all(|g| g.1 == Duration::from_millis(2)));
        for w in got.windows(2) {
            assert!(w[1].2 >= w[0].2, "read off earlier at {}", w[1].0);
            assert!(w[1].3.0 >= w[0].3.0, "went back at {}", w[1].0);
        }
        let steps: Vec<i16> = got[5..].windows(2).map(|w| w[1].3.0 - w[0].3.0).collect();
        assert!(steps.iter().all(|s| *s == 10), "{steps:?}");

        // Four moves every 4 ms call for 4 ms; the lag stops at two ticks.
        let got = run(&mut t, t0, &mut x, (40, 80), 4, 4);
        assert!(got.iter().all(|g| g.1 <= Duration::from_millis(2)));
        assert_eq!(got.last().unwrap().1, Duration::from_millis(2));
    }

    #[test]
    fn the_lag_shrinks_slowly_after_a_calm_spell() {
        let (mut t, t0) = started();
        let mut x = 0;
        let bunched = run(&mut t, t0, &mut x, (2, 39), 2, 2);
        let last_bunch = 38;
        let mut got = run(&mut t, t0, &mut x, (39, 39 + 600), 1, 1);
        let calm_ms = CALM.as_millis() as u32;
        for (at, lag, ..) in &got {
            if *at < last_bunch + calm_ms {
                assert_eq!(*lag, Duration::from_millis(2), "kept at {at}");
            }
        }
        let shrunk = got
            .iter()
            .find(|g| g.1.is_zero())
            .expect("the lag never reached zero")
            .0;
        // 2 ms less 1/8 ms a millisecond from the first calm read-off.
        assert_eq!(shrunk, last_bunch + calm_ms + 2 * SHRINK - 1);
        got.insert(0, *bunched.last().unwrap());
        for w in got.windows(2) {
            let (a, b) = (w[0], w[1]);
            assert!(b.2 >= a.2, "read off earlier at {}", b.0);
            assert!(
                a.1 - b.1 <= Duration::from_millis(1) / SHRINK,
                "jumped at {}",
                b.0
            );
            let step = b.3.0 - a.3.0;
            assert!((10..=12).contains(&step), "step {step} at {}", b.0);
        }
        let last = got.last().unwrap();
        assert_eq!(last.3, last.4);
    }

    #[test]
    fn after_forget_the_next_read_starts_afresh_whatever_the_lag() {
        let (mut t, t0) = started();
        let mut x = 0;
        run(&mut t, t0, &mut x, (2, 40), 2, 2);
        assert_eq!(t.lag(), Duration::from_millis(2));
        t.forget();
        assert!(!t.pending());
        assert_eq!(t.newest(), None);
        for p in [(1890, 500), (1900, 500)] {
            t.push(p, ms(t0, 41.0));
        }
        assert_eq!(
            t.read_off(ms(t0, 41.0), Duration::from_millis(1)),
            Some((1900, 500))
        );
        assert!(!t.pending());
        t.push((1910, 500), ms(t0, 42.0));
        let next = t.read_off(ms(t0, 42.0), Duration::from_millis(1)).unwrap();
        assert!((1900..=1910).contains(&next.0), "{next:?}");
    }

    #[test]
    fn nothing_before_a_restart_is_read_off_again() {
        let t0 = Instant::now();
        let mut t = Timeline::new();
        t.push((0, 0), t0);
        t.at(t0);
        t.push((10, 0), ms(t0, 1.0));
        t.push((20, 0), ms(t0, 1.0));
        t.restart(ms(t0, 1.0), (20, 0), false);
        assert!(!t.pending());
        assert_eq!(t.at(ms(t0, 0.5)), Some((20, 0)));
        t.push((30, 0), ms(t0, 1.0));
        assert_eq!(t.at(ms(t0, 0.5)), Some((20, 0)));
        assert_eq!(t.at(ms(t0, 1.0)), Some((30, 0)));
    }
}
