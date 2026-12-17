//! Waiting on the relay's two sockets.
//!
//! `read_until` waits for bytes from the server or for a deadline, whichever
//! comes first. On Linux it uses `ppoll`, whose timeout is in nanoseconds;
//! a socket read timeout is rounded up to the kernel's millisecond tick,
//! which made a waiting move go out late. On Windows a socket read timeout
//! follows the system timer, about 15.6 ms by default; there a zero-byte
//! overlapped receive signals an event when bytes arrive, and the wait is
//! on that event and a high resolution waitable timer. On macOS a socket
//! read timeout follows the kernel's clock tick as well; there the wait is a
//! kqueue on the socket and a nanosecond timer marked critical, which the
//! kernel does not move later to batch it with other timers.
//!
//! `ClientQueue` reports how many bytes the client has not read yet. On
//! loopback the bytes we send land in the client's receive queue at once and
//! are acknowledged, so our own send queue stays empty while the client is
//! not reading. The client's socket is looked up with NETLINK_SOCK_DIAG
//! instead. It only works when the client runs on this machine; otherwise
//! it reports nothing, as on other systems, Windows included.

use std::io::{self, Read};
use std::net::TcpStream;
use std::time::Instant;

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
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
#[cfg(windows)]
pub fn read_until(
    mut sock: &TcpStream,
    buf: &mut [u8],
    deadline: Option<Instant>,
) -> io::Result<Option<usize>> {
    if let Some(deadline) = deadline
        && !windows::wait_in(sock, deadline)?
    {
        return Ok(None);
    }
    sock.read(buf).map(Some)
}

/// Reads from `sock`, waiting at most until `deadline`. `Ok(None)` means the
/// deadline passed first.
#[cfg(target_os = "macos")]
pub fn read_until(
    mut sock: &TcpStream,
    buf: &mut [u8],
    deadline: Option<Instant>,
) -> io::Result<Option<usize>> {
    if let Some(deadline) = deadline
        && !macos::wait_in(sock, deadline)?
    {
        return Ok(None);
    }
    sock.read(buf).map(Some)
}

/// Reads from `sock`, waiting at most until `deadline`. `Ok(None)` means the
/// deadline passed first.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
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

