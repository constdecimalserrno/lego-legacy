//! Zero-crate RFC 2083 PNG decoder writing `RGBA8888` directly into a
//! caller-owned framebuffer with reusable scratch buffers (ADR-0001, #487).
//!
//! Supports 8-bit non-interlaced RGB24 (`color_type = 2`, alpha set to `255`)
//! and RGBA32 (`color_type = 6`, preserving source alpha) across all five
//! scanline filters (`None`, `Sub`, `Up`, `Average`, `Paeth`), validating every
//! chunk CRC-32 and the zlib Adler-32 checksum without panicking (`RULE-025`).

use crate::inflate::{inflate_into, InflateError};

/// RFC 2083 8-byte PNG file signature.
const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
/// Byte length of an RFC 2083 `IHDR` chunk payload.
const IHDR_LEN: usize = 13;
/// Byte overhead of every PNG chunk: 4B length + 4B type + 4B CRC-32.
const CHUNK_OVERHEAD: usize = 12;
/// Minimum valid RFC 1950 zlib wrapper length: 2B header + 4B Adler-32 trailer.
const ZLIB_MIN_LEN: usize = 6;
/// RFC 1950 Adler-32 prime modulus (`65521`).
const ADLER_MOD: u32 = 65_521;
/// Maximum bytes processed before reducing Adler-32 accumulators without `u32` overflow.
const ADLER_NMAX: usize = 5_552;

/// Compile-time IEEE 802.3 CRC-32 lookup table (polynomial `0xedb8_8320`).
const CRC_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut n = 0usize;
    while n < 256 {
        let mut c = n as u32;
        let mut k = 0;
        while k < 8 {
            c = (c >> 1) ^ (0xedb8_8320 & (c & 1).wrapping_neg());
            k += 1;
        }
        table[n] = c;
        n += 1;
    }
    table
};

/// Errors returned while decoding a PNG image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PngError {
    /// Missing or invalid 8-byte PNG file signature.
    InvalidSignature,
    /// Input ended mid-chunk, mid-header, or mid-zlib wrapper.
    Truncated,
    /// A chunk's IEEE 802.3 CRC-32 did not match its computed checksum.
    BadCrc,
    /// `IHDR` was missing, duplicated, wrong length, or had zero/invalid fields.
    InvalidIhdr,
    /// Dimensions exceeded the caller's configured `max_dim` or overflowed.
    DimensionsOutOfBounds,
    /// Decoded `IHDR` dimensions did not match the caller's expected dimensions.
    DimensionMismatch,
    /// Unsupported bit depth, color type, compression/filter/interlace method,
    /// or unrecognized critical chunk.
    UnsupportedFormat,
    /// `IHDR` was not first, `IDAT` preceded `IHDR`, or `IDAT` chunks were non-consecutive.
    InvalidChunkOrder,
    /// Required `IHDR`, `IDAT`, or `IEND` chunk was missing, or `IEND` was non-empty.
    MissingChunk,
    /// Invalid RFC 1950 zlib header or unsupported preset dictionary flag.
    InvalidZlibHeader,
    /// Underlying RFC 1951 DEFLATE decompression failed.
    Inflate(InflateError),
    /// Inflated scanline stream failed its RFC 1950 Adler-32 checksum.
    BadAdler32,
    /// Inflated scanline byte count did not equal `(width * bpp + 1) * height`.
    InvalidDataLength,
    /// A scanline specified an unknown RFC 2083 filter byte (`> 4`).
    InvalidFilter(u8),
}

/// Metadata for a successfully decoded PNG image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodedPngInfo {
    /// Image width in pixels.
    pub width: u32,
    /// Image height in pixels.
    pub height: u32,
    /// `true` for RGBA32 (`color_type = 6`), `false` for RGB24 (`color_type = 2`).
    pub has_alpha: bool,
}

/// Reusable scratch buffers allowing repeated PNG decodes to run with zero heap
/// allocations in steady state.
#[derive(Debug, Default)]
pub struct PngScratch {
    /// Concatenated `IDAT` payload buffer (used only when a PNG spans multiple `IDAT` chunks).
    zlib: Vec<u8>,
    /// Inflated filtered scanline buffer of length `(width * bpp + 1) * height`.
    raw: Vec<u8>,
    /// Previous reconstructed scanline (`width * bpp` bytes).
    prev_row: Vec<u8>,
    /// Current reconstructed scanline (`width * bpp` bytes).
    curr_row: Vec<u8>,
}

