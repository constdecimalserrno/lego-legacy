//! Zero-GC WS v2 binary video frame parser and single-pass BGRA PackBits-RLE
//! XOR delta decoder operating directly on a persistent linear-memory RGBA8888
//! framebuffer (#462).
//!
//! Wire format from `core/src/control/ws.rs`:
//! - v1 header (9B): `[1B flags][4B LE u32 flip][2B LE u16 w][2B LE u16 h][payload]`
//! - v2 header (14B, `flags & 0x80 != 0`):
//!   v1 + `[2B LE i16 ptr_x][2B LE i16 ptr_y][1B ptr_flags][payload]`
//!   where `ptr_flags & 0x01` = `POINTER_FLAG_SHOWN` and `ptr_flags & 0x02` = `POINTER_FLAG_BLANK`.

use crate::cursor::cursor_overlay_visible;

/// Binary video frame v1 header size in bytes.
pub const FRAME_HEADER_LEN: usize = 9;
/// Binary video frame v2 header size (with 5-byte pointer extension) in bytes.
pub const FRAME_HEADER_V2_LEN: usize = 14;
/// Payload kind: PNG keyframe.
pub const FRAME_KIND_PNG_KEYFRAME: u8 = 0;
/// Payload kind: PackBits-RLE encoded BGRA XOR delta.
pub const FRAME_KIND_XOR_RLE_DELTA: u8 = 1;
/// Low-nibble mask extracting payload kind from `flags`.
pub const FRAME_FLAG_KIND_MASK: u8 = 0x0f;
/// High-bit flag indicating the 5-byte frame-locked pointer extension follows.
pub const FRAME_FLAG_HAS_POINTER: u8 = 0x80;
/// Pointer status bit 0: host OS cursor is shown (`ShowCursor >= 0`).
pub const POINTER_FLAG_SHOWN: u8 = 0x01;
/// Pointer status bit 1: OS cursor shape is blank (`SetCursor(NULL)`).
pub const POINTER_FLAG_BLANK: u8 = 0x02;

/// Maximum framebuffer dimension supported per axis (4096x4096x4 = 64 MiB).
const MAX_FRAME_DIM: u32 = 4096;

/// Outcome of processing one binary WS video frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessOutcome {
    /// Keyframe header parsed; JS should decode PNG payload from
    /// `(payload_ptr, payload_len)`, write RGBA into `reserve_framebuffer(w, h)`,
    /// and call `commit_keyframe(w, h)`.
    Keyframe { width: u32, height: u32 },
    /// XOR-RLE delta applied in-place onto the persistent linear-memory RGBA
    /// framebuffer; JS can call `ctx.putImageData` immediately.
    DeltaApplied,
    /// Delta arrived before a keyframe (or with different dimensions after a
    /// channel switch / resize); safely ignored until the next keyframe.
    NeedsKeyframe,
}

impl ProcessOutcome {
    #[must_use]
    pub const fn as_code(self) -> i32 {
        match self {
            Self::Keyframe { .. } => 0,
            Self::DeltaApplied => 1,
            Self::NeedsKeyframe => 2,
        }
    }
}

/// Errors returned by video frame parsing or PackBits-RLE delta decoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoError {
    TruncatedHeader,
    InvalidDimensions,
    UnknownFrameKind,
    MalformedDelta,
    FramebufferSizeMismatch,
}

impl VideoError {
    #[must_use]
    pub const fn as_code(self) -> i32 {
        match self {
            Self::TruncatedHeader => -1,
            Self::InvalidDimensions => -2,
            Self::UnknownFrameKind => -3,
            Self::MalformedDelta => -4,
            Self::FramebufferSizeMismatch => -5,
        }
    }
}

/// Decoded WS v1/v2 binary video frame header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameHeader {
    pub flags: u8,
    pub kind: u8,
    pub flip: u32,
    pub width: u16,
    pub height: u16,
    pub has_pointer: bool,
    pub pointer_x: i32,
    pub pointer_y: i32,
    pub pointer_flags: u8,
    pub pointer_shown: bool,
    pub cursor_blank: bool,
    pub cursor_visible: bool,
    pub payload_offset: usize,
    pub payload_len: usize,
}