/// Lets timers on this thread fire without the default 50 us slack, and
/// raises the thread's priority (see `rt`).
pub fn precise_timers() {
    #[cfg(target_os = "linux")]
    linux::precise_timers();
    crate::rt::raise_this_thread();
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

#[cfg(target_os = "macos")]
mod macos {
    use std::cell::RefCell;
    use std::ffi::c_void;
    use std::io;
    use std::net::TcpStream;
    use std::os::fd::AsRawFd;
    use std::time::Instant;

    #[repr(C)]
    struct Kevent {
        ident: usize,
        filter: i16,
        flags: u16,
        fflags: u32,
        data: isize,
        udata: *mut c_void,
    }

    #[repr(C)]
    struct Timespec {
        sec: i64,
        nsec: i64,
    }

    unsafe extern "C" {
        fn kqueue() -> i32;
        fn kevent(
            kq: i32,
            changes: *const Kevent,
            n_changes: i32,
            events: *mut Kevent,
            n_events: i32,
            timeout: *const Timespec,
        ) -> i32;
        fn close(fd: i32) -> i32;
    }

    const EVFILT_READ: i16 = -1;
    const EVFILT_TIMER: i16 = -7;
    const EV_ADD: u16 = 0x0001;
    const EV_ONESHOT: u16 = 0x0010;
    const EV_ERROR: u16 = 0x4000;
    const NOTE_NSECONDS: u32 = 0x0000_0004;
    const NOTE_CRITICAL: u32 = 0x0000_0020;
    /// The ident of the deadline timer; no descriptor has it.
    const TIMER: usize = usize::MAX;

    fn event(ident: usize, filter: i16, flags: u16, fflags: u32, data: isize) -> Kevent {
        Kevent {
            ident,
            filter,
            flags,
            fflags,
            data,
            udata: std::ptr::null_mut(),
        }
    }

    /// The kqueue of one relay thread, closed when the thread ends.
    struct Queue(i32);

    impl Drop for Queue {
        fn drop(&mut self) {
            // SAFETY: the descriptor is owned here and closed once.
            unsafe { close(self.0) };
        }
    }

    thread_local! {
        static QUEUE: RefCell<Option<Queue>> = const { RefCell::new(None) };
    }

    fn queue() -> io::Result<i32> {
        QUEUE.with(|q| {
            if let Some(q) = q.borrow().as_ref() {
                return Ok(q.0);
            }
            // SAFETY: plain call; the result is checked.
            let fd = unsafe { kqueue() };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            *q.borrow_mut() = Some(Queue(fd));
            Ok(fd)
        })
    }

    /// Waits until `sock` has bytes (or is closed) or `deadline` passes.
    /// True when it has. Bytes already waiting end the wait at once, even
    /// past the deadline.
    ///
    /// The deadline is a kqueue timer marked critical: a timeout given to
    /// kevent itself is coalesced with other timers and was measured to
    /// wake the relay about 0.4 ms late on a GitHub macOS runner.
    pub fn wait_in(sock: &TcpStream, deadline: Instant) -> io::Result<bool> {
        let kq = queue()?;
        let fd = sock.as_raw_fd();
        loop {
            let wait = deadline.saturating_duration_since(Instant::now());
            let read = event(fd as usize, EVFILT_READ, EV_ADD | EV_ONESHOT, 0, 0);
            let mut got = [event(0, 0, 0, 0, 0), event(0, 0, 0, 0, 0)];
            let n = if wait.is_zero() {
                let now = Timespec { sec: 0, nsec: 0 };
                // SAFETY: one change, room for two events, all valid for the call.
                unsafe { kevent(kq, &read, 1, got.as_mut_ptr(), 2, &now) }
            } else {
                let ns = isize::try_from(wait.as_nanos()).unwrap_or(isize::MAX);
                let timer = event(
                    TIMER,
                    EVFILT_TIMER,
                    EV_ADD | EV_ONESHOT,
                    NOTE_NSECONDS | NOTE_CRITICAL,
                    ns,
                );
                let changes = [read, timer];
                // SAFETY: two changes and room for two events, valid for the
                // call; the timer ends the wait, so no timeout is needed.
                unsafe {
                    kevent(
                        kq,
                        changes.as_ptr(),
                        2,
                        got.as_mut_ptr(),
                        2,
                        std::ptr::null(),
                    )
                }
            };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            for e in &got[..n as usize] {
                if e.flags & EV_ERROR != 0 && e.data != 0 {
                    return Err(io::Error::from_raw_os_error(e.data as i32));
                }
                if e.ident == fd as usize && e.filter == EVFILT_READ {
                    return Ok(true);
                }
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            // The timer of an earlier wait, or a socket this thread waited
            // on before: their events are gone now.
        }
    }
}

#[cfg(windows)]
mod windows {
    use std::cell::RefCell;
    use std::io;
    use std::net::TcpStream;
    use std::os::windows::io::AsRawSocket;
    use std::time::Instant;

    use windows_sys::Win32::Foundation::{
        CloseHandle, FALSE, HANDLE, TRUE, WAIT_FAILED, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Networking::WinSock::{
        SOCKET, WSA_IO_PENDING, WSA_OPERATION_ABORTED, WSABUF, WSAGetLastError,
        WSAGetOverlappedResult, WSARecv,
    };
    use windows_sys::Win32::System::IO::{CancelIoEx, OVERLAPPED};
    use windows_sys::Win32::System::Threading::{
        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateEventW, CreateWaitableTimerExW, INFINITE,
        ResetEvent, SetWaitableTimer, TIMER_ALL_ACCESS, WaitForMultipleObjects,
    };

    /// The event and timer one relay thread waits on.
    struct Waiter {
        event: HANDLE,
        timer: HANDLE,
    }

    impl Waiter {
        fn new() -> io::Result<Self> {
            // SAFETY: plain calls with null attributes and names; results
            // are checked before use.
            let event = unsafe { CreateEventW(std::ptr::null(), TRUE, FALSE, std::ptr::null()) };
            if event.is_null() {
                return Err(io::Error::last_os_error());
            }
            let mut timer = unsafe {
                CreateWaitableTimerExW(
                    std::ptr::null(),
                    std::ptr::null(),
                    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                    TIMER_ALL_ACCESS,
                )
            };
            if timer.is_null() {
                // Windows 10 before 1803 has no high resolution timers; an
                // ordinary one follows the system timer.
                timer = unsafe {
                    CreateWaitableTimerExW(std::ptr::null(), std::ptr::null(), 0, TIMER_ALL_ACCESS)
                };
            }
            if timer.is_null() {
                let e = io::Error::last_os_error();
                unsafe { CloseHandle(event) };
                return Err(e);
            }
            Ok(Self { event, timer })
        }

        /// True when `s` has bytes, end of stream or an error to read
        /// before `deadline`.
        fn wait(&self, s: SOCKET, deadline: Instant) -> io::Result<bool> {
            // SAFETY: OVERLAPPED is plain data; all zero is its idle state.
            let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
            ov.hEvent = self.event;
            let empty = WSABUF {
                len: 0,
                buf: std::ptr::null_mut(),
            };
            let (mut got, mut flags) = (0u32, 0u32);
            // SAFETY: the event is ours; a zero-byte receive reads nothing.
            // `ov` stays in place until the receive is finished below.
            unsafe { ResetEvent(self.event) };
            let r = unsafe { WSARecv(s, &empty, 1, &mut got, &mut flags, &mut ov, None) };
            if r == 0 || unsafe { WSAGetLastError() } != WSA_IO_PENDING {
                // Bytes or end of stream are there now, or the read reports
                // the error.
                return Ok(true);
            }
            let ready = self.wait_event(deadline);
            if ready.as_ref().is_ok_and(|r| *r) {
                // SAFETY: the receive has finished, so this does not block.
                unsafe { WSAGetOverlappedResult(s, &ov, &mut got, FALSE, &mut flags) };
                return Ok(true);
            }
            // SAFETY: cancels only this receive, then waits until it is
            // finished so `ov` is no longer in use.
            unsafe { CancelIoEx(s as HANDLE, &ov) };
            let done = unsafe { WSAGetOverlappedResult(s, &ov, &mut got, TRUE, &mut flags) };
            ready?;
            // Finished before the cancel took: bytes are there.
            Ok(done != 0 || unsafe { WSAGetLastError() } != WSA_OPERATION_ABORTED)
        }

        /// True when the event fired before `deadline`.
        fn wait_event(&self, deadline: Instant) -> io::Result<bool> {
            let now = Instant::now();
            if deadline <= now {
                return Ok(false);
            }
            // Relative due times are negative, in 100 ns units.
            let due = -((deadline - now).as_nanos().div_ceil(100) as i64);
            // SAFETY: the timer is ours; no completion routine.
            if unsafe { SetWaitableTimer(self.timer, &due, 0, None, std::ptr::null(), FALSE) } == 0
            {
                return Err(io::Error::last_os_error());
            }
            let handles = [self.event, self.timer];
            // SAFETY: both handles stay open for the call.
            let r = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), FALSE, INFINITE) };
            if r == WAIT_FAILED {
                return Err(io::Error::last_os_error());
            }
            Ok(r == WAIT_OBJECT_0)
        }
    }

    impl Drop for Waiter {
        fn drop(&mut self) {
            // SAFETY: both handles are ours and not used after this.
            unsafe {
                CloseHandle(self.event);
                CloseHandle(self.timer);
            }
        }
    }

    thread_local! {
        static WAITER: RefCell<Option<Waiter>> = const { RefCell::new(None) };
    }

    /// True when `sock` has bytes (or end of stream, or an error) to read
    /// before `deadline`.
    pub fn wait_in(sock: &TcpStream, deadline: Instant) -> io::Result<bool> {
        WAITER.with(|w| {
            let mut w = w.borrow_mut();
            if w.is_none() {
                *w = Some(Waiter::new()?);
            }
            let waiter = w.as_ref().expect("set above");
            waiter.wait(sock.as_raw_socket() as SOCKET, deadline)
        })
    }
}

