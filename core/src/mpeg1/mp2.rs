//! ISO/IEC 11172-3 MPEG-1 Audio Layer II (MP2) decoder.
//!
//! Pure-Rust, zero-crate, deterministic decoder supporting Mono, Stereo,
//! Joint Stereo (intensity stereo `bound`), and Dual Channel across all
//! MPEG-1 Layer II bitrates and sample rates (32 / 44.1 / 48 kHz), with
//! precomputed synthesis tables (zero runtime `libm` calls).

use super::{BitReader, Error};

/// Decoded interleaved stereo `i16` PCM output from an MP2 elementary stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedAudio {
    pub sample_rate: u32,
    pub channels: u16,
    /// Interleaved stereo (`[L0, R0, L1, R1, ...]`) at `sample_rate`.
    pub samples: Vec<i16>,
    /// Number of valid MP2 frames decoded.
    pub frames: usize,
}

/// MPEG-1 Layer II bitrates in kbps indexed by the 4-bit header field.
const BITRATES_KBPS: [u32; 16] = [
    0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 0,
];

/// MPEG-1 sampling frequencies in Hz indexed by the 2-bit header field.
const SAMPLE_RATES: [u32; 4] = [44_100, 48_000, 32_000, 0];

/// Quantizer step counts per ISO/IEC 11172-3 Tables 3-B.2a–d.
const STEPS_AB_LOW: [u32; 16] = [
    0, 3, 7, 15, 31, 63, 127, 255, 511, 1023, 2047, 4095, 8191, 16383, 32767, 65535,
];
const STEPS_AB_MID: [u32; 16] = [
    0, 3, 5, 7, 9, 15, 31, 63, 127, 255, 511, 1023, 2047, 4095, 8191, 65535,
];
const STEPS_AB_HI: [u32; 8] = [0, 3, 5, 7, 9, 15, 31, 65535];
const STEPS_AB_TOP: [u32; 4] = [0, 3, 5, 65535];

const STEPS_CD_LOW: [u32; 16] = [
    0, 3, 5, 9, 15, 31, 63, 127, 255, 511, 1023, 2047, 4095, 8191, 16383, 32767,
];
const STEPS_CD_HI: [u32; 8] = [0, 3, 5, 9, 15, 31, 63, 127];

/// ISO/IEC 11172-3 Table 3-B.1 scale factors: `2.0 * 2^(-i / 3)` (`sf[63] = 0`).
#[allow(clippy::excessive_precision)]
const SF_TABLE: [f64; 64] = {
    let mut t = [0.0; 64];
    t[0] = 2.0;
    t[1] = 1.587_401_051_968_199_4;
    t[2] = 1.259_921_049_894_873_2;
    let mut i = 3;
    while i < 63 {
        t[i] = t[i - 3] * 0.5;
        i += 1;
    }
    t
};