/// Parse a WS v1 (9B) or v2 (14B) binary video frame header without panicking.
///
/// # Errors
/// Returns [`VideoError`] on truncated headers, zero/oversized dimensions, or
/// unknown frame kinds.
pub fn parse_frame_header(data: &[u8]) -> Result<FrameHeader, VideoError> {
    let base = data
        .get(..FRAME_HEADER_LEN)
        .ok_or(VideoError::TruncatedHeader)?;
    let flags = base.first().copied().unwrap_or(0);
    let kind = flags & FRAME_FLAG_KIND_MASK;
    if kind != FRAME_KIND_PNG_KEYFRAME && kind != FRAME_KIND_XOR_RLE_DELTA {
        return Err(VideoError::UnknownFrameKind);
    }

    let flip = u32::from_le_bytes([
        base.get(1).copied().unwrap_or(0),
        base.get(2).copied().unwrap_or(0),
        base.get(3).copied().unwrap_or(0),
        base.get(4).copied().unwrap_or(0),
    ]);
    let width = u16::from_le_bytes([
        base.get(5).copied().unwrap_or(0),
        base.get(6).copied().unwrap_or(0),
    ]);
    let height = u16::from_le_bytes([
        base.get(7).copied().unwrap_or(0),
        base.get(8).copied().unwrap_or(0),
    ]);
    if width == 0
        || height == 0
        || u32::from(width) > MAX_FRAME_DIM
        || u32::from(height) > MAX_FRAME_DIM
    {
        return Err(VideoError::InvalidDimensions);
    }

    let has_pointer = (flags & FRAME_FLAG_HAS_POINTER) != 0;
    let (
        pointer_x,
        pointer_y,
        pointer_flags,
        pointer_shown,
        cursor_blank,
        cursor_visible,
        payload_offset,
    ) = if has_pointer {
        let ext = data
            .get(FRAME_HEADER_LEN..FRAME_HEADER_V2_LEN)
            .ok_or(VideoError::TruncatedHeader)?;
        let px = i32::from(i16::from_le_bytes([
            ext.first().copied().unwrap_or(0),
            ext.get(1).copied().unwrap_or(0),
        ]));
        let py = i32::from(i16::from_le_bytes([
            ext.get(2).copied().unwrap_or(0),
            ext.get(3).copied().unwrap_or(0),
        ]));
        let pflags = ext.get(4).copied().unwrap_or(0);
        let shown = (pflags & POINTER_FLAG_SHOWN) != 0;
        let blank = (pflags & POINTER_FLAG_BLANK) != 0;
        let visible = cursor_overlay_visible(shown, blank);
        (px, py, pflags, shown, blank, visible, FRAME_HEADER_V2_LEN)
    } else {
        (0, 0, 0, false, false, true, FRAME_HEADER_LEN)
    };

    Ok(FrameHeader {
        flags,
        kind,
        flip,
        width,
        height,
        has_pointer,
        pointer_x,
        pointer_y,
        pointer_flags,
        pointer_shown,
        cursor_blank,
        cursor_visible,
        payload_offset,
        payload_len: data.len().saturating_sub(payload_offset),
    })
}

/// Fast O(runs) PackBits stream pre-validator ensuring the stream decodes to
/// exactly `expected_len` bytes with no truncation or overflow before any pixel
/// in the framebuffer is mutated.
fn validate_packbits_stream(encoded: &[u8], expected_len: usize) -> Result<(), VideoError> {
    let mut src = 0usize;
    let mut dst = 0usize;
    while let Some(&ctrl) = encoded.get(src) {
        src += 1;
        if ctrl == 128 {
            continue;
        }
        if ctrl <= 127 {
            let count = usize::from(ctrl) + 1;
            let next_src = src.checked_add(count).ok_or(VideoError::MalformedDelta)?;
            if next_src > encoded.len() {
                return Err(VideoError::MalformedDelta);
            }
            let next_dst = dst.checked_add(count).ok_or(VideoError::MalformedDelta)?;
            if next_dst > expected_len {
                return Err(VideoError::MalformedDelta);
            }
            src = next_src;
            dst = next_dst;
        } else {
            let count = 257usize - usize::from(ctrl);
            if src >= encoded.len() {
                return Err(VideoError::MalformedDelta);
            }
            src += 1;
            let next_dst = dst.checked_add(count).ok_or(VideoError::MalformedDelta)?;
            if next_dst > expected_len {
                return Err(VideoError::MalformedDelta);
            }
            dst = next_dst;
        }
    }
    if dst != expected_len {
        return Err(VideoError::MalformedDelta);
    }
    Ok(())
}

#[inline]
fn xor_bgra_byte_into_rgba(fb: &mut [u8], bgra_offset: usize, val: u8) {
    let pixel_base = bgra_offset & !3;
    match bgra_offset & 3 {
        0 => {
            if let Some(slot) = fb.get_mut(pixel_base + 2) {
                *slot ^= val;
            }
        }
        1 => {
            if let Some(slot) = fb.get_mut(pixel_base + 1) {
                *slot ^= val;
            }
        }
        2 => {
            if let Some(slot) = fb.get_mut(pixel_base) {
                *slot ^= val;
            }
        }
        _ => {
            if let Some(slot) = fb.get_mut(pixel_base + 3) {
                *slot = 255;
            }
        }
    }
}

