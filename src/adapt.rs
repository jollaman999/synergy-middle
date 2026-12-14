//! Adjusts the move interval to what the compositor keeps up with.
//!
//! The Synergy client hands cursor moves to the compositor over a libei
//! socket. When the compositor falls behind, unread bytes pile up on its end
//! of that socket. `ss` reports that queue (Recv-Q) without extra privileges.
//! A non-empty queue widens the interval; a quiet stretch narrows it again,
//! so the interval settles at the shortest gap the compositor absorbs.

use std::collections::HashSet;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_millis(100);
const REDISCOVER: Duration = Duration::from_secs(10);
const LOG_EVERY: Duration = Duration::from_secs(60);
/// Quiet ticks in a row before the interval may shrink.
const QUIET_TICKS: u32 = 10;
const STEP_DOWN_US: u64 = 250;

pub struct Controller {
    pub min_us: u64,
    pub max_us: u64,
    quiet: u32,
}

impl Controller {
    pub fn new(min_us: u64, max_us: u64) -> Self {
        Self {
            min_us,
            max_us,
            quiet: 0,
        }
    }

    /// Next interval given the current one and the observed backlog.
    /// `None` means the backlog could not be read; the interval stays.
    pub fn step(&mut self, current_us: u64, backlog: Option<u64>) -> u64 {
        match backlog {
            Some(0) => {
                self.quiet += 1;
                if self.quiet >= QUIET_TICKS {
                    self.quiet = 0;
                    return current_us.saturating_sub(STEP_DOWN_US).max(self.min_us);
                }
                current_us
            }
            Some(_) => {
                self.quiet = 0;
                (current_us * 3 / 2).max(current_us + STEP_DOWN_US).min(self.max_us)
            }
            None => current_us,
        }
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
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

pub struct Probe {
    client: String,
    compositor: String,
    inodes: Vec<u64>,
    discovered: Option<Instant>,
}

impl Probe {
    pub fn new(client: &str, compositor: &str) -> Self {
        Self {
            client: client.to_string(),
            compositor: compositor.to_string(),
            inodes: Vec::new(),
            discovered: None,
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
        let backlog = backlog_of(&run_ss(&["-xn"])?, &self.inodes);
        if backlog.is_none() {
            // The client reconnected and got a new socket: look again now
            // instead of waiting out the rediscovery delay.
            self.inodes.clear();
            self.discover();
            return backlog_of(&run_ss(&["-xn"])?, &self.inodes);
        }
        backlog
    }
}

/// Runs the controller loop on its own thread.
pub fn spawn(interval_us: Arc<AtomicU64>, mut ctl: Controller, mut probe: Probe) {
    thread::spawn(move || {
        let mut next_log = Instant::now() + LOG_EVERY;
        let (mut ticks, mut busy, mut blind, mut max_backlog) = (0u32, 0u32, 0u32, 0u64);
        let (mut lo, mut hi) = (u64::MAX, 0u64);
        loop {
            thread::sleep(TICK);
            let backlog = probe.sample();
            let cur = interval_us.load(Ordering::Relaxed);
            let next = ctl.step(cur, backlog);
            interval_us.store(next, Ordering::Relaxed);

            ticks += 1;
            match backlog {
                Some(b) if b > 0 => {
                    busy += 1;
                    max_backlog = max_backlog.max(b);
                }
                None => blind += 1,
                _ => {}
            }
            (lo, hi) = (lo.min(next), hi.max(next));

            if Instant::now() >= next_log {
                eprintln!(
                    "adapt last {}s: interval {:.2}..{:.2}ms now {:.2}ms, backlog seen {busy}/{ticks} max {max_backlog}B, unreadable {blind}/{ticks}",
                    LOG_EVERY.as_secs(),
                    lo as f64 / 1000.0,
                    hi as f64 / 1000.0,
                    next as f64 / 1000.0
                );
                (ticks, busy, blind, max_backlog) = (0, 0, 0, 0);
                (lo, hi) = (u64::MAX, 0);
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
        assert_eq!(find_compositor_inodes(SS_XPN, 72154, "gnome-shell"), vec![307551]);
        assert!(find_compositor_inodes(SS_XPN, 1, "gnome-shell").is_empty());
    }

    #[test]
    fn reads_backlog_of_known_inodes() {
        assert_eq!(backlog_of(SS_XPN, &[307551]), Some(52));
        assert_eq!(backlog_of(SS_XPN, &[999]), None);
    }

    #[test]
    fn backlog_widens_and_quiet_narrows() {
        let mut c = Controller::new(1000, 16000);
        assert_eq!(c.step(4000, Some(52)), 6000);
        assert_eq!(c.step(15000, Some(1)), 16000);
        let mut cur = 4000;
        for _ in 0..QUIET_TICKS {
            cur = c.step(cur, Some(0));
        }
        assert_eq!(cur, 3750);
        assert_eq!(c.step(1100, None), 1100);
        let mut low = 1100;
        for _ in 0..QUIET_TICKS {
            low = c.step(low, Some(0));
        }
        assert_eq!(low, 1000);
    }
}
