//! Synergy clipboard messages and the conversion of their formats to the
//! MIME types a desktop clipboard uses.
//!
//! The server owns the clipboard while the cursor is on its screen. When the
//! cursor enters a client (`CINN`, which carries a sequence number) the server
//! pushes each clipboard the client has not seen as a run of `DCLP` chunks: a
//! start chunk whose data is the total size as decimal ASCII, data chunks of
//! at most 512 KiB, and an empty end chunk. The assembled bytes are a
//! marshalled clipboard: a format count, then per format an id, a size and
//! the data, all integers 4-byte big-endian.
//!
//! A client that takes over a clipboard sends `CCLP` with the sequence number
//! of the latest `CINN`, and sends the data as `DCLP` chunks with that same
//! number when the cursor leaves (`COUT`). The server always uses sequence 0.
//!
//! Formats: text is UTF-8 with LF line ends, HTML is a UTF-8 fragment with LF
//! line ends, and a bitmap is a BMP file without its 14-byte file header (a
//! DIB: BITMAPINFOHEADER and pixels, 24 or 32 bits, BI_RGB).

use std::collections::BTreeMap;
use std::fmt;
use std::io::Cursor;

use image::codecs::bmp::BmpDecoder;
use image::codecs::png::{CompressionType, FilterType, PngDecoder, PngEncoder};
use image::{DynamicImage, ImageDecoder};

use crate::frame::encode;

/// The clipboard pasted with Ctrl+V.
pub const ID_CLIPBOARD: u8 = 0;
/// The X11 primary selection, pasted with the middle button.
pub const ID_SELECTION: u8 = 1;
/// Number of clipboard ids; an id at or above this is invalid.
pub const ID_COUNT: u8 = 2;

pub const MARK_START: u8 = 1;
pub const MARK_DATA: u8 = 2;
pub const MARK_END: u8 = 3;

/// Largest data chunk a sender puts in one `DCLP`.
pub const CHUNK_SIZE: usize = 512 * 1024;
/// Synergy's default limit for a marshalled clipboard (3 MiB).
pub const DEFAULT_MAX_BYTES: usize = 3 * 1024 * 1024;
/// Highest limit taken from a server (64 MiB, the most read from the
/// desktop clipboard).
pub const MAX_LIMIT: usize = 64 * 1024 * 1024;
/// Largest image converted in either direction (an 8K screen).
pub const MAX_IMAGE_PIXELS: u64 = 7680 * 4320;

pub const MIME_TEXT_UTF8: &str = "text/plain;charset=utf-8";
pub const MIME_TEXT: &str = "text/plain";
pub const MIME_HTML: &str = "text/html";
pub const MIME_PNG: &str = "image/png";

const DIB_HEADER_SIZE: usize = 40;
const DIB_PELS_PER_METER: i32 = 2835;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Format {
    Text = 0,
    Html = 1,
    Bitmap = 2,
    /// A PNG file as it is: how Synergy 1.22 and later send images. Read
    /// from the server only; images copied here still go out as `Bitmap`,
    /// which those servers take too.
    Png = 5,
}

impl Format {
    /// The formats read from the desktop and sent to the server.
    pub const ALL: [Format; 3] = [Format::Text, Format::Html, Format::Bitmap];
    /// Every format taken from the server.
    pub const KNOWN: [Format; 4] = [Format::Text, Format::Html, Format::Bitmap, Format::Png];

    pub fn id(self) -> u32 {
        self as u32
    }

    pub fn from_id(id: u32) -> Option<Format> {
        Format::KNOWN.into_iter().find(|f| f.id() == id)
    }

    /// MIME types offered for this format, preferred first.
    pub fn mimes(self) -> &'static [&'static str] {
        match self {
            Format::Text => &[MIME_TEXT_UTF8, MIME_TEXT],
            Format::Html => &[MIME_HTML],
            Format::Bitmap | Format::Png => &[MIME_PNG],
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ClipError {
    /// The frame is not a well formed message of the expected kind.
    BadFrame(&'static str),
    InvalidId(u8),
    BadSizeHeader(Vec<u8>),
    DataBeforeStart(u8),
    EndBeforeStart(u8),
    ExceedsDeclared {
        id: u8,
        size: usize,
        declared: usize,
    },
    SizeMismatch {
        id: u8,
        expected: usize,
        actual: usize,
    },
    UnknownMark(u8),
    BadDib(&'static str),
    ImageTooLarge {
        width: u32,
        height: u32,
    },
    TooLarge {
        size: usize,
        max: usize,
    },
    Image(String),
}

impl fmt::Display for ClipError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClipError::BadFrame(what) => write!(f, "malformed {what} message"),
            ClipError::InvalidId(id) => write!(f, "invalid clipboard id {id}"),
            ClipError::BadSizeHeader(raw) => write!(
                f,
                "invalid clipboard size header {:?}",
                String::from_utf8_lossy(raw)
            ),
            ClipError::DataBeforeStart(id) => {
                write!(f, "clipboard {id} data chunk before start")
            }
            ClipError::EndBeforeStart(id) => write!(f, "clipboard {id} end chunk before start"),
            ClipError::ExceedsDeclared { id, size, declared } => write!(
                f,
                "clipboard {id} size {size} exceeds declared size {declared}"
            ),
            ClipError::SizeMismatch {
                id,
                expected,
                actual,
            } => write!(
                f,
                "clipboard {id} ended at {actual} bytes, expected {expected}"
            ),
            ClipError::UnknownMark(mark) => write!(f, "unknown clipboard chunk mark {mark}"),
            ClipError::BadDib(why) => write!(f, "malformed clipboard bitmap: {why}"),
            ClipError::ImageTooLarge { width, height } => write!(
                f,
                "image {width}x{height} exceeds {MAX_IMAGE_PIXELS} pixels"
            ),
            ClipError::TooLarge { size, max } => {
                write!(f, "clipboard data of {size} bytes exceeds limit {max}")
            }
            ClipError::Image(msg) => write!(f, "image conversion failed: {msg}"),
        }
    }
}

impl std::error::Error for ClipError {}

impl From<image::ImageError> for ClipError {
    fn from(e: image::ImageError) -> Self {
        ClipError::Image(e.to_string())
    }
}

/// One clipboard: data per format, in Synergy's encoding.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Clipboard {
    pub formats: BTreeMap<Format, Vec<u8>>,
}