/// Apply a PackBits-RLE encoded BGRA XOR delta directly onto an in-place
/// `RGBA8888` framebuffer with zero heap allocations.
///
/// Validates the entire RLE stream first so malformed packets leave the
/// framebuffer untouched. Repeat runs of `0x00` (unchanged pixels) advance in
/// O(1) without touching memory.
///
/// # Errors
/// Returns [`VideoError::FramebufferSizeMismatch`] if `framebuffer.len()` is
/// not a multiple of 4, or [`VideoError::MalformedDelta`] if `encoded` is
/// truncated or does not decode to `framebuffer.len()` bytes.
pub fn apply_bgra_xor_rle_to_rgba(
    framebuffer: &mut [u8],
    encoded: &[u8],
) -> Result<(), VideoError> {
    if !framebuffer.len().is_multiple_of(4) {
        return Err(VideoError::FramebufferSizeMismatch);
    }
    validate_packbits_stream(encoded, framebuffer.len())?;

    let mut src = 0usize;
    let mut dst = 0usize;
    while let Some(&ctrl) = encoded.get(src) {
        src += 1;
        if ctrl == 128 {
            continue;
        }
        if ctrl <= 127 {
            let mut rem = usize::from(ctrl) + 1;
            // Align `dst` to a 4-byte pixel boundary.
            while rem > 0 && (dst & 3) != 0 {
                let val = encoded.get(src).copied().unwrap_or(0);
                xor_bgra_byte_into_rgba(framebuffer, dst, val);
                src += 1;
                dst += 1;
                rem -= 1;
            }
            // Fast path: 4-byte aligned BGRA -> RGBA pixel XOR loop.
            let aligned_bytes = rem & !3;
            if aligned_bytes > 0 {
                if let (Some(dst_slice), Some(src_slice)) = (
                    framebuffer.get_mut(dst..dst + aligned_bytes),
                    encoded.get(src..src + aligned_bytes),
                ) {
                    let (dst_pxs, _) = dst_slice.as_chunks_mut::<4>();
                    let (src_pxs, _) = src_slice.as_chunks::<4>();
                    for ([dr, dg, db, da], &[sb, sg, sr, _]) in dst_pxs.iter_mut().zip(src_pxs) {
                        *dr ^= sr;
                        *dg ^= sg;
                        *db ^= sb;
                        *da = 255;
                    }
                }
                src += aligned_bytes;
                dst += aligned_bytes;
                rem -= aligned_bytes;
            }
            // Trailing unaligned bytes.
            while rem > 0 {
                let val = encoded.get(src).copied().unwrap_or(0);
                xor_bgra_byte_into_rgba(framebuffer, dst, val);
                src += 1;
                dst += 1;
                rem -= 1;
            }
        } else {
            let mut rem = 257usize - usize::from(ctrl);
            let val = encoded.get(src).copied().unwrap_or(0);
            src += 1;
            // Dominant hot path: unchanged zero-delta pixels skip in O(1).
            if val == 0 {
                dst += rem;
                continue;
            }
            while rem > 0 && (dst & 3) != 0 {
                xor_bgra_byte_into_rgba(framebuffer, dst, val);
                dst += 1;
                rem -= 1;
            }
            let aligned_bytes = rem & !3;
            if aligned_bytes > 0 {
                if let Some(dst_slice) = framebuffer.get_mut(dst..dst + aligned_bytes) {
                    let (dst_pxs, _) = dst_slice.as_chunks_mut::<4>();
                    for [dr, dg, db, da] in dst_pxs {
                        *dr ^= val;
                        *dg ^= val;
                        *db ^= val;
                        *da = 255;
                    }
                }
                dst += aligned_bytes;
                rem -= aligned_bytes;
            }
            while rem > 0 {
                xor_bgra_byte_into_rgba(framebuffer, dst, val);
                dst += 1;
                rem -= 1;
            }
        }
    }

    Ok(())
}

/// Persistent linear-memory video frame decoder with rolling telemetry.
#[derive(Debug)]
pub struct VideoDecoder {
    input: Vec<u8>,
    framebuffer: Vec<u8>,
    width: u32,
    height: u32,
    has_keyframe: bool,
    last_flip: u32,
    last_kind: u8,
    has_pointer: bool,
    pointer_x: i32,
    pointer_y: i32,
    pointer_flags: u8,
    pointer_shown: bool,
    cursor_blank: bool,
    cursor_visible: bool,
    payload_offset: usize,
    payload_len: usize,
    pending_width: u32,
    pending_height: u32,
    window_start_ms: f64,
    window_frames: u32,
    window_bytes: u64,
    fps_x10: u32,
    kbps: u32,
    total_frames: u64,
    keyframes: u64,
    deltas: u64,
}

