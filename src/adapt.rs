//! Adjusts the move interval to what the compositor keeps up with.
//!
//! The Synergy client hands cursor moves to the compositor over a libei
//! socket. When the compositor falls behind, unread bytes pile up on its end
//! of that socket. `ss -xp` finds that socket once per connection; after
//! that the queue (Recv-Q) is read through NETLINK_SOCK_DIAG, which needs
//! no extra privileges.
//!
//! A changing interval is itself visible as uneven motion, so the interval
//! moves rarely and in fixed steps: the backlog is sampled every 100 ms, a
//! verdict is taken once per 5 s window from the samples taken while the
//! cursor was moving, and the interval moves at most one step per window.

use std::collections::HashSet;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::diag::SockDiag;

const TICK: Duration = Duration::from_millis(100);
const WINDOW_TICKS: u32 = 50;
const REDISCOVER: Duration = Duration::from_secs(10);
const LOG_EVERY: Duration = Duration::from_secs(60);

/// Intervals the controller may pick, in microseconds.
pub const LEVELS_US: [u64; 8] = [1000, 2000, 3000, 4000, 6000, 8000, 12000, 16000];
/// A window counts only if the cursor moved in at least this many ticks.
const MIN_ACTIVE_TICKS: u32 = 10;
/// Step up when this share of active ticks saw a backlog.
const UP_RATIO: f64 = 0.10;
/// Step down after this many active windows in a row without any backlog.
const CLEAN_WINDOWS_DOWN: u32 = 3;

#[derive(Debug, PartialEq, Eq)]
pub struct Change {
    pub from_us: u64,
    pub to_us: u64,
    pub busy: u32,
    pub active: u32,
}

pub struct Controller {
    levels: Vec<u64>,
    idx: usize,
    ticks: u32,
    active: u32,
    busy: u32,
    clean_windows: u32,
}

impl Controller {
    /// Uses the steps within `min_us..=max_us` and starts at the step
    /// closest to `start_us`.
    pub fn new(min_us: u64, max_us: u64, start_us: u64) -> Self {
        let mut levels: Vec<u64> = LEVELS_US
            .iter()
            .copied()
            .filter(|l| (min_us..=max_us).contains(l))
            .collect();
        if levels.is_empty() {
            levels.push(start_us.clamp(min_us, max_us));
        }
        let idx = (0..levels.len())
            .min_by_key(|&i| levels[i].abs_diff(start_us))
            .unwrap_or(0);
        Self {
            levels,
            idx,
            ticks: 0,
            active: 0,
            busy: 0,
            clean_windows: 0,
        }
    }

    pub fn current_us(&self) -> u64 {
        self.levels[self.idx]
    }

    /// Feeds one sample. `moving` says whether cursor moves arrived since
    /// the last tick; `backlog` is `None` when it could not be read.
    /// Returns the change made at the end of a window, if any.
    pub fn tick(&mut self, moving: bool, backlog: Option<u64>) -> Option<Change> {
        self.ticks += 1;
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

        let from_us = self.current_us();
        if busy as f64 >= active as f64 * UP_RATIO {
            self.clean_windows = 0;
            if self.idx + 1 < self.levels.len() {
                self.idx += 1;
            }
        } else if busy == 0 {
            self.clean_windows += 1;
            if self.clean_windows >= CLEAN_WINDOWS_DOWN {
                self.clean_windows = 0;
                self.idx = self.idx.saturating_sub(1);
            }
        } else {
            self.clean_windows = 0;
        }
        let to_us = self.current_us();
        (to_us != from_us).then_some(Change {
            from_us,
            to_us,
            busy,
            active,
        })
    }
}

/// One line of `ss -x` output.
struct UnixSock<'a> {
    recv_q: u64,
    local_path: &'a str,
    inode: u64,
    peer_inode: u64,
    process: &'a str,
}

fn parse_line(line: &str) -> Option<UnixSock<'_>> {
    let f: Vec<&str> = line.split_whitespace().collect();
    if f.len() < 8 || !f[0].starts_with("u_") {
        return None;
    }
    Some(UnixSock {
        recv_q: f[2].parse().ok()?,
        local_path: f[4],
        inode: f[5].parse().ok()?,
        peer_inode: f[7].parse().ok()?,
        process: f.get(8).copied().unwrap_or(""),
    })
}

/// Inodes of the compositor's end of the client's anonymous sockets.
/// The libei socket is handed over by the portal, so it has no path,
/// unlike the regular Wayland connection.
pub fn find_compositor_inodes(ss_xpn: &str, client_pid: u32, compositor: &str) -> Vec<u64> {
    let tag = format!("pid={client_pid},");
    let peers: HashSet<u64> = ss_xpn
        .lines()
        .filter_map(parse_line)
        .filter(|s| s.process.contains(&tag))
        .map(|s| s.peer_inode)
        .collect();
    let name = format!("((\"{compositor}\"");
    ss_xpn
        .lines()
        .filter_map(parse_line)
        .filter(|s| peers.contains(&s.inode) && s.local_path == "*" && s.process.contains(&name))
        .map(|s| s.inode)
        .collect()
}

/// Sum of Recv-Q over the given inodes, or `None` if none of them exist.
pub fn backlog_of(ss_xn: &str, inodes: &[u64]) -> Option<u64> {
    let mut found = false;
    let mut total = 0;
    for s in ss_xn.lines().filter_map(parse_line) {
        if inodes.contains(&s.inode) {
            found = true;
            total += s.recv_q;
        }
    }
    found.then_some(total)
}