impl Clipboard {
    pub fn is_empty(&self) -> bool {
        self.formats.is_empty()
    }

    /// Count, then id, size and data per format in id order.
    pub fn marshall(&self) -> Vec<u8> {
        let size = 4 + self.formats.values().map(|d| 8 + d.len()).sum::<usize>();
        let mut out = Vec::with_capacity(size);
        out.extend_from_slice(&(self.formats.len() as u32).to_be_bytes());
        for (format, data) in &self.formats {
            out.extend_from_slice(&format.id().to_be_bytes());
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(data);
        }
        out
    }

    /// Reads a marshalled clipboard the way Synergy does: unknown format ids
    /// are skipped, a later entry for the same format replaces an earlier
    /// one, and a truncated entry ends the read keeping what came before.
    /// The formats in marshalled `data` that `unmarshall` leaves out: the
    /// format number, the size and the first bytes in hex, for the log.
    pub fn unknown_formats(data: &[u8]) -> Vec<(u32, usize, String)> {
        let mut out = Vec::new();
        let Some(count) = read_u32(data, 0) else {
            return out;
        };
        let mut at = 4;
        for _ in 0..count {
            let (Some(id), Some(size)) = (read_u32(data, at), read_u32(data, at + 4)) else {
                break;
            };
            at += 8;
            let size = size as usize;
            if size > data.len() - at {
                break;
            }
            if Format::from_id(id).is_none() {
                let head = data[at..at + size.min(8)]
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<Vec<_>>()
                    .join(" ");
                out.push((id, size, head));
            }
            at += size;
        }
        out
    }

    pub fn unmarshall(data: &[u8]) -> Clipboard {
        let mut clip = Clipboard::default();
        let Some(count) = read_u32(data, 0) else {
            return clip;
        };
        let mut at = 4;
        for _ in 0..count {
            let (Some(id), Some(size)) = (read_u32(data, at), read_u32(data, at + 4)) else {
                break;
            };
            at += 8;
            let size = size as usize;
            if size > data.len() - at {
                break;
            }
            if let Some(format) = Format::from_id(id) {
                clip.formats.insert(format, data[at..at + size].to_vec());
            }
            at += size;
        }
        clip
    }
}

fn read_u32(data: &[u8], at: usize) -> Option<u32> {
    let b = data.get(at..at.checked_add(4)?)?;
    Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

/// Payload of a frame with the given code, after checking the length prefix.
fn payload<'a>(frame: &'a [u8], code: &[u8; 4]) -> Option<&'a [u8]> {
    if frame.len() < 8 || &frame[4..8] != code {
        return None;
    }
    let len = u32::from_be_bytes([frame[0], frame[1], frame[2], frame[3]]) as usize;
    (len == frame.len() - 4).then(|| &frame[8..])
}

/// Sequence number of a `CINN` (x i16, y i16, seq u32, mask u16).
pub fn cinn_seq(frame: &[u8]) -> Option<u32> {
    let p = payload(frame, b"CINN")?;
    if p.len() != 10 {
        return None;
    }
    read_u32(p, 4)
}

pub fn is_cout(frame: &[u8]) -> bool {
    payload(frame, b"COUT").is_some_and(|p| p.is_empty())
}

pub fn is_dclp(frame: &[u8]) -> bool {
    payload(frame, b"DCLP").is_some()
}

/// Id and sequence number of a `CCLP`.
pub fn parse_cclp(frame: &[u8]) -> Option<(u8, u32)> {
    let p = payload(frame, b"CCLP")?;
    if p.len() != 5 {
        return None;
    }
    Some((p[0], read_u32(p, 1)?))
}

pub fn encode_cclp(id: u8, seq: u32) -> Vec<u8> {
    let mut p = b"CCLP".to_vec();
    p.push(id);
    p.extend_from_slice(&seq.to_be_bytes());
    encode(&p)
}

#[derive(Debug, PartialEq, Eq)]
pub struct Chunk<'a> {
    pub id: u8,
    pub seq: u32,
    pub mark: u8,
    pub data: &'a [u8],
}

/// Splits a `DCLP` frame: id u8, seq u32, mark u8, then a string (u32
/// length and bytes).
pub fn parse_dclp(frame: &[u8]) -> Result<Chunk<'_>, ClipError> {
    let p = payload(frame, b"DCLP").ok_or(ClipError::BadFrame("DCLP"))?;
    if p.len() < 10 {
        return Err(ClipError::BadFrame("DCLP"));
    }
    let seq = read_u32(p, 1).ok_or(ClipError::BadFrame("DCLP"))?;
    let len = read_u32(p, 6).ok_or(ClipError::BadFrame("DCLP"))? as usize;
    if len != p.len() - 10 {
        return Err(ClipError::BadFrame("DCLP"));
    }
    Ok(Chunk {
        id: p[0],
        seq,
        mark: p[5],
        data: &p[10..],
    })
}

pub fn encode_dclp(id: u8, seq: u32, mark: u8, data: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(14 + data.len());
    p.extend_from_slice(b"DCLP");
    p.push(id);
    p.extend_from_slice(&seq.to_be_bytes());
    p.push(mark);
    p.extend_from_slice(&(data.len() as u32).to_be_bytes());
    p.extend_from_slice(data);
    encode(&p)
}

/// The `DCLP` frames that carry `marshalled`: start with the decimal size,
/// data chunks of `CHUNK_SIZE` (one empty chunk for empty data, as Synergy
/// sends), then end.
pub fn chunk_frames(id: u8, seq: u32, marshalled: &[u8]) -> Vec<Vec<u8>> {
    let mut frames = vec![encode_dclp(
        id,
        seq,
        MARK_START,
        marshalled.len().to_string().as_bytes(),
    )];
    if marshalled.is_empty() {
        frames.push(encode_dclp(id, seq, MARK_DATA, &[]));
    }
    for part in marshalled.chunks(CHUNK_SIZE) {
        frames.push(encode_dclp(id, seq, MARK_DATA, part));
    }
    frames.push(encode_dclp(id, seq, MARK_END, &[]));
    frames
}

