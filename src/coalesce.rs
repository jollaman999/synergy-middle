//! Keeps only the newest absolute move per interval.
//!
//! Moves are absolute, so dropping the ones in between still lands the
//! cursor on the right spot. A move is sent as soon as the interval since
//! the last sent move has passed; otherwise it waits and is replaced by any
//! newer move. Any other message first releases the waiting move so that
//! clicks and keys happen at the position the user saw.

use std::time::{Duration, Instant};

#[derive(Default)]
pub struct Coalescer {
    pending: Option<Vec<u8>>,
    last_sent: Option<Instant>,
    pub received: u64,
    pub sent: u64,
}

impl Coalescer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Stores a move; it replaces any move still waiting.
    pub fn on_move(&mut self, frame: Vec<u8>) {
        self.received += 1;
        self.pending = Some(frame);
    }

    /// Releases the waiting move regardless of timing.
    pub fn flush(&mut self, now: Instant) -> Option<Vec<u8>> {
        let frame = self.pending.take()?;
        self.last_sent = Some(now);
        self.sent += 1;
        Some(frame)
    }

    /// Releases the waiting move if the interval has passed.
    pub fn on_tick(&mut self, now: Instant, interval: Duration) -> Option<Vec<u8>> {
        self.pending.as_ref()?;
        match self.last_sent {
            Some(t) if now < t + interval => None,
            _ => self.flush(now),
        }
    }

    /// When the waiting move becomes due, if there is one. A move that may
    /// go out right away reports `now`.
    pub fn deadline(&self, now: Instant, interval: Duration) -> Option<Instant> {
        self.pending.as_ref()?;
        Some(match self.last_sent {
            Some(t) => (t + interval).max(now),
            None => now,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::abs_move;

    const IV: Duration = Duration::from_millis(4);

    #[test]
    fn first_move_goes_out_immediately() {
        let mut c = Coalescer::new();
        let t0 = Instant::now();
        c.on_move(abs_move(1, 1));
        assert_eq!(
            c.on_tick(t0 + Duration::from_millis(1), IV),
            Some(abs_move(1, 1))
        );
    }

    #[test]
    fn burst_collapses_to_newest() {
        let mut c = Coalescer::new();
        let t0 = Instant::now();
        c.on_move(abs_move(0, 0));
        c.on_tick(t0, IV).unwrap();
        for i in 1..=50 {
            c.on_move(abs_move(i, i));
        }
        assert_eq!(c.on_tick(t0 + Duration::from_millis(2), IV), None);
        assert_eq!(c.on_tick(t0 + IV, IV), Some(abs_move(50, 50)));
        assert_eq!((c.received, c.sent), (51, 2));
    }

    #[test]
    fn flush_releases_before_interval() {
        let mut c = Coalescer::new();
        let t0 = Instant::now();
        c.on_move(abs_move(0, 0));
        c.on_tick(t0, IV).unwrap();
        c.on_move(abs_move(9, 9));
        assert_eq!(c.flush(t0 + Duration::from_millis(1)), Some(abs_move(9, 9)));
        assert_eq!(c.flush(t0 + Duration::from_millis(1)), None);
    }

    #[test]
    fn no_deadline_without_pending() {
        let c = Coalescer::new();
        assert_eq!(c.deadline(Instant::now(), IV), None);
    }
}
