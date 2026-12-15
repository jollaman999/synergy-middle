//! Times how long the Synergy client takes to answer, for adaptive mode
//! where the display server's socket cannot be read (Windows, macOS, and
//! Linux when `detect` finds nothing).
//!
//! While the cursor moves, the relay puts a `QINF` (query info) after a
//! move now and then. The client handles what it receives in order, so its
//! `DINF` answer comes late when it is still busy with the moves before.
//! Answering has no side effect: the client reads its screen shape and
//! cursor position and sends them. The relay takes the answer out of the
//! stream; the server never sees it.
//!
//! The server asks with `QINF` too. Each connection keeps the order of the
//! `QINF`s sent to the client, the server's and its own, and a `DINF`
//! answers the oldest one still open. A `DINF` the client sends unasked
//! (its screen changed) passes when nothing is open; while one of ours is
//! open it is taken for that answer and ours passes in its place, which
//! carries the same information.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The shortest time between two probes on one connection.
pub const PROBE_EVERY: Duration = Duration::from_millis(25);
/// An answer this late, or a probe open this long, counts as a backlog.
/// A client keeping up answered within 5 ms in the worst case measured on
/// Windows, with every core busy at high priority.
pub const RTT_BUSY: Duration = Duration::from_millis(8);

/// The probe frame: `QINF` with its length.
pub const QINF: [u8; 8] = [0, 0, 0, 4, b'Q', b'I', b'N', b'F'];

/// Shared by the rate thread and every connection.
#[derive(Default)]
pub struct RoundTrips {
    probing: AtomicBool,
    next_id: AtomicU64,
    seen: Mutex<Seen>,
}

#[derive(Default)]
struct Seen {
    /// The longest round trip that ended since the last `sample`.
    worst: Option<Duration>,
    /// When the open probe of each connection was sent.
    open: HashMap<u64, Instant>,
    /// Answers to probes so far.
    answered: u64,
}

impl RoundTrips {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Whether connections send probes.
    pub fn set_probing(&self, on: bool) {
        self.probing.store(on, Ordering::Relaxed);
    }

    pub fn probing(&self) -> bool {
        self.probing.load(Ordering::Relaxed)
    }

    /// Starts following one connection.
    pub fn connection(self: &Arc<Self>) -> Conn {
        Conn {
            trips: Arc::clone(self),
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            state: Mutex::new(ConnState::default()),
        }
    }