/// Precomputed `cos(m * pi / 64)` for `m in 0..64` (used to evaluate the
/// 64×32 synthesis matrix `cos((16 + i) * (2*k + 1) * pi / 64)` without `libm`).
#[allow(clippy::excessive_precision, clippy::approx_constant)]
#[rustfmt::skip]
const COS64: [f64; 64] = [
    1.000000000000000e+00, 9.987954562051724e-01, 9.951847266721969e-01, 9.891765099647810e-01,
    9.807852804032304e-01, 9.700312531945440e-01, 9.569403357322088e-01, 9.415440651830208e-01,
    9.238795325112867e-01, 9.039892931234433e-01, 8.819212643483550e-01, 8.577286100002721e-01,
    8.314696123025452e-01, 8.032075314806449e-01, 7.730104533627370e-01, 7.409511253549592e-01,
    7.071067811865476e-01, 6.715589548470183e-01, 6.343932841636455e-01, 5.956993044924335e-01,
    5.555702330196023e-01, 5.141027441932217e-01, 4.713967368259978e-01, 4.275550934302822e-01,
    3.826834323650898e-01, 3.368898533922201e-01, 2.902846772544623e-01, 2.429801799032640e-01,
    1.950903220161283e-01, 1.467304744553617e-01, 9.801714032956077e-02, 4.906767432741813e-02,
    6.123233995736766e-17, -4.906767432741801e-02, -9.801714032956065e-02, -1.467304744553616e-01,
    -1.950903220161282e-01, -2.429801799032639e-01, -2.902846772544622e-01, -3.368898533922199e-01,
    -3.826834323650897e-01, -4.275550934302819e-01, -4.713967368259977e-01, -5.141027441932217e-01,
    -5.555702330196020e-01, -5.956993044924334e-01, -6.343932841636454e-01, -6.715589548470184e-01,
    -7.071067811865475e-01, -7.409511253549589e-01, -7.730104533627370e-01, -8.032075314806448e-01,
    -8.314696123025453e-01, -8.577286100002720e-01, -8.819212643483549e-01, -9.039892931234433e-01,
    -9.238795325112867e-01, -9.415440651830207e-01, -9.569403357322088e-01, -9.700312531945440e-01,
    -9.807852804032304e-01, -9.891765099647810e-01, -9.951847266721968e-01, -9.987954562051724e-01,
];

/// Exact ISO/IEC 11172-3 Table 3-B.3 synthesis window half (`D[0..=256] * 65536`,
/// with `D[256] = 75038 / 65536 = 1.144989014`).
#[rustfmt::skip]
const ENWINDOW_Q16: [i32; 257] = [
    0, -1, -1, -1, -1, -1, -1, -2, -2, -2, -2, -3, -3, -4, -4, -5,
    -5, -6, -7, -7, -8, -9, -10, -11, -13, -14, -16, -17, -19, -21, -24, -26,
    -29, -31, -35, -38, -41, -45, -49, -53, -58, -63, -68, -73, -79, -85, -91, -97,
    -104, -111, -117, -125, -132, -139, -147, -154, -161, -169, -176, -183, -190, -196, -202, -208,
    213, 218, 222, 225, 227, 228, 228, 227, 224, 221, 215, 208, 200, 189, 177, 163,
    146, 127, 106, 83, 57, 29, -2, -36, -72, -111, -153, -197, -244, -294, -347, -401,
    -459, -519, -581, -645, -711, -779, -848, -919, -991, -1064, -1137, -1210, -1283, -1356, -1428, -1498,
    -1567, -1634, -1698, -1759, -1817, -1870, -1919, -1962, -2001, -2032, -2057, -2075, -2085, -2087, -2080, -2063,
    2037, 2000, 1952, 1893, 1822, 1739, 1644, 1535, 1414, 1280, 1131, 970, 794, 605, 402, 185,
    -45, -288, -545, -814, -1095, -1388, -1692, -2006, -2330, -2663, -3004, -3351, -3705, -4063, -4425, -4788,
    -5153, -5517, -5879, -6237, -6589, -6935, -7271, -7597, -7910, -8209, -8491, -8755, -8998, -9219, -9416, -9585,
    -9727, -9838, -9916, -9959, -9966, -9935, -9863, -9750, -9592, -9389, -9139, -8840, -8492, -8092, -7640, -7134,
    6574, 5959, 5288, 4561, 3776, 2935, 2037, 1082, 70, -998, -2122, -3300, -4533, -5818, -7154, -8540,
    -9975, -11455, -12980, -14548, -16155, -17799, -19478, -21189, -22929, -24694, -26482, -28289, -30112, -31947, -33791, -35640,
    -37489, -39336, -41176, -43006, -44821, -46617, -48390, -50137, -51853, -53534, -55178, -56778, -58333, -59838, -61289, -62684,
    -64019, -65290, -66494, -67629, -68692, -69679, -70590, -71420, -72169, -72835, -73415, -73908, -74313, -74630, -74856, -74992,
    75038,
];

