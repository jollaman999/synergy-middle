//! Synergy wire framing.
//!
//! Every message on the wire, including the hello, is a 4-byte big-endian
//! length followed by that many payload bytes. The payload starts with a
//! 4-byte ASCII code such as `DMMV`.

use std::fmt;

/// Upper bound for one frame. Clipboard chunks are the largest messages and
/// stay far below this; anything bigger means the stream is not Synergy.
pub const MAX_FRAME: usize = 16 * 1024 * 1024;

/// Capacity an emptied buffer may keep. A large frame such as a clipboard
/// chunk grows a buffer; this gives the memory back once it is drained.
pub const KEEP_CAPACITY: usize = 64 * 1024;

/// Empties `buf` and gives back memory beyond `KEEP_CAPACITY`.
pub fn trim(buf: &mut Vec<u8>) {
    buf.clear();
    if buf.capacity() > KEEP_CAPACITY {
        buf.shrink_to(KEEP_CAPACITY);
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct FrameTooLarge(pub usize);

impl fmt::Display for FrameTooLarge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "frame length {} exceeds {}", self.0, MAX_FRAME)
    }
}

impl std::error::Error for FrameTooLarge {}

/// Accumulates raw bytes and hands out complete frames.
#[derive(Default)]
pub struct FrameBuf {
    buf: Vec<u8>,
    start: usize,
}

impl FrameBuf {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn extend(&mut self, data: &[u8]) {
        if self.start > 0 && self.start * 2 >= self.buf.len() {
            self.buf.drain(..self.start);
            self.start = 0;
        }
        self.buf.extend_from_slice(data);
    }

    /// Returns the next complete frame, length prefix included.
    pub fn next_frame(&mut self) -> Result<Option<Vec<u8>>, FrameTooLarge> {
        if self.start == self.buf.len() {
            self.start = 0;
            trim(&mut self.buf);
            return Ok(None);
        }
        let avail = &self.buf[self.start..];
        if avail.len() < 4 {
            return Ok(None);
        }
        let len = u32::from_be_bytes([avail[0], avail[1], avail[2], avail[3]]) as usize;
        if len > MAX_FRAME {
            return Err(FrameTooLarge(len));
        }
        if avail.len() < 4 + len {
            return Ok(None);
        }
        let frame = avail[..4 + len].to_vec();
        self.start += 4 + len;
        Ok(Some(frame))
    }
}

/// True for an absolute mouse move: `DMMV` + i16 x + i16 y.
pub fn is_abs_move(frame: &[u8]) -> bool {
    frame.len() == 12 && &frame[0..4] == [0, 0, 0, 8] && &frame[4..8] == b"DMMV"
}

/// Builds a frame from a payload. Used by tests and tools.
pub fn encode(payload: &[u8]) -> Vec<u8> {
    let mut out = (payload.len() as u32).to_be_bytes().to_vec();
    out.extend_from_slice(payload);
    out
}

/// Builds an absolute move frame.
pub fn abs_move(x: i16, y: i16) -> Vec<u8> {
    let mut payload = b"DMMV".to_vec();
    payload.extend_from_slice(&x.to_be_bytes());
    payload.extend_from_slice(&y.to_be_bytes());
    encode(&payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_frames_across_reads() {
        let mut stream = abs_move(1, 2);
        stream.extend(encode(b"CALV"));
        let mut fb = FrameBuf::new();
        fb.extend(&stream[..5]);
        assert_eq!(fb.next_frame().unwrap(), None);
        fb.extend(&stream[5..]);
        let first = fb.next_frame().unwrap().unwrap();
        assert!(is_abs_move(&first));
        let second = fb.next_frame().unwrap().unwrap();
        assert_eq!(&second[4..], b"CALV");
        assert_eq!(fb.next_frame().unwrap(), None);
    }

    #[test]
    fn rejects_oversized_length() {
        let mut fb = FrameBuf::new();
        fb.extend(&u32::MAX.to_be_bytes());
        assert!(fb.next_frame().is_err());
    }

    #[test]
    fn a_drained_buffer_gives_back_a_large_frame() {
        let big = encode(&vec![7u8; 1024 * 1024]);
        let mut fb = FrameBuf::new();
        fb.extend(&big[..100]);
        assert_eq!(fb.next_frame().unwrap(), None);
        fb.extend(&big[100..]);
        fb.extend(&abs_move(1, 1)[..6]);
        assert_eq!(fb.next_frame().unwrap().unwrap(), big);
        assert_eq!(fb.next_frame().unwrap(), None);
        assert!(
            fb.buf.capacity() > KEEP_CAPACITY,
            "partial frame still held"
        );
        fb.extend(&abs_move(1, 1)[6..]);
        assert_eq!(fb.next_frame().unwrap().unwrap(), abs_move(1, 1));
        assert_eq!(fb.next_frame().unwrap(), None);
        assert!(fb.buf.capacity() <= KEEP_CAPACITY);
        fb.extend(&abs_move(2, 2));
        assert_eq!(fb.next_frame().unwrap().unwrap(), abs_move(2, 2));
    }

    #[test]
    fn trim_keeps_small_buffers() {
        let mut v = Vec::with_capacity(1024);
        v.extend_from_slice(b"abc");
        trim(&mut v);
        assert!(v.is_empty());
        assert_eq!(v.capacity(), 1024);
        let mut v = vec![0u8; 1024 * 1024];
        trim(&mut v);
        assert!(v.is_empty() && v.capacity() <= KEEP_CAPACITY);
    }

    #[test]
    fn only_dmmv_is_a_move() {
        assert!(is_abs_move(&abs_move(-5, 300)));
        assert!(!is_abs_move(&encode(b"DMRM\x00\x01\x00\x02")));
        assert!(!is_abs_move(&encode(b"DMMVextra-bytes")));
    }
}
