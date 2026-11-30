//! Pure-Rust, zero-crate ISO/IEC 11172 (MPEG-1) System demuxer, Video decoder,
//! and Layer II (MP2) audio decoder.
//!
//! - [`demux`] extracts contiguous video and audio elementary streams from an
//!   ISO/IEC 11172-1 Program Stream (`0x000001BA`) or raw MPEG-1 video stream
//!   (`0x000001B3`) and indexes picture boundaries and sequence metadata.
//! - [`video::Decoder`] decodes ISO/IEC 11172-2 I/P/B pictures with display-order
//!   reordering, half-pel motion compensation, and deterministic integer 8×8 IDCT.
//! - [`mp2::decode`] decodes ISO/IEC 11172-3 Layer II audio into deterministic
//!   stereo `i16` PCM.

pub mod mp2;
pub mod video;

use crate::snap::{Snap, Visitor};
use std::fmt;

/// Why an MPEG-1 stream or packet failed to parse or decode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error(pub String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "MPEG-1: {}", self.0)
    }
}

impl std::error::Error for Error {}

/// A decoded YUV 4:2:0 picture (luma full resolution, Cb/Cr half each way).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Picture {
    pub width: usize,
    pub height: usize,
    /// Padded macroblock stride in luma samples (`width` rounded up to 16).
    pub mb_width: usize,
    /// Padded macroblock height in luma rows (`height` rounded up to 16).
    pub mb_height: usize,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
}

impl Picture {
    /// Resize planes in-place when dimensions change.
    pub fn ensure_size(&mut self, width: usize, height: usize) {
        let mb_w = width.div_ceil(16);
        let mb_h = height.div_ceil(16);
        let y_len = mb_w * 16 * mb_h * 16;
        let c_len = mb_w * 8 * mb_h * 8;
        self.width = width;
        self.height = height;
        self.mb_width = mb_w;
        self.mb_height = mb_h;
        if self.y.len() != y_len {
            self.y.resize(y_len, 16);
        }
        if self.u.len() != c_len {
            self.u.resize(c_len, 128);
        }
        if self.v.len() != c_len {
            self.v.resize(c_len, 128);
        }
    }

    /// Luma plane stride in pixels.
    #[must_use]
    #[inline]
    pub fn y_stride(&self) -> usize {
        self.mb_width * 16
    }

    /// Chroma plane stride in samples.
    #[must_use]
    #[inline]
    pub fn c_stride(&self) -> usize {
        self.mb_width * 8
    }

    /// Validate that plane buffers exactly match `width`/`height`/`mb_width`/`mb_height`.
    #[must_use]
    pub fn planes_valid(&self) -> bool {
        if self.width == 0
            && self.height == 0
            && self.mb_width == 0
            && self.mb_height == 0
            && self.y.is_empty()
            && self.u.is_empty()
            && self.v.is_empty()
        {
            return true;
        }
        if self.width == 0
            || self.height == 0
            || self.mb_width != self.width.div_ceil(16)
            || self.mb_height != self.height.div_ceil(16)
        {
            return false;
        }
        let Some(y_need) = self.mb_width.checked_mul(16).and_then(|s| {
            self.mb_height
                .checked_mul(16)
                .and_then(|r| s.checked_mul(r))
        }) else {
            return false;
        };
        let Some(c_need) = self
            .mb_width
            .checked_mul(8)
            .and_then(|s| self.mb_height.checked_mul(8).and_then(|r| s.checked_mul(r)))
        else {
            return false;
        };
        self.y.len() == y_need && self.u.len() == c_need && self.v.len() == c_need
    }

    /// Convert pixel `(x, y)` to RGB888 using integer ITU-R BT.601 studio range.
    #[must_use]
    #[inline]
    pub fn rgb(&self, x: usize, y: usize) -> (u8, u8, u8) {
        let ys = self.y_stride();
        let cs = self.c_stride();
        let luma = i32::from(self.y[y * ys + x]);
        let cat = (y >> 1) * cs + (x >> 1);
        let u = i32::from(self.u[cat]);
        let v = i32::from(self.v[cat]);
        crate::iv50::bt601(luma, u, v)
    }
}

