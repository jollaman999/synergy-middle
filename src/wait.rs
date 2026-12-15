//! Waiting on the relay's two sockets.
//!
//! `read_until` waits for bytes from the server or for a deadline, whichever
//! comes first. On Linux it uses `ppoll`, whose timeout is in nanoseconds;
//! a socket read timeout is rounded up to the kernel's millisecond tick,
//! which made a waiting move go out late.
//!
//! `ClientQueue` reports how many bytes the client has not read yet. On
//! loopback the bytes we send land in the client's receive queue at once and
//! are acknowledged, so our own send queue stays empty while the client is
//! not reading. The client's socket is looked up with NETLINK_SOCK_DIAG
//! instead. It only works when the client runs on this machine; otherwise
//! it reports nothing, as on other systems.

use std::io::{self, Read};
use std::net::TcpStream;
use std::time::Instant;

#[cfg(not(target_os = "linux"))]
use std::time::Duration;

/// Reads from `sock`, waiting at most until `deadline`. `Ok(None)` means the
/// deadline passed first.
#[cfg(target_os = "linux")]
pub fn read_until(
    mut sock: &TcpStream,
    buf: &mut [u8],
    deadline: Option<Instant>,
) -> io::Result<Option<usize>> {
    let wait = deadline.map(|d| d.saturating_duration_since(Instant::now()));
    if !linux::poll_in(sock, wait)? {
        return Ok(None);
    }
    sock.read(buf).map(Some)
}