impl PngScratch {
    /// Construct an empty scratch state (`const` so `VideoDecoder::new` stays `const`).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            zlib: Vec::new(),
            raw: Vec::new(),
            prev_row: Vec::new(),
            curr_row: Vec::new(),
        }
    }
}

/// Compute the IEEE 802.3 CRC-32 over a PNG chunk's 4-byte type and payload.
fn crc32(kind: &[u8; 4], data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in kind.iter().chain(data) {
        crc = CRC_TABLE[((crc ^ u32::from(byte)) & 0xff) as usize] ^ (crc >> 8);
    }
    !crc
}

/// Compute the RFC 1950 Adler-32 checksum over `bytes`.
fn adler32(bytes: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for chunk in bytes.chunks(ADLER_NMAX) {
        for &byte in chunk {
            a += u32::from(byte);
            b += a;
        }
        a %= ADLER_MOD;
        b %= ADLER_MOD;
    }
    (b << 16) | a
}

/// RFC 2083 §6.6 Paeth predictor selecting whichever of `a` (left), `b` (up), or
/// `c` (up-left) is nearest to `a + b - c`.
#[inline]
fn paeth_predictor(a: u8, b: u8, c: u8) -> u8 {
    let a = i32::from(a);
    let b = i32::from(b);
    let c = i32::from(c);
    let p = a + b - c;
    let pa = (p - a).abs();
    let pb = (p - b).abs();
    let pc = (p - c).abs();
    if pa <= pb && pa <= pc {
        a as u8
    } else if pb <= pc {
        b as u8
    } else {
        c as u8
    }
}

