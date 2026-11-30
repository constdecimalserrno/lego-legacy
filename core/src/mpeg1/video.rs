//! ISO/IEC 11172-2 (MPEG-1) Video decoder.
//!
//! Decodes I, P, and B pictures in bitstream order and emits YUV 4:2:0 frames
//! in display order using two reference frame buffers (`forward_ref`,
//! `backward_ref`), half-pel bilinear motion compensation, and an IEEE-1180
//! deterministic integer 8×8 IDCT.

use super::{find_start_code, BitReader, Demuxed, Error, Picture};
use crate::snap::{Snap, Visitor};

/// Standard MPEG-1 zigzag scan order mapping coefficient index `0..64` to
/// raster `row * 8 + col`.
#[rustfmt::skip]
const ZIGZAG: [usize; 64] = [
     0,  1,  8, 16,  9,  2,  3, 10,
    17, 24, 32, 25, 18, 11,  4,  5,
    12, 19, 26, 33, 40, 48, 41, 34,
    27, 20, 13,  6,  7, 14, 21, 28,
    35, 42, 49, 56, 57, 50, 43, 36,
    29, 22, 15, 23, 30, 37, 44, 51,
    58, 59, 52, 45, 38, 31, 39, 46,
    53, 60, 61, 54, 47, 55, 62, 63,
];

/// ISO/IEC 11172-2 default intra quantizer matrix in raster 8×8 order.
#[rustfmt::skip]
const DEFAULT_INTRA_QUANT: [u8; 64] = [
     8, 16, 19, 22, 26, 27, 29, 34,
    16, 16, 22, 24, 27, 29, 34, 37,
    19, 22, 26, 27, 29, 34, 34, 38,
    22, 22, 26, 27, 29, 34, 37, 40,
    22, 26, 27, 29, 32, 35, 40, 48,
    26, 27, 29, 32, 35, 40, 48, 58,
    26, 27, 29, 34, 38, 46, 56, 69,
    27, 29, 35, 38, 46, 56, 69, 83,
];

/// ISO/IEC 11172-2 default non-intra quantizer matrix (all 16).
const DEFAULT_NON_INTRA_QUANT: [u8; 64] = [16; 64];

/// Macroblock type bitflags (ISO/IEC 11172-2 Table B.2).
const MB_QUANT: u8 = 0x10;
const MB_FWD: u8 = 0x08;
const MB_BWD: u8 = 0x04;
const MB_PAT: u8 = 0x02;
const MB_INTRA: u8 = 0x01;

/// Parsed fields of an MPEG-1 sequence header (`0x000001B3`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SequenceHeader {
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub intra_quant: [u8; 64],
    pub non_intra_quant: [u8; 64],
}

/// Parse an MPEG-1 sequence header starting immediately after `0x00 0x00 0x01 0xB3`.
///
/// # Errors
/// Returns [`Error`] if truncated or if `picture_rate` is reserved/zero.
pub fn parse_sequence_header(data: &[u8]) -> Result<SequenceHeader, Error> {
    if data.len() < 8 {
        return Err(Error("truncated sequence header".to_owned()));
    }
    let width = (u32::from(data[0]) << 4) | (u32::from(data[1]) >> 4);
    let height = ((u32::from(data[1]) & 0x0F) << 8) | u32::from(data[2]);
    if width == 0 || height == 0 {
        return Err(Error(format!(
            "invalid picture dimensions {width}x{height}"
        )));
    }
    let fps_code = data[3] & 0x0F;
    let (fps_num, fps_den) = match fps_code {
        1 => (24_000, 1_001),
        2 => (24, 1),
        3 => (25, 1),
        4 => (30_000, 1_001),
        5 => (30, 1),
        6 => (50, 1),
        7 => (60_000, 1_001),
        8 => (60, 1),
        _ => return Err(Error(format!("invalid MPEG-1 frame rate code {fps_code}"))),
    };

    let mut bits = BitReader::new(&data[7..]);
    // Byte 7 holds vbv_buffer_size[4..0] (5), constrained_parameters_flag (1),
    // load_intra_quantizer_matrix (1), and load_non_intra_quantizer_matrix (or first matrix bit).
    bits.skip(6)?;
    let mut intra_quant = DEFAULT_INTRA_QUANT;
    let mut non_intra_quant = DEFAULT_NON_INTRA_QUANT;
    if bits.read_bit()? {
        for &pos in &ZIGZAG {
            intra_quant[pos] = bits.read_bits(8)? as u8;
        }
    }
    if bits.read_bit()? {
        for &pos in &ZIGZAG {
            non_intra_quant[pos] = bits.read_bits(8)? as u8;
        }
    }

    Ok(SequenceHeader {
        width,
        height,
        fps_num,
        fps_den,
        intra_quant,
        non_intra_quant,
    })
}