impl Snap for Picture {
    fn snap(&mut self, v: &mut dyn Visitor) {
        let Self {
            width,
            height,
            mb_width,
            mb_height,
            y,
            u,
            v: cr,
        } = self;
        v.usize(width);
        v.usize(height);
        v.usize(mb_width);
        v.usize(mb_height);
        v.byte_vec(y);
        v.byte_vec(u);
        v.byte_vec(cr);
        if v.is_reading() && !v.failed() && !self.planes_valid() {
            v.mark_corrupt("mpeg1::Picture invalid planes");
        }
    }
}

/// MSB-first bitstream reader shared by the MPEG-1 video and MP2 audio decoders.
pub(crate) struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    pub(crate) fn from_bit(data: &'a [u8], bit_pos: usize) -> Self {
        Self { data, bit_pos }
    }

    #[inline]
    pub(crate) fn bit_pos(&self) -> usize {
        self.bit_pos
    }

    #[inline]
    pub(crate) fn bits_left(&self) -> usize {
        (self.data.len() * 8).saturating_sub(self.bit_pos)
    }

    /// Peek up to 24 bits MSB-first, zero-padded past end of slice.
    #[inline]
    pub(crate) fn peek_bits(&self, n: u32) -> u32 {
        debug_assert!(n > 0 && n <= 24);
        let byte = self.bit_pos >> 3;
        let shift = self.bit_pos & 7;
        let b0 = u32::from(*self.data.get(byte).unwrap_or(&0));
        let b1 = u32::from(*self.data.get(byte + 1).unwrap_or(&0));
        let b2 = u32::from(*self.data.get(byte + 2).unwrap_or(&0));
        let b3 = u32::from(*self.data.get(byte + 3).unwrap_or(&0));
        let word = (b0 << 24) | (b1 << 16) | (b2 << 8) | b3;
        (word << shift) >> (32 - n)
    }

    #[inline]
    pub(crate) fn skip(&mut self, n: u32) -> Result<(), Error> {
        let next = self.bit_pos + n as usize;
        if next > self.data.len() * 8 {
            return Err(Error("unexpected end of bitstream".to_owned()));
        }
        self.bit_pos = next;
        Ok(())
    }

    #[inline]
    pub(crate) fn read_bits(&mut self, n: u32) -> Result<u32, Error> {
        if n == 0 {
            return Ok(0);
        }
        if self.bit_pos + n as usize > self.data.len() * 8 {
            return Err(Error("unexpected end of bitstream".to_owned()));
        }
        let val = self.peek_bits(n);
        self.bit_pos += n as usize;
        Ok(val)
    }

    #[inline]
    pub(crate) fn read_bit(&mut self) -> Result<bool, Error> {
        Ok(self.read_bits(1)? != 0)
    }
}

/// Demuxed MPEG-1 System (or raw video elementary) stream ready for playback.
#[derive(Clone, Debug)]
pub struct Demuxed {
    /// Video frame dimensions from the first sequence header (`0x000001B3`).
    pub width: u32,
    pub height: u32,
    /// Rational frame rate (`fps_num / fps_den` frames per second).
    pub fps_num: u32,
    pub fps_den: u32,
    /// First video PTS in 90 kHz ticks, if present in the program stream.
    pub first_video_pts: Option<u64>,
    /// First audio PTS in 90 kHz ticks, if present in the program stream.
    pub first_audio_pts: Option<u64>,
    /// Contiguous MPEG-1 video elementary stream.
    pub video_es: Vec<u8>,
    /// Byte offsets of each `0x00000100` picture start code inside `video_es`.
    pub picture_offsets: Vec<usize>,
    /// Contiguous MPEG-1 audio elementary stream (empty if video-only).
    pub audio_es: Vec<u8>,
}