/// Read a big-endian `u32` from the start of `slice`, returning
/// [`PngError::Truncated`] if fewer than 4 bytes exist.
#[inline]
fn read_be_u32(slice: &[u8]) -> Result<u32, PngError> {
    let bytes = slice.get(..4).ok_or(PngError::Truncated)?;
    Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// Parsed `IHDR` fields validated against `max_dim` and optional `expected_dims`.
struct Ihdr {
    /// Image width in pixels (`1..=max_dim`).
    width: u32,
    /// Image height in pixels (`1..=max_dim`).
    height: u32,
    /// Bytes per pixel (`3` for RGB24, `4` for RGBA32).
    bpp: usize,
}

/// Validate a 13-byte `IHDR` chunk payload.
fn parse_ihdr(
    data: &[u8],
    expected_dims: Option<(u32, u32)>,
    max_dim: u32,
) -> Result<Ihdr, PngError> {
    if data.len() != IHDR_LEN {
        return Err(PngError::InvalidIhdr);
    }
    let width = read_be_u32(data)?;
    let height = read_be_u32(data.get(4..8).ok_or(PngError::InvalidIhdr)?)?;
    if width == 0 || height == 0 || width > i32::MAX as u32 || height > i32::MAX as u32 {
        return Err(PngError::InvalidIhdr);
    }
    if width > max_dim || height > max_dim {
        return Err(PngError::DimensionsOutOfBounds);
    }
    if let Some((exp_w, exp_h)) = expected_dims {
        if width != exp_w || height != exp_h {
            return Err(PngError::DimensionMismatch);
        }
    }
    let bit_depth = *data.get(8).ok_or(PngError::InvalidIhdr)?;
    let color_type = *data.get(9).ok_or(PngError::InvalidIhdr)?;
    let compression = *data.get(10).ok_or(PngError::InvalidIhdr)?;
    let filter_method = *data.get(11).ok_or(PngError::InvalidIhdr)?;
    let interlace = *data.get(12).ok_or(PngError::InvalidIhdr)?;
    if bit_depth != 8 || compression != 0 || filter_method != 0 || interlace != 0 {
        return Err(PngError::UnsupportedFormat);
    }
    let bpp = match color_type {
        2 => 3usize,
        6 => 4usize,
        _ => return Err(PngError::UnsupportedFormat),
    };
    Ok(Ihdr { width, height, bpp })
}

/// Unfilter one scanline of `row_bytes` bytes (`bpp` bytes per pixel) from
/// `data` using `prev_row` into `curr_row`.
fn unfilter_scanline(
    filter: u8,
    data: &[u8],
    prev_row: &[u8],
    curr_row: &mut [u8],
    bpp: usize,
) -> Result<(), PngError> {
    let row_bytes = curr_row.len();
    if data.len() != row_bytes || prev_row.len() != row_bytes {
        return Err(PngError::InvalidDataLength);
    }
    match filter {
        0 => curr_row.copy_from_slice(data),
        1 => {
            for i in 0..row_bytes {
                let a = if i >= bpp { curr_row[i - bpp] } else { 0 };
                curr_row[i] = data[i].wrapping_add(a);
            }
        }
        2 => {
            for i in 0..row_bytes {
                curr_row[i] = data[i].wrapping_add(prev_row[i]);
            }
        }
        3 => {
            for i in 0..row_bytes {
                let a = if i >= bpp { curr_row[i - bpp] } else { 0 };
                let b = prev_row[i];
                let avg = ((u16::from(a) + u16::from(b)) >> 1) as u8;
                curr_row[i] = data[i].wrapping_add(avg);
            }
        }
        4 => {
            for i in 0..row_bytes {
                let a = if i >= bpp { curr_row[i - bpp] } else { 0 };
                let b = prev_row[i];
                let c = if i >= bpp { prev_row[i - bpp] } else { 0 };
                curr_row[i] = data[i].wrapping_add(paeth_predictor(a, b, c));
            }
        }
        other => return Err(PngError::InvalidFilter(other)),
    }
    Ok(())
}

/// Decode an 8-bit non-interlaced RGB24 or RGBA32 PNG directly into `out_rgba`
/// (`width * height * 4` bytes, top-down `RGBA8888`), reusing `scratch`.
///
/// Validates all chunks, CRCs, dimensions, zlib/DEFLATE/Adler-32, and every
/// scanline filter byte before mutating `out_rgba` (`PROG-064`), so any error
/// leaves `out_rgba` unchanged.
///
/// # Errors
/// Returns [`PngError`] if `png` is malformed, fails CRC/Adler-32 validation,
/// exceeds `max_dim`, or disagrees with `expected_dims`.
pub fn decode_to_rgba_into(
    png: &[u8],
    expected_dims: Option<(u32, u32)>,
    out_rgba: &mut Vec<u8>,
    scratch: &mut PngScratch,
    max_dim: u32,
) -> Result<DecodedPngInfo, PngError> {
    let Some(mut rest) = png.strip_prefix(PNG_SIGNATURE) else {
        return Err(PngError::InvalidSignature);
    };

    let mut first_chunk = true;
    let mut ihdr: Option<Ihdr> = None;
    let mut single_idat: Option<&[u8]> = None;
    let mut multi_idat = false;
    let mut idat_ended = false;
    let mut saw_iend = false;
    scratch.zlib.clear();

    while !rest.is_empty() {
        if rest.len() < CHUNK_OVERHEAD {
            return Err(PngError::Truncated);
        }
        let len = usize::try_from(read_be_u32(rest)?).map_err(|_| PngError::Truncated)?;
        let kind_slice = rest.get(4..8).ok_or(PngError::Truncated)?;
        let kind: [u8; 4] = [kind_slice[0], kind_slice[1], kind_slice[2], kind_slice[3]];
        if len > rest.len() - CHUNK_OVERHEAD {
            return Err(PngError::Truncated);
        }
        let crc_off = 8usize.checked_add(len).ok_or(PngError::Truncated)?;
        let data = rest.get(8..crc_off).ok_or(PngError::Truncated)?;
        let expected_crc = read_be_u32(rest.get(crc_off..crc_off + 4).ok_or(PngError::Truncated)?)?;
        if crc32(&kind, data) != expected_crc {
            return Err(PngError::BadCrc);
        }

        match &kind {
            b"IHDR" => {
                if !first_chunk || ihdr.is_some() {
                    return Err(PngError::InvalidChunkOrder);
                }
                ihdr = Some(parse_ihdr(data, expected_dims, max_dim)?);
            }
            b"IDAT" => {
                if ihdr.is_none() || idat_ended {
                    return Err(PngError::InvalidChunkOrder);
                }
                if multi_idat {
                    scratch.zlib.extend_from_slice(data);
                } else if let Some(prev_idat) = single_idat {
                    scratch.zlib.extend_from_slice(prev_idat);
                    scratch.zlib.extend_from_slice(data);
                    multi_idat = true;
                } else {
                    single_idat = Some(data);
                }
            }
            b"IEND" => {
                if !data.is_empty() {
                    return Err(PngError::MissingChunk);
                }
                saw_iend = true;
                break;
            }
            _ => {
                if single_idat.is_some() {
                    idat_ended = true;
                }
                // RFC 2083 §3.3: bit 5 clear in byte 0 marks a critical chunk; PLTE is optional for RGB/RGBA.
                if (kind[0] & 0x20) == 0 && &kind != b"PLTE" {
                    return Err(PngError::UnsupportedFormat);
                }
            }
        }
        first_chunk = false;
        rest = rest.get(crc_off + 4..).ok_or(PngError::Truncated)?;
    }

    let ihdr = ihdr.ok_or(PngError::MissingChunk)?;
    if !saw_iend {
        return Err(PngError::MissingChunk);
    }

    let zlib: &[u8] = if multi_idat {
        &scratch.zlib
    } else if let Some(only_idat) = single_idat {
        only_idat
    } else {
        return Err(PngError::MissingChunk);
    };
    if zlib.len() < ZLIB_MIN_LEN {
        return Err(PngError::Truncated);
    }

    let cmf = zlib[0];
    let flg = zlib[1];
    if (cmf & 0x0f) != 8
        || (cmf >> 4) > 7
        || !(u16::from(cmf) * 256 + u16::from(flg)).is_multiple_of(31)
        || (flg & 0x20) != 0
    {
        return Err(PngError::InvalidZlibHeader);
    }

    let width = ihdr.width as usize;
    let height = ihdr.height as usize;
    let bpp = ihdr.bpp;
    let (row_bytes, stride_in, expected_raw_len, out_len) = width
        .checked_mul(bpp)
        .and_then(|rb| {
            let si = rb.checked_add(1)?;
            let raw_len = si.checked_mul(height)?;
            let rgba_len = width.checked_mul(height)?.checked_mul(4)?;
            Some((rb, si, raw_len, rgba_len))
        })
        .ok_or(PngError::DimensionsOutOfBounds)?;

    let deflate_slice = zlib.get(2..zlib.len() - 4).ok_or(PngError::Truncated)?;
    let expected_adler = read_be_u32(zlib.get(zlib.len() - 4..).ok_or(PngError::Truncated)?)?;
    inflate_into(deflate_slice, &mut scratch.raw, expected_raw_len).map_err(|err| match err {
        InflateError::OutputLimitExceeded => PngError::InvalidDataLength,
        other => PngError::Inflate(other),
    })?;
    if scratch.raw.len() != expected_raw_len {
        return Err(PngError::InvalidDataLength);
    }
    if adler32(&scratch.raw) != expected_adler {
        return Err(PngError::BadAdler32);
    }

    // PROG-064: validate every scanline filter byte before mutating `out_rgba`.
    for y in 0..height {
        let filter = *scratch
            .raw
            .get(y * stride_in)
            .ok_or(PngError::InvalidDataLength)?;
        if filter > 4 {
            return Err(PngError::InvalidFilter(filter));
        }
    }

    out_rgba.resize(out_len, 0);
    scratch.prev_row.clear();
    scratch.prev_row.resize(row_bytes, 0);
    scratch.curr_row.resize(row_bytes, 0);

    let out_stride = width * 4;
    for y in 0..height {
        let line_start = y * stride_in;
        let line = scratch
            .raw
            .get(line_start..line_start + stride_in)
            .ok_or(PngError::InvalidDataLength)?;
        let filter = line[0];
        let data = line.get(1..).ok_or(PngError::InvalidDataLength)?;
        unfilter_scanline(filter, data, &scratch.prev_row, &mut scratch.curr_row, bpp)?;

        let dst_row = out_rgba
            .get_mut(y * out_stride..(y + 1) * out_stride)
            .ok_or(PngError::InvalidDataLength)?;
        if bpp == 3 {
            let (src_pxs, _) = scratch.curr_row.as_chunks::<3>();
            let (dst_pxs, _) = dst_row.as_chunks_mut::<4>();
            for (dst, &[r, g, b]) in dst_pxs.iter_mut().zip(src_pxs) {
                *dst = [r, g, b, 255];
            }
        } else {
            dst_row.copy_from_slice(&scratch.curr_row);
        }
        core::mem::swap(&mut scratch.prev_row, &mut scratch.curr_row);
    }

    Ok(DecodedPngInfo {
        width: ihdr.width,
        height: ihdr.height,
        has_alpha: bpp == 4,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use lego_legacy_core::png as core_png;

    fn push_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        out.extend_from_slice(&crc32(kind, data).to_be_bytes());
    }

    fn deflate_stored(raw: &[u8]) -> Vec<u8> {
        if raw.is_empty() {
            return vec![0x01, 0x00, 0x00, 0xff, 0xff];
        }
        let chunks: Vec<&[u8]> = raw.chunks(65_535).collect();
        let mut out = Vec::with_capacity(raw.len() + chunks.len() * 5);
        for (idx, block) in chunks.iter().enumerate() {
            out.push(u8::from(idx + 1 == chunks.len()));
            let len = block.len() as u16;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&(!len).to_le_bytes());
            out.extend_from_slice(block);
        }
        out
    }

    fn encode_synthetic_png(
        width: u32,
        height: u32,
        rgba: &[u8],
        color_type: u8,
        row_filters: &[u8],
        split_idat: bool,
    ) -> Vec<u8> {
        let w = width as usize;
        let h = height as usize;
        let bpp = if color_type == 6 { 4usize } else { 3usize };
        let row_bytes = w * bpp;
        let mut raw = Vec::with_capacity((row_bytes + 1) * h);
        let mut prev = vec![0u8; row_bytes];
        let mut curr = vec![0u8; row_bytes];

        for y in 0..h {
            for x in 0..w {
                let si = (y * w + x) * 4;
                let di = x * bpp;
                curr[di] = rgba[si];
                curr[di + 1] = rgba[si + 1];
                curr[di + 2] = rgba[si + 2];
                if bpp == 4 {
                    curr[di + 3] = rgba[si + 3];
                }
            }
            let filter = row_filters[y % row_filters.len()];
            raw.push(filter);
            for i in 0..row_bytes {
                let a = if i >= bpp { curr[i - bpp] } else { 0 };
                let b = prev[i];
                let c = if i >= bpp { prev[i - bpp] } else { 0 };
                let filtered = match filter {
                    0 => curr[i],
                    1 => curr[i].wrapping_sub(a),
                    2 => curr[i].wrapping_sub(b),
                    3 => curr[i].wrapping_sub(((u16::from(a) + u16::from(b)) >> 1) as u8),
                    4 => curr[i].wrapping_sub(paeth_predictor(a, b, c)),
                    other => other,
                };
                raw.push(filtered);
            }
            prev.copy_from_slice(&curr);
        }

        let deflated = deflate_stored(&raw);
        let mut zlib = Vec::with_capacity(2 + deflated.len() + 4);
        zlib.extend_from_slice(&[0x78, 0x01]);
        zlib.extend_from_slice(&deflated);
        zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, color_type, 0, 0, 0]);

        let mut out = Vec::new();
        out.extend_from_slice(PNG_SIGNATURE);
        push_chunk(&mut out, b"IHDR", &ihdr);
        push_chunk(&mut out, b"tEXt", b"Comment\0lego-tv-wasm");
        if split_idat && zlib.len() >= 2 {
            let mid = zlib.len() / 2;
            push_chunk(&mut out, b"IDAT", &zlib[..mid]);
            push_chunk(&mut out, b"IDAT", &zlib[mid..]);
        } else {
            push_chunk(&mut out, b"IDAT", &zlib);
        }
        push_chunk(&mut out, b"IEND", &[]);
        out
    }

    fn bgra_to_rgba_opaque(bgra: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(bgra.len());
        for &[b, g, r, _] in bgra.as_chunks::<4>().0 {
            out.extend_from_slice(&[r, g, b, 255]);
        }
        out
    }

    #[test]
    fn decodes_core_png_encode_bit_exact_across_standard_resolutions() -> Result<(), PngError> {
        let mut scratch = PngScratch::new();
        let mut out_rgba = Vec::new();

        for (w, h) in [(1u32, 1u32), (300, 150), (640, 480), (800, 600)] {
            let pixels = (w * h) as usize;
            let mut bgra = Vec::with_capacity(pixels * 4);
            for y in 0..h {
                for x in 0..w {
                    let b = ((x.wrapping_mul(7) ^ y.wrapping_mul(13)) & 0xff) as u8;
                    let g = ((x.wrapping_add(y.wrapping_mul(3))) & 0xff) as u8;
                    let r = ((x.wrapping_mul(5).wrapping_add(y)) & 0xff) as u8;
                    bgra.extend_from_slice(&[b, g, r, 0x77]);
                }
            }
            let encoded = core_png::encode(w, h, &bgra);
            let info =
                decode_to_rgba_into(&encoded, Some((w, h)), &mut out_rgba, &mut scratch, 4096)?;
            assert_eq!(
                info,
                DecodedPngInfo {
                    width: w,
                    height: h,
                    has_alpha: false,
                }
            );
            assert_eq!(out_rgba, bgra_to_rgba_opaque(&bgra));
        }
        Ok(())
    }

    #[test]
    fn decodes_all_five_scanline_filters_for_rgb24_and_rgba32_and_multi_idat(
    ) -> Result<(), PngError> {
        let (w, h) = (19u32, 15u32);
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                rgba.extend_from_slice(&[
                    ((x * 13 + y * 29) & 0xff) as u8,
                    (((x * 37) ^ (y * 11)) & 0xff) as u8,
                    ((x * 5 + y * 43 + 7) & 0xff) as u8,
                    ((x * 17 + y * 19 + 3) & 0xff) as u8,
                ]);
            }
        }
        let mut scratch = PngScratch::new();
        let mut out = Vec::new();

        let filter_sets: [&[u8]; 6] = [&[0], &[1], &[2], &[3], &[4], &[0, 1, 2, 3, 4]];
        for &filters in &filter_sets {
            let png_rgb = encode_synthetic_png(w, h, &rgba, 2, filters, false);
            let info_rgb = decode_to_rgba_into(&png_rgb, None, &mut out, &mut scratch, 4096)?;
            assert_eq!(
                info_rgb,
                DecodedPngInfo {
                    width: w,
                    height: h,
                    has_alpha: false,
                }
            );
            let mut expected_rgb = rgba.clone();
            for px in expected_rgb.as_chunks_mut::<4>().0 {
                px[3] = 255;
            }
            assert_eq!(out, expected_rgb);

            let png_rgba = encode_synthetic_png(w, h, &rgba, 6, filters, true);
            let info_rgba =
                decode_to_rgba_into(&png_rgba, Some((w, h)), &mut out, &mut scratch, 4096)?;
            assert_eq!(
                info_rgba,
                DecodedPngInfo {
                    width: w,
                    height: h,
                    has_alpha: true,
                }
            );
            assert_eq!(out, rgba);
        }
        Ok(())
    }

    #[test]
    fn rejects_malformed_pngs_with_exact_errors_and_leaves_output_untouched() -> Result<(), PngError>
    {
        let valid_bgra = vec![
            10u8, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 1, 2, 3, 255,
        ];
        let valid_png = core_png::encode(2, 2, &valid_bgra);
        let sentinel = vec![0xDEu8, 0xAD, 0xBE, 0xEF];
        let mut scratch = PngScratch::new();

        // 1. Bad signature.
        let mut out = sentinel.clone();
        assert_eq!(
            decode_to_rgba_into(b"not-a-png", None, &mut out, &mut scratch, 4096),
            Err(PngError::InvalidSignature)
        );
        assert_eq!(out, sentinel);

        // 2. Truncated at various offsets.
        for cut in [8usize, 12, 20, valid_png.len() - 1] {
            let mut out = sentinel.clone();
            let err = decode_to_rgba_into(&valid_png[..cut], None, &mut out, &mut scratch, 4096);
            assert!(
                matches!(err, Err(PngError::Truncated | PngError::MissingChunk)),
                "cut={cut}: unexpected result {err:?}"
            );
            assert_eq!(out, sentinel);
        }

        // 3. Bad chunk CRC.
        let mut bad_crc = valid_png.clone();
        bad_crc[30] ^= 0xff;
        let mut out = sentinel.clone();
        assert_eq!(
            decode_to_rgba_into(&bad_crc, None, &mut out, &mut scratch, 4096),
            Err(PngError::BadCrc)
        );
        assert_eq!(out, sentinel);

        // 4. Dimension mismatch against expected_dims.
        let mut out = sentinel.clone();
        assert_eq!(
            decode_to_rgba_into(&valid_png, Some((3, 2)), &mut out, &mut scratch, 4096),
            Err(PngError::DimensionMismatch)
        );
        assert_eq!(out, sentinel);

        // 5. Dimensions exceeding max_dim.
        let mut out = sentinel.clone();
        assert_eq!(
            decode_to_rgba_into(&valid_png, None, &mut out, &mut scratch, 1),
            Err(PngError::DimensionsOutOfBounds)
        );
        assert_eq!(out, sentinel);

        // 6. Bad Adler-32 checksum.
        let mut raw = vec![0u8, 1, 2, 3];
        let mut deflated = deflate_stored(&raw);
        let mut zlib = vec![0x78, 0x01];
        zlib.append(&mut deflated);
        zlib.extend_from_slice(&0x1234_5678u32.to_be_bytes());
        let mut bad_adler_png = PNG_SIGNATURE.to_vec();
        push_chunk(
            &mut bad_adler_png,
            b"IHDR",
            &[0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0],
        );
        push_chunk(&mut bad_adler_png, b"IDAT", &zlib);
        push_chunk(&mut bad_adler_png, b"IEND", &[]);
        let mut out = sentinel.clone();
        assert_eq!(
            decode_to_rgba_into(&bad_adler_png, None, &mut out, &mut scratch, 4096),
            Err(PngError::BadAdler32)
        );
        assert_eq!(out, sentinel);

        // 7. Invalid scanline filter byte (5) leaves `out` untouched (`PROG-064`).
        raw[0] = 5;
        let bad_filter_deflated = deflate_stored(&raw);
        let mut bad_filter_zlib = vec![0x78, 0x01];
        bad_filter_zlib.extend_from_slice(&bad_filter_deflated);
        bad_filter_zlib.extend_from_slice(&adler32(&raw).to_be_bytes());
        let mut bad_filter_png = PNG_SIGNATURE.to_vec();
        push_chunk(
            &mut bad_filter_png,
            b"IHDR",
            &[0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0],
        );
        push_chunk(&mut bad_filter_png, b"IDAT", &bad_filter_zlib);
        push_chunk(&mut bad_filter_png, b"IEND", &[]);
        let mut out = sentinel.clone();
        assert_eq!(
            decode_to_rgba_into(&bad_filter_png, None, &mut out, &mut scratch, 4096),
            Err(PngError::InvalidFilter(5))
        );
        assert_eq!(out, sentinel);

        // 8. Non-consecutive IDAT chunks rejected.
        let mut non_consec = PNG_SIGNATURE.to_vec();
        push_chunk(
            &mut non_consec,
            b"IHDR",
            &[0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0],
        );
        push_chunk(&mut non_consec, b"IDAT", &bad_filter_zlib[..4]);
        push_chunk(&mut non_consec, b"tEXt", b"gap");
        push_chunk(&mut non_consec, b"IDAT", &bad_filter_zlib[4..]);
        push_chunk(&mut non_consec, b"IEND", &[]);
        let mut out = sentinel.clone();
        assert_eq!(
            decode_to_rgba_into(&non_consec, None, &mut out, &mut scratch, 4096),
            Err(PngError::InvalidChunkOrder)
        );
        assert_eq!(out, sentinel);

        // 9. Unsupported critical chunk & unsupported interlace / color type.
        let mut bad_crit = PNG_SIGNATURE.to_vec();
        push_chunk(
            &mut bad_crit,
            b"IHDR",
            &[0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0],
        );
        push_chunk(&mut bad_crit, b"ABCD", &[]);
        push_chunk(&mut bad_crit, b"IEND", &[]);
        let mut out = sentinel.clone();
        assert_eq!(
            decode_to_rgba_into(&bad_crit, None, &mut out, &mut scratch, 4096),
            Err(PngError::UnsupportedFormat)
        );
        assert_eq!(out, sentinel);

        // 10. Zlib preset dictionary (FDICT bit set) rejected.
        let mut fdict_png = PNG_SIGNATURE.to_vec();
        push_chunk(
            &mut fdict_png,
            b"IHDR",
            &[0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0],
        );
        // 0x78 * 256 + 0xbb = 30907, divisible by 31, with FDICT bit (0x20) set.
        push_chunk(&mut fdict_png, b"IDAT", &[0x78, 0xbb, 0, 0, 0, 0]);
        push_chunk(&mut fdict_png, b"IEND", &[]);
        let mut out = sentinel.clone();
        assert_eq!(
            decode_to_rgba_into(&fdict_png, None, &mut out, &mut scratch, 4096),
            Err(PngError::InvalidZlibHeader)
        );
        assert_eq!(out, sentinel);

        Ok(())
    }

    #[test]
    fn decodes_dynamic_huffman_deflate_png_bit_exact() -> Result<(), PngError> {
        // Craft a minimal dynamic-Huffman (BTYPE=10) DEFLATE block encoding a 1x1 RGB PNG:
        // raw scanline = [0 (None), 0x41 ('A'), 0x42 ('B'), 0x41 ('A')]
        // Only symbols 0, 65, 66, 256 are active, all given 2-bit codes (Kraft sum = 4/4 = 1).
        // Code-length alphabet uses symbols 0 (len 0), 2 (len 2), and 18 (repeat zero 11..138 times)
        // with 2-bit code-length codes: sym 0 -> 00, sym 2 -> 01, sym 18 -> 10.
        let mut bits: u64 = 0;
        let mut nbits: u32 = 0;
        let mut deflate = Vec::new();
        let mut push = |val: u32, count: u32| {
            bits |= u64::from(val) << nbits;
            nbits += count;
            while nbits >= 8 {
                deflate.push(bits as u8);
                bits >>= 8;
                nbits -= 8;
            }
        };

        // BFINAL=1, BTYPE=10 (dynamic)
        push(0b101, 3);
        // HLIT = 0 (257 lit/len codes: 0..=256), HDIST = 0 (1 dist code), HCLEN = 15 (all 19 code-len slots)
        push(0, 5);
        push(0, 5);
        push(15, 4);
        // CODE_LENGTH_ORDER = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15]
        // Assign length 2 to code-len symbols 0, 2, 18; 0 to all others.
        let order = [
            16usize, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
        ];
        for &sym in &order {
            let clen = if matches!(sym, 0 | 2 | 18) { 2 } else { 0 };
            push(clen, 3);
        }
        // Canonical codes for code-len alphabet {0, 2, 18} all length 2:
        // sym 0 -> 00 (rev 00), sym 2 -> 01 (rev 10), sym 18 -> 10 (rev 01).
        let cl_zero = 0b00u32;
        let cl_two = 0b10u32;
        let cl_rep18 = 0b01u32;

        // Emit 257 lit/len lengths + 1 dist length (total 258):
        // sym 0: len 2
        push(cl_two, 2);
        // sym 1..=64 (64 zeros): rep18 with count 64 => extra = 64 - 11 = 53
        push(cl_rep18, 2);
        push(53, 7);
        // sym 65 ('A'): len 2
        push(cl_two, 2);
        // sym 66 ('B'): len 2
        push(cl_two, 2);
        // sym 67..=255 (189 zeros = 138 + 51):
        push(cl_rep18, 2);
        push(127, 7); // 138 zeros
        push(cl_rep18, 2);
        push(40, 7); // 51 zeros
                     // sym 256 (EOB): len 2
        push(cl_two, 2);
        // dist 0: len 0
        push(cl_zero, 2);

        // Canonical 2-bit codes for active lit/len symbols {0, 65, 66, 256}:
        // 0 -> 00 (rev 00), 65 -> 01 (rev 10), 66 -> 10 (rev 01), 256 -> 11 (rev 11).
        push(0b00, 2); // filter = 0
        push(0b10, 2); // R = 0x41
        push(0b01, 2); // G = 0x42
        push(0b10, 2); // B = 0x41
        push(0b11, 2); // EOB
        if nbits > 0 {
            deflate.push(bits as u8);
        }

        let raw = [0u8, 0x41, 0x42, 0x41];
        let mut zlib = vec![0x78, 0x9c];
        zlib.extend_from_slice(&deflate);
        zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

        let mut png = PNG_SIGNATURE.to_vec();
        push_chunk(&mut png, b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0]);
        push_chunk(&mut png, b"IDAT", &zlib);
        push_chunk(&mut png, b"IEND", &[]);

        let mut scratch = PngScratch::new();
        let mut out = Vec::new();
        let info = decode_to_rgba_into(&png, Some((1, 1)), &mut out, &mut scratch, 4096)?;
        assert_eq!(
            info,
            DecodedPngInfo {
                width: 1,
                height: 1,
                has_alpha: false,
            }
        );
        assert_eq!(out, [0x41, 0x42, 0x41, 255]);
        Ok(())
    }

    #[test]
    fn steady_state_png_decoding_reuses_buffers_without_reallocating() -> Result<(), PngError> {
        let (w, h) = (64u32, 48u32);
        let bgra1: Vec<u8> = (0..(w * h * 4) as usize).map(|i| (i % 251) as u8).collect();
        let bgra2: Vec<u8> = (0..(w * h * 4) as usize)
            .map(|i| ((i * 3 + 17) % 251) as u8)
            .collect();
        let png1 = core_png::encode(w, h, &bgra1);
        let png2 = core_png::encode(w, h, &bgra2);

        let mut scratch = PngScratch::new();
        let mut fb = Vec::new();
        decode_to_rgba_into(&png1, Some((w, h)), &mut fb, &mut scratch, 4096)?;

        let fb_ptr = fb.as_ptr();
        let fb_cap = fb.capacity();
        let raw_ptr = scratch.raw.as_ptr();
        let raw_cap = scratch.raw.capacity();

        decode_to_rgba_into(&png2, Some((w, h)), &mut fb, &mut scratch, 4096)?;
        assert_eq!(fb.as_ptr(), fb_ptr);
        assert_eq!(fb.capacity(), fb_cap);
        assert_eq!(scratch.raw.as_ptr(), raw_ptr);
        assert_eq!(scratch.raw.capacity(), raw_cap);
        assert_eq!(fb, bgra_to_rgba_opaque(&bgra2));
        Ok(())
    }
}