/// Full 512-entry ISO/IEC 11172-3 Table 3-B.3 synthesis window `D[0..512]`
/// (`D[512 - n] = +D[n]` for `n % 64 == 0`, `-D[n]` otherwise).
const SYNTH_WINDOW: [f64; 512] = {
    let mut d = [0.0; 512];
    let mut n = 0;
    while n < 512 {
        let q = if n <= 256 {
            ENWINDOW_Q16[n]
        } else if n & 63 == 0 {
            ENWINDOW_Q16[512 - n]
        } else {
            -ENWINDOW_Q16[512 - n]
        };
        d[n] = (q as f64) / 65_536.0;
        n += 1;
    }
    d
};

/// Compile-time 64×32 synthesis cosine matrix `N[i][k] = cos((16 + i) * (2*k + 1) * pi / 64)`.
const SYNTH_MATRIX: [[f64; 32]; 64] = {
    let mut m = [[0.0; 32]; 64];
    let mut i = 0;
    while i < 64 {
        let mut k = 0;
        while k < 32 {
            let idx = ((16 + i) * (2 * k + 1)) & 127;
            m[i][k] = if idx < 64 {
                COS64[idx]
            } else {
                -COS64[idx - 64]
            };
            k += 1;
        }
        i += 1;
    }
    m
};

/// Which ISO/IEC 11172-3 Table 3-B.2 bit allocation profile applies to a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AllocTable {
    /// Table 3-B.2a (`sblimit = 27`).
    B2a,
    /// Table 3-B.2b (`sblimit = 30`).
    B2b,
    /// Table 3-B.2c (`sblimit = 8`).
    B2c,
    /// Table 3-B.2d (`sblimit = 12`).
    B2d,
}

impl AllocTable {
    fn select(bitrate_kbps: u32, channels: usize, sample_rate: u32) -> Self {
        let per_ch = bitrate_kbps / channels as u32;
        if per_ch <= 48 {
            if sample_rate == 32_000 {
                Self::B2d
            } else {
                Self::B2c
            }
        } else if sample_rate == 48_000 || per_ch <= 80 {
            Self::B2a
        } else {
            Self::B2b
        }
    }

    fn sblimit(self) -> usize {
        match self {
            Self::B2a => 27,
            Self::B2b => 30,
            Self::B2c => 8,
            Self::B2d => 12,
        }
    }

    fn nbal(self, sb: usize) -> u32 {
        match self {
            Self::B2a | Self::B2b => {
                if sb < 11 {
                    4
                } else if sb < 23 {
                    3
                } else {
                    2
                }
            }
            Self::B2c | Self::B2d => {
                if sb < 2 {
                    4
                } else {
                    3
                }
            }
        }
    }

    fn steps(self, sb: usize, alloc_idx: usize) -> u32 {
        if alloc_idx == 0 {
            return 0;
        }
        match self {
            Self::B2a | Self::B2b => {
                if sb < 3 {
                    STEPS_AB_LOW[alloc_idx]
                } else if sb < 11 {
                    STEPS_AB_MID[alloc_idx]
                } else if sb < 23 {
                    STEPS_AB_HI[alloc_idx]
                } else {
                    STEPS_AB_TOP[alloc_idx]
                }
            }
            Self::B2c | Self::B2d => {
                if sb < 2 {
                    STEPS_CD_LOW[alloc_idx]
                } else {
                    STEPS_CD_HI[alloc_idx]
                }
            }
        }
    }
}

/// Per-channel 32-subband PQMF synthesis filterbank state.
struct SynthBank {
    v: [f64; 1024],
    offset: usize,
}

impl SynthBank {
    fn new() -> Self {
        Self {
            v: [0.0; 1024],
            offset: 0,
        }
    }