    /// A backlog sample in microseconds, as `adapt` takes them: the age of
    /// a probe open for `RTT_BUSY` or more, or else the longest round trip
    /// since the last sample when it took that long, or else 0. `None`
    /// until a probe was answered: a client that never answers says nothing.
    pub fn sample(&self, now: Instant) -> Option<u64> {
        let mut seen = self.lock();
        let worst = seen.worst.take();
        if seen.answered == 0 {
            return None;
        }
        let open = seen
            .open
            .values()
            .map(|&sent| now.saturating_duration_since(sent))
            .max();
        let late = [open, worst]
            .into_iter()
            .flatten()
            .filter(|d| *d >= RTT_BUSY)
            .max();
        Some(late.map_or(0, |d| d.as_micros() as u64))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Seen> {
        self.seen.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[derive(Default)]
struct ConnState {
    /// The `QINF`s sent to the client and not answered yet, oldest first:
    /// when ours was sent, `None` for the server's.
    asked: VecDeque<Option<Instant>>,
    last_probe: Option<Instant>,
    /// The client answered a probe before. Until it has, an open probe is
    /// not counted: a client that does not answer says nothing.
    answers: bool,
}

/// One connection: the downward thread notes the `QINF`s it sends, the
/// upward thread the `DINF`s it receives.
pub struct Conn {
    trips: Arc<RoundTrips>,
    id: u64,
    state: Mutex<ConnState>,
}

impl Conn {
    /// The server's `QINF` goes to the client now.
    pub fn server_asked(&self) {
        self.lock().asked.push_back(None);
    }

    /// True when a probe should go to the client now, behind the move just
    /// written; it is counted as sent at `now`. At most one is open at a
    /// time, and they are `PROBE_EVERY` apart.
    pub fn probe_due(&self, now: Instant) -> bool {
        if !self.trips.probing() {
            return false;
        }
        let mut st = self.lock();
        if st.asked.iter().any(Option::is_some)
            || st
                .last_probe
                .is_some_and(|t| now.saturating_duration_since(t) < PROBE_EVERY)
        {
            return false;
        }
        st.asked.push_back(Some(now));
        st.last_probe = Some(now);
        let answers = st.answers;
        drop(st);
        if answers {
            self.trips.lock().open.insert(self.id, now);
        }
        true
    }

    /// The client's `DINF` arrived at `now`. True when it goes on to the
    /// server, false when it answers a probe.
    pub fn answer(&self, now: Instant) -> bool {
        let mut st = self.lock();
        let Some(Some(sent)) = st.asked.pop_front() else {
            return true;
        };
        st.answers = true;
        drop(st);
        let rtt = now.saturating_duration_since(sent);
        let mut seen = self.trips.lock();
        seen.open.remove(&self.id);
        seen.answered += 1;
        seen.worst = Some(seen.worst.map_or(rtt, |w| w.max(rtt)));
        false
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ConnState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl std::fmt::Debug for Conn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Conn")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.trips.lock().open.remove(&self.id);
    }
}

/// True for a `DINF` frame head (length prefix and code).
pub fn is_info(head: &[u8]) -> bool {
    head.get(4..8) == Some(b"DINF")
}

/// True for a `QINF` frame.
pub fn is_query(frame: &[u8]) -> bool {
    frame == QINF
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(t0: Instant, ms: u64) -> Instant {
        t0 + Duration::from_millis(ms)
    }

    #[test]
    fn nothing_is_sent_unless_probing() {
        let trips = RoundTrips::new();
        let c = trips.connection();
        assert!(!c.probe_due(Instant::now()));
        trips.set_probing(true);
        assert!(c.probe_due(Instant::now()));
    }

    #[test]
    fn one_probe_is_open_at_a_time_and_they_are_spaced() {
        let trips = RoundTrips::new();
        trips.set_probing(true);
        let c = trips.connection();
        let t0 = Instant::now();
        assert!(c.probe_due(t0));
        assert!(!c.answer(at(t0, 10)));
        assert!(!c.probe_due(at(t0, 20)), "too soon after the last");
        assert!(c.probe_due(at(t0, 25)));
        assert!(!c.probe_due(at(t0, 60)), "one is open");
        assert!(!c.answer(at(t0, 61)));
        assert!(c.probe_due(at(t0, 61)));
    }

    #[test]
    fn answers_follow_the_order_of_the_questions() {
        let trips = RoundTrips::new();
        trips.set_probing(true);
        let c = trips.connection();
        let t0 = Instant::now();
        c.server_asked();
        assert!(c.probe_due(t0));
        c.server_asked();
        assert!(c.answer(at(t0, 1)), "the server's first");
        assert!(!c.answer(at(t0, 2)), "then ours");
        assert!(c.answer(at(t0, 3)), "then the server's second");
        assert!(c.answer(at(t0, 4)), "an unasked one passes");
    }

    #[test]
    fn nothing_is_known_before_the_first_answer() {
        let trips = RoundTrips::new();
        trips.set_probing(true);
        let c = trips.connection();
        let t0 = Instant::now();
        assert!(c.probe_due(t0));
        assert_eq!(trips.sample(at(t0, 100)), None);
    }

    #[test]
    fn a_quick_answer_is_no_backlog_and_a_slow_one_is() {
        let trips = RoundTrips::new();
        trips.set_probing(true);
        let c = trips.connection();
        let t0 = Instant::now();
        assert!(c.probe_due(t0));
        c.answer(at(t0, 2));
        assert_eq!(trips.sample(at(t0, 25)), Some(0));
        assert!(c.probe_due(at(t0, 25)));
        c.answer(at(t0, 37));
        assert_eq!(trips.sample(at(t0, 50)), Some(12_000));
        assert_eq!(trips.sample(at(t0, 75)), Some(0), "taken once");
    }

    #[test]
    fn a_probe_left_open_is_a_backlog_that_grows() {
        let trips = RoundTrips::new();
        trips.set_probing(true);
        let c = trips.connection();
        let t0 = Instant::now();
        assert!(c.probe_due(t0));
        c.answer(at(t0, 1));
        assert!(c.probe_due(at(t0, 25)));
        assert_eq!(trips.sample(at(t0, 30)), Some(0), "5 ms open is fine");
        assert_eq!(trips.sample(at(t0, 50)), Some(25_000));
        assert_eq!(trips.sample(at(t0, 75)), Some(50_000));
    }

    #[test]
    fn a_client_that_never_answered_is_not_counted_as_late() {
        let trips = RoundTrips::new();
        trips.set_probing(true);
        let t0 = Instant::now();
        let first = trips.connection();
        assert!(first.probe_due(t0));
        first.answer(at(t0, 1));
        drop(first);
        let second = trips.connection();
        assert!(second.probe_due(at(t0, 10)));
        assert_eq!(trips.sample(at(t0, 200)), Some(0));
        second.answer(at(t0, 201));
        assert!(second.probe_due(at(t0, 225)));
        assert_eq!(trips.sample(at(t0, 300)), Some(191_000), "its late answer");
        assert_eq!(
            trips.sample(at(t0, 325)),
            Some(100_000),
            "the probe open since"
        );
    }

    #[test]
    fn a_closed_connection_leaves_no_open_probe() {
        let trips = RoundTrips::new();
        trips.set_probing(true);
        let t0 = Instant::now();
        let c = trips.connection();
        assert!(c.probe_due(t0));
        c.answer(at(t0, 1));
        assert!(c.probe_due(at(t0, 25)));
        drop(c);
        assert_eq!(trips.sample(at(t0, 100)), Some(0));
    }

    #[test]
    fn frames_are_recognised() {
        assert!(is_query(&crate::frame::encode(b"QINF")));
        assert!(!is_query(&crate::frame::encode(
            b"CINN\0\0\0\0\0\0\0\0\0\0"
        )));
        assert!(is_info(&crate::frame::encode(b"DINF")));
        assert!(!is_info(b"\0\0\0\x04DIN"));
    }
}