impl Demuxed {
    /// Total number of displayable video frames in the stream.
    #[must_use]
    pub fn frames(&self) -> usize {
        self.picture_offsets.len()
    }

    /// Slice of `video_es` covering coded picture `idx` (from its `0x00000100`
    /// start code up to the next picture start code or end of stream).
    #[must_use]
    pub fn picture_slice(&self, idx: usize) -> &[u8] {
        let start = self.picture_offsets[idx];
        let end = self
            .picture_offsets
            .get(idx + 1)
            .copied()
            .unwrap_or(self.video_es.len());
        &self.video_es[start..end]
    }
}

/// Check whether `bytes` begins with an MPEG-1 Program Stream pack (`0x000001BA`)
/// or a raw MPEG-1 video sequence header (`0x000001B3`).
#[must_use]
pub fn looks_like_mpeg1(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\x00\x00\x01\xba") || bytes.starts_with(b"\x00\x00\x01\xb3")
}

/// Find the next `0x00 0x00 0x01` start-code prefix at or after `from`.
pub(crate) fn find_start_code(data: &[u8], from: usize) -> Option<usize> {
    data.get(from..)?
        .windows(3)
        .position(|w| w == [0, 0, 1])
        .map(|i| from + i)
}

/// Decode a 5-byte MPEG-1 PTS/DTS timestamp field (33 bits, 90 kHz ticks).
fn parse_pts(b: &[u8]) -> Option<u64> {
    if b.len() < 5 {
        return None;
    }
    let p0 = u64::from((b[0] >> 1) & 0x07) << 30;
    let p1 = u64::from(b[1]) << 22;
    let p2 = u64::from(b[2] >> 1) << 15;
    let p3 = u64::from(b[3]) << 7;
    let p4 = u64::from(b[4] >> 1);
    Some(p0 | p1 | p2 | p3 | p4)
}