    /// Synthesize 32 PCM samples from 32 subband values.
    fn synthesize(&mut self, subbands: &[f64; 32], out: &mut [i16; 32]) {
        self.offset = (self.offset + 1024 - 64) & 1023;
        let base = self.offset;
        for (i, row) in SYNTH_MATRIX.iter().enumerate() {
            let mut sum = 0.0;
            for (c, s) in row.iter().zip(subbands.iter()) {
                sum += c * s;
            }
            self.v[base + i] = sum;
        }

        let mut u = [0.0f64; 512];
        for i in 0..8 {
            let v_even = (base + i * 128) & 1023;
            let v_odd = (base + i * 128 + 96) & 1023;
            let u_even = i * 64;
            let u_odd = u_even + 32;
            u[u_even..u_even + 32].copy_from_slice(&self.v[v_even..v_even + 32]);
            u[u_odd..u_odd + 32].copy_from_slice(&self.v[v_odd..v_odd + 32]);
        }

        for (j, slot) in out.iter_mut().enumerate() {
            let mut sum = 0.0;
            for i in 0..16 {
                let idx = i * 32 + j;
                sum += u[idx] * SYNTH_WINDOW[idx];
            }
            let scaled = (sum * 32_768.0).round().clamp(-32_768.0, 32_767.0);
            *slot = scaled as i16;
        }
    }
}

