//! Finds the socket adaptive mode watches, with nothing to configure.
//!
//! The Synergy client is the process holding the other end of a TCP
//! connection to our listen port. The display server is the process
//! listening on a Wayland socket (`$XDG_RUNTIME_DIR/wayland-N`) or an X11
//! socket (`/tmp/.X11-unix/XN`, plain or abstract). Cursor moves the desktop
//! has not taken yet pile up on the display server's end of the client's
//! connection to it: on Wayland that is the libei socket, which the portal
//! hands over without a path; on X11 it is the client's X connection.
//!
//! Sockets are listed through NETLINK_SOCK_DIAG (inet_diag and unix_diag)
//! and matched to processes through `/proc/<pid>/fd`; neither needs extra
//! privileges for processes of the same user. On other systems nothing is
//! found.

use std::fmt;
use std::net::SocketAddr;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Process {
    pub pid: u32,
    pub name: String,
}

impl fmt::Display for Process {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}[{}]", self.name, self.pid)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    /// The compositor's end of the client's libei socket (Wayland).
    Libei,
    /// The X server's end of the client's X connection.
    X11,
}

impl Channel {
    pub fn as_str(self) -> &'static str {
        match self {
            Channel::Libei => "libei",
            Channel::X11 => "X11",
        }
    }
}

/// Where the backlog of cursor moves can be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signal {
    pub client: Process,
    pub display: Process,
    pub channel: Channel,
    /// Unix socket inodes on the display server's side; the sum of their
    /// receive queues is the backlog.
    pub inodes: Vec<u32>,
}

impl fmt::Display for Signal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let n = self.inodes.len();
        write!(
            f,
            "{} -> {} via {}, {n} socket{}",
            self.client,
            self.display,
            self.channel.as_str(),
            if n == 1 { "" } else { "s" }
        )
    }
}

/// Who holds the other end of a connection the relay accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Peer {
    /// A process of this user on this machine.
    Local(Process),
    /// A socket on this machine that the user with this uid owns.
    OtherUser(u32),
    /// No socket on this machine has that address.
    Remote,
}

/// Finds the process at the other end of the connection whose ends are
/// `ours` (the relay's side) and `theirs`. Works in either mode.
pub fn peer(ours: SocketAddr, theirs: SocketAddr) -> Result<Peer, String> {
    #[cfg(target_os = "linux")]
    return linux::peer(ours, theirs);
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (ours, theirs);
        Err("not supported on this system".into())
    }
}