fn find_pid(comm: &str) -> Option<u32> {
    std::fs::read_dir("/proc").ok()?.flatten().find_map(|e| {
        let pid: u32 = e.file_name().to_str()?.parse().ok()?;
        let name = std::fs::read_to_string(e.path().join("comm")).ok()?;
        (name.trim_end() == comm).then_some(pid)
    })
}

fn run_ss(args: &[&str]) -> Option<String> {
    let out = Command::new("ss").args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

pub struct Probe {
    client: String,
    compositor: String,
    inodes: Vec<u64>,
    discovered: Option<Instant>,
    diag: Option<SockDiag>,
}

impl Probe {
    pub fn new(client: &str, compositor: &str) -> Self {
        Self {
            client: client.to_string(),
            compositor: compositor.to_string(),
            inodes: Vec::new(),
            discovered: None,
            diag: None,
        }
    }

    fn discover(&mut self) {
        self.discovered = Some(Instant::now());
        self.inodes = find_pid(&self.client)
            .and_then(|pid| {
                let text = run_ss(&["-xpn"])?;
                Some(find_compositor_inodes(&text, pid, &self.compositor))
            })
            .unwrap_or_default();
    }

    pub fn sample(&mut self) -> Option<u64> {
        let stale = self.discovered.is_none_or(|t| t.elapsed() >= REDISCOVER);
        if self.inodes.is_empty() && stale {
            self.discover();
        }
        if self.inodes.is_empty() {
            return None;
        }
        let backlog = self.read_backlog();
        if backlog.is_none() {
            // The client reconnected and got a new socket: look again now
            // instead of waiting out the rediscovery delay.
            self.inodes.clear();
            self.discover();
            return self.read_backlog();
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
            match diag.recv_queue(u32::try_from(ino).ok()?) {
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

fn ms(us: u64) -> f64 {
    us as f64 / 1000.0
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
                interval_us.store(c.to_us, Ordering::Relaxed);
                eprintln!(
                    "interval {:.2}ms -> {:.2}ms (backlog in {}/{} moving samples)",
                    ms(c.from_us),
                    ms(c.to_us),
                    c.busy,
                    c.active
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
                    "adapt last {}s: interval {:.2}ms, backlog in {busy}/{active} moving samples max {max_backlog}B, unreadable {blind}/{ticks}",
                    LOG_EVERY.as_secs(),
                    ms(ctl.current_us())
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

    const SS_XPN: &str = "\
Netid State Recv-Q Send-Q Local Address:Port Peer Address:Port Process
u_str ESTAB 0 0 * 307552 * 307551 users:((\"synergy-core\",pid=72154,fd=21))
u_str ESTAB 52 0 * 307551 * 307552 users:((\"gnome-shell\",pid=3502,fd=90))
u_str ESTAB 0 0 * 305743 * 309453 users:((\"synergy-core\",pid=72154,fd=9))
u_str ESTAB 0 0 /run/user/1000/wayland-0 309453 * 305743 users:((\"gnome-shell\",pid=3502,fd=40))
u_str ESTAB 7 0 * 111 * 222 users:((\"gnome-shell\",pid=3502,fd=41))
";

    #[test]
    fn finds_only_the_pathless_compositor_peer() {
        assert_eq!(
            find_compositor_inodes(SS_XPN, 72154, "gnome-shell"),
            vec![307551]
        );
        assert!(find_compositor_inodes(SS_XPN, 1, "gnome-shell").is_empty());
    }

    #[test]
    fn reads_backlog_of_known_inodes() {
        assert_eq!(backlog_of(SS_XPN, &[307551]), Some(52));
        assert_eq!(backlog_of(SS_XPN, &[999]), None);
    }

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
        assert_eq!(Controller::new(1000, 16000, 4000).current_us(), 4000);
        assert_eq!(Controller::new(1000, 16000, 5000).current_us(), 4000);
        assert_eq!(Controller::new(3000, 8000, 1000).current_us(), 3000);
    }

    #[test]
    fn steps_up_one_level_per_busy_window() {
        let mut c = Controller::new(1000, 16000, 4000);
        let change = window(&mut c, 40, 4).unwrap();
        assert_eq!((change.from_us, change.to_us), (4000, 6000));
        window(&mut c, 40, 40);
        assert_eq!(c.current_us(), 8000);
    }

    #[test]
    fn steps_down_only_after_three_clean_windows() {
        let mut c = Controller::new(1000, 16000, 4000);
        assert_eq!(window(&mut c, 40, 0), None);
        assert_eq!(window(&mut c, 40, 0), None);
        assert_eq!(
            window(&mut c, 40, 1),
            None,
            "one stray sample resets the run"
        );
        window(&mut c, 40, 0);
        window(&mut c, 40, 0);
        assert_eq!(c.current_us(), 4000);
        window(&mut c, 40, 0);
        assert_eq!(c.current_us(), 3000);
    }

    #[test]
    fn idle_and_unreadable_windows_change_nothing() {
        let mut c = Controller::new(1000, 16000, 4000);
        for _ in 0..5 {
            assert_eq!(window(&mut c, 5, 5), None);
        }
        for _ in 0..WINDOW_TICKS {
            c.tick(true, None);
        }
        assert_eq!(c.current_us(), 4000);
    }

    #[test]
    fn stays_within_bounds() {
        let mut c = Controller::new(1000, 16000, 16000);
        window(&mut c, 50, 50);
        assert_eq!(c.current_us(), 16000);
        let mut c = Controller::new(1000, 16000, 1000);
        for _ in 0..6 {
            window(&mut c, 50, 0);
        }
        assert_eq!(c.current_us(), 1000);
    }
}