/// Reads from `sock`, waiting at most until `deadline`. `Ok(None)` means the
/// deadline passed first.
#[cfg(not(target_os = "linux"))]
pub fn read_until(
    mut sock: &TcpStream,
    buf: &mut [u8],
    deadline: Option<Instant>,
) -> io::Result<Option<usize>> {
    /// Shortest read timeout; std rejects a zero timeout.
    const MIN_WAIT: Duration = Duration::from_micros(50);
    let wait = deadline.map(|d| d.saturating_duration_since(Instant::now()).max(MIN_WAIT));
    sock.set_read_timeout(wait)?;
    match sock.read(buf) {
        Ok(n) => Ok(Some(n)),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// Lets timers on this thread fire without the default 50 us slack.
pub fn precise_timers() {
    #[cfg(target_os = "linux")]
    linux::precise_timers();
}

/// Unread bytes on the client's side of the connection.
pub struct ClientQueue {
    #[cfg(target_os = "linux")]
    diag: Option<linux::PeerDiag>,
}

impl ClientQueue {
    pub fn new(client: &TcpStream) -> Self {
        #[cfg(target_os = "linux")]
        return Self {
            diag: linux::PeerDiag::open(client),
        };
        #[cfg(not(target_os = "linux"))]
        {
            let _ = client;
            Self {}
        }
    }

    /// Whether the client's queue can be seen at all.
    pub fn known(&self) -> bool {
        #[cfg(target_os = "linux")]
        return self.diag.is_some();
        #[cfg(not(target_os = "linux"))]
        false
    }

    /// Bytes sent to the client that it has not read yet; 0 when unknown.
    pub fn unread(&mut self) -> u32 {
        #[cfg(target_os = "linux")]
        if let Some(d) = &mut self.diag {
            return d.rqueue().unwrap_or(0);
        }
        0
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::{c_int, c_long, c_ulong, c_void};
    use std::io;
    use std::net::{SocketAddr, TcpStream};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::time::Duration;

    const POLLIN: i16 = 1;
    const PR_SET_TIMERSLACK: c_int = 29;

    const AF_INET: u8 = 2;
    const AF_INET6: u8 = 10;
    const IPPROTO_TCP: u8 = 6;
    const AF_NETLINK: c_int = 16;
    const SOCK_DGRAM: c_int = 2;
    const SOCK_CLOEXEC: c_int = 0o2000000;
    const NETLINK_SOCK_DIAG: c_int = 4;
    const SOCK_DIAG_BY_FAMILY: u16 = 20;
    const NLM_F_REQUEST: u16 = 1;
    const NLMSG_HDR: usize = 16;
    const REQ_LEN: usize = NLMSG_HDR + 56;
    /// `idiag_rqueue` in the reply: header + family/state/timer/retrans +
    /// 48-byte socket id + expires.
    const RQUEUE_AT: usize = NLMSG_HDR + 4 + 48 + 4;

    #[repr(C)]
    struct PollFd {
        fd: c_int,
        events: i16,
        revents: i16,
    }

    #[repr(C)]
    struct Timespec {
        tv_sec: c_long,
        tv_nsec: c_long,
    }

    unsafe extern "C" {
        fn ppoll(
            fds: *mut PollFd,
            nfds: c_ulong,
            timeout: *const Timespec,
            sigmask: *const c_void,
        ) -> c_int;
        fn prctl(option: c_int, ...) -> c_int;
        fn socket(domain: c_int, ty: c_int, protocol: c_int) -> c_int;
        fn send(fd: c_int, buf: *const u8, len: usize, flags: c_int) -> isize;
        fn recv(fd: c_int, buf: *mut u8, len: usize, flags: c_int) -> isize;
    }

    pub fn precise_timers() {
        // SAFETY: PR_SET_TIMERSLACK takes one unsigned long and only affects
        // the calling thread.
        unsafe { prctl(PR_SET_TIMERSLACK, 1 as c_ulong) };
    }

    /// True when `sock` has bytes (or end of stream, or an error) to read.
    pub fn poll_in(sock: &TcpStream, wait: Option<Duration>) -> io::Result<bool> {
        let mut pfd = PollFd {
            fd: sock.as_raw_fd(),
            events: POLLIN,
            revents: 0,
        };
        let ts = wait.map(|w| Timespec {
            tv_sec: w.as_secs() as c_long,
            tv_nsec: w.subsec_nanos() as c_long,
        });
        let tsp = ts
            .as_ref()
            .map_or(std::ptr::null(), |t| t as *const Timespec);
        // SAFETY: pfd and ts outlive the call; a null sigmask keeps the mask.
        let n = unsafe { ppoll(&mut pfd, 1, tsp, std::ptr::null()) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(n > 0)
    }

    /// Asks the kernel for the receive queue of the client's own socket.
    pub struct PeerDiag {
        fd: OwnedFd,
        req: [u8; REQ_LEN],
    }

    impl PeerDiag {
        /// `None` when the client's socket is not on this machine.
        pub fn open(client: &TcpStream) -> Option<Self> {
            let (local, peer) = (client.local_addr().ok()?, client.peer_addr().ok()?);
            Self::with_request(request(peer, local))
        }

        pub(super) fn with_request(req: [u8; REQ_LEN]) -> Option<Self> {
            // SAFETY: plain syscall; the result is checked before use.
            let fd = unsafe { socket(AF_NETLINK, SOCK_DGRAM | SOCK_CLOEXEC, NETLINK_SOCK_DIAG) };
            if fd < 0 {
                return None;
            }
            // SAFETY: fd is a fresh descriptor that nothing else owns.
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            let mut d = Self { fd, req };
            d.rqueue().ok()?;
            Some(d)
        }

        pub fn rqueue(&mut self) -> io::Result<u32> {
            // SAFETY: req is a valid buffer of the given length.
            let n = unsafe { send(self.fd.as_raw_fd(), self.req.as_ptr(), REQ_LEN, 0) };
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut buf = [0u8; 512];
            // SAFETY: buf is writable for its full length.
            let n = unsafe { recv(self.fd.as_raw_fd(), buf.as_mut_ptr(), buf.len(), 0) };
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            parse_reply(&buf[..n as usize])
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "socket not found"))
        }
    }

    /// An inet_diag request for the socket whose own address is `src` and
    /// whose remote address is `dst`.
    pub(super) fn request(src: SocketAddr, dst: SocketAddr) -> [u8; REQ_LEN] {
        let mut b = Vec::with_capacity(REQ_LEN);
        b.extend_from_slice(&(REQ_LEN as u32).to_ne_bytes());
        b.extend_from_slice(&SOCK_DIAG_BY_FAMILY.to_ne_bytes());
        b.extend_from_slice(&NLM_F_REQUEST.to_ne_bytes());
        b.extend_from_slice(&0u32.to_ne_bytes()); // seq
        b.extend_from_slice(&0u32.to_ne_bytes()); // pid
        // struct inet_diag_req_v2
        let family = if src.is_ipv4() { AF_INET } else { AF_INET6 };
        b.extend_from_slice(&[family, IPPROTO_TCP, 0, 0]);
        b.extend_from_slice(&u32::MAX.to_ne_bytes()); // all states
        // struct inet_diag_sockid
        b.extend_from_slice(&src.port().to_be_bytes());
        b.extend_from_slice(&dst.port().to_be_bytes());
        b.extend_from_slice(&addr16(src));
        b.extend_from_slice(&addr16(dst));
        b.extend_from_slice(&0u32.to_ne_bytes()); // any interface
        b.extend_from_slice(&u32::MAX.to_ne_bytes()); // no cookie
        b.extend_from_slice(&u32::MAX.to_ne_bytes());
        b.try_into().expect("request length")
    }

    fn addr16(a: SocketAddr) -> [u8; 16] {
        match a {
            SocketAddr::V4(v4) => {
                let mut b = [0u8; 16];
                b[..4].copy_from_slice(&v4.ip().octets());
                b
            }
            SocketAddr::V6(v6) => v6.ip().octets(),
        }
    }

    /// Pulls `idiag_rqueue` out of a reply; an error reply yields `None`.
    pub(super) fn parse_reply(b: &[u8]) -> Option<u32> {
        let ty = u16::from_ne_bytes(b.get(4..6)?.try_into().ok()?);
        if ty != SOCK_DIAG_BY_FAMILY {
            return None;
        }
        Some(u32::from_ne_bytes(
            b.get(RQUEUE_AT..RQUEUE_AT + 4)?.try_into().ok()?,
        ))
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;
    use std::time::Duration;

    fn pair() -> (TcpStream, TcpStream) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let a = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (b, _) = l.accept().unwrap();
        (a, b)
    }

    #[test]
    fn deadline_passes_without_data() {
        let (_a, b) = pair();
        let mut buf = [0u8; 8];
        let t0 = Instant::now();
        let due = t0 + Duration::from_micros(1500);
        assert_eq!(read_until(&b, &mut buf, Some(due)).unwrap(), None);
        let late = Instant::now().duration_since(due);
        assert!(late < Duration::from_micros(500), "woke {late:?} late");
    }

    #[test]
    fn data_ends_the_wait() {
        let (mut a, b) = pair();
        a.write_all(b"abc").unwrap();
        let mut buf = [0u8; 8];
        let due = Instant::now() + Duration::from_secs(5);
        assert_eq!(read_until(&b, &mut buf, Some(due)).unwrap(), Some(3));
        assert_eq!(&buf[..3], b"abc");
        let past = Instant::now() - Duration::from_millis(1);
        a.write_all(b"d").unwrap();
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(read_until(&b, &mut buf, Some(past)).unwrap(), Some(1));
    }

    #[test]
    fn sees_bytes_the_client_has_not_read() {
        let (mut client, server_side) = pair();
        let mut q = ClientQueue::new(&server_side);
        assert!(q.known());
        assert_eq!(q.unread(), 0);
        (&server_side).write_all(&[1u8; 24]).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(q.unread(), 24);
        let mut sink = [0u8; 24];
        client.read_exact(&mut sink).unwrap();
        assert_eq!(q.unread(), 0);
    }

    #[test]
    fn a_socket_not_on_this_machine_is_unknown() {
        let req = linux::request(
            "192.0.2.1:40000".parse().unwrap(),
            "127.0.0.1:9".parse().unwrap(),
        );
        assert!(linux::PeerDiag::with_request(req).is_none());
        assert_eq!(linux::parse_reply(&[0u8; 8]), None);
    }
}