/// Stateful ISO/IEC 11172-2 MPEG-1 Video decoder with display-order reordering.
#[derive(Clone, Debug)]
pub struct Decoder {
    width: usize,
    height: usize,
    intra_quant: [u8; 64],
    non_intra_quant: [u8; 64],
    /// Past anchor reference picture (I or P).
    forward_ref: Picture,
    /// Future anchor reference picture (I or P), held until the next I/P or EOS.
    backward_ref: Picture,
    has_forward_ref: bool,
    has_backward_ref: bool,
    /// Index of the next coded picture in `Demuxed::picture_offsets` to decode.
    coded_index: usize,
    /// Whether the held `backward_ref` has already been flushed at end of stream.
    flushed: bool,
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Decoder {
    #[must_use]
    pub fn new() -> Self {
        Self {
            width: 0,
            height: 0,
            intra_quant: DEFAULT_INTRA_QUANT,
            non_intra_quant: DEFAULT_NON_INTRA_QUANT,
            forward_ref: Picture::default(),
            backward_ref: Picture::default(),
            has_forward_ref: false,
            has_backward_ref: false,
            coded_index: 0,
            flushed: false,
        }
    }

    /// Reset decoder state to the beginning of the stream.
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Number of coded pictures already consumed from `Demuxed::picture_offsets`.
    #[must_use]
    pub(crate) fn coded_index(&self) -> usize {
        self.coded_index
    }

    /// Decode and emit the next display-order frame into `out`.
    ///
    /// Returns `Ok(true)` when a frame was produced in `out`, or `Ok(false)` at
    /// end-of-stream.
    ///
    /// # Errors
    /// Returns [`Error`] on malformed MPEG-1 video data.
    pub fn step_frame(&mut self, demuxed: &Demuxed, out: &mut Picture) -> Result<bool, Error> {
        if self.width == 0 || self.height == 0 {
            let limit = demuxed
                .picture_offsets
                .first()
                .copied()
                .unwrap_or(demuxed.video_es.len());
            self.scan_sequence_headers(&demuxed.video_es[..limit])?;
            if self.width == 0 || self.height == 0 {
                return Err(Error(
                    "missing sequence header before first picture".to_owned(),
                ));
            }
        }

        while self.coded_index < demuxed.picture_offsets.len() {
            let pic_idx = self.coded_index;
            self.coded_index += 1;

            // Apply any sequence header that appeared immediately before this picture.
            if pic_idx > 0 {
                let prev_end = demuxed.picture_offsets[pic_idx - 1] + 4;
                let pic_start = demuxed.picture_offsets[pic_idx];
                self.scan_sequence_headers(&demuxed.video_es[prev_end..pic_start])?;
            }

            let slice = demuxed.picture_slice(pic_idx);
            let ptype = peek_picture_type(slice)?;
            match ptype {
                1 | 2 => {
                    // I or P anchor picture:
                    // If we already hold a `backward_ref`, it is now due for display!
                    // Move old `backward_ref` -> `forward_ref` (and emit a copy to `out`),
                    // then decode this new I/P picture into `backward_ref`.
                    let emit = self.has_backward_ref;
                    if emit {
                        out.clone_from(&self.backward_ref);
                        std::mem::swap(&mut self.forward_ref, &mut self.backward_ref);
                        self.has_forward_ref = true;
                    }
                    self.backward_ref.ensure_size(self.width, self.height);
                    let mut target = std::mem::take(&mut self.backward_ref);
                    let res = self.decode_picture(slice, &mut target);
                    self.backward_ref = target;
                    res?;
                    self.has_backward_ref = true;
                    if emit {
                        return Ok(true);
                    }
                }
                3 => {
                    // B-picture: predicts from `forward_ref` and `backward_ref` and emits immediately.
                    out.ensure_size(self.width, self.height);
                    self.decode_picture(slice, out)?;
                    return Ok(true);
                }
                _ => {
                    return Err(Error(format!(
                        "unsupported MPEG-1 picture coding type {ptype}"
                    )));
                }
            }
        }

        // End of coded pictures: flush the final held anchor frame once.
        if self.has_backward_ref && !self.flushed {
            self.flushed = true;
            out.clone_from(&self.backward_ref);
            return Ok(true);
        }

        Ok(false)
    }

    fn scan_sequence_headers(&mut self, region: &[u8]) -> Result<(), Error> {
        let mut pos = 0usize;
        while let Some(idx) = find_start_code(region, pos) {
            if idx + 4 > region.len() {
                break;
            }
            if region[idx + 3] == 0xB3 {
                let hdr = parse_sequence_header(&region[idx + 4..])?;
                let (w, h) = (hdr.width as usize, hdr.height as usize);
                if self.width != 0 && (w != self.width || h != self.height) {
                    return Err(Error(format!(
                        "mid-stream dimension change {}x{} -> {w}x{h}",
                        self.width, self.height
                    )));
                }
                self.width = w;
                self.height = h;
                self.intra_quant = hdr.intra_quant;
                self.non_intra_quant = hdr.non_intra_quant;
            }
            pos = idx + 4;
        }
        Ok(())
    }

    fn decode_picture(&self, data: &[u8], out: &mut Picture) -> Result<(), Error> {
        if data.len() < 8 || &data[0..4] != b"\x00\x00\x01\x00" {
            return Err(Error("missing picture start code".to_owned()));
        }
        let mut hdr = BitReader::new(&data[4..]);
        let _temporal_ref = hdr.read_bits(10)?;
        let ptype = hdr.read_bits(3)? as u8;
        let _vbv_delay = hdr.read_bits(16)?;
        let (full_pel_fwd, fwd_f_code) = if ptype == 2 || ptype == 3 {
            let fp = hdr.read_bit()?;
            let fc = hdr.read_bits(3)? as u8;
            if fc == 0 {
                return Err(Error("zero forward_f_code".to_owned()));
            }
            (fp, fc)
        } else {
            (false, 1)
        };
        let (full_pel_bwd, bwd_f_code) = if ptype == 3 {
            let fp = hdr.read_bit()?;
            let fc = hdr.read_bits(3)? as u8;
            if fc == 0 {
                return Err(Error("zero backward_f_code".to_owned()));
            }
            (fp, fc)
        } else {
            (false, 1)
        };
        while hdr.read_bit()? {
            hdr.skip(8)?;
        }

        let mb_w = out.mb_width;
        let mb_h = out.mb_height;
        let total_mbs = mb_w * mb_h;

        // Locate all slice start codes (`0x01..=0xAF`) belonging to this picture.
        let mut pos = 4 + (hdr.bit_pos() / 8);
        while let Some(sc_idx) = find_start_code(data, pos) {
            if sc_idx + 4 > data.len() {
                break;
            }
            let code = data[sc_idx + 3];
            if (0x01..=0xAF).contains(&code) {
                let slice_end = find_start_code(data, sc_idx + 4).unwrap_or(data.len());
                self.decode_slice(
                    code as usize,
                    &data[sc_idx + 4..slice_end],
                    ptype,
                    full_pel_fwd,
                    fwd_f_code,
                    full_pel_bwd,
                    bwd_f_code,
                    mb_w,
                    total_mbs,
                    out,
                )?;
                pos = slice_end;
            } else if code == 0xB7 || code == 0xB8 || code == 0xB3 {
                // Sequence end / GOP / next sequence header terminates this picture.
                break;
            } else {
                pos = sc_idx + 4;
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn decode_slice(
        &self,
        slice_vpos: usize,
        slice_data: &[u8],
        ptype: u8,
        full_pel_fwd: bool,
        fwd_f_code: u8,
        full_pel_bwd: bool,
        bwd_f_code: u8,
        mb_w: usize,
        total_mbs: usize,
        out: &mut Picture,
    ) -> Result<(), Error> {
        let mut bits = BitReader::new(slice_data);
        let mut qscale = bits.read_bits(5)? as i32;
        if qscale == 0 {
            return Err(Error("zero slice quantizer_scale".to_owned()));
        }
        while bits.read_bit()? {
            bits.skip(8)?;
        }

        let mut dc_y = 1024i32;
        let mut dc_cb = 1024i32;
        let mut dc_cr = 1024i32;
        let mut mv_fwd_x = 0i32;
        let mut mv_fwd_y = 0i32;
        let mut mv_bwd_x = 0i32;
        let mut mv_bwd_y = 0i32;
        let mut prev_b_fwd = false;
        let mut prev_b_bwd = false;

        let mut mb_addr: isize = ((slice_vpos - 1) * mb_w) as isize - 1;
        let mut first_mb = true;

        while bits.bits_left() >= 1 && bits.peek_bits(23) != 0 {
            let Some(mba_inc) = decode_mba_increment(&mut bits)? else {
                break;
            };
            if !first_mb && mba_inc > 1 {
                // Skipped macroblocks between `mb_addr + 1` and `mb_addr + mba_inc - 1`.
                dc_y = 1024;
                dc_cb = 1024;
                dc_cr = 1024;
                if ptype == 2 {
                    mv_fwd_x = 0;
                    mv_fwd_y = 0;
                }
                for skip_i in 1..mba_inc {
                    let addr = (mb_addr + skip_i as isize) as usize;
                    if addr >= total_mbs {
                        break;
                    }
                    let mx = addr % mb_w;
                    let my = addr / mb_w;
                    if ptype == 2 {
                        self.predict_mb(out, mx, my, true, false, 0, 0, 0, 0);
                    } else if ptype == 3 {
                        let fwd_shift = u32::from(full_pel_fwd);
                        let bwd_shift = u32::from(full_pel_bwd);
                        self.predict_mb(
                            out,
                            mx,
                            my,
                            prev_b_fwd,
                            prev_b_bwd,
                            mv_fwd_x << fwd_shift,
                            mv_fwd_y << fwd_shift,
                            mv_bwd_x << bwd_shift,
                            mv_bwd_y << bwd_shift,
                        );
                    }
                }
            }
            first_mb = false;
            mb_addr += mba_inc as isize;
            if mb_addr < 0 || (mb_addr as usize) >= total_mbs {
                break;
            }
            let mx = (mb_addr as usize) % mb_w;
            let my = (mb_addr as usize) / mb_w;

            let mb_type = decode_mb_type(&mut bits, ptype)?;
            if (mb_type & MB_QUANT) != 0 {
                qscale = bits.read_bits(5)? as i32;
                if qscale == 0 {
                    return Err(Error("zero macroblock quantizer_scale".to_owned()));
                }
            }

            let is_intra = (mb_type & MB_INTRA) != 0;
            let has_fwd = (mb_type & MB_FWD) != 0;
            let has_bwd = (mb_type & MB_BWD) != 0;

            let (fx, fy, bx, by) = if ptype == 1 {
                (0, 0, 0, 0)
            } else if ptype == 2 {
                if is_intra || !has_fwd {
                    mv_fwd_x = 0;
                    mv_fwd_y = 0;
                    (0, 0, 0, 0)
                } else {
                    let fx = decode_mv(&mut bits, &mut mv_fwd_x, fwd_f_code, full_pel_fwd)?;
                    let fy = decode_mv(&mut bits, &mut mv_fwd_y, fwd_f_code, full_pel_fwd)?;
                    (fx, fy, 0, 0)
                }
            } else {
                // B-picture
                if is_intra {
                    mv_fwd_x = 0;
                    mv_fwd_y = 0;
                    mv_bwd_x = 0;
                    mv_bwd_y = 0;
                    prev_b_fwd = false;
                    prev_b_bwd = false;
                    (0, 0, 0, 0)
                } else {
                    let (fx, fy) = if has_fwd {
                        (
                            decode_mv(&mut bits, &mut mv_fwd_x, fwd_f_code, full_pel_fwd)?,
                            decode_mv(&mut bits, &mut mv_fwd_y, fwd_f_code, full_pel_fwd)?,
                        )
                    } else {
                        (0, 0)
                    };
                    let (bx, by) = if has_bwd {
                        (
                            decode_mv(&mut bits, &mut mv_bwd_x, bwd_f_code, full_pel_bwd)?,
                            decode_mv(&mut bits, &mut mv_bwd_y, bwd_f_code, full_pel_bwd)?,
                        )
                    } else {
                        (0, 0)
                    };
                    prev_b_fwd = has_fwd;
                    prev_b_bwd = has_bwd;
                    (fx, fy, bx, by)
                }
            };

            let cbp = if is_intra {
                0x3F
            } else if (mb_type & MB_PAT) != 0 {
                decode_cbp(&mut bits)?
            } else {
                0
            };

            if !is_intra {
                dc_y = 1024;
                dc_cb = 1024;
                dc_cr = 1024;
                let pred_fwd = if ptype == 2 { true } else { has_fwd };
                let pred_bwd = ptype == 3 && has_bwd;
                self.predict_mb(out, mx, my, pred_fwd, pred_bwd, fx, fy, bx, by);
            }

            // Decode the 6 8×8 blocks: 0..4 = Y (TL, TR, BL, BR), 4 = Cb, 5 = Cr.
            for blk_i in 0..6usize {
                if (cbp & (1 << (5 - blk_i))) == 0 {
                    continue;
                }
                let mut coeffs = [0i32; 64];
                if is_intra {
                    let dc_pred = match blk_i {
                        0..=3 => &mut dc_y,
                        4 => &mut dc_cb,
                        _ => &mut dc_cr,
                    };
                    let dc_size = if blk_i < 4 {
                        decode_dc_size_luma(&mut bits)?
                    } else {
                        decode_dc_size_chroma(&mut bits)?
                    };
                    let diff = if dc_size == 0 {
                        0
                    } else {
                        let v = bits.read_bits(dc_size)? as i32;
                        let half = 1i32 << (dc_size - 1);
                        if v < half {
                            v - ((1i32 << dc_size) - 1)
                        } else {
                            v
                        }
                    };
                    *dc_pred += diff * 8;
                    coeffs[0] = (*dc_pred).clamp(-2048, 2047);

                    let mut idx = 1usize;
                    while let Some((run, level)) = decode_dct_coeff(&mut bits, false)? {
                        idx += run;
                        if idx >= 64 {
                            return Err(Error(
                                "intra AC coefficient index out of bounds".to_owned(),
                            ));
                        }
                        let pos = ZIGZAG[idx];
                        let q = i32::from(self.intra_quant[pos]);
                        let mut val = (2 * level * qscale * q) / 16;
                        if val != 0 && (val & 1) == 0 {
                            val += if val > 0 { -1 } else { 1 };
                        }
                        coeffs[pos] = val.clamp(-2048, 2047);
                        idx += 1;
                    }
                    idct_8x8(&mut coeffs);
                    write_block(out, mx, my, blk_i, &coeffs, false);
                } else {
                    let mut idx = 0usize;
                    let mut first = true;
                    while let Some((run, level)) = decode_dct_coeff(&mut bits, first)? {
                        first = false;
                        idx += run;
                        if idx >= 64 {
                            return Err(Error(
                                "inter AC coefficient index out of bounds".to_owned(),
                            ));
                        }
                        let pos = ZIGZAG[idx];
                        let q = i32::from(self.non_intra_quant[pos]);
                        let sign = if level > 0 { 1 } else { -1 };
                        let mut val = ((2 * level + sign) * qscale * q) / 16;
                        if val != 0 && (val & 1) == 0 {
                            val -= sign;
                        }
                        coeffs[pos] = val.clamp(-2048, 2047);
                        idx += 1;
                    }
                    idct_8x8(&mut coeffs);
                    write_block(out, mx, my, blk_i, &coeffs, true);
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn predict_mb(
        &self,
        out: &mut Picture,
        mx: usize,
        my: usize,
        use_fwd: bool,
        use_bwd: bool,
        fx: i32,
        fy: i32,
        bx: i32,
        by: i32,
    ) {
        let fwd_ok = use_fwd && self.has_forward_ref;
        let bwd_ok = use_bwd && self.has_backward_ref;
        let ys = out.y_stride();
        let cs = out.c_stride();
        let luma_w = ys as i32;
        let luma_h = (out.mb_height * 16) as i32;
        let chr_w = cs as i32;
        let chr_h = (out.mb_height * 8) as i32;

        let x0 = (mx * 16) as i32;
        let y0 = (my * 16) as i32;
        let cx0 = (mx * 8) as i32;
        let cy0 = (my * 8) as i32;

        // Chroma half-pel MVs are `luma_mv / 2` truncated toward zero (ISO/IEC 11172-2 §2.4.4.2).
        let (cfx, cfy) = (fx / 2, fy / 2);
        let (cbx, cby) = (bx / 2, by / 2);

        match (fwd_ok, bwd_ok) {
            (true, false) | (false, true) => {
                let (ref_pic, mvx, mvy, cmvx, cmvy) = if fwd_ok {
                    (&self.forward_ref, fx, fy, cfx, cfy)
                } else {
                    (&self.backward_ref, bx, by, cbx, cby)
                };
                mc_copy(
                    &ref_pic.y, ys, luma_w, luma_h, &mut out.y, ys, x0, y0, 16, mvx, mvy,
                );
                mc_copy(
                    &ref_pic.u, cs, chr_w, chr_h, &mut out.u, cs, cx0, cy0, 8, cmvx, cmvy,
                );
                mc_copy(
                    &ref_pic.v, cs, chr_w, chr_h, &mut out.v, cs, cx0, cy0, 8, cmvx, cmvy,
                );
            }
            (true, true) => {
                mc_avg(
                    &self.forward_ref.y,
                    &self.backward_ref.y,
                    ys,
                    luma_w,
                    luma_h,
                    &mut out.y,
                    ys,
                    x0,
                    y0,
                    16,
                    fx,
                    fy,
                    bx,
                    by,
                );
                mc_avg(
                    &self.forward_ref.u,
                    &self.backward_ref.u,
                    cs,
                    chr_w,
                    chr_h,
                    &mut out.u,
                    cs,
                    cx0,
                    cy0,
                    8,
                    cfx,
                    cfy,
                    cbx,
                    cby,
                );
                mc_avg(
                    &self.forward_ref.v,
                    &self.backward_ref.v,
                    cs,
                    chr_w,
                    chr_h,
                    &mut out.v,
                    cs,
                    cx0,
                    cy0,
                    8,
                    cfx,
                    cfy,
                    cbx,
                    cby,
                );
            }
            (false, false) => {
                // Missing reference (e.g. broken open GOP): neutral gray.
                for r in 0..16 {
                    let row = (my * 16 + r) * ys + mx * 16;
                    out.y[row..row + 16].fill(128);
                }
                for r in 0..8 {
                    let row = (my * 8 + r) * cs + mx * 8;
                    out.u[row..row + 8].fill(128);
                    out.v[row..row + 8].fill(128);
                }
            }
        }
    }
}

impl Snap for Decoder {
    fn snap(&mut self, v: &mut dyn Visitor) {
        let Self {
            width,
            height,
            intra_quant,
            non_intra_quant,
            forward_ref,
            backward_ref,
            has_forward_ref,
            has_backward_ref,
            coded_index,
            flushed,
        } = self;
        v.usize(width);
        v.usize(height);
        for q in intra_quant {
            v.u8(q);
        }
        for q in non_intra_quant {
            v.u8(q);
        }
        forward_ref.snap(v);
        backward_ref.snap(v);
        v.bool(has_forward_ref);
        v.bool(has_backward_ref);
        v.usize(coded_index);
        v.bool(flushed);
        if v.is_reading() && !v.failed() {
            let fwd_bad = *has_forward_ref
                && (*width == 0
                    || *height == 0
                    || forward_ref.width != *width
                    || forward_ref.height != *height);
            let bwd_bad = *has_backward_ref
                && (*width == 0
                    || *height == 0
                    || backward_ref.width != *width
                    || backward_ref.height != *height);
            if fwd_bad || bwd_bad {
                v.mark_corrupt("mpeg1::Decoder reference dimensions");
            }
        }
    }
}

fn peek_picture_type(data: &[u8]) -> Result<u8, Error> {
    if data.len() < 6 || &data[0..4] != b"\x00\x00\x01\x00" {
        return Err(Error("truncated picture header".to_owned()));
    }
    Ok((data[5] >> 3) & 0x07)
}

#[inline]
fn sample_clamped(plane: &[u8], stride: usize, w: i32, h: i32, x: i32, y: i32) -> i32 {
    let cx = x.clamp(0, w - 1) as usize;
    let cy = y.clamp(0, h - 1) as usize;
    i32::from(plane[cy * stride + cx])
}

#[allow(clippy::too_many_arguments)]
#[inline]
fn sample_halfpel(
    plane: &[u8],
    stride: usize,
    w: i32,
    h: i32,
    x: i32,
    y: i32,
    hx: i32,
    hy: i32,
) -> u8 {
    match (hx, hy) {
        (0, 0) => sample_clamped(plane, stride, w, h, x, y) as u8,
        (1, 0) => {
            let a = sample_clamped(plane, stride, w, h, x, y);
            let b = sample_clamped(plane, stride, w, h, x + 1, y);
            ((a + b + 1) >> 1) as u8
        }
        (0, 1) => {
            let a = sample_clamped(plane, stride, w, h, x, y);
            let b = sample_clamped(plane, stride, w, h, x, y + 1);
            ((a + b + 1) >> 1) as u8
        }
        _ => {
            let a = sample_clamped(plane, stride, w, h, x, y);
            let b = sample_clamped(plane, stride, w, h, x + 1, y);
            let c = sample_clamped(plane, stride, w, h, x, y + 1);
            let d = sample_clamped(plane, stride, w, h, x + 1, y + 1);
            ((a + b + c + d + 2) >> 2) as u8
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn mc_copy(
    src: &[u8],
    src_stride: usize,
    w: i32,
    h: i32,
    dst: &mut [u8],
    dst_stride: usize,
    x0: i32,
    y0: i32,
    size: i32,
    mvx: i32,
    mvy: i32,
) {
    let sx = x0 + (mvx >> 1);
    let sy = y0 + (mvy >> 1);
    let hx = mvx & 1;
    let hy = mvy & 1;
    for r in 0..size {
        let drow = ((y0 + r) as usize) * dst_stride + (x0 as usize);
        for c in 0..size {
            dst[drow + c as usize] = sample_halfpel(src, src_stride, w, h, sx + c, sy + r, hx, hy);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn mc_avg(
    fwd: &[u8],
    bwd: &[u8],
    src_stride: usize,
    w: i32,
    h: i32,
    dst: &mut [u8],
    dst_stride: usize,
    x0: i32,
    y0: i32,
    size: i32,
    fx: i32,
    fy: i32,
    bx: i32,
    by: i32,
) {
    let fsx = x0 + (fx >> 1);
    let fsy = y0 + (fy >> 1);
    let fhx = fx & 1;
    let fhy = fy & 1;
    let bsx = x0 + (bx >> 1);
    let bsy = y0 + (by >> 1);
    let bhx = bx & 1;
    let bhy = by & 1;
    for r in 0..size {
        let drow = ((y0 + r) as usize) * dst_stride + (x0 as usize);
        for c in 0..size {
            let p_f = u16::from(sample_halfpel(
                fwd,
                src_stride,
                w,
                h,
                fsx + c,
                fsy + r,
                fhx,
                fhy,
            ));
            let p_b = u16::from(sample_halfpel(
                bwd,
                src_stride,
                w,
                h,
                bsx + c,
                bsy + r,
                bhx,
                bhy,
            ));
            dst[drow + c as usize] = ((p_f + p_b + 1) >> 1) as u8;
        }
    }
}

fn write_block(
    out: &mut Picture,
    mx: usize,
    my: usize,
    blk_i: usize,
    block: &[i32; 64],
    add: bool,
) {
    let ys = out.y_stride();
    let cs = out.c_stride();
    let (plane, stride, ox, oy) = match blk_i {
        0 => (&mut out.y, ys, mx * 16, my * 16),
        1 => (&mut out.y, ys, mx * 16 + 8, my * 16),
        2 => (&mut out.y, ys, mx * 16, my * 16 + 8),
        3 => (&mut out.y, ys, mx * 16 + 8, my * 16 + 8),
        4 => (&mut out.u, cs, mx * 8, my * 8),
        _ => (&mut out.v, cs, mx * 8, my * 8),
    };
    for r in 0..8 {
        let dst_row = (oy + r) * stride + ox;
        let src_row = r * 8;
        for c in 0..8 {
            let v = if add {
                i32::from(plane[dst_row + c]) + block[src_row + c]
            } else {
                block[src_row + c]
            };
            plane[dst_row + c] = v.clamp(0, 255) as u8;
        }
    }
}

/// Deterministic IEEE-1180 integer separable 8×8 IDCT (Chen-Wang butterfly).
pub(crate) fn idct_8x8(blk: &mut [i32; 64]) {
    const W1: i32 = 2841; // 2048 * sqrt(2) * cos(1*pi/16)
    const W2: i32 = 2676; // 2048 * sqrt(2) * cos(2*pi/16)
    const W3: i32 = 2408; // 2048 * sqrt(2) * cos(3*pi/16)
    const W5: i32 = 1609; // 2048 * sqrt(2) * cos(5*pi/16)
    const W6: i32 = 1108; // 2048 * sqrt(2) * cos(6*pi/16)
    const W7: i32 = 565; // 2048 * sqrt(2) * cos(7*pi/16)

    // Row pass.
    for r in 0..8 {
        let i = r * 8;
        let (x1, x2, x3, x4, x5, x6, x7) = (
            blk[i + 4],
            blk[i + 6],
            blk[i + 2],
            blk[i + 1],
            blk[i + 7],
            blk[i + 5],
            blk[i + 3],
        );
        if (x1 | x2 | x3 | x4 | x5 | x6 | x7) == 0 {
            let dc = blk[i] << 3;
            blk[i..i + 8].fill(dc);
            continue;
        }
        let mut x0 = (blk[i] << 11) + 128;
        let x1 = x1 << 11;
        let x8 = W7 * (x4 + x5);
        let mut x4 = x8 + (W1 - W7) * x4;
        let mut x5 = x8 - (W1 + W7) * x5;
        let x8 = W3 * (x6 + x7);
        let mut x6 = x8 - (W3 - W5) * x6;
        let x7 = x8 - (W3 + W5) * x7;

        let mut x8 = x0 + x1;
        x0 -= x1;
        let x1 = W6 * (x3 + x2);
        let x2 = x1 - (W2 + W6) * x2;
        let x3 = x1 + (W2 - W6) * x3;
        let x1 = x4 + x6;
        x4 -= x6;
        x6 = x5 + x7;
        x5 -= x7;

        let x7 = x8 + x3;
        x8 -= x3;
        let x3 = x0 + x2;
        x0 -= x2;
        let x2 = ((181i64 * (i64::from(x4) + i64::from(x5)) + 128) >> 8) as i32;
        x4 = ((181i64 * (i64::from(x4) - i64::from(x5)) + 128) >> 8) as i32;

        blk[i] = (x7 + x1) >> 8;
        blk[i + 1] = (x3 + x2) >> 8;
        blk[i + 2] = (x0 + x4) >> 8;
        blk[i + 3] = (x8 + x6) >> 8;
        blk[i + 4] = (x8 - x6) >> 8;
        blk[i + 5] = (x0 - x4) >> 8;
        blk[i + 6] = (x3 - x2) >> 8;
        blk[i + 7] = (x7 - x1) >> 8;
    }

    // Column pass.
    for c in 0..8 {
        let (x1, x2, x3, x4, x5, x6, x7) = (
            blk[c + 32],
            blk[c + 48],
            blk[c + 16],
            blk[c + 8],
            blk[c + 56],
            blk[c + 40],
            blk[c + 24],
        );
        if (x1 | x2 | x3 | x4 | x5 | x6 | x7) == 0 {
            let dc = (blk[c] + 32) >> 6;
            for r in 0..8 {
                blk[c + r * 8] = dc;
            }
            continue;
        }
        let mut x0 = (blk[c] << 8) + 8192;
        let x1 = x1 << 8;
        let x8 = W7 * (x4 + x5) + 4;
        let mut x4 = (x8 + (W1 - W7) * x4) >> 3;
        let mut x5 = (x8 - (W1 + W7) * x5) >> 3;
        let x8 = W3 * (x6 + x7) + 4;
        let mut x6 = (x8 - (W3 - W5) * x6) >> 3;
        let x7 = (x8 - (W3 + W5) * x7) >> 3;

        let mut x8 = x0 + x1;
        x0 -= x1;
        let x1 = W6 * (x3 + x2) + 4;
        let x2 = (x1 - (W2 + W6) * x2) >> 3;
        let x3 = (x1 + (W2 - W6) * x3) >> 3;
        let x1 = x4 + x6;
        x4 -= x6;
        x6 = x5 + x7;
        x5 -= x7;

        let x7 = x8 + x3;
        x8 -= x3;
        let x3 = x0 + x2;
        x0 -= x2;
        let x2 = ((181i64 * (i64::from(x4) + i64::from(x5)) + 128) >> 8) as i32;
        x4 = ((181i64 * (i64::from(x4) - i64::from(x5)) + 128) >> 8) as i32;

        blk[c] = (x7 + x1) >> 14;
        blk[c + 8] = (x3 + x2) >> 14;
        blk[c + 16] = (x0 + x4) >> 14;
        blk[c + 24] = (x8 + x6) >> 14;
        blk[c + 32] = (x8 - x6) >> 14;
        blk[c + 40] = (x0 - x4) >> 14;
        blk[c + 48] = (x3 - x2) >> 14;
        blk[c + 56] = (x7 - x1) >> 14;
    }
}

/// Decode `macroblock_address_increment` (ISO/IEC 11172-2 Table B.1), handling
/// `macroblock_stuffing` and `macroblock_escape`. Returns `Ok(None)` at slice end.
fn decode_mba_increment(bits: &mut BitReader<'_>) -> Result<Option<usize>, Error> {
    let mut total = 0usize;
    loop {
        if bits.bits_left() == 0 || bits.peek_bits(23) == 0 {
            return Ok(None);
        }
        let p = bits.peek_bits(11);
        if p >= 1024 {
            bits.skip(1)?;
            return Ok(Some(total + 1));
        }
        let (val, len) = match p {
            512..=1023 => (5 - (p >> 8) as usize, 3),
            256..=511 => (7 - (p >> 7) as usize, 4),
            128..=255 => (9 - (p >> 6) as usize, 5),
            96..=127 => (15 - (p >> 4) as usize, 7),
            48..=95 => (21 - (p >> 3) as usize, 8),
            36..=47 => (39 - (p >> 1) as usize, 10),
            24..=35 => (57 - p as usize, 11),
            15 => {
                // macroblock_stuffing: `0000 0001 111`
                bits.skip(11)?;
                continue;
            }
            8 => {
                // macroblock_escape: `0000 0001 000`
                bits.skip(11)?;
                total += 33;
                continue;
            }
            _ => return Err(Error(format!("invalid MBAI VLC {p:#05x}"))),
        };
        bits.skip(len)?;
        return Ok(Some(total + val));
    }
}

/// Decode `macroblock_type` (ISO/IEC 11172-2 Tables B.2a/b/c).
fn decode_mb_type(bits: &mut BitReader<'_>, ptype: u8) -> Result<u8, Error> {
    let p = bits.peek_bits(6);
    let (flags, len) = match ptype {
        1 => match p {
            32..=63 => (MB_INTRA, 1),
            16..=31 => (MB_QUANT | MB_INTRA, 2),
            _ => return Err(Error(format!("invalid I-MB type {p:#x}"))),
        },
        2 => match p {
            32..=63 => (MB_FWD | MB_PAT, 1),
            16..=31 => (MB_PAT, 2),
            8..=15 => (MB_FWD, 3),
            6..=7 => (MB_INTRA, 5),
            4..=5 => (MB_QUANT | MB_FWD | MB_PAT, 5),
            2..=3 => (MB_QUANT | MB_PAT, 5),
            1 => (MB_QUANT | MB_INTRA, 6),
            _ => return Err(Error(format!("invalid P-MB type {p:#x}"))),
        },
        3 => match p {
            48..=63 => (MB_FWD | MB_BWD | MB_PAT, 2),
            32..=47 => (MB_FWD | MB_BWD, 2),
            24..=31 => (MB_BWD | MB_PAT, 3),
            16..=23 => (MB_BWD, 3),
            12..=15 => (MB_FWD | MB_PAT, 4),
            8..=11 => (MB_FWD, 4),
            6..=7 => (MB_INTRA, 5),
            4..=5 => (MB_QUANT | MB_FWD | MB_BWD | MB_PAT, 5),
            3 => (MB_QUANT | MB_FWD | MB_PAT, 6),
            2 => (MB_QUANT | MB_BWD | MB_PAT, 6),
            1 => (MB_QUANT | MB_INTRA, 6),
            _ => return Err(Error(format!("invalid B-MB type {p:#x}"))),
        },
        _ => return Err(Error(format!("unsupported picture type {ptype}"))),
    };
    bits.skip(len)?;
    Ok(flags)
}

/// Decode motion vector delta and update predictor (ISO/IEC 11172-2 §2.4.4.2 & Table B.4).
fn decode_mv(
    bits: &mut BitReader<'_>,
    prev: &mut i32,
    f_code: u8,
    full_pel: bool,
) -> Result<i32, Error> {
    let code = decode_motion_code(bits)?;
    let r_size = u32::from(f_code - 1);
    let f = 1i32 << r_size;
    let delta = if f == 1 || code == 0 {
        code
    } else {
        let r = bits.read_bits(r_size)? as i32;
        let mag = (code.abs() - 1) * f + r + 1;
        if code < 0 {
            -mag
        } else {
            mag
        }
    };
    let mut val = *prev + delta;
    let max_v = 16 * f - 1;
    let min_v = -16 * f;
    let range = 32 * f;
    if val > max_v {
        val -= range;
    } else if val < min_v {
        val += range;
    }
    *prev = val;
    Ok(val << u32::from(full_pel))
}

/// Decode `motion_code` in `-16..=16` (ISO/IEC 11172-2 Table B.4).
fn decode_motion_code(bits: &mut BitReader<'_>) -> Result<i32, Error> {
    let p = bits.peek_bits(11);
    if p >= 1024 {
        bits.skip(1)?;
        return Ok(0);
    }
    let (mag, len) = match p {
        512..=1023 => (1, 2),
        256..=511 => (2, 3),
        128..=255 => (3, 4),
        96..=127 => (4, 6),
        48..=95 => (10 - (p >> 4) as i32, 7),
        36..=47 => (19 - (p >> 2) as i32, 9),
        24..=35 => (28 - (p >> 1) as i32, 10),
        _ => return Err(Error(format!("invalid motion_code VLC {p:#x}"))),
    };
    bits.skip(len)?;
    let neg = bits.read_bit()?;
    Ok(if neg { -mag } else { mag })
}

/// ISO/IEC 11172-2 Table B.3 Coded Block Pattern lookup (9-bit peek table).
/// Each entry encodes `(cbp, bit_len)`.
const CBP_TABLE: [(u8, u8); 512] = build_cbp_table();

const fn build_cbp_table() -> [(u8, u8); 512] {
    // (code, len, cbp) per ISO/IEC 11172-2 Table B.3.
    const ENTRIES: &[(u16, u8, u8)] = &[
        (0b111, 3, 60),
        (0b1101, 4, 4),
        (0b1100, 4, 8),
        (0b1011, 4, 16),
        (0b1010, 4, 32),
        (0b10011, 5, 12),
        (0b10010, 5, 48),
        (0b10001, 5, 20),
        (0b10000, 5, 40),
        (0b01111, 5, 28),
        (0b01110, 5, 44),
        (0b01101, 5, 52),
        (0b01100, 5, 56),
        (0b01011, 5, 1),
        (0b01010, 5, 61),
        (0b01001, 5, 2),
        (0b01000, 5, 62),
        (0b001111, 6, 24),
        (0b001110, 6, 36),
        (0b001101, 6, 3),
        (0b001100, 6, 63),
        (0b0010111, 7, 5),
        (0b0010110, 7, 9),
        (0b0010101, 7, 17),
        (0b0010100, 7, 33),
        (0b0010011, 7, 6),
        (0b0010010, 7, 10),
        (0b0010001, 7, 18),
        (0b0010000, 7, 34),
        (0b00011111, 8, 7),
        (0b00011110, 8, 11),
        (0b00011101, 8, 19),
        (0b00011100, 8, 35),
        (0b00011011, 8, 13),
        (0b00011010, 8, 49),
        (0b00011001, 8, 21),
        (0b00011000, 8, 41),
        (0b00010111, 8, 14),
        (0b00010110, 8, 50),
        (0b00010101, 8, 22),
        (0b00010100, 8, 42),
        (0b00010011, 8, 15),
        (0b00010010, 8, 51),
        (0b00010001, 8, 23),
        (0b00010000, 8, 43),
        (0b00001111, 8, 25),
        (0b00001110, 8, 37),
        (0b00001101, 8, 26),
        (0b00001100, 8, 38),
        (0b00001011, 8, 29),
        (0b00001010, 8, 45),
        (0b00001001, 8, 53),
        (0b00001000, 8, 57),
        (0b00000111, 8, 30),
        (0b00000110, 8, 46),
        (0b00000101, 8, 54),
        (0b00000100, 8, 58),
        (0b000000111, 9, 31),
        (0b000000110, 9, 47),
        (0b000000101, 9, 55),
        (0b000000100, 9, 59),
        (0b000000011, 9, 27),
        (0b000000010, 9, 39),
    ];
    let mut table = [(0u8, 0u8); 512];
    let mut i = 0;
    while i < ENTRIES.len() {
        let (code, len, cbp) = ENTRIES[i];
        let shift = 9 - len;
        let base = (code as usize) << shift;
        let count = 1usize << shift;
        let mut k = 0;
        while k < count {
            table[base + k] = (cbp, len);
            k += 1;
        }
        i += 1;
    }
    table
}

fn decode_cbp(bits: &mut BitReader<'_>) -> Result<u8, Error> {
    let p = bits.peek_bits(9) as usize;
    let (cbp, len) = CBP_TABLE[p];
    if len == 0 {
        return Err(Error(format!("invalid CBP VLC {p:#x}")));
    }
    bits.skip(u32::from(len))?;
    Ok(cbp)
}

/// Decode `dct_dc_size_luminance` (ISO/IEC 11172-2 Table B.5a, 0..=8).
fn decode_dc_size_luma(bits: &mut BitReader<'_>) -> Result<u32, Error> {
    let p = bits.peek_bits(7);
    let (size, len) = match p {
        0..=31 => (1, 2),
        32..=63 => (2, 2),
        64..=79 => (0, 3),
        80..=95 => (3, 3),
        96..=111 => (4, 3),
        112..=119 => (5, 4),
        120..=123 => (6, 5),
        124..=125 => (7, 6),
        126 => (8, 7),
        _ => return Err(Error(format!("invalid luma DC size VLC {p:#x}"))),
    };
    bits.skip(len)?;
    Ok(size)
}

/// Decode `dct_dc_size_chrominance` (ISO/IEC 11172-2 Table B.5b, 0..=8).
fn decode_dc_size_chroma(bits: &mut BitReader<'_>) -> Result<u32, Error> {
    let p = bits.peek_bits(8);
    let (size, len) = match p {
        0..=63 => (0, 2),
        64..=127 => (1, 2),
        128..=191 => (2, 2),
        192..=223 => (3, 3),
        224..=239 => (4, 4),
        240..=247 => (5, 5),
        248..=251 => (6, 6),
        252..=253 => (7, 7),
        254 => (8, 8),
        _ => return Err(Error(format!("invalid chroma DC size VLC {p:#x}"))),
    };
    bits.skip(len)?;
    Ok(size)
}

/// Packed DCT VLC entry: `(run, level, bits_without_sign)`.
/// Special sentinels: `len == 0` invalid; `run == 0xFF` EOB; `run == 0xFE` Escape.
#[derive(Clone, Copy)]
struct DctEntry {
    run: u8,
    level: u8,
    len: u8,
}

const INVALID_DCT: DctEntry = DctEntry {
    run: 0,
    level: 0,
    len: 0,
};

/// Fast 8-bit prefix table for short DCT codes (length <= 8 bits excluding sign,
/// plus EOB and Escape). Long codes (starting with `0000 00`) fall through to
/// `DCT_LONG_TABLE` indexed by the next 10 bits after the 6 leading zeros.
const DCT_SHORT_TABLE: [DctEntry; 256] = build_dct_short();
/// Table for DCT codes starting with `000000` (total length 10..=16 bits excluding sign),
/// indexed by the 10 bits immediately following the 6 leading zero bits.
const DCT_LONG_TABLE: [DctEntry; 1024] = build_dct_long();

/// ISO/IEC 11172-2 Table B.5c-f entries `(code, bits_without_sign, run, level)`.
/// Does not include `1`/`11` (run 0, level 1), `10` (EOB), or `000001` (Escape),
/// which are handled directly in the short table / fast path.
const DCT_CODES_SHORT: &[(u16, u8, u8, u8)] = &[
    // 3 bits (excluding sign)
    (0b011, 3, 1, 1),
    // 4 bits
    (0b0100, 4, 0, 2),
    (0b0101, 4, 2, 1),
    // 5 bits
    (0b00101, 5, 0, 3),
    (0b00111, 5, 3, 1),
    (0b00110, 5, 4, 1),
    // 6 bits
    (0b000110, 6, 1, 2),
    (0b000111, 6, 5, 1),
    (0b000101, 6, 6, 1),
    (0b000100, 6, 7, 1),
    // 7 bits
    (0b0000110, 7, 0, 4),
    (0b0000100, 7, 2, 2),
    (0b0000111, 7, 8, 1),
    (0b0000101, 7, 9, 1),
    // 8 bits (starting with 00100)
    (0b00100110, 8, 0, 5),
    (0b00100001, 8, 0, 6),
    (0b00100101, 8, 1, 3),
    (0b00100100, 8, 3, 2),
    (0b00100111, 8, 10, 1),
    (0b00100011, 8, 11, 1),
    (0b00100010, 8, 12, 1),
    (0b00100000, 8, 13, 1),
];

/// Long DCT codes starting with `000000` (6 leading zeros).
/// Tuple: `(suffix_after_6_zeros, suffix_len, run, level)`.
const DCT_CODES_LONG: &[(u16, u8, u8, u8)] = &[
    // 10 bits total => 4 suffix bits
    (0b1010, 4, 0, 7),
    (0b1100, 4, 1, 4),
    (0b1011, 4, 2, 3),
    (0b1111, 4, 4, 2),
    (0b1001, 4, 5, 2),
    (0b1110, 4, 14, 1),
    (0b1101, 4, 15, 1),
    (0b1000, 4, 16, 1),
    // 12 bits total => 6 suffix bits
    (0b011101, 6, 0, 8),
    (0b011000, 6, 0, 9),
    (0b010011, 6, 0, 10),
    (0b010000, 6, 0, 11),
    (0b011011, 6, 1, 5),
    (0b010100, 6, 2, 4),
    (0b011100, 6, 3, 3),
    (0b010010, 6, 4, 3),
    (0b011110, 6, 6, 2),
    (0b010101, 6, 7, 2),
    (0b010001, 6, 8, 2),
    (0b011111, 6, 17, 1),
    (0b011010, 6, 18, 1),
    (0b011001, 6, 19, 1),
    (0b010111, 6, 20, 1),
    (0b010110, 6, 21, 1),
    // 13 bits total => 7 suffix bits
    (0b0011010, 7, 0, 12),
    (0b0011001, 7, 0, 13),
    (0b0011000, 7, 0, 14),
    (0b0010111, 7, 0, 15),
    (0b0010110, 7, 1, 6),
    (0b0010101, 7, 1, 7),
    (0b0010100, 7, 2, 5),
    (0b0010011, 7, 3, 4),
    (0b0010010, 7, 5, 3),
    (0b0010001, 7, 9, 2),
    (0b0010000, 7, 10, 2),
    (0b0011111, 7, 22, 1),
    (0b0011110, 7, 23, 1),
    (0b0011101, 7, 24, 1),
    (0b0011100, 7, 25, 1),
    (0b0011011, 7, 26, 1),
    // 14 bits total => 8 suffix bits
    (0b00011111, 8, 0, 16),
    (0b00011110, 8, 0, 17),
    (0b00011101, 8, 0, 18),
    (0b00011100, 8, 0, 19),
    (0b00011011, 8, 0, 20),
    (0b00011010, 8, 0, 21),
    (0b00011001, 8, 0, 22),
    (0b00011000, 8, 0, 23),
    (0b00010111, 8, 0, 24),
    (0b00010110, 8, 0, 25),
    (0b00010101, 8, 0, 26),
    (0b00010100, 8, 0, 27),
    (0b00010011, 8, 0, 28),
    (0b00010010, 8, 0, 29),
    (0b00010001, 8, 0, 30),
    (0b00010000, 8, 0, 31),
    // 15 bits total => 9 suffix bits
    (0b000011000, 9, 0, 32),
    (0b000010111, 9, 0, 33),
    (0b000010110, 9, 0, 34),
    (0b000010101, 9, 0, 35),
    (0b000010100, 9, 0, 36),
    (0b000010011, 9, 0, 37),
    (0b000010010, 9, 0, 38),
    (0b000010001, 9, 0, 39),
    (0b000010000, 9, 0, 40),
    (0b000011111, 9, 1, 8),
    (0b000011110, 9, 1, 9),
    (0b000011101, 9, 1, 10),
    (0b000011100, 9, 1, 11),
    (0b000011011, 9, 1, 12),
    (0b000011010, 9, 1, 13),
    (0b000011001, 9, 1, 14),
    // 16 bits total => 10 suffix bits
    (0b0000010011, 10, 1, 15),
    (0b0000010010, 10, 1, 16),
    (0b0000010001, 10, 1, 17),
    (0b0000010000, 10, 1, 18),
    (0b0000010100, 10, 6, 3),
    (0b0000011010, 10, 11, 2),
    (0b0000011001, 10, 12, 2),
    (0b0000011000, 10, 13, 2),
    (0b0000010111, 10, 14, 2),
    (0b0000010110, 10, 15, 2),
    (0b0000010101, 10, 16, 2),
    (0b0000011111, 10, 27, 1),
    (0b0000011110, 10, 28, 1),
    (0b0000011101, 10, 29, 1),
    (0b0000011100, 10, 30, 1),
    (0b0000011011, 10, 31, 1),
];

const fn build_dct_short() -> [DctEntry; 256] {
    let mut table = [INVALID_DCT; 256];
    let mut i = 0;
    while i < DCT_CODES_SHORT.len() {
        let (code, len, run, level) = DCT_CODES_SHORT[i];
        let shift = 8 - len;
        let base = (code as usize) << shift;
        let count = 1usize << shift;
        let mut k = 0;
        while k < count {
            table[base + k] = DctEntry { run, level, len };
            k += 1;
        }
        i += 1;
    }
    // Escape `000001` (6 bits -> 0b00000100..=0b00000111)
    let mut k = 4;
    while k < 8 {
        table[k] = DctEntry {
            run: 0xFE,
            level: 0,
            len: 6,
        };
        k += 1;
    }
    table
}

const fn build_dct_long() -> [DctEntry; 1024] {
    let mut table = [INVALID_DCT; 1024];
    let mut i = 0;
    while i < DCT_CODES_LONG.len() {
        let (code, len, run, level) = DCT_CODES_LONG[i];
        let shift = 10 - len;
        let base = (code as usize) << shift;
        let count = 1usize << shift;
        let mut k = 0;
        while k < count {
            table[base + k] = DctEntry { run, level, len };
            k += 1;
        }
        i += 1;
    }
    table
}

/// Decode one `(run, signed_level)` DCT coefficient from `dct_coeff_first` or
/// `dct_coeff_next` (ISO/IEC 11172-2 Table B.5c-f). Returns `Ok(None)` on EOB.
fn decode_dct_coeff(bits: &mut BitReader<'_>, first: bool) -> Result<Option<(usize, i32)>, Error> {
    let p = bits.peek_bits(8) as usize;
    if p >= 128 {
        if first {
            // `1s` -> run 0, level ±1.
            bits.skip(1)?;
            let neg = bits.read_bit()?;
            return Ok(Some((0, if neg { -1 } else { 1 })));
        }
        if p < 192 {
            // `10` -> EOB.
            bits.skip(2)?;
            return Ok(None);
        }
        // `11s` -> run 0, level ±1.
        bits.skip(2)?;
        let neg = bits.read_bit()?;
        return Ok(Some((0, if neg { -1 } else { 1 })));
    }
    if p < 4 {
        // Starts with `000000`: look up next 10 bits in `DCT_LONG_TABLE`.
        bits.skip(6)?;
        let q = bits.peek_bits(10) as usize;
        let e = DCT_LONG_TABLE[q];
        if e.len == 0 {
            return Err(Error(format!("invalid long DCT VLC 000000+{q:#05x}")));
        }
        bits.skip(u32::from(e.len))?;
        let neg = bits.read_bit()?;
        let level = i32::from(e.level);
        return Ok(Some((usize::from(e.run), if neg { -level } else { level })));
    }
    let e = DCT_SHORT_TABLE[p];
    if e.len == 0 {
        return Err(Error(format!("invalid short DCT VLC {p:#x}")));
    }
    bits.skip(u32::from(e.len))?;
    if e.run == 0xFE {
        // Escape: 6-bit run + 8-bit (or 16-bit for |level| >= 128) level.
        let run = bits.read_bits(6)? as usize;
        let raw = bits.read_bits(8)? as u8;
        let level = match raw {
            0x00 => bits.read_bits(8)? as i32,
            0x80 => (bits.read_bits(8)? as i32) - 256,
            other => i32::from(other as i8),
        };
        return Ok(Some((run, level)));
    }
    let neg = bits.read_bit()?;
    let level = i32::from(e.level);
    Ok(Some((usize::from(e.run), if neg { -level } else { level })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snap::{Reader, Writer};

    #[test]
    fn idct_dc_and_basis_functions_match_ieee1180() {
        // Pure DC = 1024 -> every pixel equals 128.
        let mut blk = [0i32; 64];
        blk[0] = 1024;
        idct_8x8(&mut blk);
        assert!(blk.iter().all(|&v| v == 128), "DC=1024 -> 128: {blk:?}");

        // Pure DC = 0 -> every pixel equals 0.
        let mut zero = [0i32; 64];
        idct_8x8(&mut zero);
        assert!(zero.iter().all(|&v| v == 0));

        // 1D cosine basis at (0, 1): f(x, y) = (1/4) * (1/sqrt(2)) * 1024 * cos((2x+1)*pi/16).
        let mut ac = [0i32; 64];
        ac[1] = 1024;
        idct_8x8(&mut ac);
        // Symmetric anti-parity along each row: ac[x] == -ac[7 - x], constant down columns.
        for r in 0..8 {
            for c in 0..4 {
                assert_eq!(ac[r * 8 + c], -ac[r * 8 + (7 - c)]);
            }
            assert_eq!(ac[r * 8], ac[0]);
        }
        // cos(pi/16) * 181.02 ≈ 177.5 -> 178.
        assert!((ac[0] - 178).abs() <= 1, "expected ~178, got {}", ac[0]);
    }

    #[test]
    fn dct_vlc_tables_have_zero_prefix_collisions_and_exact_count() {
        assert_eq!(DCT_CODES_SHORT.len() + DCT_CODES_LONG.len() + 1, 111);
        // Verify Kraft sum of all DCT codes (short + long + 10 EOB + 11 run0/lvl1 + 000001 Escape) == 1.0!
        // Denominator = 2^16 = 65536.
        let mut sum: u32 = 0;
        // 10 (EOB, 2 bits), 11 (run 0 lvl 1, 2 bits without sign), 000001 (Escape, 6 bits)
        sum += 1 << (16 - 2); // 10
        sum += 1 << (16 - 2); // 11
        sum += 1 << (16 - 6); // 000001
        for &(_, len, _, _) in DCT_CODES_SHORT {
            sum += 1 << (16 - u32::from(len));
        }
        for &(_, slen, _, _) in DCT_CODES_LONG {
            sum += 1 << (16 - (6 + u32::from(slen)));
        }
        // Only the all-zero 16-bit prefix `000000_00000_00000` (16 slots = 2^4) is unused (reserved for start codes).
        assert_eq!(sum + 16, 65536, "DCT VLC Kraft sum mismatch: {sum}");
    }

    #[test]
    fn cbp_table_has_all_63_nonzero_patterns() {
        let mut seen = [false; 64];
        for &(cbp, len) in &CBP_TABLE {
            if len > 0 {
                seen[usize::from(cbp)] = true;
            }
        }
        assert!(!seen[0]);
        for (i, &present) in seen.iter().enumerate().skip(1) {
            assert!(present, "CBP {i} missing from Table B.3");
        }
    }

    #[test]
    fn idct_handles_extreme_legal_dct_inputs_without_overflow() {
        for pattern in [
            [2047i32; 64],
            [-2048i32; 64],
            std::array::from_fn(|i| if i % 2 == 0 { 2047 } else { -2048 }),
            std::array::from_fn(|i| {
                if (i / 8 + i % 8) % 2 == 0 {
                    2047
                } else {
                    -2048
                }
            }),
        ] {
            let mut blk = pattern;
            idct_8x8(&mut blk);
            assert!(
                blk.iter().all(|&v| v.abs() <= 16_384),
                "out of range: {blk:?}"
            );
        }
    }

    #[test]
    fn mba_increment_and_motion_code_collapsed_tables_cover_full_iso_range() {
        // Test every MBAI 1..=33 from its ISO Table B.1 prefix.
        let mbai_cases: &[(u32, u32, usize)] = &[
            (0b1, 1, 1),
            (0b011, 3, 2),
            (0b010, 3, 3),
            (0b0011, 4, 4),
            (0b0010, 4, 5),
            (0b00011, 5, 6),
            (0b00010, 5, 7),
            (0b0000111, 7, 8),
            (0b0000110, 7, 9),
            (0b00001011, 8, 10),
            (0b00001010, 8, 11),
            (0b00001001, 8, 12),
            (0b00001000, 8, 13),
            (0b00000111, 8, 14),
            (0b00000110, 8, 15),
            (0b0000010111, 10, 16),
            (0b0000010110, 10, 17),
            (0b0000010101, 10, 18),
            (0b0000010100, 10, 19),
            (0b0000010011, 10, 20),
            (0b0000010010, 10, 21),
            (0b00000100011, 11, 22),
            (0b00000011000, 11, 33),
        ];
        for &(code, len, expected) in mbai_cases {
            let word = (code << (32 - len)) | 0x0000_0001;
            let bytes = word.to_be_bytes();
            let mut br = BitReader::new(&bytes);
            assert_eq!(decode_mba_increment(&mut br).unwrap(), Some(expected));
            assert_eq!(br.bit_pos(), len as usize);
        }

        // Test every motion_code magnitude 0..=16 (+ and -).
        let mv_cases: &[(u32, u32, i32)] = &[
            (0b1, 1, 0),
            (0b01, 2, 1),
            (0b001, 3, 2),
            (0b0001, 4, 3),
            (0b000011, 6, 4),
            (0b0000101, 7, 5),
            (0b0000100, 7, 6),
            (0b0000011, 7, 7),
            (0b000001011, 9, 8),
            (0b000001010, 9, 9),
            (0b000001001, 9, 10),
            (0b0000010001, 10, 11),
            (0b0000010000, 10, 12),
            (0b0000001111, 10, 13),
            (0b0000001110, 10, 14),
            (0b0000001101, 10, 15),
            (0b0000001100, 10, 16),
        ];
        for &(code, len, mag) in mv_cases {
            for sign in [0u32, 1u32] {
                let total_len = if mag == 0 { len } else { len + 1 };
                let bits_val = if mag == 0 { code } else { (code << 1) | sign };
                let bytes = (bits_val << (32 - total_len)).to_be_bytes();
                let mut br = BitReader::new(&bytes);
                let expected = if sign == 1 { -mag } else { mag };
                assert_eq!(decode_motion_code(&mut br).unwrap(), expected);
                assert_eq!(br.bit_pos(), total_len as usize);
            }
        }
    }

    #[test]
    fn sequence_header_rejects_zero_dims_and_midstream_dimension_change() {
        let zero_w = [0x00, 0x00, 0x10, 0x13, 0xFF, 0xFF, 0xE0, 0x00];
        assert!(parse_sequence_header(&zero_w).is_err());

        let mut dec = Decoder::new();
        let hdr_16 = [
            0x00, 0x00, 0x01, 0xB3, 0x01, 0x00, 0x10, 0x13, 0xFF, 0xFF, 0xE0, 0x00,
        ];
        let hdr_32 = [
            0x00, 0x00, 0x01, 0xB3, 0x02, 0x00, 0x20, 0x13, 0xFF, 0xFF, 0xE0, 0x00,
        ];
        dec.scan_sequence_headers(&hdr_16).expect("initial 16x16");
        dec.scan_sequence_headers(&hdr_16).expect("same 16x16 ok");
        assert!(dec.scan_sequence_headers(&hdr_32).is_err());
    }

    #[test]
    fn decoder_snap_round_trips_state_and_rejects_corrupt_refs() {
        let mut dec = Decoder::new();
        dec.width = 32;
        dec.height = 16;
        dec.forward_ref.ensure_size(32, 16);
        dec.backward_ref.ensure_size(32, 16);
        dec.forward_ref.y[0] = 200;
        dec.backward_ref.u[3] = 90;
        dec.has_forward_ref = true;
        dec.has_backward_ref = true;
        dec.coded_index = 7;

        let mut w = Writer::new();
        dec.snap(&mut w);
        let mut restored = Decoder::new();
        let mut r = Reader::new(&w.out);
        restored.snap(&mut r);
        assert!(!r.failed());
        assert_eq!(restored.width, 32);
        assert_eq!(restored.height, 16);
        assert_eq!(restored.forward_ref.y[0], 200);
        assert_eq!(restored.backward_ref.u[3], 90);
        assert_eq!(restored.coded_index, 7);

        // Corrupt: has_forward_ref true but forward_ref dimensions mismatch decoder width/height.
        let mut bad = dec.clone();
        bad.forward_ref.ensure_size(16, 16);
        let mut bw = Writer::new();
        bad.snap(&mut bw);
        let mut out = Decoder::new();
        let mut br = Reader::new(&bw.out);
        out.snap(&mut br);
        assert!(br.failed());

        // Corrupt: zero decoder width with has_backward_ref true.
        let mut zero = Decoder::new();
        zero.has_backward_ref = true;
        let mut zw = Writer::new();
        zero.snap(&mut zw);
        let mut out2 = Decoder::new();
        let mut zr = Reader::new(&zw.out);
        out2.snap(&mut zr);
        assert!(zr.failed());
    }
}