#[cfg(test)]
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

    /// The middle of `d`, sorted in place.
    fn median(d: &mut [Duration]) -> Duration {
        d.sort();
        d[d.len() / 2]
    }

    /// Time this thread has spent ready to run but waiting for a CPU, as
    /// the kernel counts it; zero where it cannot be read.
    fn run_delay() -> Duration {
        #[cfg(target_os = "linux")]
        if let Ok(s) = std::fs::read_to_string("/proc/thread-self/schedstat")
            && let Some(ns) = s.split_whitespace().nth(1).and_then(|n| n.parse().ok())
        {
            return Duration::from_nanos(ns);
        }
        Duration::ZERO
    }

    #[test]
    fn deadline_passes_without_data() {
        // The wait ends at the deadline, not rounded up to the next
        // millisecond as a socket read timeout is. The wait is held against
        // a plain sleep just as long taken in turn with it: their medians
        // stay within 300 us, where a millisecond rounding would be 500 us
        // late on average. A busy machine wakes the thread on time but gives
        // it a CPU late, by more than 300 us and by a different amount each
        // time (2.6 ms against 6 us in one run at load 50); that time is
        // counted by the kernel and taken off both, leaving how late the
        // timer itself fired, which is what a rounding would change. Where
        // it cannot be read, the plain medians are compared.
        #[cfg(target_os = "linux")]
        linux::precise_timers();
        let (mut a, b) = pair();
        let mut buf = [0u8; 8];
        let wait = Duration::from_micros(1500);
        let (mut waited, mut slept) = (Vec::new(), Vec::new());
        let (mut waited_raw, mut slept_raw) = (Vec::new(), Vec::new());
        for _ in 0..15 {
            let due = Instant::now() + wait;
            let queued = run_delay();
            assert_eq!(read_until(&b, &mut buf, Some(due)).unwrap(), None);
            let late = Instant::now().duration_since(due);
            waited.push(late.saturating_sub(run_delay().saturating_sub(queued)));
            waited_raw.push(late);
            let due = Instant::now() + wait;
            let queued = run_delay();
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
            let late = Instant::now().duration_since(due);
            slept.push(late.saturating_sub(run_delay().saturating_sub(queued)));
            slept_raw.push(late);
        }
        let (waited, slept) = (median(&mut waited), median(&mut slept));
        let (waited_raw, slept_raw) = (median(&mut waited_raw), median(&mut slept_raw));
        assert!(
            waited < slept + Duration::from_micros(300),
            "woke {waited:?} late, a sleep {slept:?}, \
             without the time waiting for a CPU taken off {waited_raw:?} and {slept_raw:?}"
        );
        a.write_all(b"xyz").unwrap();
        let due = Instant::now() + Duration::from_secs(5);
        assert_eq!(read_until(&b, &mut buf, Some(due)).unwrap(), Some(3));
        assert_eq!(&buf[..3], b"xyz");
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

    #[cfg(target_os = "macos")]
    #[test]
    fn bytes_on_another_socket_do_not_end_the_wait() {
        let (mut a_far, a) = pair();
        let (mut b_far, b) = pair();
        let mut buf = [0u8; 8];
        let soon = || Instant::now() + Duration::from_millis(5);
        assert_eq!(read_until(&a, &mut buf, Some(soon())).unwrap(), None);
        a_far.write_all(b"a").unwrap();
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(read_until(&b, &mut buf, Some(soon())).unwrap(), None);
        b_far.write_all(b"bb").unwrap();
        let due = Instant::now() + Duration::from_secs(5);
        assert_eq!(read_until(&b, &mut buf, Some(due)).unwrap(), Some(2));
        assert_eq!(read_until(&a, &mut buf, Some(due)).unwrap(), Some(1));
        assert_eq!(&buf[..1], b"a");
    }

    #[cfg(target_os = "linux")]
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

    #[cfg(target_os = "linux")]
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