impl Default for VideoDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl VideoDecoder {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            input: Vec::new(),
            framebuffer: Vec::new(),
            width: 0,
            height: 0,
            has_keyframe: false,
            last_flip: 0,
            last_kind: FRAME_KIND_PNG_KEYFRAME,
            has_pointer: false,
            pointer_x: 0,
            pointer_y: 0,
            pointer_flags: 0,
            pointer_shown: false,
            cursor_blank: false,
            cursor_visible: true,
            payload_offset: 0,
            payload_len: 0,
            pending_width: 0,
            pending_height: 0,
            window_start_ms: 0.0,
            window_frames: 0,
            window_bytes: 0,
            fps_x10: 0,
            kbps: 0,
            total_frames: 0,
            keyframes: 0,
            deltas: 0,
        }
    }

    /// Reserve at least `len` bytes in the reusable scratch input buffer and
    /// return its linear-memory write pointer.
    pub fn reserve_input(&mut self, len: usize) -> *mut u8 {
        if self.input.len() < len {
            self.input.resize(len, 0);
        }
        self.input.as_mut_ptr()
    }

    /// Reserve linear memory for an `RGBA8888` framebuffer of `width x height`
    /// and return its write pointer (`None` on invalid dimensions).
    ///
    /// Clears `has_keyframe` until [`Self::commit_keyframe`] completes so
    /// incoming deltas can never XOR against a partially written framebuffer.
    pub fn reserve_framebuffer(&mut self, width: u32, height: u32) -> Option<*mut u8> {
        if width == 0 || height == 0 || width > MAX_FRAME_DIM || height > MAX_FRAME_DIM {
            return None;
        }
        let byte_len = (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(4)?;
        self.has_keyframe = false;
        if self.framebuffer.len() != byte_len {
            self.framebuffer.resize(byte_len, 0);
        }
        Some(self.framebuffer.as_mut_ptr())
    }

    /// Reset decoder synchronization on channel switch or WebSocket reconnect,
    /// retaining linear-memory allocations for zero-GC reuse.
    pub fn reset(&mut self) {
        self.has_keyframe = false;
        self.has_pointer = false;
        self.payload_offset = 0;
        self.payload_len = 0;
        self.pending_width = 0;
        self.pending_height = 0;
    }

    fn record_telemetry(&mut self, input_len: usize, now_ms: f64) {
        if !now_ms.is_finite() || now_ms < 0.0 {
            return;
        }
        if self.window_start_ms <= 0.0 || now_ms < self.window_start_ms {
            self.window_start_ms = now_ms;
            self.window_frames = 1;
            self.window_bytes = input_len as u64;
            return;
        }
        self.window_frames = self.window_frames.saturating_add(1);
        self.window_bytes = self.window_bytes.saturating_add(input_len as u64);
        let elapsed_ms = now_ms - self.window_start_ms;
        if elapsed_ms >= 500.0 {
            let fps_x10 = (f64::from(self.window_frames) * 10_000.0 / elapsed_ms).round();
            let kbps = ((self.window_bytes as f64) * 1000.0 / (elapsed_ms * 1024.0)).round();
            self.fps_x10 = fps_x10.clamp(0.0, f64::from(u32::MAX)) as u32;
            self.kbps = kbps.clamp(0.0, f64::from(u32::MAX)) as u32;
            self.window_start_ms = now_ms;
            self.window_frames = 0;
            self.window_bytes = 0;
        }
    }

    fn apply_header_metadata(&mut self, hdr: &FrameHeader) {
        self.last_flip = hdr.flip;
        self.last_kind = hdr.kind;
        self.has_pointer = hdr.has_pointer;
        if hdr.has_pointer {
            self.pointer_x = hdr.pointer_x;
            self.pointer_y = hdr.pointer_y;
            self.pointer_flags = hdr.pointer_flags;
            self.pointer_shown = hdr.pointer_shown;
            self.cursor_blank = hdr.cursor_blank;
            self.cursor_visible = hdr.cursor_visible;
        } else {
            self.pointer_flags = 0;
            self.pointer_shown = false;
            self.cursor_blank = false;
            self.cursor_visible = true;
        }
        self.payload_offset = hdr.payload_offset;
        self.payload_len = hdr.payload_len;
    }

    /// Parse and process `input_len` bytes from the linear-memory input buffer.
    ///
    /// # Errors
    /// Returns [`VideoError`] if the frame header or XOR-RLE payload is invalid.
    pub fn process_input(
        &mut self,
        input_len: usize,
        now_ms: f64,
    ) -> Result<ProcessOutcome, VideoError> {
        let slice = self
            .input
            .get(..input_len)
            .ok_or(VideoError::TruncatedHeader)?;
        let hdr = parse_frame_header(slice)?;

        match hdr.kind {
            FRAME_KIND_PNG_KEYFRAME => {
                // Invalidate the prior delta base until this keyframe is decoded and committed.
                self.has_keyframe = false;
                self.apply_header_metadata(&hdr);
                self.pending_width = u32::from(hdr.width);
                self.pending_height = u32::from(hdr.height);
                self.record_telemetry(input_len, now_ms);
                Ok(ProcessOutcome::Keyframe {
                    width: u32::from(hdr.width),
                    height: u32::from(hdr.height),
                })
            }
            FRAME_KIND_XOR_RLE_DELTA => {
                let w = u32::from(hdr.width);
                let h = u32::from(hdr.height);
                if !self.has_keyframe || w != self.width || h != self.height {
                    return Ok(ProcessOutcome::NeedsKeyframe);
                }
                let payload = slice
                    .get(hdr.payload_offset..hdr.payload_offset + hdr.payload_len)
                    .ok_or(VideoError::MalformedDelta)?;
                apply_bgra_xor_rle_to_rgba(&mut self.framebuffer, payload)?;
                self.apply_header_metadata(&hdr);
                self.deltas = self.deltas.saturating_add(1);
                self.total_frames = self.total_frames.saturating_add(1);
                self.record_telemetry(input_len, now_ms);
                Ok(ProcessOutcome::DeltaApplied)
            }
            _ => Err(VideoError::UnknownFrameKind),
        }
    }

    /// Commit decoded `RGBA8888` keyframe pixels already written into the
    /// linear-memory framebuffer (`reserve_framebuffer(width, height)`).
    ///
    /// Normalizes alpha bytes to `255` so subsequent zero-run delta skips
    /// remain opaque and bit-exact.
    ///
    /// # Errors
    /// Returns [`VideoError::InvalidDimensions`] or
    /// [`VideoError::FramebufferSizeMismatch`] if the buffer size does not
    /// match `width * height * 4`.
    pub fn commit_keyframe(&mut self, width: u32, height: u32) -> Result<(), VideoError> {
        if width == 0 || height == 0 || width > MAX_FRAME_DIM || height > MAX_FRAME_DIM {
            return Err(VideoError::InvalidDimensions);
        }
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or(VideoError::InvalidDimensions)?;
        if self.framebuffer.len() != expected {
            return Err(VideoError::FramebufferSizeMismatch);
        }
        let (pxs, _) = self.framebuffer.as_chunks_mut::<4>();
        for [_, _, _, a] in pxs {
            *a = 255;
        }
        self.width = width;
        self.height = height;
        self.has_keyframe = true;
        self.keyframes = self.keyframes.saturating_add(1);
        self.total_frames = self.total_frames.saturating_add(1);
        Ok(())
    }

    /// Convenience helper for native unit tests: copy `bytes` into input and process.
    ///
    /// # Errors
    /// Returns [`VideoError`] on invalid header or delta.
    pub fn process_slice(
        &mut self,
        bytes: &[u8],
        now_ms: f64,
    ) -> Result<ProcessOutcome, VideoError> {
        self.input.clear();
        self.input.extend_from_slice(bytes);
        self.process_input(bytes.len(), now_ms)
    }

    /// Convenience helper for native unit tests: copy RGBA keyframe bytes and commit.
    ///
    /// # Errors
    /// Returns [`VideoError`] on dimension mismatch.
    pub fn commit_keyframe_rgba(
        &mut self,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<(), VideoError> {
        if self.reserve_framebuffer(width, height).is_none() {
            return Err(VideoError::InvalidDimensions);
        }
        if self.framebuffer.len() != rgba.len() {
            return Err(VideoError::FramebufferSizeMismatch);
        }
        self.framebuffer.copy_from_slice(rgba);
        self.commit_keyframe(width, height)
    }

    #[must_use]
    pub fn framebuffer(&self) -> &[u8] {
        &self.framebuffer
    }

    #[must_use]
    pub fn framebuffer_ptr(&self) -> *const u8 {
        self.framebuffer.as_ptr()
    }

    #[must_use]
    pub fn framebuffer_len(&self) -> usize {
        self.framebuffer.len()
    }

    #[must_use]
    pub fn payload_ptr(&self) -> *const u8 {
        self.input
            .get(self.payload_offset..)
            .map_or(core::ptr::null(), <[u8]>::as_ptr)
    }

    #[must_use]
    pub const fn payload_len(&self) -> usize {
        self.payload_len
    }

    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    #[must_use]
    pub const fn pending_width(&self) -> u32 {
        self.pending_width
    }

    #[must_use]
    pub const fn pending_height(&self) -> u32 {
        self.pending_height
    }

    #[must_use]
    pub const fn has_keyframe(&self) -> bool {
        self.has_keyframe
    }

    #[must_use]
    pub const fn last_flip(&self) -> u32 {
        self.last_flip
    }

    #[must_use]
    pub const fn last_kind(&self) -> u8 {
        self.last_kind
    }

    #[must_use]
    pub const fn has_pointer(&self) -> bool {
        self.has_pointer
    }

    #[must_use]
    pub const fn pointer_x(&self) -> i32 {
        self.pointer_x
    }

    #[must_use]
    pub const fn pointer_y(&self) -> i32 {
        self.pointer_y
    }

    #[must_use]
    pub const fn pointer_flags(&self) -> u8 {
        self.pointer_flags
    }

    #[must_use]
    pub const fn pointer_shown(&self) -> bool {
        self.pointer_shown
    }

    #[must_use]
    pub const fn cursor_blank(&self) -> bool {
        self.cursor_blank
    }

    #[must_use]
    pub const fn cursor_visible(&self) -> bool {
        self.cursor_visible
    }

    #[must_use]
    pub const fn fps_x10(&self) -> u32 {
        self.fps_x10
    }

    #[must_use]
    pub const fn kbps(&self) -> u32 {
        self.kbps
    }

    #[must_use]
    pub const fn total_frames(&self) -> u64 {
        self.total_frames
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Local PackBits-RLE encoder matching `core/src/control/ws.rs` for zero-crate unit tests.
    fn packbits_xor_bgra(prev_bgra: &[u8], curr_bgra: &[u8]) -> Vec<u8> {
        let len = prev_bgra.len().min(curr_bgra.len());
        let xor_at = |idx: usize| -> u8 {
            prev_bgra.get(idx).copied().unwrap_or(0) ^ curr_bgra.get(idx).copied().unwrap_or(0)
        };
        let mut out = Vec::new();
        let mut i = 0usize;
        while i < len {
            let first = xor_at(i);
            let mut run = 1usize;
            while run < 128 && i + run < len && xor_at(i + run) == first {
                run += 1;
            }
            if run >= 3 || (run == 2 && i + 2 == len) {
                out.push((257 - run) as u8);
                out.push(first);
                i += run;
                continue;
            }
            let lit_start = i;
            let mut lit_len = 0usize;
            while lit_len < 128 && i + lit_len < len {
                let pos = i + lit_len;
                if pos + 2 < len {
                    let b0 = xor_at(pos);
                    if xor_at(pos + 1) == b0 && xor_at(pos + 2) == b0 {
                        break;
                    }
                }
                lit_len += 1;
            }
            if lit_len == 0 {
                lit_len = 1;
            }
            out.push((lit_len - 1) as u8);
            for k in 0..lit_len {
                out.push(xor_at(lit_start + k));
            }
            i += lit_len;
        }
        out
    }

    fn bgra_to_rgba_opaque(bgra: &[u8]) -> Vec<u8> {
        let mut rgba = Vec::with_capacity(bgra.len());
        let (chunks, _) = bgra.as_chunks::<4>();
        for &[b, g, r, _] in chunks {
            rgba.extend_from_slice(&[r, g, b, 255]);
        }
        rgba
    }

    #[allow(clippy::too_many_arguments)]
    fn build_v2_frame(
        kind: u8,
        flip: u32,
        w: u16,
        h: u16,
        px: i16,
        py: i16,
        pflags: u8,
        payload: &[u8],
    ) -> Vec<u8> {
        let mut out = Vec::with_capacity(FRAME_HEADER_V2_LEN + payload.len());
        out.push((kind & FRAME_FLAG_KIND_MASK) | FRAME_FLAG_HAS_POINTER);
        out.extend_from_slice(&flip.to_le_bytes());
        out.extend_from_slice(&w.to_le_bytes());
        out.extend_from_slice(&h.to_le_bytes());
        out.extend_from_slice(&px.to_le_bytes());
        out.extend_from_slice(&py.to_le_bytes());
        out.push(pflags);
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn parses_v1_and_v2_headers_and_pointer_visibility() -> Result<(), VideoError> {
        // v1 header (9B, no pointer)
        let mut v1 = Vec::new();
        v1.push(FRAME_KIND_PNG_KEYFRAME);
        v1.extend_from_slice(&42u32.to_le_bytes());
        v1.extend_from_slice(&640u16.to_le_bytes());
        v1.extend_from_slice(&480u16.to_le_bytes());
        v1.extend_from_slice(b"PNG");
        let h1 = parse_frame_header(&v1)?;
        assert_eq!(h1.kind, FRAME_KIND_PNG_KEYFRAME);
        assert_eq!(h1.flip, 42);
        assert_eq!((h1.width, h1.height), (640, 480));
        assert!(!h1.has_pointer);
        assert!(h1.cursor_visible);
        assert_eq!((h1.payload_offset, h1.payload_len), (9, 3));

        // v2 header with shown + blank cursor -> cursor_visible == false
        let v2_blank = build_v2_frame(
            FRAME_KIND_XOR_RLE_DELTA,
            77,
            320,
            240,
            -12,
            215,
            POINTER_FLAG_SHOWN | POINTER_FLAG_BLANK,
            b"delta",
        );
        let h2 = parse_frame_header(&v2_blank)?;
        assert!(h2.has_pointer);
        assert_eq!((h2.pointer_x, h2.pointer_y), (-12, 215));
        assert!(h2.pointer_shown);
        assert!(h2.cursor_blank);
        assert!(!h2.cursor_visible);
        assert_eq!((h2.payload_offset, h2.payload_len), (14, 5));

        // v2 header with hidden cursor -> cursor_visible == true
        let v2_hidden = build_v2_frame(FRAME_KIND_PNG_KEYFRAME, 78, 640, 480, 100, 120, 0, b"x");
        let h3 = parse_frame_header(&v2_hidden)?;
        assert!(!h3.pointer_shown);
        assert!(h3.cursor_visible);
        Ok(())
    }

    #[test]
    fn keyframe_and_bgra_xor_rle_delta_reconstruct_rgba_bit_exact_and_handle_reset(
    ) -> Result<(), VideoError> {
        let mut dec = VideoDecoder::new();
        let w = 16u16;
        let h = 12u16;
        let pixels = usize::from(w) * usize::from(h);

        let mut bgra1 = Vec::with_capacity(pixels * 4);
        for i in 0..pixels {
            bgra1.extend_from_slice(&[
                (i as u8).wrapping_mul(3),
                (i as u8).wrapping_mul(5),
                (i as u8).wrapping_mul(7),
                0x80,
            ]);
        }
        let mut bgra2 = bgra1.clone();
        // Mutate a mix of single pixels, unaligned spans, and constant XOR runs.
        for px in [0usize, 1, 17, 18, 19, 100, 101, 102, 103, 191] {
            let base = px * 4;
            if let Some(slot) = bgra2.get_mut(base..base + 4) {
                let mut iter = slot.iter_mut();
                if let Some(b) = iter.next() {
                    *b ^= 0x55;
                }
                if let Some(g) = iter.next() {
                    *g ^= 0xAA;
                }
                if let Some(r) = iter.next() {
                    *r ^= 0x33;
                }
                if let Some(a) = iter.next() {
                    *a = 0xFF;
                }
            }
        }
        // Also create a long non-zero identical XOR repeat run across 10 pixels.
        for px in 40..50 {
            let base = px * 4;
            if let Some(slot) = bgra2.get_mut(base..base + 4) {
                for byte in slot {
                    *byte ^= 0x7E;
                }
            }
        }

        // Before keyframe, a delta safely yields NeedsKeyframe without error.
        let rle = packbits_xor_bgra(&bgra1, &bgra2);
        let delta_frame = build_v2_frame(
            FRAME_KIND_XOR_RLE_DELTA,
            2,
            w,
            h,
            10,
            11,
            POINTER_FLAG_SHOWN,
            &rle,
        );
        assert_eq!(
            dec.process_slice(&delta_frame, 100.0)?,
            ProcessOutcome::NeedsKeyframe
        );

        // Parse and commit keyframe 1.
        let kf_frame = build_v2_frame(
            FRAME_KIND_PNG_KEYFRAME,
            1,
            w,
            h,
            5,
            6,
            POINTER_FLAG_SHOWN,
            b"fake-png",
        );
        assert_eq!(
            dec.process_slice(&kf_frame, 110.0)?,
            ProcessOutcome::Keyframe {
                width: u32::from(w),
                height: u32::from(h),
            }
        );
        dec.commit_keyframe_rgba(u32::from(w), u32::from(h), &bgra_to_rgba_opaque(&bgra1))?;

        // Apply delta -> must equal bgra2 converted to opaque RGBA bit-for-bit!
        assert_eq!(
            dec.process_slice(&delta_frame, 126.0)?,
            ProcessOutcome::DeltaApplied
        );
        assert_eq!(dec.framebuffer(), bgra_to_rgba_opaque(&bgra2).as_slice());
        assert_eq!(
            (dec.last_flip(), dec.pointer_x(), dec.pointer_y()),
            (2, 10, 11)
        );

        // Dimension mismatch (e.g. channel switch to 8x8) safely yields NeedsKeyframe
        // and leaves existing framebuffer intact!
        let snapshot = dec.framebuffer().to_vec();
        let other_delta = build_v2_frame(FRAME_KIND_XOR_RLE_DELTA, 3, 8, 8, 0, 0, 0, &[0]);
        assert_eq!(
            dec.process_slice(&other_delta, 140.0)?,
            ProcessOutcome::NeedsKeyframe
        );
        assert_eq!(dec.framebuffer(), snapshot.as_slice());

        // Malformed delta leaves existing framebuffer untouched!
        let bad_delta = build_v2_frame(FRAME_KIND_XOR_RLE_DELTA, 4, w, h, 0, 0, 0, &[10, 1, 2]);
        assert_eq!(
            dec.process_slice(&bad_delta, 150.0),
            Err(VideoError::MalformedDelta)
        );
        assert_eq!(dec.framebuffer(), snapshot.as_slice());

        // Reset (channel switch) rejects subsequent deltas until a new keyframe arrives.
        dec.reset();
        assert_eq!(
            dec.process_slice(&delta_frame, 160.0)?,
            ProcessOutcome::NeedsKeyframe
        );
        Ok(())
    }

    #[test]
    fn uncommitted_keyframe_and_reserve_framebuffer_reject_subsequent_deltas(
    ) -> Result<(), VideoError> {
        let mut dec = VideoDecoder::new();
        let (w, h) = (4u16, 4u16);
        let bgra1 = vec![0x10u8; 4 * 4 * 4];
        let bgra2 = vec![0x20u8; 4 * 4 * 4];
        let rle = packbits_xor_bgra(&bgra1, &bgra2);

        let kf1 = build_v2_frame(FRAME_KIND_PNG_KEYFRAME, 1, w, h, 0, 0, 0, b"png1");
        assert_eq!(
            dec.process_slice(&kf1, 10.0)?,
            ProcessOutcome::Keyframe {
                width: 4,
                height: 4
            }
        );
        dec.commit_keyframe_rgba(4, 4, &bgra_to_rgba_opaque(&bgra1))?;
        assert!(dec.has_keyframe());
        let saved_fb = dec.framebuffer().to_vec();

        // (a) A new keyframe arrives, but its async PNG decode fails (commit_keyframe is never called).
        // Subsequent delta must be rejected as NeedsKeyframe instead of XORing onto the old frame!
        let kf2 = build_v2_frame(FRAME_KIND_PNG_KEYFRAME, 2, w, h, 0, 0, 0, b"bad-png");
        assert_eq!(
            dec.process_slice(&kf2, 20.0)?,
            ProcessOutcome::Keyframe {
                width: 4,
                height: 4
            }
        );
        assert!(!dec.has_keyframe());
        let delta = build_v2_frame(FRAME_KIND_XOR_RLE_DELTA, 3, w, h, 0, 0, 0, &rle);
        assert_eq!(
            dec.process_slice(&delta, 30.0)?,
            ProcessOutcome::NeedsKeyframe
        );
        assert_eq!(dec.framebuffer(), saved_fb.as_slice());

        // (b) After committing again, calling reserve_framebuffer clears has_keyframe until commit.
        dec.commit_keyframe_rgba(4, 4, &bgra_to_rgba_opaque(&bgra1))?;
        assert!(dec.has_keyframe());
        assert!(dec.reserve_framebuffer(4, 4).is_some());
        assert!(!dec.has_keyframe());
        assert_eq!(
            dec.process_slice(&delta, 40.0)?,
            ProcessOutcome::NeedsKeyframe
        );
        dec.commit_keyframe(4, 4)?;
        assert!(dec.has_keyframe());
        assert_eq!(
            dec.process_slice(&delta, 50.0)?,
            ProcessOutcome::DeltaApplied
        );
        Ok(())
    }

    #[test]
    fn v1_frame_after_v2_clears_stale_pointer_shown_and_blank_flags() -> Result<(), VideoError> {
        let mut dec = VideoDecoder::new();
        let v2_blank = build_v2_frame(
            FRAME_KIND_PNG_KEYFRAME,
            1,
            8,
            8,
            4,
            4,
            POINTER_FLAG_SHOWN | POINTER_FLAG_BLANK,
            b"v2",
        );
        dec.process_slice(&v2_blank, 10.0)?;
        assert!(dec.has_pointer());
        assert!(dec.pointer_shown());
        assert!(dec.cursor_blank());
        assert!(!dec.cursor_visible());

        // Subsequent v1 frame (no pointer extension) must clear pointer_shown and
        // cursor_blank alongside pointer_flags so cursor_visible matches
        // cursor_overlay_visible(pointer_shown, cursor_blank).
        let mut v1 = Vec::new();
        v1.push(FRAME_KIND_PNG_KEYFRAME);
        v1.extend_from_slice(&2u32.to_le_bytes());
        v1.extend_from_slice(&8u16.to_le_bytes());
        v1.extend_from_slice(&8u16.to_le_bytes());
        v1.extend_from_slice(b"v1");
        dec.process_slice(&v1, 20.0)?;
        assert!(!dec.has_pointer());
        assert_eq!(dec.pointer_flags(), 0);
        assert!(!dec.pointer_shown());
        assert!(!dec.cursor_blank());
        assert!(dec.cursor_visible());
        assert_eq!(
            dec.cursor_visible(),
            cursor_overlay_visible(dec.pointer_shown(), dec.cursor_blank())
        );
        Ok(())
    }
}
