//! Keeps only the newest absolute move per tick, or with smoothing sends the
//! position read off a timeline of the moves.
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
//! With smoothing each tick sends the position on the timeline kept by
//! `resample`, read off a lag behind the moment the tick runs. While moves
//! come evenly the lag is zero and the tick sends the newest move, as without
//! smoothing. While the network delivers them bunched up the lag grows to at
//! most two ticks, so they go out spread over the ticks they belong to. A
//! position equal to the one sent last is not sent again. The ticks go on
//! until the newest move has gone out, at most two ticks later than without
//! smoothing. Another message first releases the newest move itself, not a
//! position on the way to it, and the timeline starts over after it: the
//! client has the cursor there, so the moves after it start from there.
//! Entering or leaving the screen is different. The client puts the cursor
//! where the server says, not where the last move was, so the coalescer
//! forgets the last move and the first move after it goes out as the very
//! first one does, as itself and at once.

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

/// True for `CINN` and `COUT`, the messages that move the cursor onto this
/// screen and off it.
pub fn is_screen_switch(frame: &[u8]) -> bool {
    matches!(frame.get(4..8), Some(b"CINN" | b"COUT"))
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

    /// Releases the newest move before `frame`, another message, as `flush`
    /// does. A message entering or leaving the screen then also forgets
    /// every move, so the next one is not placed on the way from the last.
    pub fn on_other(&mut self, frame: &[u8], now: Instant) -> Option<Vec<u8>> {
        let out = self.flush(now);
        if is_screen_switch(frame) {
            self.newest = None;
            self.last_sent = None;
            if let Some(t) = self.smooth.as_mut() {
                t.forget();
            }
        }
        out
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
        self.advance(now, interval);
        let Some(t) = self.smooth.as_mut() else {
            return self.flush(now);
        };
        let pos = t.read_off(now, interval)?;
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
    use crate::resample::CALM;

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

    /// Runs `c` the way the relay does from `t0`: each read at its time in
    /// microseconds, then the tick if one is due, waking at the deadline in
    /// between. Returns the x of every move sent and when.
    fn drive_from(
        c: &mut Coalescer,
        t0: Instant,
        iv: Duration,
        reads: &[(u64, Vec<i16>)],
    ) -> Vec<(u64, i16)> {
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
                for &x in &reads[next].1 {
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

    fn drive(c: &mut Coalescer, iv: Duration, reads: &[(u64, Vec<i16>)]) -> Vec<(u64, i16)> {
        drive_from(c, Instant::now(), iv, reads)
    }

    fn smoothing() -> Coalescer {
        let mut c = Coalescer::new();
        c.set_smoothing(true, Instant::now());
        c
    }

    fn lag(c: &Coalescer) -> Duration {
        c.smooth.as_ref().unwrap().lag()
    }

    /// `n` reads every `every_us` of `per_read` moves, a mouse moving 10
    /// every `us_per_move` so that the moves of a read are the ones made
    /// since the previous read, starting at `from_us` and from `from_x`.
    fn reads(
        (from_us, from_x): (u64, i16),
        n: u64,
        every_us: u64,
        per_read: u64,
    ) -> Vec<(u64, Vec<i16>)> {
        (0..n)
            .map(|i| {
                let x = |j: u64| from_x + ((i * per_read + j) * 10) as i16;
                (from_us + i * every_us, (1..=per_read).map(x).collect())
            })
            .collect()
    }

    fn steps(sent: &[(u64, i16)]) -> Vec<(u64, i16, u64)> {
        sent.windows(2)
            .map(|w| (w[1].0, w[1].1 - w[0].1, w[1].0 - w[0].0))
            .collect()
    }

    #[test]
    fn moves_that_come_evenly_go_out_as_without_smoothing() {
        let late: Vec<(u64, Vec<i16>)> = reads((0, 0), 200, 1000, 1)
            .into_iter()
            .enumerate()
            .map(|(i, (t, m))| (if i % 2 == 0 { t + 400 } else { t }, m))
            .collect();
        let cases = [
            (
                "1000 Hz mouse at 1000 Hz",
                1000,
                reads((0, 0), 300, 1000, 1),
            ),
            ("1000 Hz mouse at 250 Hz", 4000, reads((0, 0), 300, 1000, 1)),
            ("every 0.3 ms at 1000 Hz", 1000, reads((0, 0), 1000, 300, 1)),
            ("every 0.3 ms at 4000 Hz", 250, reads((0, 0), 1000, 300, 1)),
            (
                "8000 Hz mouse, two a read",
                1000,
                reads((0, 0), 1000, 250, 2),
            ),
            ("every other read 0.4 ms late", 1000, late),
        ];
        for (what, iv_us, reads) in cases {
            let iv = Duration::from_micros(iv_us);
            let mut c = smoothing();
            let on = drive(&mut c, iv, &reads);
            let off = drive(&mut Coalescer::new(), iv, &reads);
            assert_eq!(on, off, "{what}");
            assert!(on.len() > 50, "{what}: {}", on.len());
            assert_eq!(lag(&c), Duration::ZERO, "{what}");
        }
    }

    #[test]
    fn bunched_moves_go_out_on_every_tick() {
        // Four moves every 4 ms through 2 ms, and two moves every 1.99 ms
        // through 1 ms: reads two ticks apart, the second sliding past the
        // ticks so that they fall just before a read as well as just after.
        // Without smoothing every other tick has nothing new and the next
        // jumps a whole read. The lag is the spread of a read.
        for (what, iv_us, reads, step, spread) in [
            (
                "4 every 4 ms at 500 Hz",
                2000,
                reads((0, 0), 50, 4000, 4),
                20..=20,
                4000,
            ),
            (
                "2 every 1.99 ms at 1000 Hz",
                1000,
                reads((0, 0), 200, 1990, 2),
                9..=11,
                1990,
            ),
        ] {
            let iv = Duration::from_micros(iv_us);
            let mut c = smoothing();
            let sent = drive(&mut c, iv, &reads);
            assert_eq!(lag(&c), Duration::from_micros(spread), "{what}");
            assert_eq!(
                sent.last().unwrap().1,
                *reads.last().unwrap().1.last().unwrap()
            );
            let steady: Vec<_> = steps(&sent).into_iter().filter(|s| s.0 >= 15_000).collect();
            assert!(steady.len() > 40, "{what}: {steady:?}");
            for (at, dx, gap) in &steady {
                assert!(step.contains(dx), "{what}: step {dx} at {at}");
                assert_eq!(*gap, iv_us, "{what}: gap at {at}");
            }
            let off = steps(&drive(&mut Coalescer::new(), iv, &reads));
            let mut jumps = off.iter().filter(|s| s.0 >= 15_000);
            assert!(jumps.all(|s| s.1 >= 2 * step.start()), "{what}: {off:?}");
        }
    }

    #[test]
    fn the_lag_goes_back_to_zero_once_moves_come_evenly() {
        // 0.2 s of two moves every 2 ms, then 0.8 s of one every 1 ms, the
        // mouse moving 10 a millisecond throughout.
        let iv = Duration::from_millis(1);
        let mut all = reads((0, 0), 100, 2000, 2);
        all.extend(reads((199_000, 2000), 800, 1000, 1));
        let mut c = smoothing();
        let sent = drive(&mut c, iv, &all);
        assert_eq!(lag(&c), Duration::ZERO);
        for (at, dx, _) in steps(&sent) {
            assert!(dx >= 0, "step {dx} at {at}");
            assert!(at < 10_000 || dx <= 12, "step {dx} at {at}");
        }
        let calm = 198_000 + CALM.as_micros() as u64;
        let caught_up = calm + 20_000;
        for (at, x) in sent.iter().filter(|s| s.0 >= caught_up) {
            let newest = all.iter().rfind(|r| r.0 <= *at).unwrap().1[0];
            assert_eq!(*x, newest, "at {at}");
        }
        let lagging = sent.iter().filter(|s| s.0 > 4000 && s.0 < calm);
        for (at, x) in lagging {
            assert_eq!(u64::from(x.unsigned_abs()), at / 100, "2 ms behind at {at}");
        }
    }

    #[test]
    fn another_message_gets_the_newest_move_while_lagging() {
        let t0 = Instant::now();
        let iv = Duration::from_millis(1);
        let at = |us: u64| t0 + Duration::from_micros(us);
        let mut c = smoothing();
        drive_from(&mut c, t0, iv, &reads((0, 0), 10, 2000, 2));
        assert_eq!(lag(&c), 2 * iv);
        for x in [210, 220] {
            c.on_move(abs_move(x, 0), at(20_000));
        }
        let before = c.on_tick(at(20_000), iv).map(|m| pos_of(&m).0);
        assert!(before.is_none_or(|x| x < 220), "{before:?}");
        assert_eq!(c.flush(at(20_300)), Some(abs_move(220, 0)));
        let after = drive_from(&mut c, t0, iv, &reads((22_000, 220), 5, 2000, 2));
        assert_eq!(after.last().unwrap().1, 320);
        assert!(after[0].1 > 220, "{after:?}");
        for (at, dx, _) in steps(&after) {
            assert!(dx > 0, "step {dx} at {at}");
        }
    }

    #[test]
    fn the_newest_move_goes_out_at_most_two_ticks_later() {
        for iv_us in [1000, 4000] {
            let iv = Duration::from_micros(iv_us);
            let every = iv_us * 2;
            let reads = reads((0, 0), 30, every, every / 1000);
            let last_read = reads.last().unwrap().0;
            let mut c = smoothing();
            let on = *drive(&mut c, iv, &reads).last().unwrap();
            let off = *drive(&mut Coalescer::new(), iv, &reads).last().unwrap();
            assert_eq!(lag(&c), 2 * iv);
            assert_eq!(on.1, off.1);
            assert!(off.0 <= last_read + iv_us, "{off:?}");
            assert!(on.0 <= off.0 + 2 * iv_us, "{on:?} {off:?}");
            assert!(on.0 >= last_read + 2 * iv_us, "{on:?}");
        }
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
        assert_eq!(c.on_tick(at(4000), iv), Some(abs_move(40, 0)));
        assert_eq!(c.deadline(at(4000)), None);
    }

    /// The client's cursor after the moves in `reads`, `COUT` at `leave_us`,
    /// `CINN` at `enter_us` and a move to (1900, 500) at `first_us`: the
    /// positions sent after `CINN`.
    fn after_entering(
        mut c: Coalescer,
        iv: Duration,
        reads: &[(u64, Vec<i16>)],
        (leave_us, enter_us, first_us): (u64, u64, u64),
    ) -> Vec<Pos> {
        let t0 = Instant::now();
        let at = |us: u64| t0 + Duration::from_micros(us);
        drive_from(&mut c, t0, iv, reads);
        let cout = crate::frame::encode(b"COUT");
        let cinn = crate::frame::encode(b"CINN\x07\x6c\x01\xf4\0\0\0\x01\0\0");
        assert!(is_screen_switch(&cout) && is_screen_switch(&cinn));
        c.on_other(&cout, at(leave_us));
        assert_eq!(c.on_other(&cinn, at(enter_us)), None);
        c.on_move(abs_move(1900, 500), at(first_us));
        let mut out = Vec::new();
        let mut now = at(first_us);
        while let Some(d) = c.deadline(now) {
            now = d;
            out.extend(c.on_tick(now, iv).map(|m| pos_of(&m)));
        }
        out
    }

    #[test]
    fn the_first_move_after_entering_goes_out_as_itself() {
        // Bunched moves along the diagonal up to (100, 100) raise the lag;
        // after leaving there and entering, the first move must not come
        // out on the line from (100, 100) to it.
        for iv_us in [125, 250, 1000] {
            for gap in [0, 300, 1200, 5000] {
                let iv = Duration::from_micros(iv_us);
                let reads: Vec<(u64, Vec<i16>)> = (0..10)
                    .map(|i| (i * 2 * iv_us, vec![i as i16 * 10 + 5, i as i16 * 10 + 10]))
                    .collect();
                let leave = 20 * iv_us + 1000;
                let enter = leave + 50_000;
                let what = format!("{iv_us} us, first move {gap} us after CINN");
                let sent = after_entering(smoothing(), iv, &reads, (leave, enter, enter + gap));
                assert_eq!(sent, [(1900, 500)], "{what}");
                let sent =
                    after_entering(Coalescer::new(), iv, &reads, (leave, enter, enter + gap));
                assert_eq!(sent, [(1900, 500)], "{what}, no smoothing");
            }
        }
    }

    #[test]
    fn a_move_back_to_the_last_position_after_entering_is_sent() {
        let t0 = Instant::now();
        let iv = Duration::from_millis(1);
        let at = |us: u64| t0 + Duration::from_micros(us);
        let mut c = smoothing();
        c.on_move(abs_move(5, 5), at(0));
        assert_eq!(c.on_tick(at(0), iv), Some(abs_move(5, 5)));
        c.on_other(&crate::frame::encode(b"COUT"), at(1000));
        c.on_other(&crate::frame::encode(b"CINN"), at(2000));
        c.on_move(abs_move(5, 5), at(3000));
        assert_eq!(c.on_tick(at(3000), iv), Some(abs_move(5, 5)));
    }

    #[test]
    fn other_messages_still_start_from_the_newest_move() {
        let t0 = Instant::now();
        let iv = Duration::from_millis(1);
        let at = |us: u64| t0 + Duration::from_micros(us);
        let mut c = smoothing();
        drive_from(&mut c, t0, iv, &reads((0, 0), 10, 2000, 2));
        assert_eq!(lag(&c), 2 * iv);
        assert!(!is_screen_switch(&crate::frame::encode(b"DMDN\x01")));
        c.on_other(&crate::frame::encode(b"DMDN\x01"), at(20_000));
        c.on_move(abs_move(300, 0), at(21_000));
        assert_eq!(c.on_tick(at(21_000), iv), None, "200 went out with DMDN");
        let x = pos_of(&c.on_tick(at(22_500), iv).unwrap()).0;
        assert_eq!(x, 250, "halfway from 200, 2 ms behind");
    }

    #[test]
    fn a_new_interval_never_sends_the_cursor_back() {
        // A mouse moving right, read bunched or one move at a time, while
        // the rate changes between two ticks.
        for (from_us, to_us) in [
            (125, 1000),
            (125, 8000),
            (250, 1000),
            (1000, 125),
            (4000, 500),
        ] {
            for (every, per_read) in [(1000, 1), (2000, 2), (4000, 4)] {
                let t0 = Instant::now();
                let at = |us: u64| t0 + Duration::from_micros(us);
                let mut c = smoothing();
                let mut sent = Vec::new();
                let mut x = 0;
                for us in (0..60_000).step_by(5) {
                    let iv = Duration::from_micros(if us < 30_050 { from_us } else { to_us });
                    if us < 50_000 && us % every == 0 {
                        for _ in 0..per_read {
                            x += 10;
                            c.on_move(abs_move(x, 0), at(us));
                        }
                    }
                    if c.is_due(at(us))
                        && let Some(m) = c.on_tick(at(us), iv)
                    {
                        sent.push((us, pos_of(&m).0));
                    }
                }
                let what = format!("{from_us} -> {to_us} us, {per_read} every {every} us");
                for w in sent.windows(2) {
                    assert!(w[1].1 > w[0].1, "{what}: {:?} then {:?}", w[0], w[1]);
                }
                assert_eq!(sent.last().unwrap().1, x, "{what}");
            }
        }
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
        c.on_move(abs_move(10, 0), at(500));
        c.on_move(abs_move(20, 0), at(900));
        c.set_smoothing(false, at(1000));
        assert!(!c.smoothing());
        assert_eq!(c.deadline(at(1000)), Some(at(2000)));
        assert_eq!(c.on_tick(at(2000), iv), Some(abs_move(20, 0)));
        assert_eq!(c.deadline(at(2000)), None);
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
        assert_eq!(c.on_tick(at(4000), iv), Some(abs_move(40, 0)));
        assert_eq!(c.deadline(at(4000)), None);
    }

    #[test]
    fn no_deadline_without_pending() {
        let c = Coalescer::new();
        assert_eq!(c.deadline(Instant::now()), None);
    }
}