/// Decode a complete MPEG-1 Layer II (MP2) elementary stream into interleaved
/// stereo `i16` PCM at the stream's native sample rate (e.g. 44,100 Hz).
///
/// # Errors
/// Returns [`Error`] if the stream contains no valid MPEG-1 Layer II frames.
pub fn decode(es: &[u8]) -> Result<DecodedAudio, Error> {
    let mut synth = [SynthBank::new(), SynthBank::new()];
    let mut samples = Vec::new();
    let mut stream_rate: Option<u32> = None;
    let mut stream_channels: u16 = 2;
    let mut frames = 0usize;

    let mut pos = 0usize;
    while pos + 4 <= es.len() {
        // Sync word: 12 bits of 1s (`0xFFF` -> MPEG-1 ID=1) + Layer II (`0b10` in bits 18..17).
        if es[pos] != 0xFF || (es[pos + 1] & 0xFE) != 0xFC {
            pos += 1;
            continue;
        }
        let hdr = u32::from_be_bytes([es[pos], es[pos + 1], es[pos + 2], es[pos + 3]]);
        let no_crc = ((hdr >> 16) & 1) != 0;
        let br_idx = ((hdr >> 12) & 0x0F) as usize;
        let sr_idx = ((hdr >> 10) & 0x03) as usize;
        let padding = ((hdr >> 9) & 1) as usize;
        let mode = ((hdr >> 6) & 0x03) as u8;
        let mode_ext = ((hdr >> 4) & 0x03) as usize;

        let br_kbps = BITRATES_KBPS[br_idx];
        let sr = SAMPLE_RATES[sr_idx];
        if br_kbps == 0 || sr == 0 {
            pos += 1;
            continue;
        }
        let frame_len = (144 * (br_kbps as usize * 1000)) / (sr as usize) + padding;
        if frame_len < 4 || pos + frame_len > es.len() {
            break;
        }

        let frame = &es[pos..pos + frame_len];
        pos += frame_len;

        let nch: usize = if mode == 3 { 1 } else { 2 };
        if stream_rate.is_none() {
            stream_rate = Some(sr);
            stream_channels = nch as u16;
            samples.reserve((es.len() / frame_len.max(1) + 1) * 1152 * 2);
        }

        let table = AllocTable::select(br_kbps, nch, sr);
        let sblimit = table.sblimit();
        let bound = if mode == 1 {
            ((mode_ext + 1) * 4).min(sblimit)
        } else {
            sblimit
        };

        let start_bit = if no_crc { 32 } else { 48 };
        let mut bits = BitReader::from_bit(frame, start_bit);

        // 1. Bit allocation per subband & channel.
        let mut alloc = [[0usize; 2]; 32];
        for (sb, slot) in alloc.iter_mut().enumerate().take(sblimit) {
            let nbal = table.nbal(sb);
            if sb < bound {
                for ch in slot.iter_mut().take(nch) {
                    *ch = bits.read_bits(nbal)? as usize;
                }
            } else {
                let v = bits.read_bits(nbal)? as usize;
                slot[0] = v;
                slot[1] = v;
            }
        }

        // 2. Scale factor selection information (SCFSI: 2 bits per active subband & channel).
        let mut scfsi = [[0u8; 2]; 32];
        for sb in 0..sblimit {
            for ch in 0..nch {
                if alloc[sb][ch] != 0 {
                    scfsi[sb][ch] = bits.read_bits(2)? as u8;
                }
            }
        }

        // 3. Scale factors (6 bits each -> 3 groups of 4 granules = 12 granules).
        let mut sf = [[[0usize; 3]; 2]; 32];
        for sb in 0..sblimit {
            for ch in 0..nch {
                if alloc[sb][ch] == 0 {
                    continue;
                }
                match scfsi[sb][ch] {
                    0 => {
                        sf[sb][ch][0] = bits.read_bits(6)? as usize;
                        sf[sb][ch][1] = bits.read_bits(6)? as usize;
                        sf[sb][ch][2] = bits.read_bits(6)? as usize;
                    }
                    1 => {
                        let a = bits.read_bits(6)? as usize;
                        let b = bits.read_bits(6)? as usize;
                        sf[sb][ch] = [a, a, b];
                    }
                    2 => {
                        let a = bits.read_bits(6)? as usize;
                        sf[sb][ch] = [a, a, a];
                    }
                    _ => {
                        let a = bits.read_bits(6)? as usize;
                        let b = bits.read_bits(6)? as usize;
                        sf[sb][ch] = [a, b, b];
                    }
                }
            }
        }

        // 4. Decode 12 granules × 3 consecutive subband slots = 36 slots × 32 samples = 1152 stereo samples.
        for gr in 0..12usize {
            let sf_part = gr / 4;
            let mut sb_vals = [[[0.0f64; 32]; 3]; 2];
            for sb in 0..sblimit {
                if sb < bound {
                    for ch in 0..nch {
                        let a = alloc[sb][ch];
                        if a != 0 {
                            let steps = table.steps(sb, a);
                            let raw = read_3_samples(&mut bits, steps)?;
                            let scale = SF_TABLE[sf[sb][ch][sf_part]];
                            for t in 0..3 {
                                sb_vals[ch][t][sb] = dequantize(raw[t], steps) * scale;
                            }
                        }
                    }
                } else {
                    // Intensity stereo: shared quantized samples scaled independently per channel.
                    let a = alloc[sb][0];
                    if a != 0 {
                        let steps = table.steps(sb, a);
                        let raw = read_3_samples(&mut bits, steps)?;
                        let scale_l = SF_TABLE[sf[sb][0][sf_part]];
                        let scale_r = SF_TABLE[sf[sb][1][sf_part]];
                        for t in 0..3 {
                            let q = dequantize(raw[t], steps);
                            sb_vals[0][t][sb] = q * scale_l;
                            sb_vals[1][t][sb] = q * scale_r;
                        }
                    }
                }
            }

            for (l_sb, r_sb) in sb_vals[0].iter().zip(sb_vals[1].iter()) {
                let mut pcm_l = [0i16; 32];
                synth[0].synthesize(l_sb, &mut pcm_l);
                if nch == 1 {
                    for &s in &pcm_l {
                        samples.push(s);
                        samples.push(s);
                    }
                } else {
                    let mut pcm_r = [0i16; 32];
                    synth[1].synthesize(r_sb, &mut pcm_r);
                    for (&l, &r) in pcm_l.iter().zip(pcm_r.iter()) {
                        samples.push(l);
                        samples.push(r);
                    }
                }
            }
        }
        frames += 1;
    }

    let sample_rate = stream_rate.ok_or_else(|| Error("no valid MP2 audio frames".to_owned()))?;
    Ok(DecodedAudio {
        sample_rate,
        channels: stream_channels,
        samples,
        frames,
    })
}