/// The `DCLP` frames that send `clip` as clipboard `id`.
pub fn clipboard_frames(id: u8, seq: u32, clip: &Clipboard) -> Vec<Vec<u8>> {
    chunk_frames(id, seq, &clip.marshall())
}

#[derive(Debug, PartialEq, Eq)]
pub enum Progress {
    Started {
        id: u8,
        size: usize,
    },
    InProgress {
        id: u8,
    },
    Finished {
        id: u8,
        seq: u32,
        clipboard: Clipboard,
    },
    /// A transfer larger than the limit; its chunks are dropped until its
    /// end, which reports `done`.
    Oversize {
        id: u8,
        size: usize,
        done: bool,
    },
}

struct Transfer {
    expected: usize,
    data: Vec<u8>,
    oversize: bool,
}

/// Collects `DCLP` chunks into clipboards, one transfer per clipboard id.
pub struct Assembler {
    max_bytes: usize,
    slots: [Option<Transfer>; ID_COUNT as usize],
}

impl Assembler {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            slots: [None, None],
        }
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Takes effect from the next start chunk.
    pub fn set_max_bytes(&mut self, max_bytes: usize) {
        self.max_bytes = max_bytes;
    }

    /// True while a transfer for any id is between start and end.
    pub fn busy(&self) -> bool {
        self.slots.iter().any(Option::is_some)
    }

    /// Feeds one `DCLP` frame. An error drops the transfer for that id.
    pub fn push(&mut self, frame: &[u8]) -> Result<Progress, ClipError> {
        let chunk = parse_dclp(frame)?;
        let id = chunk.id;
        if id >= ID_COUNT {
            return Err(ClipError::InvalidId(id));
        }
        let slot = &mut self.slots[id as usize];
        match chunk.mark {
            MARK_START => {
                *slot = None;
                let expected = parse_size(chunk.data)?;
                let mut data = Vec::new();
                let oversize =
                    expected > self.max_bytes || data.try_reserve_exact(expected).is_err();
                *slot = Some(Transfer {
                    expected,
                    data,
                    oversize,
                });
                Ok(if oversize {
                    Progress::Oversize {
                        id,
                        size: expected,
                        done: false,
                    }
                } else {
                    Progress::Started { id, size: expected }
                })
            }
            MARK_DATA => {
                let Some(t) = slot.as_mut() else {
                    return Err(ClipError::DataBeforeStart(id));
                };
                if t.oversize {
                    return Ok(Progress::Oversize {
                        id,
                        size: t.expected,
                        done: false,
                    });
                }
                if chunk.data.len() > t.expected - t.data.len() {
                    let err = ClipError::ExceedsDeclared {
                        id,
                        size: t.data.len() + chunk.data.len(),
                        declared: t.expected,
                    };
                    *slot = None;
                    return Err(err);
                }
                t.data.extend_from_slice(chunk.data);
                Ok(Progress::InProgress { id })
            }
            MARK_END => {
                let Some(t) = slot.take() else {
                    return Err(ClipError::EndBeforeStart(id));
                };
                if t.oversize {
                    return Ok(Progress::Oversize {
                        id,
                        size: t.expected,
                        done: true,
                    });
                }
                if t.data.len() != t.expected {
                    return Err(ClipError::SizeMismatch {
                        id,
                        expected: t.expected,
                        actual: t.data.len(),
                    });
                }
                for (format, size, head) in Clipboard::unknown_formats(&t.data) {
                    eprintln!(
                        "clipboard: from the server: format {format} ({size} bytes, starting {head}) is not one this relay knows; left out"
                    );
                }
                Ok(Progress::Finished {
                    id,
                    seq: chunk.seq,
                    clipboard: Clipboard::unmarshall(&t.data),
                })
            }
            mark => {
                *slot = None;
                Err(ClipError::UnknownMark(mark))
            }
        }
    }
}

fn parse_size(raw: &[u8]) -> Result<usize, ClipError> {
    let bad = || ClipError::BadSizeHeader(raw.to_vec());
    if raw.is_empty() || !raw.iter().all(u8::is_ascii_digit) {
        return Err(bad());
    }
    std::str::from_utf8(raw)
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .ok_or_else(bad)
}

/// The format a MIME type carries, ignoring ASCII case.
pub fn format_for_mime(mime: &str) -> Option<Format> {
    Format::ALL
        .into_iter()
        .find(|f| f.mimes().iter().any(|m| m.eq_ignore_ascii_case(mime)))
}

/// MIME types to offer for `clip`, preferred first within each format.
pub fn offered_mimes(clip: &Clipboard) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    for mime in clip.formats.keys().flat_map(|f| f.mimes().iter().copied()) {
        if !out.contains(&mime) {
            out.push(mime);
        }
    }
    out
}

/// For each format, the most preferred of the `available` MIME types to read.
pub fn pick_mimes<'a>(available: &[&'a str]) -> Vec<(Format, &'a str)> {
    Format::ALL
        .into_iter()
        .filter_map(|f| {
            f.mimes().iter().find_map(|want| {
                available
                    .iter()
                    .find(|have| have.eq_ignore_ascii_case(want))
                    .map(|have| (f, *have))
            })
        })
        .collect()
}

/// Synergy data to the bytes served for the format's MIME type.
pub fn to_mime_data(format: Format, data: &[u8]) -> Result<Vec<u8>, ClipError> {
    match format {
        Format::Text | Format::Html | Format::Png => Ok(data.to_vec()),
        Format::Bitmap => dib_to_png(data),
    }
}

