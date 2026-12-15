//! Reads the receive queue of one unix socket straight from the kernel.
//!
//! Spawning `ss` ten times a second cost about 13% of a core. This asks
//! NETLINK_SOCK_DIAG for a single inode instead, which is one small request
//! and reply. Only the standard library and libc symbols are used. Other
//! systems have no such interface; there `SockDiag::open` fails.

#[cfg(target_os = "linux")]
pub use linux::SockDiag;

#[cfg(target_os = "linux")]
mod linux {
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    const AF_UNIX: u8 = 1;
    const AF_NETLINK: i32 = 16;
    const SOCK_DGRAM: i32 = 2;
    const SOCK_CLOEXEC: i32 = 0o2000000;
    const NETLINK_SOCK_DIAG: i32 = 4;
    const SOCK_DIAG_BY_FAMILY: u16 = 20;
    const NLM_F_REQUEST: u16 = 1;
    const NLMSG_ERROR: u16 = 2;
    const UDIAG_SHOW_RQLEN: u32 = 0x10;
    const UNIX_DIAG_RQLEN: u16 = 4;
    const NLMSG_HDR: usize = 16;
    const UNIX_DIAG_MSG: usize = 16;

    unsafe extern "C" {
        fn socket(domain: i32, ty: i32, protocol: i32) -> i32;
        fn send(fd: i32, buf: *const u8, len: usize, flags: i32) -> isize;
        fn recv(fd: i32, buf: *mut u8, len: usize, flags: i32) -> isize;
    }

    pub struct SockDiag {
        fd: OwnedFd,
        seq: u32,
    }

    impl SockDiag {
        pub fn open() -> io::Result<Self> {
            // SAFETY: plain syscall; the result is checked before use.
            let fd = unsafe { socket(AF_NETLINK, SOCK_DGRAM | SOCK_CLOEXEC, NETLINK_SOCK_DIAG) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: fd is a fresh descriptor that nothing else owns.
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            Ok(Self { fd, seq: 0 })
        }

        /// Unread bytes on the unix socket with this inode, or `None` if the
        /// kernel no longer knows it.
        pub fn recv_queue(&mut self, inode: u32) -> io::Result<Option<u32>> {
            self.seq = self.seq.wrapping_add(1);
            let req = request(inode, self.seq);
            // SAFETY: req is a valid buffer of the given length.
            let n = unsafe { send(self.fd.as_raw_fd(), req.as_ptr(), req.len(), 0) };
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut buf = [0u8; 512];
            // SAFETY: buf is writable for its full length.
            let n = unsafe { recv(self.fd.as_raw_fd(), buf.as_mut_ptr(), buf.len(), 0) };
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(parse_reply(&buf[..n as usize]))
        }
    }

    fn request(inode: u32, seq: u32) -> Vec<u8> {
        let len = (NLMSG_HDR + 24) as u32;
        let mut b = Vec::with_capacity(len as usize);
        b.extend_from_slice(&len.to_ne_bytes());
        b.extend_from_slice(&SOCK_DIAG_BY_FAMILY.to_ne_bytes());
        b.extend_from_slice(&NLM_F_REQUEST.to_ne_bytes());
        b.extend_from_slice(&seq.to_ne_bytes());
        b.extend_from_slice(&0u32.to_ne_bytes());
        // struct unix_diag_req
        b.extend_from_slice(&[AF_UNIX, 0, 0, 0]);
        b.extend_from_slice(&u32::MAX.to_ne_bytes()); // all states
        b.extend_from_slice(&inode.to_ne_bytes());
        b.extend_from_slice(&UDIAG_SHOW_RQLEN.to_ne_bytes());
        b.extend_from_slice(&u32::MAX.to_ne_bytes()); // no cookie
        b.extend_from_slice(&u32::MAX.to_ne_bytes());
        b
    }

    fn u16_at(b: &[u8], at: usize) -> Option<u16> {
        Some(u16::from_ne_bytes(b.get(at..at + 2)?.try_into().ok()?))
    }

    fn u32_at(b: &[u8], at: usize) -> Option<u32> {
        Some(u32::from_ne_bytes(b.get(at..at + 4)?.try_into().ok()?))
    }

    /// Pulls `udiag_rqueue` out of a reply. An error reply or a reply without
    /// the attribute yields `None`.
    fn parse_reply(b: &[u8]) -> Option<u32> {
        let msg_len = u32_at(b, 0)? as usize;
        if u16_at(b, 4)? == NLMSG_ERROR || msg_len > b.len() {
            return None;
        }
        let mut at = NLMSG_HDR + UNIX_DIAG_MSG;
        while at + 4 <= msg_len {
            let rta_len = u16_at(b, at)? as usize;
            let rta_type = u16_at(b, at + 2)?;
            if rta_len < 4 {
                return None;
            }
            if rta_type == UNIX_DIAG_RQLEN {
                return u32_at(b, at + 4);
            }
            at += (rta_len + 3) & !3;
        }
        None
    }
}

#[cfg(not(target_os = "linux"))]
pub struct SockDiag;

#[cfg(not(target_os = "linux"))]
impl SockDiag {
    pub fn open() -> std::io::Result<Self> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "socket diagnostics need Linux",
        ))
    }

    pub fn recv_queue(&mut self, _inode: u32) -> std::io::Result<Option<u32>> {
        Ok(None)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::net::UnixStream;

    fn inode_of(s: &UnixStream) -> u32 {
        let path = format!("/proc/self/fd/{}", s.as_raw_fd());
        std::fs::metadata(path).unwrap().ino() as u32
    }

    #[test]
    fn reads_unread_bytes_of_a_live_socket() {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        let mut diag = SockDiag::open().unwrap();
        let ino = inode_of(&b);
        assert_eq!(diag.recv_queue(ino).unwrap(), Some(0));
        a.write_all(&[7u8; 52]).unwrap();
        assert_eq!(diag.recv_queue(ino).unwrap(), Some(52));
        let mut sink = [0u8; 52];
        b.read_exact(&mut sink).unwrap();
        assert_eq!(diag.recv_queue(ino).unwrap(), Some(0));
    }

    #[test]
    fn unknown_inode_is_none() {
        let mut diag = SockDiag::open().unwrap();
        assert_eq!(diag.recv_queue(u32::MAX - 1).unwrap(), None);
    }
}