/// Read 3 quantized samples for one subband granule, unpacking 3-sample grouping
/// for `steps` in `{3, 5, 9}` per ISO/IEC 11172-3 §2.4.2.3.
#[inline]
fn read_3_samples(bits: &mut BitReader<'_>, steps: u32) -> Result<[u32; 3], Error> {
    match steps {
        3 => {
            let c = bits.read_bits(5)?;
            Ok([c % 3, (c / 3) % 3, (c / 9) % 3])
        }
        5 => {
            let c = bits.read_bits(7)?;
            Ok([c % 5, (c / 5) % 5, (c / 25) % 5])
        }
        9 => {
            let c = bits.read_bits(10)?;
            Ok([c % 9, (c / 9) % 9, (c / 81) % 9])
        }
        n => {
            let w = 32 - n.leading_zeros();
            Ok([bits.read_bits(w)?, bits.read_bits(w)?, bits.read_bits(w)?])
        }
    }
}

/// Dequantize an ISO/IEC 11172-3 Layer II sample index `c in 0..steps` into `(-1, 1)`.
#[inline]
fn dequantize(c: u32, steps: u32) -> f64 {
    let clamped = c.min(steps.saturating_sub(1));
    let num = (2.0 * f64::from(clamped)) - f64::from(steps - 1);
    num / f64::from(steps)
}