/// Bytes read for the format's MIME type to Synergy data. Text and HTML lose
/// trailing NULs and CRLF becomes LF; HTML that is not UTF-8 is read as
/// UTF-16. A bitmap whose DIB would exceed `max_bytes` is refused before it
/// is decoded.
pub fn from_mime_data(
    format: Format,
    bytes: &[u8],
    max_bytes: usize,
) -> Result<Vec<u8>, ClipError> {
    match format {
        Format::Text => Ok(normalize_text(bytes.to_vec())),
        Format::Html => {
            let utf8 = if std::str::from_utf8(bytes).is_ok() {
                bytes.to_vec()
            } else {
                utf16_to_utf8(bytes)
            };
            Ok(normalize_text(utf8))
        }
        Format::Bitmap => png_to_dib(bytes, max_bytes),
        Format::Png => Ok(bytes.to_vec()),
    }
}

/// The fewest bytes [`from_mime_data`] can make of `bytes`, found without
/// converting them. Text loses trailing NULs and at most half the rest to
/// CRLF; UTF-16 HTML loses its byte order mark and half again. A bitmap is
/// held to the limit by [`png_to_dib`] before it is decoded.
pub fn converted_size_floor(format: Format, bytes: &[u8]) -> usize {
    let len = bytes.len() - bytes.iter().rev().take_while(|&&b| b == 0).count();
    match format {
        Format::Text => len / 2,
        Format::Html => len.saturating_sub(2) / 4,
        Format::Bitmap => 0,
        Format::Png => bytes.len(),
    }
}

fn normalize_text(mut text: Vec<u8>) -> Vec<u8> {
    while text.last() == Some(&0) {
        text.pop();
    }
    let mut out = Vec::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        if text[i] == b'\r' && text.get(i + 1) == Some(&b'\n') {
            i += 1;
            continue;
        }
        out.push(text[i]);
        i += 1;
    }
    out
}

/// UTF-16 with an optional byte order mark; little-endian without one.
fn utf16_to_utf8(bytes: &[u8]) -> Vec<u8> {
    let (big, body) = match bytes {
        [0xfe, 0xff, rest @ ..] => (true, rest),
        [0xff, 0xfe, rest @ ..] => (false, rest),
        _ => (false, bytes),
    };
    let units: Vec<u16> = body
        .chunks_exact(2)
        .map(|c| {
            if big {
                u16::from_be_bytes([c[0], c[1]])
            } else {
                u16::from_le_bytes([c[0], c[1]])
            }
        })
        .collect();
    String::from_utf16_lossy(&units).into_bytes()
}

fn check_pixels(width: u32, height: u32) -> Result<(), ClipError> {
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS {
        return Err(ClipError::ImageTooLarge { width, height });
    }
    Ok(())
}