/// Looks for the client connected to `listen` and the sockets its cursor
/// moves wait in. The error says why nothing was found.
pub fn detect(listen: SocketAddr) -> Result<Signal, String> {
    #[cfg(target_os = "linux")]
    return linux::detect(listen);
    #[cfg(not(target_os = "linux"))]
    {
        let _ = listen;
        Err("not supported on this system".into())
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{Channel, Peer, Process, Signal};
    use std::collections::{HashMap, HashSet};
    use std::ffi::OsStr;
    use std::io;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::fs::MetadataExt;

    const AF_UNIX: u8 = 1;
    const AF_INET: u8 = 2;
    const AF_INET6: u8 = 10;
    const IPPROTO_TCP: u8 = 6;
    const TCP_ESTABLISHED: u8 = 1;
    const TCP_LISTEN: u8 = 10;
    const AF_NETLINK: i32 = 16;
    const SOCK_DGRAM: i32 = 2;
    const SOCK_CLOEXEC: i32 = 0o2000000;
    const NETLINK_SOCK_DIAG: i32 = 4;
    const SOCK_DIAG_BY_FAMILY: u16 = 20;
    const NLM_F_REQUEST: u16 = 1;
    const NLM_F_DUMP: u16 = 0x300;
    const NLMSG_ERROR: u16 = 2;
    const NLMSG_DONE: u16 = 3;
    const NLMSG_HDR: usize = 16;
    const UDIAG_SHOW_NAME: u32 = 0x1;
    const UDIAG_SHOW_PEER: u32 = 0x4;
    const UNIX_DIAG_NAME: u16 = 0;
    const UNIX_DIAG_PEER: u16 = 2;
    /// struct unix_diag_msg
    const UNIX_DIAG_MSG: usize = 16;
    /// struct inet_diag_msg up to and including idiag_inode.
    const INET_DIAG_MSG: usize = 72;
    const INET_UID_AT: usize = 64;
    const INET_INODE_AT: usize = 68;

    unsafe extern "C" {
        fn socket(domain: i32, ty: i32, protocol: i32) -> i32;
        fn send(fd: i32, buf: *const u8, len: usize, flags: i32) -> isize;
        fn recv(fd: i32, buf: *mut u8, len: usize, flags: i32) -> isize;
    }

    /// An established TCP socket, addresses as seen from its own side.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) struct TcpSock {
        pub src: SocketAddr,
        pub dst: SocketAddr,
        pub inode: u32,
        pub uid: u32,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) struct UnixSock {
        pub inode: u32,
        pub listening: bool,
        /// Bound or inherited path; abstract names start with `@`.
        pub name: Option<String>,
        /// Inode of the other end, 0 if not connected.
        pub peer: u32,
    }

    /// Socket inodes held by each process this user can see.
    #[derive(Debug, Default)]
    pub(super) struct Procs {
        pub owners: HashMap<u32, Vec<u32>>,
        pub fds: HashMap<u32, Vec<u32>>,
        pub names: HashMap<u32, String>,
    }

    impl Procs {
        pub fn scan() -> Self {
            let mut p = Procs::default();
            let Ok(dir) = std::fs::read_dir("/proc") else {
                return p;
            };
            for e in dir.flatten() {
                let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
                    continue;
                };
                let Ok(fds) = std::fs::read_dir(e.path().join("fd")) else {
                    continue;
                };
                let mut socks: Vec<u32> = fds
                    .flatten()
                    .filter_map(|fd| socket_inode(std::fs::read_link(fd.path()).ok()?.as_os_str()))
                    .collect();
                if socks.is_empty() {
                    continue;
                }
                socks.sort_unstable();
                socks.dedup();
                for &ino in &socks {
                    p.owners.entry(ino).or_default().push(pid);
                }
                if let Ok(name) = std::fs::read_to_string(e.path().join("comm")) {
                    p.names.insert(pid, name.trim_end().to_string());
                }
                p.fds.insert(pid, socks);
            }
            for pids in p.owners.values_mut() {
                pids.sort_unstable();
            }
            p
        }

        fn owners(&self, inode: u32) -> &[u32] {
            self.owners.get(&inode).map_or(&[], Vec::as_slice)
        }

        fn process(&self, pid: u32) -> Process {
            Process {
                pid,
                name: self.names.get(&pid).cloned().unwrap_or_default(),
            }
        }
    }

    /// The first process but `skip` that holds the socket `inode`. Stops
    /// at the first one found and reads the name of that one only, unlike
    /// `Procs::scan`, which looks at every socket of every process.
    pub(super) fn holder(inode: u32, skip: u32) -> Option<Process> {
        let dir = std::fs::read_dir("/proc").ok()?;
        for e in dir.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            if pid == skip {
                continue;
            }
            let Ok(fds) = std::fs::read_dir(e.path().join("fd")) else {
                continue;
            };
            let held = fds.flatten().any(|fd| {
                std::fs::read_link(fd.path())
                    .is_ok_and(|l| socket_inode(l.as_os_str()) == Some(inode))
            });
            if held {
                let name = std::fs::read_to_string(e.path().join("comm"))
                    .map(|n| n.trim_end().to_string())
                    .unwrap_or_default();
                return Some(Process { pid, name });
            }
        }
        None
    }

    fn socket_inode(link: &OsStr) -> Option<u32> {
        link.to_str()?
            .strip_prefix("socket:[")?
            .strip_suffix(']')?
            .parse()
            .ok()
    }

    pub fn detect(listen: SocketAddr) -> Result<Signal, String> {
        let failed = |e: io::Error| format!("socket diagnostics failed: {e}");
        let mut nl = Netlink::open().map_err(failed)?;
        let mut tcp = Vec::new();
        for family in [AF_INET, AF_INET6] {
            let msgs = nl.dump(&inet_request(family)).map_err(failed)?;
            tcp.extend(msgs.iter().filter_map(|m| parse_inet(m)));
        }
        let candidates = client_inodes(listen, &tcp);
        if candidates.is_empty() {
            return Err(format!("no Synergy client connected to {listen}"));
        }
        let unix: Vec<UnixSock> = nl
            .dump(&unix_request())
            .map_err(failed)?
            .iter()
            .filter_map(|m| parse_unix(m))
            .collect();
        find(
            listen,
            &candidates,
            &unix,
            &Procs::scan(),
            std::process::id(),
            &runtime_dir(),
        )
    }

    pub fn peer(ours: SocketAddr, theirs: SocketAddr) -> Result<Peer, String> {
        let failed = |e: io::Error| format!("socket diagnostics failed: {e}");
        let mut nl = Netlink::open().map_err(failed)?;
        let mut tcp = Vec::new();
        for family in [AF_INET, AF_INET6] {
            let msgs = nl.dump(&inet_request(family)).map_err(failed)?;
            tcp.extend(msgs.iter().filter_map(|m| parse_inet(m)));
        }
        let me = std::process::id();
        let uid = std::fs::metadata("/proc/self").map_or(0, |m| m.uid());
        match peer_socket(ours, theirs, &tcp, uid) {
            PeerSock::Mine(inode) => holder(inode, me)
                .map(Peer::Local)
                .ok_or_else(|| format!("cannot find the process holding {theirs}")),
            PeerSock::Other(uid) => Ok(Peer::OtherUser(uid)),
            PeerSock::Remote => Ok(Peer::Remote),
        }
    }

    /// The socket at the other end of a connection, as `peer_socket` sees it.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum PeerSock {
        /// Owned by the given user; its inode.
        Mine(u32),
        /// Owned by another user; that uid.
        Other(u32),
        /// Not on this machine.
        Remote,
    }

    /// Looks among `tcp` for the far end of the connection from `ours` to
    /// `theirs`, and whether user `uid` owns it.
    pub(super) fn peer_socket(
        ours: SocketAddr,
        theirs: SocketAddr,
        tcp: &[TcpSock],
        uid: u32,
    ) -> PeerSock {
        let canon = |a: SocketAddr| SocketAddr::new(a.ip().to_canonical(), a.port());
        let (ours, theirs) = (canon(ours), canon(theirs));
        match tcp.iter().find(|s| s.src == theirs && s.dst == ours) {
            None => PeerSock::Remote,
            Some(s) if s.uid != uid => PeerSock::Other(s.uid),
            Some(s) => PeerSock::Mine(s.inode),
        }
    }

    fn runtime_dir() -> String {
        match std::env::var("XDG_RUNTIME_DIR") {
            Ok(d) if !d.is_empty() => d.trim_end_matches('/').to_string(),
            _ => {
                let uid = std::fs::metadata("/proc/self").map_or(0, |m| m.uid());
                format!("/run/user/{uid}")
            }
        }
    }

    /// Inodes of the client ends of connections to `listen`, newest first.
    /// Only connections whose other end is also on this machine count.
    pub(super) fn client_inodes(listen: SocketAddr, tcp: &[TcpSock]) -> Vec<u32> {
        let ip = listen.ip().to_canonical();
        let mut found: Vec<u32> = tcp
            .iter()
            .filter(|s| {
                s.dst.port() == listen.port()
                    && (ip.is_unspecified() || s.dst.ip() == ip)
                    && tcp.iter().any(|o| o.src == s.dst && o.dst == s.src)
            })
            .map(|s| s.inode)
            .collect();
        found.sort_unstable_by(|a, b| b.cmp(a));
        found.dedup();
        found
    }

    fn is_wayland(name: &str, runtime: &str) -> bool {
        name.strip_prefix(runtime)
            .and_then(|rest| rest.strip_prefix("/wayland-"))
            .is_some_and(all_digits)
    }

    fn is_x11(name: &str) -> bool {
        name.trim_start_matches('@')
            .strip_prefix("/tmp/.X11-unix/X")
            .is_some_and(all_digits)
    }

    fn all_digits(s: &str) -> bool {
        !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
    }

    /// Picks the client among the owners of `candidates` (not `me`) and the
    /// display server's ends of its unix sockets. libei wins over X11.
    pub(super) fn find(
        listen: SocketAddr,
        candidates: &[u32],
        unix: &[UnixSock],
        procs: &Procs,
        me: u32,
        runtime: &str,
    ) -> Result<Signal, String> {
        let client_pid = candidates
            .iter()
            .find_map(|&ino| procs.owners(ino).iter().copied().find(|&p| p != me))
            .ok_or_else(|| format!("cannot find the client process connected to {listen}"))?;
        let client = procs.process(client_pid);

        let by_inode: HashMap<u32, &UnixSock> = unix.iter().map(|s| (s.inode, s)).collect();
        let servers = |is_server: &dyn Fn(&str) -> bool| -> HashSet<u32> {
            unix.iter()
                .filter(|s| s.listening && s.name.as_deref().is_some_and(is_server))
                .flat_map(|s| procs.owners(s.inode).iter().copied())
                .collect()
        };
        let wayland = servers(&|n| is_wayland(n, runtime));
        let x11 = servers(&is_x11);

        let mut peers: Vec<&UnixSock> = procs
            .fds
            .get(&client_pid)
            .into_iter()
            .flatten()
            .filter_map(|ino| by_inode.get(ino))
            .filter(|s| s.peer != 0)
            .filter_map(|s| by_inode.get(&s.peer).copied())
            .collect();
        peers.sort_unstable_by_key(|s| s.inode);
        peers.dedup_by_key(|s| s.inode);

        let pick = |servers: &HashSet<u32>, wanted: &dyn Fn(&UnixSock) -> bool| {
            let mut ends: Vec<(u32, u32)> = peers
                .iter()
                .filter(|s| wanted(s))
                .filter_map(|s| {
                    let pid = procs.owners(s.inode).iter().find(|p| servers.contains(p))?;
                    Some((*pid, s.inode))
                })
                .collect();
            ends.sort_unstable();
            let pid = ends.first()?.0;
            let inodes: Vec<u32> = ends
                .into_iter()
                .filter(|e| e.0 == pid)
                .map(|e| e.1)
                .collect();
            Some((pid, inodes))
        };
        let (channel, (pid, inodes)) = if let Some(f) = pick(&wayland, &|s| s.name.is_none()) {
            (Channel::Libei, f)
        } else if let Some(f) = pick(&x11, &|s| s.name.as_deref().is_some_and(is_x11)) {
            (Channel::X11, f)
        } else {
            return Err(format!(
                "{client} has no libei socket to a Wayland compositor and no X server connection"
            ));
        };
        Ok(Signal {
            client,
            display: procs.process(pid),
            channel,
            inodes,
        })
    }

    struct Netlink {
        fd: OwnedFd,
        seq: u32,
    }

    impl Netlink {
        fn open() -> io::Result<Self> {
            // SAFETY: plain syscall; the result is checked before use.
            let fd = unsafe { socket(AF_NETLINK, SOCK_DGRAM | SOCK_CLOEXEC, NETLINK_SOCK_DIAG) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: fd is a fresh descriptor that nothing else owns.
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            Ok(Self { fd, seq: 0 })
        }

        /// Sends one dump request and returns the body of every reply.
        fn dump(&mut self, body: &[u8]) -> io::Result<Vec<Vec<u8>>> {
            self.seq = self.seq.wrapping_add(1);
            let len = (NLMSG_HDR + body.len()) as u32;
            let mut req = Vec::with_capacity(len as usize);
            req.extend_from_slice(&len.to_ne_bytes());
            req.extend_from_slice(&SOCK_DIAG_BY_FAMILY.to_ne_bytes());
            req.extend_from_slice(&(NLM_F_REQUEST | NLM_F_DUMP).to_ne_bytes());
            req.extend_from_slice(&self.seq.to_ne_bytes());
            req.extend_from_slice(&0u32.to_ne_bytes());
            req.extend_from_slice(body);
            // SAFETY: req is a valid buffer of the given length.
            let n = unsafe { send(self.fd.as_raw_fd(), req.as_ptr(), req.len(), 0) };
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut out = Vec::new();
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                // SAFETY: buf is writable for its full length.
                let n = unsafe { recv(self.fd.as_raw_fd(), buf.as_mut_ptr(), buf.len(), 0) };
                if n < 0 {
                    let e = io::Error::last_os_error();
                    if e.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(e);
                }
                if n == 0 {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                if split(&buf[..n as usize], &mut out)? {
                    return Ok(out);
                }
            }
        }
    }

    fn u16_at(b: &[u8], at: usize) -> Option<u16> {
        Some(u16::from_ne_bytes(b.get(at..at + 2)?.try_into().ok()?))
    }

    fn u32_at(b: &[u8], at: usize) -> Option<u32> {
        Some(u32::from_ne_bytes(b.get(at..at + 4)?.try_into().ok()?))
    }

    /// Appends the body of each message in one datagram to `out`. True once
    /// the end of the dump is seen.
    pub(super) fn split(buf: &[u8], out: &mut Vec<Vec<u8>>) -> io::Result<bool> {
        let bad = || io::Error::new(io::ErrorKind::InvalidData, "malformed netlink reply");
        let mut at = 0;
        while at + NLMSG_HDR <= buf.len() {
            let len = u32_at(buf, at).ok_or_else(bad)? as usize;
            let ty = u16_at(buf, at + 4).ok_or_else(bad)?;
            if len < NLMSG_HDR || at + len > buf.len() {
                return Err(bad());
            }
            match ty {
                NLMSG_DONE => return Ok(true),
                NLMSG_ERROR => {
                    let code = u32_at(buf, at + NLMSG_HDR).ok_or_else(bad)? as i32;
                    return if code == 0 {
                        Ok(true)
                    } else {
                        Err(io::Error::from_raw_os_error(-code))
                    };
                }
                _ => out.push(buf[at + NLMSG_HDR..at + len].to_vec()),
            }
            at += (len + 3) & !3;
        }
        Ok(false)
    }

    /// struct inet_diag_req_v2 for every established TCP socket.
    fn inet_request(family: u8) -> Vec<u8> {
        let mut b = vec![family, IPPROTO_TCP, 0, 0];
        b.extend_from_slice(&(1u32 << TCP_ESTABLISHED).to_ne_bytes());
        b.extend_from_slice(&[0u8; 48]); // struct inet_diag_sockid
        b
    }

    /// struct unix_diag_req for every unix socket, with names and peers.
    fn unix_request() -> Vec<u8> {
        let mut b = vec![AF_UNIX, 0, 0, 0];
        b.extend_from_slice(&u32::MAX.to_ne_bytes()); // all states
        b.extend_from_slice(&0u32.to_ne_bytes()); // any inode
        b.extend_from_slice(&(UDIAG_SHOW_NAME | UDIAG_SHOW_PEER).to_ne_bytes());
        b.extend_from_slice(&u32::MAX.to_ne_bytes()); // no cookie
        b.extend_from_slice(&u32::MAX.to_ne_bytes());
        b
    }

    fn ip_at(family: u8, b: &[u8]) -> Option<IpAddr> {
        match family {
            AF_INET => Some(IpAddr::V4(Ipv4Addr::from(
                <[u8; 4]>::try_from(b.get(..4)?).ok()?,
            ))),
            AF_INET6 => Some(
                IpAddr::V6(Ipv6Addr::from(<[u8; 16]>::try_from(b.get(..16)?).ok()?)).to_canonical(),
            ),
            _ => None,
        }
    }

    /// One struct inet_diag_msg. IPv4 mapped IPv6 addresses come out as IPv4.
    pub(super) fn parse_inet(m: &[u8]) -> Option<TcpSock> {
        if m.len() < INET_DIAG_MSG || m[1] != TCP_ESTABLISHED {
            return None;
        }
        let family = m[0];
        let sport = u16::from_be_bytes([m[4], m[5]]);
        let dport = u16::from_be_bytes([m[6], m[7]]);
        Some(TcpSock {
            src: SocketAddr::new(ip_at(family, &m[8..])?, sport),
            dst: SocketAddr::new(ip_at(family, &m[24..])?, dport),
            inode: u32_at(m, INET_INODE_AT)?,
            uid: u32_at(m, INET_UID_AT)?,
        })
    }

    fn sock_name(data: &[u8]) -> String {
        let (prefix, rest) = match data.split_first() {
            Some((0, rest)) => ("@", rest),
            _ => ("", data),
        };
        let end = rest.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
        format!("{prefix}{}", String::from_utf8_lossy(&rest[..end]))
    }

    /// One struct unix_diag_msg with its NAME and PEER attributes.
    pub(super) fn parse_unix(m: &[u8]) -> Option<UnixSock> {
        if m.len() < UNIX_DIAG_MSG || m[0] != AF_UNIX {
            return None;
        }
        let mut s = UnixSock {
            inode: u32_at(m, 4)?,
            listening: m[2] == TCP_LISTEN,
            name: None,
            peer: 0,
        };
        let mut at = UNIX_DIAG_MSG;
        while at + 4 <= m.len() {
            let len = u16_at(m, at)? as usize;
            let ty = u16_at(m, at + 2)?;
            if len < 4 || at + len > m.len() {
                break;
            }
            let data = &m[at + 4..at + len];
            match ty {
                UNIX_DIAG_NAME if !data.is_empty() => s.name = Some(sock_name(data)),
                UNIX_DIAG_PEER => s.peer = u32_at(data, 0)?,
                _ => {}
            }
            at += (len + 3) & !3;
        }
        Some(s)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::net::{TcpListener, TcpStream};
        use std::os::linux::net::SocketAddrExt;
        use std::os::unix::net::{UnixListener, UnixStream};

        fn msg(ty: u16, body: &[u8]) -> Vec<u8> {
            let len = (NLMSG_HDR + body.len()) as u32;
            let mut b = len.to_ne_bytes().to_vec();
            b.extend_from_slice(&ty.to_ne_bytes());
            b.extend_from_slice(&[0u8; 10]);
            b.extend_from_slice(body);
            while b.len() % 4 != 0 {
                b.push(0);
            }
            b
        }

        fn attr(ty: u16, data: &[u8]) -> Vec<u8> {
            let mut b = ((4 + data.len()) as u16).to_ne_bytes().to_vec();
            b.extend_from_slice(&ty.to_ne_bytes());
            b.extend_from_slice(data);
            while b.len() % 4 != 0 {
                b.push(0);
            }
            b
        }

        fn unix_msg(inode: u32, state: u8, attrs: &[Vec<u8>]) -> Vec<u8> {
            let mut b = vec![AF_UNIX, 1, state, 0];
            b.extend_from_slice(&inode.to_ne_bytes());
            b.extend_from_slice(&[0xff; 8]);
            for a in attrs {
                b.extend_from_slice(a);
            }
            b
        }

        fn inet_msg(
            family: u8,
            src: &[u8],
            sport: u16,
            dst: &[u8],
            dport: u16,
            ino: u32,
        ) -> Vec<u8> {
            let mut b = vec![family, TCP_ESTABLISHED, 0, 0];
            b.extend_from_slice(&sport.to_be_bytes());
            b.extend_from_slice(&dport.to_be_bytes());
            let mut a = [0u8; 16];
            a[..src.len()].copy_from_slice(src);
            b.extend_from_slice(&a);
            let mut a = [0u8; 16];
            a[..dst.len()].copy_from_slice(dst);
            b.extend_from_slice(&a);
            b.extend_from_slice(&[0u8; 28]); // if, cookie, expires, queues, uid
            b.extend_from_slice(&ino.to_ne_bytes());
            b
        }

        #[test]
        fn splits_a_multipart_reply() {
            let mut buf = msg(SOCK_DIAG_BY_FAMILY, b"abc");
            buf.extend(msg(SOCK_DIAG_BY_FAMILY, b"defgh"));
            let mut out = Vec::new();
            assert!(!split(&buf, &mut out).unwrap());
            assert_eq!(out, [b"abc".to_vec(), b"defgh".to_vec()]);
            assert!(split(&msg(NLMSG_DONE, &[0; 4]), &mut out).unwrap());
            assert_eq!(out.len(), 2);
            let err = split(&msg(NLMSG_ERROR, &(-13i32).to_ne_bytes()), &mut out).unwrap_err();
            assert_eq!(err.raw_os_error(), Some(13));
            let mut cut = msg(SOCK_DIAG_BY_FAMILY, b"abcdefgh");
            cut.truncate(20);
            assert!(split(&cut, &mut out).is_err());
        }

        #[test]
        fn parses_unix_names_and_peers() {
            let m = unix_msg(
                33688,
                TCP_LISTEN,
                &[attr(UNIX_DIAG_NAME, b"/run/user/1000/wayland-0")],
            );
            assert_eq!(
                parse_unix(&m),
                Some(UnixSock {
                    inode: 33688,
                    listening: true,
                    name: Some("/run/user/1000/wayland-0".into()),
                    peer: 0,
                })
            );
            let m = unix_msg(
                7,
                TCP_ESTABLISHED,
                &[
                    attr(UNIX_DIAG_NAME, b"\0/tmp/.X11-unix/X99"),
                    attr(3, &[1, 2, 3, 4, 5]),
                    attr(UNIX_DIAG_PEER, &8u32.to_ne_bytes()),
                ],
            );
            let s = parse_unix(&m).unwrap();
            assert_eq!(s.name.as_deref(), Some("@/tmp/.X11-unix/X99"));
            assert_eq!((s.listening, s.peer), (false, 8));
            let s = parse_unix(&unix_msg(9, TCP_ESTABLISHED, &[])).unwrap();
            assert_eq!((s.name, s.peer), (None, 0));
            assert_eq!(parse_unix(&[AF_UNIX, 0, 0]), None);
        }

        #[test]
        fn parses_inet_and_unmaps_ipv4() {
            let m = inet_msg(AF_INET, &[127, 0, 0, 1], 44350, &[127, 0, 0, 1], 24800, 42);
            assert_eq!(
                parse_inet(&m),
                Some(TcpSock {
                    src: "127.0.0.1:44350".parse().unwrap(),
                    dst: "127.0.0.1:24800".parse().unwrap(),
                    inode: 42,
                    uid: 0,
                })
            );
            let mapped = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 127, 0, 0, 1];
            let m = inet_msg(AF_INET6, &mapped, 24800, &mapped, 44350, 43);
            let s = parse_inet(&m).unwrap();
            assert_eq!(s.src, "127.0.0.1:24800".parse().unwrap());
            assert_eq!(parse_inet(&m[..40]), None);
        }

        fn tcp(src: &str, dst: &str, inode: u32) -> TcpSock {
            TcpSock {
                src: src.parse().unwrap(),
                dst: dst.parse().unwrap(),
                inode,
                uid: 1000,
            }
        }

        #[test]
        fn reads_the_owner_uid() {
            let mut m = inet_msg(AF_INET, &[127, 0, 0, 1], 44350, &[127, 0, 0, 1], 24800, 42);
            m[INET_UID_AT..INET_UID_AT + 4].copy_from_slice(&1001u32.to_ne_bytes());
            assert_eq!(parse_inet(&m).unwrap().uid, 1001);
        }

        #[test]
        fn the_peer_is_the_far_end_of_this_connection() {
            let ours: SocketAddr = "127.0.0.1:24800".parse().unwrap();
            let mut other = tcp("127.0.0.1:40002", "127.0.0.1:24800", 30);
            other.uid = 1001;
            let socks = [
                tcp("127.0.0.1:40000", "127.0.0.1:24800", 10),
                tcp("127.0.0.1:24800", "127.0.0.1:40000", 11),
                other,
                tcp("127.0.0.1:24800", "127.0.0.1:40002", 31),
                tcp("127.0.0.1:24800", "192.0.2.5:40003", 32),
            ];
            let at = |s: &str| peer_socket(ours, s.parse().unwrap(), &socks, 1000);
            assert_eq!(at("127.0.0.1:40000"), PeerSock::Mine(10));
            assert_eq!(at("127.0.0.1:40002"), PeerSock::Other(1001));
            assert_eq!(at("192.0.2.5:40003"), PeerSock::Remote);
            // Our end seen as IPv4 mapped IPv6 on a dual stack listener.
            let mapped: SocketAddr = "[::ffff:127.0.0.1]:24800".parse().unwrap();
            let theirs: SocketAddr = "[::ffff:127.0.0.1]:40000".parse().unwrap();
            assert_eq!(
                peer_socket(mapped, theirs, &socks, 1000),
                PeerSock::Mine(10)
            );
        }

        #[test]
        fn finds_the_process_at_the_far_end() {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
            let (s, _) = l.accept().unwrap();
            let theirs = s.peer_addr().unwrap();
            // The far end is in this process, which `peer` never picks.
            assert_eq!(
                peer(s.local_addr().unwrap(), theirs),
                Err(format!("cannot find the process holding {theirs}"))
            );
            let far: SocketAddr = "192.0.2.5:40003".parse().unwrap();
            assert_eq!(peer(s.local_addr().unwrap(), far), Ok(Peer::Remote));
            drop(c);
        }

        #[test]
        fn the_holder_of_a_socket_is_found_by_its_inode() {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
            let me = std::process::id();
            let comm = std::fs::read_to_string("/proc/self/comm").unwrap();
            let ino = inode_of(c.as_raw_fd());
            assert_eq!(
                holder(ino, 0),
                Some(Process {
                    pid: me,
                    name: comm.trim_end().to_string()
                })
            );
            assert_eq!(
                holder(ino, me),
                None,
                "the skipped process is not looked at"
            );
            assert_eq!(holder(0, 0), None, "no socket has inode 0");
        }

        #[test]
        fn client_ends_need_a_local_peer() {
            let listen: SocketAddr = "127.0.0.1:24800".parse().unwrap();
            let socks = [
                tcp("127.0.0.1:40000", "127.0.0.1:24800", 10),
                tcp("127.0.0.1:24800", "127.0.0.1:40000", 11),
                tcp("127.0.0.1:40002", "127.0.0.1:24800", 30),
                tcp("127.0.0.1:24800", "127.0.0.1:40002", 31),
                // Our own connection to the real server, same port.
                tcp("192.0.2.5:35614", "192.0.2.10:24800", 20),
                // A peer on another machine.
                tcp("127.0.0.1:40001", "127.0.0.1:24800", 21),
            ];
            assert_eq!(client_inodes(listen, &socks), [30, 10]);
            let any: SocketAddr = "0.0.0.0:24800".parse().unwrap();
            assert_eq!(client_inodes(any, &socks), [30, 10]);
            let other: SocketAddr = "127.0.0.2:24800".parse().unwrap();
            assert!(client_inodes(other, &socks).is_empty());
        }

        fn us(inode: u32, listening: bool, name: Option<&str>, peer: u32) -> UnixSock {
            UnixSock {
                inode,
                listening,
                name: name.map(str::to_string),
                peer,
            }
        }

        const ME: u32 = 500;
        const CLIENT: u32 = 72154;
        const SHELL: u32 = 3502;
        const XWAYLAND: u32 = 4819;

        /// Modelled on `ss -xp` of a GNOME Wayland session.
        fn gnome() -> (Vec<UnixSock>, Procs) {
            let unix = vec![
                us(33688, true, Some("/run/user/1000/wayland-0"), 0),
                us(33685, true, Some("/tmp/.X11-unix/X0"), 0),
                us(33686, true, Some("@/tmp/.X11-unix/X1"), 0),
                // client <-> gnome-shell over wayland-0
                us(2722205, false, None, 2725133),
                us(2725133, false, Some("/run/user/1000/wayland-0"), 2722205),
                // client <-> gnome-shell libei
                us(2725187, false, None, 2725186),
                us(2725186, false, None, 2725187),
                // client <-> dbus
                us(2724331, false, None, 2726070),
                us(2726070, false, Some("/run/user/1000/bus"), 2724331),
                // client <-> Xwayland
                us(500, false, None, 501),
                us(501, false, Some("@/tmp/.X11-unix/X0"), 500),
            ];
            let mut p = Procs::default();
            p.fds
                .insert(CLIENT, vec![11, 2722205, 2725187, 2724331, 500]);
            p.fds.insert(SHELL, vec![33688, 33686, 2725133, 2725186]);
            p.fds.insert(XWAYLAND, vec![33685, 501]);
            p.fds.insert(2391, vec![2726070]);
            p.fds.insert(ME, vec![12]);
            for (&pid, inodes) in &p.fds {
                for &i in inodes {
                    p.owners.entry(i).or_default().push(pid);
                }
            }
            p.names.insert(CLIENT, "synergy-core".into());
            p.names.insert(SHELL, "gnome-shell".into());
            p.names.insert(XWAYLAND, "Xwayland".into());
            (unix, p)
        }

        fn find_gnome(unix: &[UnixSock], p: &Procs) -> Result<Signal, String> {
            let listen = "127.0.0.1:24800".parse().unwrap();
            find(listen, &[12, 11], unix, p, ME, "/run/user/1000")
        }

        #[test]
        fn prefers_the_pathless_compositor_end() {
            let (unix, p) = gnome();
            let s = find_gnome(&unix, &p).unwrap();
            assert_eq!(s.client.name, "synergy-core");
            assert_eq!(s.client.pid, CLIENT);
            assert_eq!(s.display.pid, SHELL);
            assert_eq!(s.channel, Channel::Libei);
            assert_eq!(s.inodes, [2725186]);
            assert_eq!(
                s.to_string(),
                "synergy-core[72154] -> gnome-shell[3502] via libei, 1 socket"
            );
        }

        #[test]
        fn falls_back_to_the_x_server_end() {
            let (mut unix, p) = gnome();
            unix.retain(|s| s.inode != 2725186);
            let s = find_gnome(&unix, &p).unwrap();
            assert_eq!((s.display.pid, s.channel), (XWAYLAND, Channel::X11));
            assert_eq!(s.inodes, [501]);
            // A compositor under another runtime dir is not a Wayland server.
            let (unix, p) = gnome();
            let listen = "127.0.0.1:24800".parse().unwrap();
            let s = find(listen, &[11], &unix, &p, ME, "/run/user/1001").unwrap();
            assert_eq!(s.channel, Channel::X11);
        }

        #[test]
        fn nothing_to_watch_is_an_error() {
            let (mut unix, p) = gnome();
            unix.retain(|s| s.inode != 2725186 && s.inode != 501);
            let e = find_gnome(&unix, &p).unwrap_err();
            assert!(e.contains("synergy-core[72154] has no libei socket"), "{e}");
            let listen = "127.0.0.1:24800".parse().unwrap();
            let e = find(listen, &[12], &unix, &p, ME, "/run/user/1000").unwrap_err();
            assert!(e.contains("cannot find the client process"), "{e}");
        }

        #[test]
        fn names_match_display_sockets_only() {
            assert!(is_wayland("/run/user/1000/wayland-0", "/run/user/1000"));
            assert!(is_wayland("/run/user/1000/wayland-12", "/run/user/1000"));
            assert!(!is_wayland(
                "/run/user/1000/wayland-0.lock",
                "/run/user/1000"
            ));
            assert!(!is_wayland("/run/user/1000/wayland-", "/run/user/1000"));
            assert!(!is_wayland("/run/user/1001/wayland-0", "/run/user/1000"));
            assert!(is_x11("/tmp/.X11-unix/X99"));
            assert!(is_x11("@/tmp/.X11-unix/X0"));
            assert!(!is_x11("/tmp/.X11-unix/Xa"));
            assert!(!is_x11("/tmp/.ICE-unix/1"));
        }

        fn inode_of(fd: i32) -> u32 {
            socket_inode(
                std::fs::read_link(format!("/proc/self/fd/{fd}"))
                    .unwrap()
                    .as_os_str(),
            )
            .unwrap()
        }

        #[test]
        fn the_kernel_lists_live_sockets() {
            let name = format!("synergy-middle-detect-{}", std::process::id());
            let addr = std::os::unix::net::SocketAddr::from_abstract_name(&name).unwrap();
            let l = UnixListener::bind_addr(&addr).unwrap();
            let c = UnixStream::connect_addr(&addr).unwrap();
            let (a, _) = l.accept().unwrap();
            let mut nl = Netlink::open().unwrap();
            let unix: Vec<UnixSock> = nl
                .dump(&unix_request())
                .unwrap()
                .iter()
                .filter_map(|m| parse_unix(m))
                .collect();
            let get = |ino: u32| unix.iter().find(|s| s.inode == ino).cloned().unwrap();
            let (li, ci, ai) = (
                inode_of(l.as_raw_fd()),
                inode_of(c.as_raw_fd()),
                inode_of(a.as_raw_fd()),
            );
            let want = format!("@{name}");
            assert_eq!(get(li), us(li, true, Some(&want), 0));
            assert_eq!(get(ci), us(ci, false, None, ai));
            assert_eq!(get(ai), us(ai, false, Some(&want), ci));

            let tl = TcpListener::bind("127.0.0.1:0").unwrap();
            let listen = tl.local_addr().unwrap();
            let tc = TcpStream::connect(listen).unwrap();
            let (_ta, _) = tl.accept().unwrap();
            let tcp: Vec<TcpSock> = nl
                .dump(&inet_request(AF_INET))
                .unwrap()
                .iter()
                .filter_map(|m| parse_inet(m))
                .collect();
            assert_eq!(client_inodes(listen, &tcp), [inode_of(tc.as_raw_fd())]);
            // The only client is this process, which never counts.
            let e = detect(listen).unwrap_err();
            assert!(e.contains("cannot find the client process"), "{e}");
        }
    }
}