/// Deterministically resample interleaved stereo `i16` PCM from `src_rate` to `dst_rate`.
///
/// Uses an exact 2:1 box average when `src_rate == 2 * dst_rate` (the common
/// 44,100 Hz -> 22,050 Hz path) and deterministic integer linear interpolation
/// otherwise.
#[must_use]
pub fn resample_stereo(samples: &[i16], src_rate: u32, dst_rate: u32) -> Vec<i16> {
    if src_rate == dst_rate || src_rate == 0 || dst_rate == 0 || samples.len() < 2 {
        return samples.to_vec();
    }
    let src_frames = samples.len() / 2;
    if src_rate == dst_rate.saturating_mul(2) {
        let out_frames = src_frames / 2;
        let mut out = Vec::with_capacity(out_frames * 2);
        for i in 0..out_frames {
            let a = i * 4;
            let l = (i32::from(samples[a]) + i32::from(samples[a + 2])) >> 1;
            let r = (i32::from(samples[a + 1]) + i32::from(samples[a + 3])) >> 1;
            out.push(l as i16);
            out.push(r as i16);
        }
        return out;
    }
    let out_frames = ((src_frames as u64 * u64::from(dst_rate)) / u64::from(src_rate)) as usize;
    let mut out = Vec::with_capacity(out_frames * 2);
    let src_r = u64::from(src_rate);
    let dst_r = u64::from(dst_rate);
    for i in 0..out_frames {
        let num = i as u64 * src_r;
        let idx0 = (num / dst_r) as usize;
        let rem = num % dst_r;
        let idx1 = (idx0 + 1).min(src_frames - 1);
        for ch in 0..2 {
            let a = i64::from(samples[idx0 * 2 + ch]);
            let b = i64::from(samples[idx1 * 2 + ch]);
            let v = a + ((b - a) * rem as i64) / dst_r as i64;
            out.push(v.clamp(-32_768, 32_767) as i16);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dequantize_matches_iso_table_3_b4_endpoints_and_zero() {
        // Grouped 3-level: -2/3, 0, +2/3
        assert!((dequantize(0, 3) + 2.0 / 3.0).abs() < 1e-12);
        assert!(dequantize(1, 3).abs() < 1e-12);
        assert!((dequantize(2, 3) - 2.0 / 3.0).abs() < 1e-12);
        // Grouped 5-level: -4/5, -2/5, 0, +2/5, +4/5
        assert!((dequantize(0, 5) + 0.8).abs() < 1e-12);
        assert!(dequantize(2, 5).abs() < 1e-12);
        assert!((dequantize(4, 5) - 0.8).abs() < 1e-12);
        // Ungrouped 7-level: -6/7 .. +6/7
        assert!((dequantize(0, 7) + 6.0 / 7.0).abs() < 1e-12);
        assert!(dequantize(3, 7).abs() < 1e-12);
        assert!((dequantize(6, 7) - 6.0 / 7.0).abs() < 1e-12);
    }

    #[test]
    fn synth_bank_produces_nonzero_clean_tone_for_subband_excitation() {
        let mut bank = SynthBank::new();
        let mut sb = [0.0f64; 32];
        sb[1] = 0.25;
        let mut all = Vec::new();
        for _ in 0..36 {
            let mut blk = [0i16; 32];
            bank.synthesize(&sb, &mut blk);
            all.extend_from_slice(&blk);
        }
        let peak = all.iter().map(|s| i32::from(*s).abs()).max().unwrap_or(0);
        assert!(peak > 1_000 && peak < 30_000, "unexpected tone peak {peak}");
    }

    #[test]
    fn resample_stereo_44100_to_22050_halves_length_and_preserves_dc() {
        let src: Vec<i16> = (0..200).flat_map(|_| [10_000i16, -6_000i16]).collect();
        let dst = resample_stereo(&src, 44_100, 22_050);
        assert_eq!(dst.len(), 200);
        assert_eq!(dst[0], 10_000);
        assert_eq!(dst[1], -6_000);
    }

    #[test]
    fn decode_rejects_non_mp2_garbage_and_mpeg2_id_zero() {
        assert!(decode(b"not mp2 audio at all").is_err());
        // MPEG-2 Layer II (`ID = 0`, second byte `0xF4`/`0xF5`) must not match MPEG-1 Layer II sync.
        let mut mpeg2_frame = vec![0u8; 576];
        mpeg2_frame[0] = 0xFF;
        mpeg2_frame[1] = 0xF5;
        mpeg2_frame[2] = 0xA4;
        mpeg2_frame[3] = 0xC0;
        assert!(decode(&mpeg2_frame).is_err());
    }

    #[test]
    fn iso_tables_window_sf_and_alloc_selection_match_spec() {
        assert_eq!(STEPS_CD_LOW[15], 32_767);
        assert!((SF_TABLE[0] - 2.0).abs() < 1e-12);
        assert!((SF_TABLE[3] - 1.0).abs() < 1e-12);
        assert!((SF_TABLE[6] - 0.5).abs() < 1e-12);
        assert_eq!(SF_TABLE[63], 0.0);

        assert!((SYNTH_WINDOW[256] - (75_038.0 / 65_536.0)).abs() < 1e-12);
        for n in 1..256 {
            let expected = if n % 64 == 0 {
                SYNTH_WINDOW[n]
            } else {
                -SYNTH_WINDOW[n]
            };
            assert!((SYNTH_WINDOW[512 - n] - expected).abs() < 1e-12);
        }

        assert_eq!(AllocTable::select(32, 1, 32_000), AllocTable::B2d);
        assert_eq!(AllocTable::select(48, 1, 44_100), AllocTable::B2c);
        assert_eq!(AllocTable::select(64, 1, 32_000), AllocTable::B2a);
        assert_eq!(AllocTable::select(112, 2, 44_100), AllocTable::B2a);
        assert_eq!(AllocTable::select(192, 1, 32_000), AllocTable::B2b);
        assert_eq!(AllocTable::select(192, 1, 48_000), AllocTable::B2a);
    }
}