/// DIB to PNG. A 32-bit BI_RGB DIB is read without alpha, as Synergy does.
pub fn dib_to_png(dib: &[u8]) -> Result<Vec<u8>, ClipError> {
    let header = dib
        .get(..4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
        .ok_or(ClipError::BadDib("shorter than its header size"))?;
    if header < 12 || header > dib.len() {
        return Err(ClipError::BadDib("header size out of range"));
    }
    let decoder = BmpDecoder::new_without_file_header(Cursor::new(dib))?;
    let (width, height) = decoder.dimensions();
    check_pixels(width, height)?;
    let img = DynamicImage::from_decoder(decoder)?;
    let mut png = Vec::new();
    let encoder =
        PngEncoder::new_with_quality(&mut png, CompressionType::Fast, FilterType::Adaptive);
    img.write_with_encoder(encoder)?;
    Ok(png)
}

/// PNG to a bottom-up BI_RGB DIB: 24 bits when every pixel is opaque, else
/// 32 bits with the alpha in the fourth byte.
pub fn png_to_dib(png: &[u8], max_bytes: usize) -> Result<Vec<u8>, ClipError> {
    let decoder = PngDecoder::new(Cursor::new(png))?;
    let (width, height) = decoder.dimensions();
    check_pixels(width, height)?;
    let smallest = DIB_HEADER_SIZE + row_bytes(width, 3) * height as usize;
    if smallest > max_bytes {
        return Err(ClipError::TooLarge {
            size: smallest,
            max: max_bytes,
        });
    }
    let img = DynamicImage::from_decoder(decoder)?;
    let rgba = img.to_rgba8();
    let opaque = rgba.pixels().all(|p| p[3] == 255);
    let bpp = if opaque { 3 } else { 4 };
    let stride = row_bytes(width, bpp);
    let size = DIB_HEADER_SIZE + stride * height as usize;
    if size > max_bytes {
        return Err(ClipError::TooLarge {
            size,
            max: max_bytes,
        });
    }
    let mut dib = Vec::with_capacity(size);
    dib.extend_from_slice(&(DIB_HEADER_SIZE as u32).to_le_bytes());
    dib.extend_from_slice(&(width as i32).to_le_bytes());
    dib.extend_from_slice(&(height as i32).to_le_bytes());
    dib.extend_from_slice(&1u16.to_le_bytes());
    dib.extend_from_slice(&(bpp as u16 * 8).to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    dib.extend_from_slice(&((stride * height as usize) as u32).to_le_bytes());
    dib.extend_from_slice(&DIB_PELS_PER_METER.to_le_bytes());
    dib.extend_from_slice(&DIB_PELS_PER_METER.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    let pad = stride - width as usize * bpp;
    for row in rgba.rows().rev() {
        for p in row {
            dib.extend_from_slice(&[p[2], p[1], p[0]]);
            if bpp == 4 {
                dib.push(p[3]);
            }
        }
        dib.extend(std::iter::repeat_n(0, pad));
    }
    Ok(dib)
}

fn row_bytes(width: u32, bpp: usize) -> usize {
    (width as usize * bpp).div_ceil(4) * 4
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_clip(text: &[u8]) -> Clipboard {
        let mut clip = Clipboard::default();
        clip.formats.insert(Format::Text, text.to_vec());
        clip
    }

    fn feed(asm: &mut Assembler, frames: &[Vec<u8>]) -> Vec<Result<Progress, ClipError>> {
        frames.iter().map(|f| asm.push(f)).collect()
    }

    #[test]
    fn cclp_matches_protocol_bytes() {
        let frame = encode_cclp(ID_CLIPBOARD, 1);
        assert_eq!(frame, b"\x00\x00\x00\x09CCLP\x00\x00\x00\x00\x01".to_vec());
        assert_eq!(parse_cclp(&frame), Some((0, 1)));
        assert_eq!(parse_cclp(&encode(b"CCLP\x00\x00")), None);
    }

    #[test]
    fn cinn_seq_from_protocol_example() {
        let frame = encode(b"CINN\x01\x90\x01\x2C\x00\x00\x00\x01\x00\x00");
        assert_eq!(cinn_seq(&frame), Some(1));
        let frame = encode(b"CINN\x00\x00\x00\x00\x12\x34\x56\x78\x00\x00");
        assert_eq!(cinn_seq(&frame), Some(0x1234_5678));
        assert_eq!(cinn_seq(&encode(b"CINN\x00\x00")), None);
        assert_eq!(cinn_seq(&encode(b"COUT")), None);
    }

    #[test]
    fn cout_is_recognised() {
        assert!(is_cout(&encode(b"COUT")));
        assert!(!is_cout(&encode(b"COUTx")));
        assert!(!is_cout(&encode(b"CINN")));
        let mut bad_len = encode(b"COUT");
        bad_len[3] = 5;
        assert!(!is_cout(&bad_len));
    }

    #[test]
    fn text_transfer_matches_hand_made_frames() {
        let clip = text_clip(b"hi\n");
        let marshalled = b"\x00\x00\x00\x01\x00\x00\x00\x00\x00\x00\x00\x03hi\n";
        assert_eq!(clip.marshall(), marshalled.to_vec());

        let frames = clipboard_frames(ID_CLIPBOARD, 7, &clip);
        let mut want_start = b"\x00\x00\x00\x10DCLP\x00\x00\x00\x00\x07\x01".to_vec();
        want_start.extend_from_slice(b"\x00\x00\x00\x0215");
        let mut want_data = b"\x00\x00\x00\x1dDCLP\x00\x00\x00\x00\x07\x02".to_vec();
        want_data.extend_from_slice(b"\x00\x00\x00\x0f");
        want_data.extend_from_slice(marshalled);
        let want_end = b"\x00\x00\x00\x0eDCLP\x00\x00\x00\x00\x07\x03\x00\x00\x00\x00".to_vec();
        assert_eq!(frames, vec![want_start, want_data, want_end]);

        let mut asm = Assembler::new(DEFAULT_MAX_BYTES);
        let got = feed(&mut asm, &frames);
        assert_eq!(got[0], Ok(Progress::Started { id: 0, size: 15 }));
        assert_eq!(got[1], Ok(Progress::InProgress { id: 0 }));
        assert_eq!(
            got[2],
            Ok(Progress::Finished {
                id: 0,
                seq: 7,
                clipboard: clip
            })
        );
        assert!(!asm.busy());
    }

    #[test]
    fn all_formats_round_trip() {
        let mut clip = Clipboard::default();
        clip.formats.insert(Format::Bitmap, vec![9; 70]);
        clip.formats
            .insert(Format::Text, "한글 text\n".as_bytes().to_vec());
        clip.formats.insert(Format::Html, b"<b>x</b>".to_vec());
        let m = clip.marshall();
        assert_eq!(&m[..4], &[0, 0, 0, 3]);
        assert_eq!(&m[4..8], &[0, 0, 0, 0]);
        assert_eq!(Clipboard::unmarshall(&m), clip);

        let mut asm = Assembler::new(DEFAULT_MAX_BYTES);
        let last = feed(&mut asm, &clipboard_frames(ID_SELECTION, 0, &clip)).pop();
        assert_eq!(
            last,
            Some(Ok(Progress::Finished {
                id: 1,
                seq: 0,
                clipboard: clip
            }))
        );
    }

    #[test]
    fn chunk_boundaries() {
        let exact = vec![1u8; CHUNK_SIZE];
        let frames = chunk_frames(0, 0, &exact);
        assert_eq!(frames.len(), 3);
        assert_eq!(parse_dclp(&frames[1]).unwrap().data.len(), CHUNK_SIZE);

        let over = vec![2u8; CHUNK_SIZE + 1];
        let frames = chunk_frames(0, 0, &over);
        assert_eq!(frames.len(), 4);
        assert_eq!(parse_dclp(&frames[1]).unwrap().data.len(), CHUNK_SIZE);
        assert_eq!(parse_dclp(&frames[2]).unwrap().data, &[2]);
        assert_eq!(parse_dclp(&frames[0]).unwrap().data, b"524289");

        let mut asm = Assembler::new(4 * CHUNK_SIZE);
        let got = feed(&mut asm, &frames);
        let Some(Ok(Progress::Finished { .. })) = got.last() else {
            panic!("{got:?}");
        };
    }

    #[test]
    fn empty_data_and_empty_clipboard() {
        let frames = chunk_frames(0, 3, &[]);
        assert_eq!(frames.len(), 3);
        assert_eq!(parse_dclp(&frames[0]).unwrap().data, b"0");
        assert_eq!(parse_dclp(&frames[1]).unwrap().data, b"");
        let mut asm = Assembler::new(DEFAULT_MAX_BYTES);
        let got = feed(&mut asm, &frames);
        assert_eq!(
            got[2],
            Ok(Progress::Finished {
                id: 0,
                seq: 3,
                clipboard: Clipboard::default()
            })
        );

        let empty = Clipboard::default();
        assert_eq!(empty.marshall(), vec![0, 0, 0, 0]);
        let got = feed(&mut asm, &clipboard_frames(0, 0, &empty));
        assert_eq!(
            got.last(),
            Some(&Ok(Progress::Finished {
                id: 0,
                seq: 0,
                clipboard: empty
            }))
        );
    }

    #[test]
    fn out_of_order_chunks_are_errors() {
        let mut asm = Assembler::new(DEFAULT_MAX_BYTES);
        assert_eq!(
            asm.push(&encode_dclp(0, 0, MARK_DATA, b"AB")),
            Err(ClipError::DataBeforeStart(0))
        );
        assert_eq!(
            asm.push(&encode_dclp(1, 0, MARK_END, b"")),
            Err(ClipError::EndBeforeStart(1))
        );

        asm.push(&encode_dclp(0, 7, MARK_START, b"4")).unwrap();
        asm.push(&encode_dclp(0, 7, MARK_DATA, b"AB")).unwrap();
        assert_eq!(
            asm.push(&encode_dclp(0, 7, MARK_END, b"")),
            Err(ClipError::SizeMismatch {
                id: 0,
                expected: 4,
                actual: 2
            })
        );
        assert!(!asm.busy());

        asm.push(&encode_dclp(0, 7, MARK_START, b"1")).unwrap();
        assert_eq!(
            asm.push(&encode_dclp(0, 7, MARK_DATA, b"AA")),
            Err(ClipError::ExceedsDeclared {
                id: 0,
                size: 2,
                declared: 1
            })
        );
        assert_eq!(
            asm.push(&encode_dclp(0, 7, MARK_END, b"")),
            Err(ClipError::EndBeforeStart(0))
        );

        assert_eq!(
            asm.push(&encode_dclp(0, 0, 0, b"Hello World")),
            Err(ClipError::UnknownMark(0))
        );
        assert_eq!(
            asm.push(&encode_dclp(2, 0, MARK_START, b"1")),
            Err(ClipError::InvalidId(2))
        );
        for bad in [&b""[..], b"abc", b"-1", b" 4", b"99999999999999999999999"] {
            assert_eq!(
                asm.push(&encode_dclp(0, 0, MARK_START, bad)),
                Err(ClipError::BadSizeHeader(bad.to_vec()))
            );
        }
    }

    #[test]
    fn malformed_dclp_frames() {
        assert_eq!(
            parse_dclp(&encode(b"DCLP\x00")),
            Err(ClipError::BadFrame("DCLP"))
        );
        let mut frame = encode_dclp(0, 0, MARK_DATA, b"abc");
        frame.push(b'x');
        frame[3] += 1;
        assert_eq!(parse_dclp(&frame), Err(ClipError::BadFrame("DCLP")));
        assert_eq!(
            parse_dclp(&encode(b"CCLP\x00\x00\x00\x00\x00")),
            Err(ClipError::BadFrame("DCLP"))
        );
        assert!(is_dclp(&encode_dclp(0, 0, MARK_END, b"")));
        assert!(!is_dclp(&encode(b"CCLP")));
    }

    #[test]
    fn oversize_is_dropped_then_next_transfer_works() {
        let mut asm = Assembler::new(4);
        let over = [
            encode_dclp(0, 7, MARK_START, b"8"),
            encode_dclp(0, 7, MARK_DATA, b"ABCD"),
            encode_dclp(0, 7, MARK_DATA, b"EFGH"),
            encode_dclp(0, 7, MARK_END, b""),
        ];
        let got = feed(&mut asm, &over);
        assert_eq!(
            got,
            vec![
                Ok(Progress::Oversize {
                    id: 0,
                    size: 8,
                    done: false
                }),
                Ok(Progress::Oversize {
                    id: 0,
                    size: 8,
                    done: false
                }),
                Ok(Progress::Oversize {
                    id: 0,
                    size: 8,
                    done: false
                }),
                Ok(Progress::Oversize {
                    id: 0,
                    size: 8,
                    done: true
                }),
            ]
        );
        let raw = b"\x00\x00\x00\x00";
        let ok = chunk_frames(0, 8, raw);
        let got = feed(&mut asm, &ok);
        assert_eq!(got[0], Ok(Progress::Started { id: 0, size: 4 }));
        assert!(matches!(got[2], Ok(Progress::Finished { seq: 8, .. })));

        asm.set_max_bytes(3);
        assert!(matches!(
            asm.push(&ok[0]),
            Ok(Progress::Oversize { size: 4, .. })
        ));
    }

    #[test]
    fn the_size_floor_is_never_above_the_converted_size() {
        let mut utf16 = vec![0xff, 0xfe];
        for u in "\r\n<b>\u{e9}\u{1f600}</b>\r\n\0\0".encode_utf16() {
            utf16.extend_from_slice(&u.to_le_bytes());
        }
        let cases: [(Format, &[u8]); 8] = [
            (Format::Text, b""),
            (Format::Text, b"\r\n\r\n\r"),
            (Format::Text, b"abc\0\0\0"),
            (Format::Text, &[b'a'; 1000]),
            (Format::Html, b"<p>\r\n</p>"),
            (Format::Html, &utf16),
            (Format::Html, b"\xff\xfe\r\0\n\0"),
            (Format::Html, b"\xff\xfe\r\0\n"),
        ];
        for (format, bytes) in cases {
            let floor = converted_size_floor(format, bytes);
            let got = from_mime_data(format, bytes, usize::MAX).unwrap().len();
            assert!(floor <= got, "{format:?} {bytes:?}: {floor} > {got}");
        }
        assert_eq!(converted_size_floor(Format::Text, &[b'a'; 1000]), 500);
        assert_eq!(converted_size_floor(Format::Html, &[b'a'; 1002]), 250);
        assert_eq!(converted_size_floor(Format::Bitmap, &[1; 1000]), 0);
    }

    #[test]
    fn a_size_that_cannot_be_held_is_not_taken() {
        let mut asm = Assembler::new(usize::MAX);
        let size = isize::MAX as usize + 1;
        assert_eq!(
            asm.push(&encode_dclp(0, 0, MARK_START, size.to_string().as_bytes())),
            Ok(Progress::Oversize {
                id: 0,
                size,
                done: false
            })
        );
        let got = feed(&mut asm, &clipboard_frames(0, 1, &text_clip(b"x")));
        assert!(matches!(got[2], Ok(Progress::Finished { seq: 1, .. })));
    }

    #[test]
    fn restart_drops_partial_transfer() {
        let mut asm = Assembler::new(DEFAULT_MAX_BYTES);
        asm.push(&encode_dclp(0, 7, MARK_START, b"8")).unwrap();
        asm.push(&encode_dclp(0, 7, MARK_DATA, b"ABCD")).unwrap();
        let clip = text_clip(b"x");
        let got = feed(&mut asm, &clipboard_frames(0, 8, &clip));
        assert_eq!(
            got.last(),
            Some(&Ok(Progress::Finished {
                id: 0,
                seq: 8,
                clipboard: clip
            }))
        );
    }

    #[test]
    fn ids_assemble_independently() {
        let a = clipboard_frames(0, 1, &text_clip(b"first"));
        let b = clipboard_frames(1, 1, &text_clip(b"second"));
        let mut asm = Assembler::new(DEFAULT_MAX_BYTES);
        let order = [&a[0], &b[0], &a[1], &b[1], &b[2], &a[2]];
        let got: Vec<_> = order.iter().map(|f| asm.push(f)).collect();
        assert_eq!(
            got[4],
            Ok(Progress::Finished {
                id: 1,
                seq: 1,
                clipboard: text_clip(b"second")
            })
        );
        assert_eq!(
            got[5],
            Ok(Progress::Finished {
                id: 0,
                seq: 1,
                clipboard: text_clip(b"first")
            })
        );
    }

    #[test]
    fn unknown_formats_are_listed_for_the_log() {
        let mut m = Vec::new();
        m.extend_from_slice(&2u32.to_be_bytes());
        m.extend_from_slice(&0u32.to_be_bytes());
        m.extend_from_slice(&2u32.to_be_bytes());
        m.extend_from_slice(b"hi");
        m.extend_from_slice(&7u32.to_be_bytes());
        m.extend_from_slice(&10u32.to_be_bytes());
        m.extend_from_slice(b"\x89PNG\r\n\x1a\nab");
        assert_eq!(
            Clipboard::unknown_formats(&m),
            [(7, 10, "89 50 4e 47 0d 0a 1a 0a".to_string())]
        );
        assert_eq!(Clipboard::unmarshall(&m).formats.len(), 1);
    }

    #[test]
    fn unmarshall_is_lenient_like_synergy() {
        let mut data = Vec::new();
        data.extend_from_slice(&3u32.to_be_bytes());
        data.extend_from_slice(&7u32.to_be_bytes());
        data.extend_from_slice(&2u32.to_be_bytes());
        data.extend_from_slice(b"zz");
        data.extend_from_slice(&0u32.to_be_bytes());
        data.extend_from_slice(&1u32.to_be_bytes());
        data.extend_from_slice(b"a");
        data.extend_from_slice(&1u32.to_be_bytes());
        data.extend_from_slice(&100u32.to_be_bytes());
        data.extend_from_slice(b"short");
        assert_eq!(Clipboard::unmarshall(&data), text_clip(b"a"));
        assert_eq!(Clipboard::unmarshall(&[0, 0]), Clipboard::default());
        assert_eq!(Clipboard::unmarshall(&[]), Clipboard::default());

        let mut dup = Vec::new();
        dup.extend_from_slice(&2u32.to_be_bytes());
        for text in [&b"old"[..], b"new"] {
            dup.extend_from_slice(&0u32.to_be_bytes());
            dup.extend_from_slice(&3u32.to_be_bytes());
            dup.extend_from_slice(text);
        }
        assert_eq!(Clipboard::unmarshall(&dup), text_clip(b"new"));
    }

    #[test]
    fn mime_mapping() {
        assert_eq!(
            format_for_mime("text/plain;charset=UTF-8"),
            Some(Format::Text)
        );
        assert_eq!(format_for_mime("text/plain"), Some(Format::Text));
        assert_eq!(format_for_mime("text/html"), Some(Format::Html));
        assert_eq!(format_for_mime("image/png"), Some(Format::Bitmap));
        assert_eq!(format_for_mime("image/bmp"), None);

        let mut clip = text_clip(b"x");
        clip.formats.insert(Format::Bitmap, vec![]);
        assert_eq!(
            offered_mimes(&clip),
            vec![MIME_TEXT_UTF8, MIME_TEXT, MIME_PNG]
        );

        let available = [
            "image/png",
            "text/plain",
            "text/plain;charset=utf-8",
            "x-special",
        ];
        assert_eq!(
            pick_mimes(&available),
            vec![
                (Format::Text, "text/plain;charset=utf-8"),
                (Format::Bitmap, "image/png")
            ]
        );
        assert_eq!(
            pick_mimes(&["text/plain", "text/html"]),
            vec![(Format::Text, "text/plain"), (Format::Html, "text/html")]
        );
    }

    #[test]
    fn text_from_desktop_is_normalised() {
        assert_eq!(
            from_mime_data(Format::Text, b"a\r\nb\rc\n\0\0", 100).unwrap(),
            b"a\nb\rc\n".to_vec()
        );
        assert_eq!(
            from_mime_data(Format::Text, b"", 100).unwrap(),
            b"".to_vec()
        );
        assert_eq!(
            to_mime_data(Format::Text, b"a\nb").unwrap(),
            b"a\nb".to_vec()
        );

        let mut utf16 = vec![0xff, 0xfe];
        for u in "<p>한\r\n</p>\0".encode_utf16() {
            utf16.extend_from_slice(&u.to_le_bytes());
        }
        assert_eq!(
            from_mime_data(Format::Html, &utf16, 100).unwrap(),
            "<p>한\n</p>".as_bytes().to_vec()
        );
        let mut utf16be = vec![0xfe, 0xff];
        for u in "<i>é</i>".encode_utf16() {
            utf16be.extend_from_slice(&u.to_be_bytes());
        }
        assert_eq!(
            from_mime_data(Format::Html, &utf16be, 100).unwrap(),
            "<i>é</i>".as_bytes().to_vec()
        );
        assert_eq!(
            from_mime_data(Format::Html, "<b>ü</b>".as_bytes(), 100).unwrap(),
            "<b>ü</b>".as_bytes().to_vec()
        );
    }

    /// 2x2, 24 bits, bottom-up: bottom row blue, white; top row red, green.
    fn dib_2x2_24() -> Vec<u8> {
        let mut dib = Vec::new();
        for v in [40u32, 2, 2] {
            dib.extend_from_slice(&v.to_le_bytes());
        }
        dib.extend_from_slice(&1u16.to_le_bytes());
        dib.extend_from_slice(&24u16.to_le_bytes());
        dib.extend_from_slice(&0u32.to_le_bytes());
        dib.extend_from_slice(&16u32.to_le_bytes());
        dib.extend_from_slice(&2835u32.to_le_bytes());
        dib.extend_from_slice(&2835u32.to_le_bytes());
        dib.extend_from_slice(&0u32.to_le_bytes());
        dib.extend_from_slice(&0u32.to_le_bytes());
        dib.extend_from_slice(&[255, 0, 0, 255, 255, 255, 0, 0]);
        dib.extend_from_slice(&[0, 0, 255, 0, 255, 0, 0, 0]);
        dib
    }

    fn decode_png(png: &[u8]) -> image::RgbaImage {
        image::load_from_memory_with_format(png, image::ImageFormat::Png)
            .unwrap()
            .to_rgba8()
    }

    #[test]
    fn bitmap_round_trip_matches_hand_made_dib() {
        let dib = dib_2x2_24();
        let png = to_mime_data(Format::Bitmap, &dib).unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        let img = decode_png(&png);
        assert_eq!(img.dimensions(), (2, 2));
        assert_eq!(img.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert_eq!(img.get_pixel(1, 0).0, [0, 255, 0, 255]);
        assert_eq!(img.get_pixel(0, 1).0, [0, 0, 255, 255]);
        assert_eq!(img.get_pixel(1, 1).0, [255, 255, 255, 255]);

        assert_eq!(from_mime_data(Format::Bitmap, &png, 1000).unwrap(), dib);
    }

    #[test]
    fn bitmap_32_bit_ignores_alpha_and_top_down_works() {
        let mut dib = Vec::new();
        dib.extend_from_slice(&40u32.to_le_bytes());
        dib.extend_from_slice(&1i32.to_le_bytes());
        dib.extend_from_slice(&(-2i32).to_le_bytes());
        dib.extend_from_slice(&1u16.to_le_bytes());
        dib.extend_from_slice(&32u16.to_le_bytes());
        dib.extend_from_slice(&[0; 24]);
        dib.extend_from_slice(&[0, 0, 200, 0]);
        dib.extend_from_slice(&[10, 20, 30, 0]);
        let img = decode_png(&dib_to_png(&dib).unwrap());
        assert_eq!(img.get_pixel(0, 0).0, [200, 0, 0, 255]);
        assert_eq!(img.get_pixel(0, 1).0, [30, 20, 10, 255]);
    }

    #[test]
    fn transparent_png_becomes_32_bit_dib() {
        let mut img = image::RgbaImage::new(1, 2);
        img.put_pixel(0, 0, image::Rgba([1, 2, 3, 0]));
        img.put_pixel(0, 1, image::Rgba([4, 5, 6, 128]));
        let mut png = Vec::new();
        img.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let dib = png_to_dib(&png, 1000).unwrap();
        assert_eq!(dib.len(), 40 + 8);
        assert_eq!(&dib[14..16], &32u16.to_le_bytes());
        assert_eq!(&dib[8..12], &2i32.to_le_bytes());
        assert_eq!(&dib[40..], &[6, 5, 4, 128, 3, 2, 1, 0]);
    }

    #[test]
    fn bitmap_limits_and_garbage() {
        let png = dib_to_png(&dib_2x2_24()).unwrap();
        assert_eq!(
            png_to_dib(&png, 55),
            Err(ClipError::TooLarge { size: 56, max: 55 })
        );
        assert!(png_to_dib(&png, 56).is_ok());
        assert!(matches!(
            png_to_dib(b"not a png", 1000),
            Err(ClipError::Image(_))
        ));
        assert_eq!(
            dib_to_png(&[1, 0]),
            Err(ClipError::BadDib("shorter than its header size"))
        );
        assert_eq!(
            dib_to_png(&[200, 0, 0, 0, 0, 0]),
            Err(ClipError::BadDib("header size out of range"))
        );

        let mut huge = dib_2x2_24();
        huge[4..8].copy_from_slice(&100_000i32.to_le_bytes());
        huge[8..12].copy_from_slice(&100_000i32.to_le_bytes());
        assert!(matches!(
            dib_to_png(&huge),
            Err(ClipError::ImageTooLarge { .. }) | Err(ClipError::Image(_))
        ));
    }

    #[test]
    #[ignore = "takes about 15 s in a debug build; run with --release --ignored"]
    fn screen_sized_image_converts_both_ways() {
        let (w, h) = (3840u32, 2160u32);
        let img = image::RgbImage::from_fn(w, h, |x, y| {
            image::Rgb([(x % 256) as u8, (y % 256) as u8, ((x ^ y) % 256) as u8])
        });
        let mut png = Vec::new();
        img.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();

        let t = std::time::Instant::now();
        let dib = png_to_dib(&png, 64 * 1024 * 1024).unwrap();
        let to_dib = t.elapsed();
        assert_eq!(dib.len(), 40 + 3840 * 3 * 2160);

        let t = std::time::Instant::now();
        let back = dib_to_png(&dib).unwrap();
        let to_png = t.elapsed();
        let decoded = decode_png(&back);
        assert_eq!(decoded.dimensions(), (w, h));
        assert_eq!(decoded.get_pixel(300, 1000).0, [44, 232, 196, 255]);
        eprintln!(
            "3840x2160: png {} B, dib {} B, png->dib {to_dib:?}, dib->png {to_png:?} ({} B)",
            png.len(),
            dib.len(),
            back.len()
        );
    }
}
