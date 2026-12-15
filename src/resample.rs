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

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// A cursor position, x and y as in `DMMV`.
pub type Pos = (i16, i16);

/// The most time one move of a read is spread over.
pub const SPREAD_PER_MOVE: Duration = Duration::from_micros(1500);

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

    /// Places the moves of the read that came in last.
    fn place(&mut self) {
        let Some((now, moves)) = self.read.take() else {
            return;
        };
        let k = moves.len() as u32;
        let span = self.prev_read.map_or(Duration::ZERO, |p| {
            now.saturating_duration_since(p).min(SPREAD_PER_MOVE * k)
        });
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