/// Demux an ISO/IEC 11172-1 Program Stream (or raw ISO/IEC 11172-2 video ES)
/// into contiguous video & audio elementary streams and indexed picture offsets.
///
/// # Errors
/// Returns [`Error`] if the input is not MPEG-1, lacks a valid sequence header,
/// or contains zero video pictures.
pub fn demux(bytes: &[u8]) -> Result<Demuxed, Error> {
    if !looks_like_mpeg1(bytes) {
        return Err(Error("not an MPEG-1 program or video stream".to_owned()));
    }

    let mut video_es = Vec::new();
    let mut audio_es = Vec::new();
    let mut first_video_pts = None;
    let mut first_audio_pts = None;

    if bytes.starts_with(b"\x00\x00\x01\xb3") {
        // Raw MPEG-1 video elementary stream.
        video_es.extend_from_slice(bytes);
    } else {
        // ISO/IEC 11172-1 Program Stream.
        let mut video_stream_id: Option<u8> = None;
        let mut audio_stream_id: Option<u8> = None;
        let mut pos = 0usize;
        while let Some(idx) = find_start_code(bytes, pos) {
            if idx + 4 > bytes.len() {
                break;
            }
            let code = bytes[idx + 3];
            match code {
                0xBA => {
                    // ISO/IEC 11172-1 pack header (12 bytes).
                    pos = if idx + 12 <= bytes.len() && (bytes[idx + 4] & 0xF0) == 0x20 {
                        idx + 12
                    } else {
                        idx + 4
                    };
                }
                0xBB => {
                    // System header.
                    if idx + 6 > bytes.len() {
                        break;
                    }
                    let len = usize::from(u16::from_be_bytes([bytes[idx + 4], bytes[idx + 5]]));
                    pos = (idx + 6 + len).min(bytes.len());
                }
                0xB9 => {
                    // Program end code.
                    break;
                }
                0xBC..=0xFF => {
                    if idx + 6 > bytes.len() {
                        break;
                    }
                    let len = usize::from(u16::from_be_bytes([bytes[idx + 4], bytes[idx + 5]]));
                    let body_start = idx + 6;
                    let body_end = (body_start + len).min(bytes.len());
                    let is_video = (0xE0..=0xEF).contains(&code);
                    let is_audio = (0xC0..=0xDF).contains(&code);
                    if is_video || is_audio {
                        let mut p = body_start;
                        let mut pts = None;
                        // ISO/IEC 11172-1 PES header: optional 0xFF stuffing,
                        // optional 2-byte STD buffer, then PTS/DTS or 0x0F.
                        while p < body_end && bytes[p] == 0xFF {
                            p += 1;
                        }
                        if p + 2 <= body_end && (bytes[p] & 0xC0) == 0x40 {
                            p += 2;
                        }
                        if p < body_end {
                            let b = bytes[p];
                            if (b & 0xF0) == 0x20 {
                                if p + 5 <= body_end {
                                    pts = parse_pts(&bytes[p..p + 5]);
                                    p += 5;
                                } else {
                                    p = body_end;
                                }
                            } else if (b & 0xF0) == 0x30 {
                                if p + 10 <= body_end {
                                    pts = parse_pts(&bytes[p..p + 5]);
                                    p += 10;
                                } else {
                                    p = body_end;
                                }
                            } else if b == 0x0F {
                                p += 1;
                            }
                        }
                        if is_video {
                            let target = *video_stream_id.get_or_insert(code);
                            if code == target {
                                if first_video_pts.is_none() {
                                    first_video_pts = pts;
                                }
                                video_es.extend_from_slice(&bytes[p..body_end]);
                            }
                        } else {
                            let target = *audio_stream_id.get_or_insert(code);
                            if code == target {
                                if first_audio_pts.is_none() {
                                    first_audio_pts = pts;
                                }
                                audio_es.extend_from_slice(&bytes[p..body_end]);
                            }
                        }
                    }
                    pos = body_end;
                }
                _ => {
                    pos = idx + 4;
                }
            }
        }
    }

    if video_es.is_empty() {
        return Err(Error("no MPEG-1 video stream found".to_owned()));
    }

    // Scan video ES for the first sequence header and every picture start code.
    let mut seq_info: Option<(u32, u32, u32, u32)> = None;
    let mut picture_offsets = Vec::new();
    let mut vpos = 0usize;
    while let Some(idx) = find_start_code(&video_es, vpos) {
        if idx + 4 > video_es.len() {
            break;
        }
        match video_es[idx + 3] {
            0xB3 if seq_info.is_none() => {
                let hdr = video::parse_sequence_header(&video_es[idx + 4..])?;
                seq_info = Some((hdr.width, hdr.height, hdr.fps_num, hdr.fps_den));
            }
            0x00 => {
                picture_offsets.push(idx);
            }
            _ => {}
        }
        vpos = idx + 4;
    }

    let (width, height, fps_num, fps_den) =
        seq_info.ok_or_else(|| Error("missing MPEG-1 sequence header".to_owned()))?;
    if width == 0 || height == 0 {
        return Err(Error(format!(
            "invalid picture dimensions {width}x{height}"
        )));
    }
    if picture_offsets.is_empty() {
        return Err(Error("no MPEG-1 pictures found".to_owned()));
    }

    Ok(Demuxed {
        width,
        height,
        fps_num,
        fps_den,
        first_video_pts,
        first_audio_pts,
        video_es,
        picture_offsets,
        audio_es,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_seq_header(w: u16, h: u16, fps_code: u8) -> Vec<u8> {
        let mut out = vec![0x00, 0x00, 0x01, 0xB3];
        out.push((w >> 4) as u8);
        out.push((((w & 0x0F) as u8) << 4) | ((h >> 8) as u8));
        out.push((h & 0xFF) as u8);
        out.push(0x10 | (fps_code & 0x0F)); // aspect=1, fps=fps_code
        out.extend_from_slice(&[0xFF, 0xFF, 0xE0, 0x00]); // bitrate, marker, vbv, flags
        out
    }

    fn make_pes(stream_id: u8, pts: Option<u64>, payload: &[u8]) -> Vec<u8> {
        let mut hdr = Vec::new();
        if let Some(p) = pts {
            hdr.push(0x21 | ((((p >> 30) & 0x07) as u8) << 1));
            hdr.push(((p >> 22) & 0xFF) as u8);
            hdr.push(0x01 | ((((p >> 15) & 0x7F) as u8) << 1));
            hdr.push(((p >> 7) & 0xFF) as u8);
            hdr.push(0x01 | (((p & 0x7F) as u8) << 1));
        } else {
            hdr.push(0x0F);
        }
        let total = hdr.len() + payload.len();
        let mut out = vec![0x00, 0x00, 0x01, stream_id];
        out.extend_from_slice(&(total as u16).to_be_bytes());
        out.extend_from_slice(&hdr);
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn demuxes_program_stream_video_audio_and_pts() {
        let mut ps = Vec::new();
        // Pack header (12 bytes)
        ps.extend_from_slice(&[
            0x00, 0x00, 0x01, 0xBA, 0x21, 0x00, 0x01, 0x00, 0x01, 0x80, 0x00, 0x01,
        ]);
        // System header
        ps.extend_from_slice(&[0x00, 0x00, 0x01, 0xBB, 0x00, 0x06, 0, 0, 0, 0, 0, 0]);
        // Video PES with sequence header + 2 dummy picture headers
        let mut vid = make_seq_header(320, 240, 3);
        vid.extend_from_slice(&[0x00, 0x00, 0x01, 0x00, 0x00, 0x08, 0xFF, 0xFF]);
        vid.extend_from_slice(&[0x00, 0x00, 0x01, 0x00, 0x00, 0x50, 0xFF, 0xFF]);
        ps.extend_from_slice(&make_pes(0xE0, Some(9000), &vid));
        // Audio PES
        ps.extend_from_slice(&make_pes(0xC0, Some(9000), &[0xFF, 0xFD, 0x70, 0x00]));
        // Program end
        ps.extend_from_slice(&[0x00, 0x00, 0x01, 0xB9]);

        let d = demux(&ps).expect("valid program stream");
        assert_eq!((d.width, d.height), (320, 240));
        assert_eq!((d.fps_num, d.fps_den), (25, 1));
        assert_eq!(d.first_video_pts, Some(9000));
        assert_eq!(d.first_audio_pts, Some(9000));
        assert_eq!(d.frames(), 2);
        assert_eq!(d.audio_es, [0xFF, 0xFD, 0x70, 0x00]);
    }

    #[test]
    fn rejects_non_mpeg_and_missing_pictures() {
        assert!(demux(b"RIFF\x00\x00\x00\x00AVI ").is_err());
        let seq_only = make_seq_header(64, 64, 3);
        assert!(demux(&seq_only).is_err());
    }

    #[test]
    fn find_start_code_handles_short_slices_and_oob_from() {
        assert_eq!(find_start_code(&[], 0), None);
        assert_eq!(find_start_code(&[0], 0), None);
        assert_eq!(find_start_code(&[0, 0], 0), None);
        assert_eq!(find_start_code(&[0, 0, 1], 0), Some(0));
        assert_eq!(find_start_code(&[0, 0, 1], 1), None);
        assert_eq!(find_start_code(&[0, 0, 1], 99), None);
    }

    #[test]
    fn picture_planes_valid_requires_exact_lengths_and_mb_dims() {
        assert!(Picture::default().planes_valid());
        let mut p = Picture::default();
        p.ensure_size(16, 16);
        assert!(p.planes_valid());

        let mut extra = p.clone();
        extra.y.push(0);
        assert!(!extra.planes_valid());

        let mut wrong_mb = p.clone();
        wrong_mb.mb_width = 2;
        assert!(!wrong_mb.planes_valid());

        let mut zero_dim_nonempty = Picture {
            y: vec![16],
            ..Picture::default()
        };
        assert!(!zero_dim_nonempty.planes_valid());
        zero_dim_nonempty.y.clear();
        assert!(zero_dim_nonempty.planes_valid());
    }
}
