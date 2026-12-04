//! Tier 3 seeded deterministic protocol & fault simulation suite for
//! `tools/tv-wasm` (`PROG-007`, `PROG-012`, `PROG-019`, issue #473).
//!
//! Pure-`std` + workspace-only (`lego-legacy-core` oracle); zero external
//! crates and zero `.unwrap()` / `.expect()` (RULE-025).
//!
//! Environment controls:
//! - `LEGO_WASM_SIM_SEED`: decimal or `0x`-prefixed hex `u64` to replay 1 exact
//!   seed.
//! - `LEGO_WASM_SIM_SEEDS`: number of deterministic seeds to run when
//!   `LEGO_WASM_SIM_SEED` is unset (default: `50`).

use std::env;
use std::sync::Mutex;

use lego_legacy_core::control::cursor::CursorModel;
use lego_legacy_core::control::ws;
use lego_legacy_core::png as core_png;
use lego_tv_wasm::audio::{
    AudioDecoder, AudioError, DecodedAudio, AUDIO_FRAME_HEADER_LEN, FADE_IN_RAMP_SAMPLES,
    MAX_AUDIO_SAMPLE_RATE_HZ, MIN_AUDIO_SAMPLE_RATE_HZ,
};
use lego_tv_wasm::cursor::{cursor_overlay_visible, should_hide_os_cursor, stage_coords};
use lego_tv_wasm::video::{
    apply_bgra_xor_rle_to_rgba, parse_frame_header, ProcessOutcome, VideoDecoder, VideoError,
    FRAME_FLAG_HAS_POINTER, FRAME_KIND_PNG_KEYFRAME, FRAME_KIND_XOR_RLE_DELTA, POINTER_FLAG_BLANK,
    POINTER_FLAG_SHOWN,
};

/// Default PR seed count (`< 1s` under `--release`).
const DEFAULT_SIM_SEEDS: usize = 50;
/// Deterministic base seed used to derive multi-seed schedules.
const SCHEDULE_BASE_SEED: u64 = 0x4C45_474F_5741_534D;
/// Fixed seed for deterministic replay verification.
const REPLAY_CHECK_SEED: u64 = 0xA1B2_C3D4_E5F6_0718;
/// Distinct secondary seed for replay non-degeneracy verification.
const REPLAY_ALT_SEED: u64 = 0x1807_F6E5_D4C3_B2A1;

/// SplitMix64 Weyl increment constant.
const SPLITMIX_GAMMA: u64 = 0x9E37_79B9_7F4A_7C15;
/// SplitMix64 first avalanche multiplier.
const SPLITMIX_MUL_1: u64 = 0xBF58_476D_1CE4_E5B9;
/// SplitMix64 second avalanche multiplier.
const SPLITMIX_MUL_2: u64 = 0x94D0_49BB_1331_11EB;

/// 64-bit FNV-1a offset basis.
const FNV1A_OFFSET_BASIS: u64 = 0xCBF2_9CE4_8422_2325;
/// 64-bit FNV-1a prime.
const FNV1A_PRIME: u64 = 0x0100_0000_01B3;

/// Maximum framebuffer dimension supported by `VideoDecoder`.
const MAX_VIDEO_DIM: u32 = 4096;
/// Maximum PCM frames accepted in one `/api/audio` packet.
const MAX_AUDIO_FRAMES: usize = 96_000;
/// `i16 -> f32` full-scale divisor matching `tools/tv-wasm/src/audio.rs`.
const I16_TO_F32_SCALE: f32 = 1.0 / 32_768.0;
/// Maximum permitted float deviation against the pure audio reference oracle.
const AUDIO_ORACLE_EPSILON: f32 = 1e-6;
/// Number of clean XOR-RLE deltas applied in every video calm phase (`PROG-007`).
const VIDEO_CALM_DELTAS: usize = 8;
/// Number of video fault bursts per seed.
const VIDEO_FAULT_BURSTS: usize = 3;
/// Fault/mixed steps per video fault burst.
const VIDEO_STEPS_PER_BURST: usize = 18;
/// Number of audio fault/valid steps per seed.
const AUDIO_STEPS_PER_SEED: usize = 28;
/// Number of randomized `stage_coords` probe batches per seed.
const STAGE_RANDOM_BATCHES: usize = 16;

const SAMPLE_RATES: [u32; 7] = [11_025, 22_050, 32_000, 44_100, 48_000, 88_200, 96_000];
const AUDIO_FRAME_COUNTS: [usize; 7] = [0, 1, 17, 63, 64, 65, 1024];

/// Global mutex serializing `extern "C"` WASM ABI tests over `ENGINE`.
static ABI_TEST_LOCK: Mutex<()> = Mutex::new(());

// ---------------------------------------------------------------------------
// Hand-rolled SplitMix64 PRNG & FNV-1a trace digester
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct SimRng(u64);

impl SimRng {
    const fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(SPLITMIX_GAMMA);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(SPLITMIX_MUL_1);
        z = (z ^ (z >> 27)).wrapping_mul(SPLITMIX_MUL_2);
        z ^ (z >> 31)
    }

    fn next_u32(&mut self) -> u32 {
        (self.next_u64() >> 32) as u32
    }

    fn next_u16(&mut self) -> u16 {
        (self.next_u64() >> 48) as u16
    }

    fn next_u8(&mut self) -> u8 {
        (self.next_u64() >> 56) as u8
    }

    fn next_bool(&mut self) -> bool {
        (self.next_u64() & 1) != 0
    }

    fn gen_range_usize(&mut self, low: usize, high_exclusive: usize) -> usize {
        if high_exclusive <= low {
            return low;
        }
        let span = (high_exclusive - low) as u64;
        low + (self.next_u64() % span) as usize
    }

    fn gen_range_u32(&mut self, low: u32, high_exclusive: u32) -> u32 {
        if high_exclusive <= low {
            return low;
        }
        let span = u64::from(high_exclusive - low);
        low + (self.next_u64() % span) as u32
    }

    fn gen_range_i16(&mut self, low: i16, high_inclusive: i16) -> i16 {
        if high_inclusive <= low {
            return low;
        }
        let span = (i32::from(high_inclusive) - i32::from(low) + 1) as u64;
        (i32::from(low) + (self.next_u64() % span) as i32) as i16
    }

    fn next_f64_unit(&mut self) -> f64 {
        // 53-bit uniform mantissa in [0.0, 1.0).
        ((self.next_u64() >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
    }

    fn fill_bytes(&mut self, dst: &mut [u8]) {
        let mut idx = 0usize;
        while idx < dst.len() {
            let word = self.next_u64().to_le_bytes();
            let take = (dst.len() - idx).min(word.len());
            if let (Some(out_slice), Some(word_slice)) =
                (dst.get_mut(idx..idx + take), word.get(..take))
            {
                out_slice.copy_from_slice(word_slice);
            }
            idx += take;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Fnv1a64(u64);

impl Fnv1a64 {
    const fn new() -> Self {
        Self(FNV1A_OFFSET_BASIS)
    }

    fn write_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(FNV1A_PRIME);
        }
    }

    fn write_u8(&mut self, v: u8) {
        self.write_bytes(&[v]);
    }

    fn write_u32(&mut self, v: u32) {
        self.write_bytes(&v.to_le_bytes());
    }

    fn write_i32(&mut self, v: i32) {
        self.write_bytes(&v.to_le_bytes());
    }

    fn write_u64(&mut self, v: u64) {
        self.write_bytes(&v.to_le_bytes());
    }

    const fn finish(self) -> u64 {
        self.0
    }
}

// ---------------------------------------------------------------------------
// Machine-readable JSON summary (`PROG-012`) & env config (`PROG-075`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
struct SimSummary {
    seed: u64,
    video_steps: u64,
    video_faults: u64,
    video_recoveries: u64,
    audio_steps: u64,
    audio_faults: u64,
    stage_probes: u64,
    trace_digest: u64,
    ok: bool,
}

impl SimSummary {
    fn to_json(&self) -> String {
        format!(
            concat!(
                "{{\"seed\":{},\"video_steps\":{},\"video_faults\":{},",
                "\"video_recoveries\":{},\"audio_steps\":{},\"audio_faults\":{},",
                "\"stage_probes\":{},\"trace_digest\":\"0x{:016x}\",\"ok\":{}}}"
            ),
            self.seed,
            self.video_steps,
            self.video_faults,
            self.video_recoveries,
            self.audio_steps,
            self.audio_faults,
            self.stage_probes,
            self.trace_digest,
            self.ok
        )
    }

    fn to_error_json(&self, err: &str) -> String {
        let escaped = escape_json_str(err);
        format!(
            concat!(
                "{{\"seed\":{},\"video_steps\":{},\"video_faults\":{},",
                "\"video_recoveries\":{},\"audio_steps\":{},\"audio_faults\":{},",
                "\"stage_probes\":{},\"trace_digest\":\"0x{:016x}\",\"ok\":false,",
                "\"error\":\"{}\"}}"
            ),
            self.seed,
            self.video_steps,
            self.video_faults,
            self.video_recoveries,
            self.audio_steps,
            self.audio_faults,
            self.stage_probes,
            self.trace_digest,
            escaped
        )
    }
}

fn escape_json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

fn parse_seed_str(raw: &str) -> Result<u64, String> {
    let trimmed = raw.trim();
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        u64::from_str_radix(hex, 16)
            .map_err(|e| format!("invalid hex seed `{raw}` in LEGO_WASM_SIM_SEED: {e}"))
    } else {
        trimmed
            .parse::<u64>()
            .map_err(|e| format!("invalid decimal seed `{raw}` in LEGO_WASM_SIM_SEED: {e}"))
    }
}

fn load_seed_schedule() -> Result<Vec<u64>, String> {
    match env::var("LEGO_WASM_SIM_SEED") {
        Ok(raw_seed) => {
            let seed = parse_seed_str(&raw_seed)?;
            return Ok(vec![seed]);
        }
        Err(env::VarError::NotPresent) => {}
        Err(env::VarError::NotUnicode(_)) => {
            return Err("LEGO_WASM_SIM_SEED is not valid UTF-8".to_owned());
        }
    }

    let count = match env::var("LEGO_WASM_SIM_SEEDS") {
        Ok(raw_count) => {
            let parsed = raw_count.trim().parse::<usize>().map_err(|e| {
                format!("invalid integer `{raw_count}` in LEGO_WASM_SIM_SEEDS: {e}")
            })?;
            if parsed == 0 {
                return Err("LEGO_WASM_SIM_SEEDS must be >= 1".to_owned());
            }
            parsed
        }
        Err(env::VarError::NotPresent) => DEFAULT_SIM_SEEDS,
        Err(env::VarError::NotUnicode(_)) => {
            return Err("LEGO_WASM_SIM_SEEDS is not valid UTF-8".to_owned());
        }
    };

    let mut seeds = Vec::with_capacity(count);
    let fixed = [0u64, 1, u64::MAX, REPLAY_CHECK_SEED];
    for &s in &fixed {
        if seeds.len() >= count {
            break;
        }
        seeds.push(s);
    }
    let mut sched_rng = SimRng::new(SCHEDULE_BASE_SEED);
    while seeds.len() < count {
        seeds.push(sched_rng.next_u64());
    }
    Ok(seeds)
}

// ---------------------------------------------------------------------------
// Video protocol helpers & state snapshots (`PROG-019`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
struct VideoSnapshot {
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
    payload_len: usize,
    pending_width: u32,
    pending_height: u32,
    fps_x10: u32,
    kbps: u32,
    total_frames: u64,
}

impl VideoSnapshot {
    fn capture(dec: &VideoDecoder) -> Self {
        Self {
            framebuffer: dec.framebuffer().to_vec(),
            width: dec.width(),
            height: dec.height(),
            has_keyframe: dec.has_keyframe(),
            last_flip: dec.last_flip(),
            last_kind: dec.last_kind(),
            has_pointer: dec.has_pointer(),
            pointer_x: dec.pointer_x(),
            pointer_y: dec.pointer_y(),
            pointer_flags: dec.pointer_flags(),
            pointer_shown: dec.pointer_shown(),
            cursor_blank: dec.cursor_blank(),
            cursor_visible: dec.cursor_visible(),
            payload_len: dec.payload_len(),
            pending_width: dec.pending_width(),
            pending_height: dec.pending_height(),
            fps_x10: dec.fps_x10(),
            kbps: dec.kbps(),
            total_frames: dec.total_frames(),
        }
    }
}

fn bgra_to_rgba_opaque(bgra: &[u8]) -> Vec<u8> {
    let mut rgba = Vec::with_capacity(bgra.len());
    let (chunks, _) = bgra.as_chunks::<4>();
    for &[b, g, r, _] in chunks {
        rgba.extend_from_slice(&[r, g, b, 255]);
    }
    rgba
}

fn bgra_to_rgba_hostile_alpha(bgra: &[u8], rng: &mut SimRng) -> Vec<u8> {
    let mut rgba = Vec::with_capacity(bgra.len());
    let (chunks, _) = bgra.as_chunks::<4>();
    for &[b, g, r, _] in chunks {
        let hostile_alpha = rng.next_u8();
        rgba.extend_from_slice(&[r, g, b, hostile_alpha]);
    }
    rgba
}

#[derive(Clone, Copy)]
struct RawV2Meta {
    kind: u8,
    flip: u32,
    width: u16,
    height: u16,
    px: i16,
    py: i16,
    ptr_flags: u8,
}

fn build_raw_v2_frame(meta: RawV2Meta, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(ws::FRAME_HEADER_V2_LEN + payload.len());
    out.push((meta.kind & ws::FRAME_FLAG_KIND_MASK) | FRAME_FLAG_HAS_POINTER);
    out.extend_from_slice(&meta.flip.to_le_bytes());
    out.extend_from_slice(&meta.width.to_le_bytes());
    out.extend_from_slice(&meta.height.to_le_bytes());
    out.extend_from_slice(&meta.px.to_le_bytes());
    out.extend_from_slice(&meta.py.to_le_bytes());
    out.push(meta.ptr_flags);
    out.extend_from_slice(payload);
    out
}

/// Insert PackBits NOP (`0x80`) bytes at valid control boundaries so the stream
/// decodes identically to `encoded`.
fn inject_packbits_nops(encoded: &[u8], rng: &mut SimRng) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(encoded.len() + 8);
    if rng.next_bool() {
        out.push(128);
    }
    let mut src = 0usize;
    while let Some(&ctrl) = encoded.get(src) {
        if rng.gen_range_usize(0, 4) == 0 {
            out.push(128);
            if rng.next_bool() {
                out.push(128);
            }
        }
        src += 1;
        out.push(ctrl);
        if ctrl == 128 {
            continue;
        }
        if ctrl <= 127 {
            let count = usize::from(ctrl) + 1;
            let slice = encoded
                .get(src..src + count)
                .ok_or_else(|| "oracle PackBits literal run unexpectedly truncated".to_owned())?;
            out.extend_from_slice(slice);
            src += count;
        } else {
            let &val = encoded
                .get(src)
                .ok_or_else(|| "oracle PackBits repeat run unexpectedly truncated".to_owned())?;
            out.push(val);
            src += 1;
        }
    }
    if rng.next_bool() {
        out.push(128);
    }
    Ok(out)
}

/// Produce a next BGRA frame that exercises unaligned 1/2/3B edits, long `0x00`
/// runs, non-zero repeat runs, and full-frame transitions.
fn mutate_bgra_frame(prev: &[u8], rng: &mut SimRng, pattern_selector: usize) -> Vec<u8> {
    let mut next = prev.to_vec();
    let len = next.len();
    if len == 0 {
        return next;
    }

    match pattern_selector % 6 {
        0 => {
            // Identical frame: exercises pure long 0x00 repeat runs across the entire buffer.
        }
        1 => {
            // Unaligned 1-byte, 2-byte, and 3-byte edits across all mod-4 offsets.
            let edits = rng.gen_range_usize(1, 10);
            for _ in 0..edits {
                let start = rng.gen_range_usize(0, len);
                let span = rng.gen_range_usize(1, 4).min(len - start);
                for offset in 0..span {
                    if let Some(slot) = next.get_mut(start + offset) {
                        *slot ^= rng.next_u8().max(1);
                    }
                }
            }
        }
        2 => {
            // Non-zero constant XOR repeat run starting at an arbitrary (often unaligned) offset.
            let start = rng.gen_range_usize(0, len);
            let max_run = (len - start).min(260);
            let run_len = rng.gen_range_usize(3.min(max_run), max_run + 1);
            let xor_val = rng.next_u8().max(1);
            if let Some(slice) = next.get_mut(start..start + run_len) {
                for byte in slice {
                    *byte ^= xor_val;
                }
            }
        }
        3 => {
            // Mixed untouched 0x00 prefix/suffix with dense random literal span in the middle.
            let start = rng.gen_range_usize(0, len);
            let span = rng.gen_range_usize(1, (len - start).min(48) + 1);
            if let Some(slice) = next.get_mut(start..start + span) {
                for byte in slice {
                    *byte ^= rng.next_u8();
                }
            }
        }
        4 => {
            // Alternating identical bytes and distinct bytes (stresses literal/repeat transitions).
            let xor_a = rng.next_u8().max(1);
            let xor_b = rng.next_u8().max(1);
            for (idx, byte) in next.iter_mut().enumerate() {
                if (idx / 5) % 2 == 0 {
                    *byte ^= xor_a;
                } else if idx % 3 == 0 {
                    *byte ^= xor_b;
                }
            }
        }
        _ => {
            // Full random frame mutation.
            rng.fill_bytes(&mut next);
        }
    }
    next
}

fn choose_pointer_coords(rng: &mut SimRng) -> (i32, i32) {
    match rng.gen_range_usize(0, 8) {
        0 => (i32::from(i16::MIN), i32::from(i16::MIN)),
        1 => (i32::from(i16::MAX), i32::from(i16::MAX)),
        2 => (i32::from(i16::MIN), i32::from(i16::MAX)),
        3 => (i32::from(i16::MAX), i32::from(i16::MIN)),
        4 => (-1, 0),
        5 => (0, -1),
        6 => (-40_000, 40_000),
        _ => (
            i32::from(rng.gen_range_i16(i16::MIN, i16::MAX)),
            i32::from(rng.gen_range_i16(i16::MIN, i16::MAX)),
        ),
    }
}

fn choose_now_ms(rng: &mut SimRng, clock_ms: &mut f64, allow_hostile: bool) -> f64 {
    if allow_hostile && rng.gen_range_usize(0, 5) == 0 {
        return match rng.gen_range_usize(0, 8) {
            0 => f64::NAN,
            1 => f64::INFINITY,
            2 => f64::NEG_INFINITY,
            3 => -1.0,
            4 => -0.0,
            5 => 0.0,
            6 => (*clock_ms - 750.0).max(0.0),
            _ => f64::MAX,
        };
    }
    *clock_ms += 16.0 + (rng.next_u8() as f64) * 3.5;
    *clock_ms
}

fn verify_video_invariants(
    dec: &VideoDecoder,
    synced_expected_rgba: Option<&[u8]>,
    step_label: &str,
) -> Result<(), String> {
    let expected_overlay = CursorModel::overlay_visible(dec.pointer_shown(), dec.cursor_blank());
    if dec.cursor_visible() != expected_overlay {
        return Err(format!(
            "{step_label}: cursor_visible()={} disagrees with CursorModel::overlay_visible(shown={}, blank={})={expected_overlay}",
            dec.cursor_visible(),
            dec.pointer_shown(),
            dec.cursor_blank()
        ));
    }

    if dec.has_keyframe() {
        let w = dec.width();
        let h = dec.height();
        if w == 0 || h == 0 || w > MAX_VIDEO_DIM || h > MAX_VIDEO_DIM {
            return Err(format!(
                "{step_label}: has_keyframe with invalid dims {w}x{h}"
            ));
        }
        let expected_len = (w as usize)
            .checked_mul(h as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| format!("{step_label}: dimension byte length overflow"))?;
        let fb = dec.framebuffer();
        if fb.len() != expected_len {
            return Err(format!(
                "{step_label}: fb.len()={} != expected {expected_len} for {w}x{h}",
                fb.len()
            ));
        }
        for (px_idx, px) in fb.as_chunks::<4>().0.iter().enumerate() {
            if px[3] != 255 {
                return Err(format!(
                    "{step_label}: pixel {px_idx} has non-opaque alpha {} != 255",
                    px[3]
                ));
            }
        }
        if let Some(expected) = synced_expected_rgba {
            if fb != expected {
                return Err(format!(
                    "{step_label}: synced framebuffer mismatch (len={} vs {})",
                    fb.len(),
                    expected.len()
                ));
            }
        }
    }
    Ok(())
}

fn digest_video_state(digest: &mut Fnv1a64, tag: u8, dec: &VideoDecoder) {
    digest.write_u8(tag);
    digest.write_u8(u8::from(dec.has_keyframe()));
    digest.write_u32(dec.width());
    digest.write_u32(dec.height());
    digest.write_u32(dec.last_flip());
    digest.write_u8(dec.last_kind());
    digest.write_u8(u8::from(dec.has_pointer()));
    digest.write_i32(dec.pointer_x());
    digest.write_i32(dec.pointer_y());
    digest.write_u8(dec.pointer_flags());
    digest.write_u8(u8::from(dec.cursor_visible()));
    digest.write_u64(dec.total_frames());
    digest.write_bytes(dec.framebuffer());
}

struct VideoClock {
    clock_ms: f64,
    flip_counter: u32,
}

fn run_video_calm_phase(
    dec: &mut VideoDecoder,
    rng: &mut SimRng,
    digest: &mut Fnv1a64,
    summary: &mut SimSummary,
    clock: &mut VideoClock,
    dims: (u32, u32),
    phase_tag: &str,
) -> Result<Vec<u8>, String> {
    let (width, height) = dims;
    let byte_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| format!("{phase_tag}: calm phase dims overflow"))?;
    let mut oracle_bgra = vec![0u8; byte_len];
    rng.fill_bytes(&mut oracle_bgra);

    clock.flip_counter = clock.flip_counter.wrapping_add(1);
    let ptr = choose_pointer_coords(rng);
    let shown = rng.next_bool();
    let blank = rng.next_bool();
    let kf_png = core_png::encode(width, height, &oracle_bgra);
    let kf_wire = ws::encode_binary_frame_with_pointer_state(
        ws::FRAME_FLAG_PNG_KEYFRAME,
        u64::from(clock.flip_counter),
        width,
        height,
        ptr,
        shown,
        blank,
        &kf_png,
    );
    let now = choose_now_ms(rng, &mut clock.clock_ms, false);
    let outcome = dec
        .process_slice(&kf_wire, now)
        .map_err(|e| format!("{phase_tag}: calm keyframe failed: {e:?}"))?;
    summary.video_steps += 1;
    if outcome != (ProcessOutcome::Keyframe { width, height }) {
        return Err(format!(
            "{phase_tag}: expected Keyframe({width}x{height}), got {outcome:?}"
        ));
    }
    if !dec.has_keyframe() {
        return Err(format!(
            "{phase_tag}: synchronous PNG keyframe must set has_keyframe = true"
        ));
    }

    let expected_rgba = bgra_to_rgba_opaque(&oracle_bgra);
    verify_video_invariants(dec, Some(&expected_rgba), phase_tag)?;
    digest_video_state(digest, 0x10, dec);

    for delta_idx in 0..VIDEO_CALM_DELTAS {
        let next_bgra = mutate_bgra_frame(&oracle_bgra, rng, delta_idx);
        let raw_rle = ws::encode_xor_rle(&oracle_bgra, &next_bgra)
            .map_err(|e| format!("{phase_tag}: ws::encode_xor_rle failed: {e}"))?;
        let rle = if delta_idx % 3 == 2 {
            inject_packbits_nops(&raw_rle, rng)?
        } else {
            raw_rle
        };

        clock.flip_counter = clock.flip_counter.wrapping_add(1);
        let d_ptr = choose_pointer_coords(rng);
        let d_shown = (delta_idx & 1) != 0;
        let d_blank = (delta_idx & 2) != 0;

        let delta_wire = if delta_idx == 7 {
            // Exercise explicit raw v2 flags (including `!shown && blank`, byte 0x02).
            let raw_px = d_ptr.0.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
            let raw_py = d_ptr.1.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
            build_raw_v2_frame(
                RawV2Meta {
                    kind: FRAME_KIND_XOR_RLE_DELTA,
                    flip: clock.flip_counter,
                    width: width as u16,
                    height: height as u16,
                    px: raw_px,
                    py: raw_py,
                    ptr_flags: POINTER_FLAG_BLANK,
                },
                &rle,
            )
        } else {
            ws::encode_binary_frame_with_pointer_state(
                ws::FRAME_FLAG_XOR_RLE_DELTA,
                u64::from(clock.flip_counter),
                width,
                height,
                d_ptr,
                d_shown,
                d_blank,
                &rle,
            )
        };

        let ws_hdr = ws::decode_binary_frame(&delta_wire).ok_or_else(|| {
            format!("{phase_tag}: core ws::decode_binary_frame rejected calm delta")
        })?;
        let ws_oracle_bgra = ws::decode_xor_rle(&oracle_bgra, ws_hdr.payload).map_err(|e| {
            format!("{phase_tag}: core ws::decode_xor_rle rejected calm delta: {e}")
        })?;
        if ws_oracle_bgra != next_bgra {
            return Err(format!(
                "{phase_tag}: core ws::decode_xor_rle round-trip mismatch at delta {delta_idx}"
            ));
        }

        let d_now = choose_now_ms(rng, &mut clock.clock_ms, false);
        let d_outcome = dec
            .process_slice(&delta_wire, d_now)
            .map_err(|e| format!("{phase_tag}: calm delta {delta_idx} failed: {e:?}"))?;
        summary.video_steps += 1;
        if d_outcome != ProcessOutcome::DeltaApplied {
            return Err(format!(
                "{phase_tag}: expected DeltaApplied at calm delta {delta_idx}, got {d_outcome:?}"
            ));
        }
        if dec.cursor_visible() != ws_hdr.cursor_visible() {
            return Err(format!(
                "{phase_tag}: decoder cursor_visible()={} != ws oracle {} at delta {delta_idx}",
                dec.cursor_visible(),
                ws_hdr.cursor_visible()
            ));
        }
        if dec.last_flip() != clock.flip_counter {
            return Err(format!(
                "{phase_tag}: last_flip={} != expected {}",
                dec.last_flip(),
                clock.flip_counter
            ));
        }
        let clamped_x = d_ptr.0.clamp(i32::from(i16::MIN), i32::from(i16::MAX));
        let clamped_y = d_ptr.1.clamp(i32::from(i16::MIN), i32::from(i16::MAX));
        if dec.pointer_x() != clamped_x || dec.pointer_y() != clamped_y {
            return Err(format!(
                "{phase_tag}: pointer ({}, {}) != expected ({clamped_x}, {clamped_y})",
                dec.pointer_x(),
                dec.pointer_y()
            ));
        }

        oracle_bgra = next_bgra;
        let expected_rgba = bgra_to_rgba_opaque(&oracle_bgra);
        verify_video_invariants(dec, Some(&expected_rgba), phase_tag)?;
        digest_video_state(digest, 0x11, dec);
    }

    summary.video_recoveries += 1;
    Ok(oracle_bgra)
}

fn verify_video_boundary_dimensions(
    dec: &mut VideoDecoder,
    rng: &mut SimRng,
    digest: &mut Fnv1a64,
    summary: &mut SimSummary,
    clock_ms: &mut f64,
    flip_counter: &mut u32,
) -> Result<(), String> {
    // OOB dimensions must be rejected cleanly with unchanged state (`PROG-019`, `PROG-020`).
    let oob_dims: [(u16, u16); 9] = [
        (0, 0),
        (0, 1),
        (1, 0),
        (0, 480),
        (640, 0),
        (4097, 1),
        (1, 4097),
        (u16::MAX, 1),
        (1, u16::MAX),
    ];
    for (w, h) in oob_dims {
        let before = VideoSnapshot::capture(dec);
        let wire = ws::encode_binary_frame(
            ws::FRAME_FLAG_PNG_KEYFRAME,
            u64::from(*flip_counter),
            u32::from(w),
            u32::from(h),
            b"oob",
        );
        let err = dec.process_slice(&wire, *clock_ms);
        summary.video_steps += 1;
        summary.video_faults += 1;
        if err != Err(VideoError::InvalidDimensions) {
            return Err(format!(
                "OOB dims {w}x{h}: expected Err(InvalidDimensions), got {err:?}"
            ));
        }
        if VideoSnapshot::capture(dec) != before {
            return Err(format!("OOB dims {w}x{h} mutated decoder state"));
        }
        if dec
            .reserve_framebuffer(u32::from(w), u32::from(h))
            .is_some()
        {
            return Err(format!("reserve_framebuffer accepted OOB dims {w}x{h}"));
        }
        if dec.commit_keyframe(u32::from(w), u32::from(h)) != Err(VideoError::InvalidDimensions) {
            return Err(format!("commit_keyframe did not reject OOB dims {w}x{h}"));
        }
        if VideoSnapshot::capture(dec) != before {
            return Err(format!(
                "reserve/commit on OOB dims {w}x{h} mutated decoder state"
            ));
        }
        digest.write_u8(0x20);
        digest.write_u32(u32::from(w));
        digest.write_u32(u32::from(h));
    }

    // Valid extreme boundaries: 1x1, 4096x1, 1x4096.
    for (w, h) in [(1u32, 1u32), (4096, 1), (1, 4096)] {
        let byte_len = (w as usize) * (h as usize) * 4;
        let mut bgra1 = vec![0u8; byte_len];
        rng.fill_bytes(&mut bgra1);
        let bgra2 = mutate_bgra_frame(&bgra1, rng, 1);
        let rle = ws::encode_xor_rle(&bgra1, &bgra2)
            .map_err(|e| format!("boundary {w}x{h} ws::encode_xor_rle failed: {e}"))?;

        *flip_counter = flip_counter.wrapping_add(1);
        let kf_png = core_png::encode(w, h, &bgra1);
        let kf = ws::encode_binary_frame_with_pointer_state(
            ws::FRAME_FLAG_PNG_KEYFRAME,
            u64::from(*flip_counter),
            w,
            h,
            (0, 0),
            true,
            false,
            &kf_png,
        );
        let now = choose_now_ms(rng, clock_ms, false);
        let outcome = dec
            .process_slice(&kf, now)
            .map_err(|e| format!("boundary {w}x{h} kf failed: {e:?}"))?;
        summary.video_steps += 1;
        if outcome
            != (ProcessOutcome::Keyframe {
                width: w,
                height: h,
            })
        {
            return Err(format!(
                "boundary {w}x{h} kf expected Keyframe, got {outcome:?}"
            ));
        }
        verify_video_invariants(dec, Some(&bgra_to_rgba_opaque(&bgra1)), "boundary_dims_kf")?;

        *flip_counter = flip_counter.wrapping_add(1);
        let df = ws::encode_binary_frame(
            ws::FRAME_FLAG_XOR_RLE_DELTA,
            u64::from(*flip_counter),
            w,
            h,
            &rle,
        );
        let d_now = choose_now_ms(rng, clock_ms, false);
        let d_outcome = dec
            .process_slice(&df, d_now)
            .map_err(|e| format!("boundary {w}x{h} delta failed: {e:?}"))?;
        summary.video_steps += 1;
        if d_outcome != ProcessOutcome::DeltaApplied {
            return Err(format!(
                "boundary {w}x{h} delta expected DeltaApplied, got {d_outcome:?}"
            ));
        }
        let expected_rgba = bgra_to_rgba_opaque(&bgra2);
        verify_video_invariants(dec, Some(&expected_rgba), "boundary_dims")?;
        digest_video_state(digest, 0x21, dec);
    }

    Ok(())
}

fn build_malformed_rle(expected_len: usize, variant: usize, rng: &mut SimRng) -> Vec<u8> {
    match variant % 6 {
        0 => Vec::new(),           // empty payload -> under-length
        1 => vec![10, 0xAA, 0xBB], // truncated literal run
        2 => vec![255],            // truncated repeat run (missing val byte)
        3 => vec![128, 128, 128],  // NOP-only -> 0 decoded bytes
        4 => {
            // Under-length valid stream (decodes to expected_len - 1 bytes).
            let mut out = Vec::new();
            let mut rem = expected_len.saturating_sub(1);
            while rem > 0 {
                let take = rem.min(128);
                if take >= 2 {
                    out.push((257 - take) as u8);
                    out.push(0);
                } else {
                    out.push(0);
                    out.push(0);
                }
                rem -= take;
            }
            out
        }
        _ => {
            // Over-length stream (decodes to expected_len + extra bytes).
            let mut out = Vec::new();
            let target = expected_len + rng.gen_range_usize(1, 17);
            let mut rem = target;
            while rem > 0 {
                let take = rem.min(128);
                if take >= 2 {
                    out.push((257 - take) as u8);
                    out.push(rng.next_u8());
                } else {
                    out.push(0);
                    out.push(rng.next_u8());
                }
                rem -= take;
            }
            out
        }
    }
}

fn run_video_sim(
    rng: &mut SimRng,
    digest: &mut Fnv1a64,
    summary: &mut SimSummary,
) -> Result<(), String> {
    let mut dec = VideoDecoder::new();
    let mut clock = VideoClock {
        clock_ms: 100.0,
        flip_counter: rng.next_u32(),
    };

    verify_video_invariants(&dec, None, "video_init")?;
    verify_video_boundary_dimensions(
        &mut dec,
        rng,
        digest,
        summary,
        &mut clock.clock_ms,
        &mut clock.flip_counter,
    )?;

    // Also test direct `apply_bgra_xor_rle_to_rgba` FramebufferSizeMismatch on unaligned buffer.
    let mut bad_fb = [1u8, 2, 3];
    let fb_err = apply_bgra_xor_rle_to_rgba(&mut bad_fb, &[0, 0]);
    if fb_err != Err(VideoError::FramebufferSizeMismatch) || bad_fb != [1, 2, 3] {
        return Err(format!(
            "apply_bgra_xor_rle_to_rgba on 3B fb expected Err(FramebufferSizeMismatch), got {fb_err:?}"
        ));
    }

    let dim_pool: [(u32, u32); 6] = [(1, 1), (3, 5), (7, 4), (16, 12), (31, 19), (64, 48)];

    for burst in 0..VIDEO_FAULT_BURSTS {
        let (mut cur_w, mut cur_h) = dim_pool[rng.gen_range_usize(0, dim_pool.len())];
        let mut oracle_bgra = run_video_calm_phase(
            &mut dec,
            rng,
            digest,
            summary,
            &mut clock,
            (cur_w, cur_h),
            &format!("video_pre_burst_{burst}"),
        )?;
        let mut synced = true;

        for step in 0..VIDEO_STEPS_PER_BURST {
            let step_label = format!("video_burst_{burst}_step_{step}");
            let action = rng.gen_range_usize(0, 15);
            let now = choose_now_ms(rng, &mut clock.clock_ms, true);

            match action {
                // 0: Valid v1/v2 synchronous PNG keyframe, OR malformed/mismatched PNG fault injection.
                0 => {
                    let (nw, nh) = dim_pool[rng.gen_range_usize(0, dim_pool.len())];
                    let byte_len = (nw as usize) * (nh as usize) * 4;
                    let mut next_bgra = vec![0u8; byte_len];
                    rng.fill_bytes(&mut next_bgra);
                    let valid_png = core_png::encode(nw, nh, &next_bgra);

                    let use_v2 = rng.next_bool();
                    let flip = match rng.gen_range_usize(0, 3) {
                        0 => clock.flip_counter.wrapping_add(1),
                        1 => clock.flip_counter, // repeated flip
                        _ => clock.flip_counter.wrapping_sub(5), // out-of-order flip
                    };
                    clock.flip_counter = flip;

                    let png_fault_mode = rng.gen_range_usize(0, 4);
                    let (payload, expected_err): (Vec<u8>, Option<VideoError>) =
                        match png_fault_mode {
                            0 | 1 => (valid_png, None),
                            2 => {
                                // Bit-flipped or truncated PNG payload -> MalformedPng.
                                let mut corrupted = valid_png;
                                if rng.next_bool() && corrupted.len() > 16 {
                                    let cut = rng.gen_range_usize(0, corrupted.len() - 1);
                                    corrupted.truncate(cut);
                                } else if !corrupted.is_empty() {
                                    let idx = rng.gen_range_usize(0, corrupted.len());
                                    if let Some(slot) = corrupted.get_mut(idx) {
                                        *slot ^= 0xff;
                                    }
                                }
                                (corrupted, Some(VideoError::MalformedPng))
                            }
                            _ => {
                                // Valid PNG with dimensions that disagree with the WS header.
                                let (mw, mh) = if nw == 1 { (2, nh) } else { (1, nh) };
                                let wrong_png =
                                    core_png::encode(mw, mh, &vec![0x5Au8; (mw * mh * 4) as usize]);
                                (wrong_png, Some(VideoError::PngDimensionMismatch))
                            }
                        };

                    let wire = if use_v2 {
                        let ptr = choose_pointer_coords(rng);
                        let shown = rng.next_bool();
                        let blank = rng.next_bool();
                        if !shown && blank && rng.next_bool() {
                            build_raw_v2_frame(
                                RawV2Meta {
                                    kind: FRAME_KIND_PNG_KEYFRAME,
                                    flip,
                                    width: nw as u16,
                                    height: nh as u16,
                                    px: ptr.0.clamp(i32::from(i16::MIN), i32::from(i16::MAX))
                                        as i16,
                                    py: ptr.1.clamp(i32::from(i16::MIN), i32::from(i16::MAX))
                                        as i16,
                                    ptr_flags: POINTER_FLAG_BLANK,
                                },
                                &payload,
                            )
                        } else {
                            ws::encode_binary_frame_with_pointer_state(
                                ws::FRAME_FLAG_PNG_KEYFRAME,
                                u64::from(flip),
                                nw,
                                nh,
                                ptr,
                                shown,
                                blank,
                                &payload,
                            )
                        }
                    } else {
                        ws::encode_binary_frame(
                            ws::FRAME_FLAG_PNG_KEYFRAME,
                            u64::from(flip),
                            nw,
                            nh,
                            &payload,
                        )
                    };

                    let before_fb = dec.framebuffer().to_vec();
                    let res = dec.process_slice(&wire, now);
                    summary.video_steps += 1;

                    if let Some(exp_err) = expected_err {
                        summary.video_faults += 1;
                        if res != Err(exp_err) {
                            return Err(format!(
                                "{step_label}: faulted PNG keyframe expected {exp_err:?}, got {res:?}"
                            ));
                        }
                        if dec.has_keyframe() {
                            return Err(format!(
                                "{step_label}: faulted PNG keyframe left has_keyframe = true"
                            ));
                        }
                        if dec.framebuffer() != before_fb.as_slice() {
                            return Err(format!(
                                "{step_label}: faulted PNG keyframe mutated framebuffer"
                            ));
                        }
                        synced = false;
                    } else {
                        let outcome =
                            res.map_err(|e| format!("{step_label}: valid keyframe failed: {e:?}"))?;
                        if outcome
                            != (ProcessOutcome::Keyframe {
                                width: nw,
                                height: nh,
                            })
                        {
                            return Err(format!("{step_label}: unexpected outcome {outcome:?}"));
                        }
                        if !dec.has_keyframe() {
                            return Err(format!(
                                "{step_label}: synchronous keyframe did not set has_keyframe"
                            ));
                        }
                        if !use_v2
                            && (dec.has_pointer() || dec.pointer_shown() || dec.cursor_blank())
                        {
                            return Err(format!(
                                "{step_label}: v1 keyframe left stale pointer flags (has={}, shown={}, blank={})",
                                dec.has_pointer(),
                                dec.pointer_shown(),
                                dec.cursor_blank()
                            ));
                        }
                        cur_w = nw;
                        cur_h = nh;
                        oracle_bgra = next_bgra;
                        synced = true;
                    }
                }

                // 1: Valid v1 or v2 delta against current oracle.
                1 => {
                    let next_bgra = mutate_bgra_frame(&oracle_bgra, rng, step);
                    let raw_rle = ws::encode_xor_rle(&oracle_bgra, &next_bgra)
                        .map_err(|e| format!("{step_label}: ws::encode_xor_rle: {e}"))?;
                    let rle = if rng.next_bool() {
                        inject_packbits_nops(&raw_rle, rng)?
                    } else {
                        raw_rle
                    };
                    let flip = match rng.gen_range_usize(0, 4) {
                        0 => clock.flip_counter.wrapping_add(1),
                        1 => clock.flip_counter,
                        2 => clock.flip_counter.wrapping_sub(1),
                        _ => u32::MAX,
                    };
                    clock.flip_counter = flip;
                    let use_v2 = rng.next_bool();
                    let wire = if use_v2 {
                        ws::encode_binary_frame_with_pointer_state(
                            ws::FRAME_FLAG_XOR_RLE_DELTA,
                            u64::from(flip),
                            cur_w,
                            cur_h,
                            choose_pointer_coords(rng),
                            rng.next_bool(),
                            rng.next_bool(),
                            &rle,
                        )
                    } else {
                        ws::encode_binary_frame(
                            ws::FRAME_FLAG_XOR_RLE_DELTA,
                            u64::from(flip),
                            cur_w,
                            cur_h,
                            &rle,
                        )
                    };

                    let before = VideoSnapshot::capture(&dec);
                    let outcome = dec
                        .process_slice(&wire, now)
                        .map_err(|e| format!("{step_label}: valid delta failed: {e:?}"))?;
                    summary.video_steps += 1;

                    if !before.has_keyframe || before.width != cur_w || before.height != cur_h {
                        if outcome != ProcessOutcome::NeedsKeyframe {
                            return Err(format!(
                                "{step_label}: expected NeedsKeyframe, got {outcome:?}"
                            ));
                        }
                        if VideoSnapshot::capture(&dec) != before {
                            return Err(format!(
                                "{step_label}: NeedsKeyframe mutated decoder state"
                            ));
                        }
                    } else {
                        if outcome != ProcessOutcome::DeltaApplied {
                            return Err(format!(
                                "{step_label}: expected DeltaApplied, got {outcome:?}"
                            ));
                        }
                        if synced {
                            oracle_bgra = next_bgra;
                        }
                    }
                }

                // 2: Dropped delta (oracle advances without delivering packet; next delta desyncs).
                2 => {
                    let dropped_bgra = mutate_bgra_frame(&oracle_bgra, rng, step + 1);
                    let next_bgra = mutate_bgra_frame(&dropped_bgra, rng, step + 2);
                    let rle = ws::encode_xor_rle(&dropped_bgra, &next_bgra)
                        .map_err(|e| format!("{step_label}: dropped-delta rle: {e}"))?;
                    clock.flip_counter = clock.flip_counter.wrapping_add(2);
                    let wire = ws::encode_binary_frame_with_pointer_state(
                        ws::FRAME_FLAG_XOR_RLE_DELTA,
                        u64::from(clock.flip_counter),
                        cur_w,
                        cur_h,
                        choose_pointer_coords(rng),
                        true,
                        false,
                        &rle,
                    );
                    let before = VideoSnapshot::capture(&dec);
                    let outcome = dec
                        .process_slice(&wire, now)
                        .map_err(|e| format!("{step_label}: post-drop delta erred: {e:?}"))?;
                    summary.video_steps += 1;
                    summary.video_faults += 1;
                    if !before.has_keyframe || before.width != cur_w || before.height != cur_h {
                        if outcome != ProcessOutcome::NeedsKeyframe
                            || VideoSnapshot::capture(&dec) != before
                        {
                            return Err(format!(
                                "{step_label}: post-drop NeedsKeyframe invariant failed"
                            ));
                        }
                    } else if outcome != ProcessOutcome::DeltaApplied {
                        return Err(format!(
                            "{step_label}: post-drop valid-length delta expected DeltaApplied, got {outcome:?}"
                        ));
                    } else {
                        // Framebuffer XORed against stale base -> unsynced until calm keyframe.
                        synced = false;
                    }
                }

                // 3: Truncated v1 header (0..9 bytes).
                3 => {
                    let trunc_len = rng.gen_range_usize(0, ws::FRAME_HEADER_LEN);
                    let mut buf = vec![0u8; trunc_len];
                    rng.fill_bytes(&mut buf);
                    let before = VideoSnapshot::capture(&dec);
                    let res = dec.process_slice(&buf, now);
                    summary.video_steps += 1;
                    summary.video_faults += 1;
                    if res != Err(VideoError::TruncatedHeader) {
                        return Err(format!(
                            "{step_label}: truncated v1 ({trunc_len}B) expected TruncatedHeader, got {res:?}"
                        ));
                    }
                    if VideoSnapshot::capture(&dec) != before {
                        return Err(format!("{step_label}: truncated v1 mutated state"));
                    }
                }

                // 4: Truncated v2 header (9..14 bytes with HAS_POINTER set, valid kind & dims).
                4 => {
                    let trunc_len =
                        rng.gen_range_usize(ws::FRAME_HEADER_LEN, ws::FRAME_HEADER_V2_LEN);
                    let mut wire = build_raw_v2_frame(
                        RawV2Meta {
                            kind: if rng.next_bool() {
                                FRAME_KIND_PNG_KEYFRAME
                            } else {
                                FRAME_KIND_XOR_RLE_DELTA
                            },
                            flip: clock.flip_counter,
                            width: cur_w as u16,
                            height: cur_h as u16,
                            px: 10,
                            py: 20,
                            ptr_flags: POINTER_FLAG_SHOWN,
                        },
                        &[],
                    );
                    wire.truncate(trunc_len);
                    let before = VideoSnapshot::capture(&dec);
                    let res = dec.process_slice(&wire, now);
                    summary.video_steps += 1;
                    summary.video_faults += 1;
                    if res != Err(VideoError::TruncatedHeader) {
                        return Err(format!(
                            "{step_label}: truncated v2 ({trunc_len}B) expected TruncatedHeader, got {res:?}"
                        ));
                    }
                    if VideoSnapshot::capture(&dec) != before {
                        return Err(format!("{step_label}: truncated v2 mutated state"));
                    }
                }

                // 5: `input_len > reserved` passed to `process_input`.
                5 => {
                    // `process_slice` sets `input.len()` to the slice length; `reserve_input`
                    // only grows. Ensure `oversized` strictly exceeds `input.len()` even right
                    // after a 4096x1 frame (~16 KiB).
                    let reserved_len = rng.gen_range_usize(0, 16);
                    let _ptr = dec.reserve_input(reserved_len);
                    let before = VideoSnapshot::capture(&dec);
                    let oversized =
                        (MAX_VIDEO_DIM as usize) * 8 + 1024 + rng.gen_range_usize(1, 256);
                    let res = dec.process_input(oversized, now);
                    summary.video_steps += 1;
                    summary.video_faults += 1;
                    if res != Err(VideoError::TruncatedHeader) {
                        return Err(format!(
                            "{step_label}: input_len>{reserved_len} expected TruncatedHeader, got {res:?}"
                        ));
                    }
                    if VideoSnapshot::capture(&dec) != before {
                        return Err(format!("{step_label}: input_len>reserved mutated state"));
                    }
                }

                // 6: Unknown frame kind (2..=15), with or without HAS_POINTER.
                6 => {
                    let bad_kind = rng.gen_range_u32(2, 16) as u8;
                    let flags = bad_kind
                        | if rng.next_bool() {
                            FRAME_FLAG_HAS_POINTER
                        } else {
                            0
                        };
                    let wire = ws::encode_binary_frame(
                        flags,
                        u64::from(clock.flip_counter),
                        cur_w,
                        cur_h,
                        &[0u8; 16],
                    );
                    let before = VideoSnapshot::capture(&dec);
                    let res = dec.process_slice(&wire, now);
                    summary.video_steps += 1;
                    summary.video_faults += 1;
                    if res != Err(VideoError::UnknownFrameKind) {
                        return Err(format!(
                            "{step_label}: unknown kind {bad_kind} expected UnknownFrameKind, got {res:?}"
                        ));
                    }
                    if VideoSnapshot::capture(&dec) != before {
                        return Err(format!("{step_label}: unknown kind mutated state"));
                    }
                }

                // 7: OOB dimensions inside frame header.
                7 => {
                    let (bw, bh): (u16, u16) = match rng.gen_range_usize(0, 6) {
                        0 => (0, cur_h as u16),
                        1 => (cur_w as u16, 0),
                        2 => (4097, 1),
                        3 => (1, 4097),
                        4 => (u16::MAX, cur_h as u16),
                        _ => (cur_w as u16, u16::MAX),
                    };
                    let kind = if rng.next_bool() {
                        ws::FRAME_FLAG_PNG_KEYFRAME
                    } else {
                        ws::FRAME_FLAG_XOR_RLE_DELTA
                    };
                    let wire = ws::encode_binary_frame(
                        kind,
                        u64::from(clock.flip_counter),
                        u32::from(bw),
                        u32::from(bh),
                        &[0u8; 16],
                    );
                    let before = VideoSnapshot::capture(&dec);
                    let res = dec.process_slice(&wire, now);
                    summary.video_steps += 1;
                    summary.video_faults += 1;
                    if res != Err(VideoError::InvalidDimensions) {
                        return Err(format!(
                            "{step_label}: OOB header dims {bw}x{bh} expected InvalidDimensions, got {res:?}"
                        ));
                    }
                    if VideoSnapshot::capture(&dec) != before {
                        return Err(format!("{step_label}: OOB header dims mutated state"));
                    }
                }

                // 8: Deterministic malformed RLE (truncated / under-length / over-length / NOP-only).
                8 => {
                    let expected_len = (cur_w as usize) * (cur_h as usize) * 4;
                    let bad_rle = build_malformed_rle(expected_len, step, rng);
                    let wire = ws::encode_binary_frame_with_pointer_state(
                        ws::FRAME_FLAG_XOR_RLE_DELTA,
                        u64::from(clock.flip_counter.wrapping_add(1)),
                        cur_w,
                        cur_h,
                        (12, 34),
                        true,
                        true,
                        &bad_rle,
                    );
                    let before = VideoSnapshot::capture(&dec);
                    let res = dec.process_slice(&wire, now);
                    summary.video_steps += 1;
                    summary.video_faults += 1;
                    if before.has_keyframe && before.width == cur_w && before.height == cur_h {
                        if res != Err(VideoError::MalformedDelta) {
                            return Err(format!(
                                "{step_label}: malformed RLE expected MalformedDelta, got {res:?}"
                            ));
                        }
                    } else if res != Ok(ProcessOutcome::NeedsKeyframe) {
                        return Err(format!(
                            "{step_label}: malformed RLE without matching keyframe expected NeedsKeyframe, got {res:?}"
                        ));
                    }
                    if VideoSnapshot::capture(&dec) != before {
                        return Err(format!("{step_label}: malformed RLE mutated state"));
                    }
                }

                // 9: Random byte-corrupted RLE cross-checked against `ws::decode_xor_rle` oracle.
                9 => {
                    let raw_len = rng.gen_range_usize(0, 64);
                    let mut random_rle = vec![0u8; raw_len];
                    rng.fill_bytes(&mut random_rle);
                    let wire = ws::encode_binary_frame(
                        ws::FRAME_FLAG_XOR_RLE_DELTA,
                        u64::from(clock.flip_counter.wrapping_add(1)),
                        cur_w,
                        cur_h,
                        &random_rle,
                    );
                    let before = VideoSnapshot::capture(&dec);
                    let res = dec.process_slice(&wire, now);
                    summary.video_steps += 1;
                    summary.video_faults += 1;

                    if before.has_keyframe && before.width == cur_w && before.height == cur_h {
                        let oracle_res = ws::decode_xor_rle(&oracle_bgra, &random_rle);
                        match (res, oracle_res) {
                            (Err(VideoError::MalformedDelta), Err(_)) => {
                                if VideoSnapshot::capture(&dec) != before {
                                    return Err(format!(
                                        "{step_label}: random malformed RLE mutated state"
                                    ));
                                }
                            }
                            (Ok(ProcessOutcome::DeltaApplied), Ok(next_bgra)) => {
                                if synced {
                                    oracle_bgra = next_bgra;
                                }
                            }
                            (got, exp) => {
                                return Err(format!(
                                    "{step_label}: random RLE oracle disagreement: decoder={got:?}, ws_oracle_ok={}",
                                    exp.is_ok()
                                ));
                            }
                        }
                    } else if res != Ok(ProcessOutcome::NeedsKeyframe)
                        || VideoSnapshot::capture(&dec) != before
                    {
                        return Err(format!(
                            "{step_label}: random RLE without keyframe violated NeedsKeyframe"
                        ));
                    }
                }

                // 10: Dimension-changing delta -> NeedsKeyframe + unchanged framebuffer.
                10 => {
                    let (other_w, other_h) = if cur_w == 64 { (16, 12) } else { (64, 48) };
                    let wire = ws::encode_binary_frame_with_pointer_state(
                        ws::FRAME_FLAG_XOR_RLE_DELTA,
                        u64::from(clock.flip_counter.wrapping_add(1)),
                        other_w,
                        other_h,
                        (5, 5),
                        true,
                        true,
                        &[0, 0],
                    );
                    let before = VideoSnapshot::capture(&dec);
                    let res = dec.process_slice(&wire, now);
                    summary.video_steps += 1;
                    summary.video_faults += 1;
                    if res != Ok(ProcessOutcome::NeedsKeyframe) {
                        return Err(format!(
                            "{step_label}: dimension-changing delta expected NeedsKeyframe, got {res:?}"
                        ));
                    }
                    if VideoSnapshot::capture(&dec) != before {
                        return Err(format!(
                            "{step_label}: dimension-changing delta mutated decoder state"
                        ));
                    }
                }

                // 11: Mismatched `reserve_framebuffer` / `commit_keyframe`.
                11 => {
                    let (rw, rh) = (4u32, 4u32);
                    let ptr = dec.reserve_framebuffer(rw, rh);
                    summary.video_steps += 1;
                    summary.video_faults += 1;
                    if ptr.is_none() {
                        return Err(format!(
                            "{step_label}: reserve_framebuffer(4, 4) returned None"
                        ));
                    }
                    if dec.has_keyframe() {
                        return Err(format!(
                            "{step_label}: reserve_framebuffer failed to clear has_keyframe"
                        ));
                    }
                    synced = false;

                    let before = VideoSnapshot::capture(&dec);
                    let commit_err = dec.commit_keyframe(5, 4);
                    if commit_err != Err(VideoError::FramebufferSizeMismatch) {
                        return Err(format!(
                            "{step_label}: mismatched commit_keyframe(5,4) expected FramebufferSizeMismatch, got {commit_err:?}"
                        ));
                    }
                    if VideoSnapshot::capture(&dec) != before {
                        return Err(format!(
                            "{step_label}: mismatched commit_keyframe mutated state"
                        ));
                    }

                    // Also check commit_keyframe_rgba with wrong slice length.
                    let wrong_len = vec![0u8; 12];
                    let rgba_err = dec.commit_keyframe_rgba(4, 4, &wrong_len);
                    if rgba_err != Err(VideoError::FramebufferSizeMismatch) {
                        return Err(format!(
                            "{step_label}: commit_keyframe_rgba wrong len expected FramebufferSizeMismatch, got {rgba_err:?}"
                        ));
                    }
                    if dec.has_keyframe() {
                        return Err(format!(
                            "{step_label}: failed commit_keyframe_rgba set has_keyframe"
                        ));
                    }
                }

                // 12: `video.reset()` followed by a delta -> NeedsKeyframe + unchanged fb.
                12 => {
                    dec.reset();
                    summary.video_steps += 1;
                    summary.video_faults += 1;
                    synced = false;
                    if dec.has_keyframe()
                        || dec.has_pointer()
                        || dec.pointer_x() != 0
                        || dec.pointer_y() != 0
                        || dec.pointer_flags() != 0
                        || dec.pointer_shown()
                        || dec.cursor_blank()
                        || !dec.cursor_visible()
                        || dec.payload_len() != 0
                        || dec.pending_width() != 0
                        || dec.pending_height() != 0
                        || dec.fps_x10() != 0
                        || dec.kbps() != 0
                    {
                        return Err(format!(
                            "{step_label}: reset() did not clear sync, pointer, and telemetry fields"
                        ));
                    }
                    let before = VideoSnapshot::capture(&dec);
                    let wire = ws::encode_binary_frame(
                        ws::FRAME_FLAG_XOR_RLE_DELTA,
                        u64::from(clock.flip_counter.wrapping_add(1)),
                        cur_w,
                        cur_h,
                        &[0, 0],
                    );
                    let res = dec.process_slice(&wire, now);
                    if res != Ok(ProcessOutcome::NeedsKeyframe) {
                        return Err(format!(
                            "{step_label}: delta after reset expected NeedsKeyframe, got {res:?}"
                        ));
                    }
                    if VideoSnapshot::capture(&dec) != before {
                        return Err(format!("{step_label}: delta after reset mutated state"));
                    }
                }

                // 13: Parse-header parity check against `core::control::ws::decode_binary_frame`.
                13 => {
                    let use_v2 = rng.next_bool();
                    let kind = if rng.next_bool() {
                        ws::FRAME_FLAG_PNG_KEYFRAME
                    } else {
                        ws::FRAME_FLAG_XOR_RLE_DELTA
                    };
                    let ptr = choose_pointer_coords(rng);
                    let shown = rng.next_bool();
                    let blank = rng.next_bool();
                    let payload = [0x11u8, 0x22, 0x33, 0x44, 0x55];
                    let wire = if use_v2 {
                        ws::encode_binary_frame_with_pointer_state(
                            kind,
                            u64::from(clock.flip_counter),
                            cur_w,
                            cur_h,
                            ptr,
                            shown,
                            blank,
                            &payload,
                        )
                    } else {
                        ws::encode_binary_frame(
                            kind,
                            u64::from(clock.flip_counter),
                            cur_w,
                            cur_h,
                            &payload,
                        )
                    };
                    let wasm_hdr = parse_frame_header(&wire)
                        .map_err(|e| format!("{step_label}: parse_frame_header failed: {e:?}"))?;
                    let core_hdr = ws::decode_binary_frame(&wire).ok_or_else(|| {
                        format!("{step_label}: core ws::decode_binary_frame returned None")
                    })?;
                    summary.video_steps += 1;
                    if wasm_hdr.kind != core_hdr.kind
                        || wasm_hdr.flip != core_hdr.flip
                        || wasm_hdr.width != core_hdr.width
                        || wasm_hdr.height != core_hdr.height
                        || wasm_hdr.cursor_visible != core_hdr.cursor_visible()
                        || wasm_hdr.payload_len != core_hdr.payload.len()
                    {
                        return Err(format!(
                            "{step_label}: header parity mismatch wasm={wasm_hdr:?} core={core_hdr:?}"
                        ));
                    }
                }

                // 14: V2 -> V1 transition with hostile `now_ms` & standalone `decode_png_raw` fuzzing.
                _ => {
                    let v1_png = core_png::encode(cur_w, cur_h, &oracle_bgra);
                    let wire = ws::encode_binary_frame(
                        ws::FRAME_FLAG_PNG_KEYFRAME,
                        u64::from(clock.flip_counter.wrapping_add(1)),
                        cur_w,
                        cur_h,
                        &v1_png,
                    );
                    let hostile_now = match step % 4 {
                        0 => f64::NAN,
                        1 => f64::INFINITY,
                        2 => f64::NEG_INFINITY,
                        _ => -42.5,
                    };
                    let res = dec.process_slice(&wire, hostile_now);
                    summary.video_steps += 1;
                    summary.video_faults += 1;
                    if res
                        != Ok(ProcessOutcome::Keyframe {
                            width: cur_w,
                            height: cur_h,
                        })
                    {
                        return Err(format!(
                            "{step_label}: v1 keyframe with hostile now_ms={hostile_now} got {res:?}"
                        ));
                    }
                    if rng.next_bool() {
                        // Valid standalone PNG decode via `decode_png_raw_slice`.
                        let raw_dims = dec.decode_png_raw_slice(&v1_png).map_err(|e| {
                            format!("{step_label}: decode_png_raw_slice failed: {e:?}")
                        })?;
                        if raw_dims != (cur_w, cur_h)
                            || !dec.has_keyframe()
                            || dec.has_pointer()
                            || dec.pointer_shown()
                            || dec.cursor_blank()
                            || !dec.cursor_visible()
                        {
                            return Err(format!(
                                "{step_label}: decode_png_raw_slice returned {raw_dims:?} or left stale pointer state"
                            ));
                        }
                        synced = true;
                    } else {
                        // Fuzz standalone PNG decoder with random bytes -> never panics, clears has_keyframe.
                        let fuzz_len = rng.gen_range_usize(0, 64);
                        let mut junk = vec![0u8; fuzz_len];
                        rng.fill_bytes(&mut junk);
                        let before_fb = dec.framebuffer().to_vec();
                        let fuzz_res = dec.decode_png_raw_slice(&junk);
                        if fuzz_res.is_ok() || dec.has_keyframe() {
                            return Err(format!(
                                "{step_label}: random junk unexpectedly decoded as PNG: {fuzz_res:?}"
                            ));
                        }
                        if dec.framebuffer() != before_fb.as_slice() {
                            return Err(format!(
                                "{step_label}: failed decode_png_raw_slice mutated framebuffer"
                            ));
                        }
                        synced = false;
                    }
                }
            }

            let expected_opt = if synced {
                Some(bgra_to_rgba_opaque(&oracle_bgra))
            } else {
                None
            };
            verify_video_invariants(&dec, expected_opt.as_deref(), &step_label)?;
            digest_video_state(digest, 0x30 + (action as u8), &dec);
        }

        // Calm phase recovery after every fault burst (`PROG-007`).
        let (rec_w, rec_h) = dim_pool[(burst + 2) % dim_pool.len()];
        let _ = run_video_calm_phase(
            &mut dec,
            rng,
            digest,
            summary,
            &mut clock,
            (rec_w, rec_h),
            &format!("video_post_burst_{burst}"),
        )?;
    }

    // Final end-of-seed calm phase at a deterministic non-trivial size.
    let _ = run_video_calm_phase(
        &mut dec,
        rng,
        digest,
        summary,
        &mut clock,
        (24, 18),
        "video_seed_end_calm",
    )?;

    Ok(())
}

// ---------------------------------------------------------------------------
// Audio protocol & fade-in reference oracle (`PROG-007`, `PROG-019`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
struct AudioSnapshot {
    left: Vec<f32>,
    right: Vec<f32>,
    last_frames: usize,
    sample_rate_hz: u32,
    last_seq: u32,
    discontinuity: bool,
    total_frames: u64,
}

impl AudioSnapshot {
    fn capture(dec: &AudioDecoder) -> Self {
        Self {
            left: dec.left().to_vec(),
            right: dec.right().to_vec(),
            last_frames: dec.last_frames(),
            sample_rate_hz: dec.sample_rate_hz(),
            last_seq: dec.last_seq(),
            discontinuity: dec.discontinuity(),
            total_frames: dec.total_frames(),
        }
    }
}

#[derive(Clone, Debug)]
struct AudioOracle {
    last_seq: Option<u32>,
    sample_rate_hz: u32,
    needs_fade_in: bool,
    total_frames: u64,
}

impl AudioOracle {
    const fn new() -> Self {
        Self {
            last_seq: None,
            sample_rate_hz: 22_050,
            needs_fade_in: true,
            total_frames: 0,
        }
    }

    fn reset(&mut self) {
        self.last_seq = None;
        self.needs_fade_in = true;
    }

    fn apply(
        &mut self,
        seq: u32,
        sample_rate_hz: u32,
        interleaved: &[i16],
    ) -> (DecodedAudio, Vec<f32>, Vec<f32>) {
        let frames = interleaved.len() / 2;
        let seq_or_rate_gap = match self.last_seq {
            None => true,
            Some(prev) => seq != prev.wrapping_add(1) || sample_rate_hz != self.sample_rate_hz,
        };
        let discontinuity = seq_or_rate_gap || self.needs_fade_in;
        let ramp_len = if discontinuity {
            FADE_IN_RAMP_SAMPLES.min(frames)
        } else {
            0
        };
        let mut left = Vec::with_capacity(frames);
        let mut right = Vec::with_capacity(frames);
        for frame_idx in 0..frames {
            let l_i16 = interleaved.get(frame_idx * 2).copied().unwrap_or(0);
            let r_i16 = interleaved.get(frame_idx * 2 + 1).copied().unwrap_or(0);
            let gain = if frame_idx < ramp_len {
                ((frame_idx + 1) as f32) / (ramp_len as f32)
            } else {
                1.0
            };
            left.push(f32::from(l_i16) * I16_TO_F32_SCALE * gain);
            right.push(f32::from(r_i16) * I16_TO_F32_SCALE * gain);
        }
        self.last_seq = Some(seq);
        self.sample_rate_hz = sample_rate_hz;
        self.needs_fade_in = discontinuity && frames == 0;
        self.total_frames = self.total_frames.saturating_add(frames as u64);
        (
            DecodedAudio {
                seq,
                sample_rate_hz,
                frames,
                discontinuity,
            },
            left,
            right,
        )
    }
}

fn gen_interleaved_pcm(frames: usize, rng: &mut SimRng) -> Vec<i16> {
    let mut out = Vec::with_capacity(frames * 2);
    for idx in 0..frames {
        let (l, r) = match idx % 8 {
            0 => (i16::MIN, i16::MAX),
            1 => (i16::MAX, i16::MIN),
            2 => (0, 0),
            3 => (16_384, -16_384),
            _ => (rng.next_u16() as i16, rng.next_u16() as i16),
        };
        out.push(l);
        out.push(r);
    }
    out
}

struct AudioPacket<'a> {
    seq: u32,
    sample_rate_hz: u32,
    samples: &'a [i16],
}

fn verify_audio_valid_packet(
    dec: &mut AudioDecoder,
    oracle: &mut AudioOracle,
    pkt: AudioPacket<'_>,
    digest: &mut Fnv1a64,
    summary: &mut SimSummary,
    label: &str,
) -> Result<(), String> {
    let AudioPacket {
        seq,
        sample_rate_hz,
        samples,
    } = pkt;
    let wire = ws::encode_audio_frame(u64::from(seq), sample_rate_hz, samples);

    // Cross-check wire packet with `core::control::ws::decode_audio_frame`.
    let (core_seq, core_rate, core_pcm) = ws::decode_audio_frame(&wire)
        .ok_or_else(|| format!("{label}: core ws::decode_audio_frame rejected valid packet"))?;
    if core_seq != seq || core_rate != sample_rate_hz || core_pcm.len() != samples.len() * 2 {
        return Err(format!(
            "{label}: core ws::decode_audio_frame mismatch ({core_seq}, {core_rate}, {})",
            core_pcm.len()
        ));
    }

    let decoded = dec
        .decode_slice(&wire)
        .map_err(|e| format!("{label}: AudioDecoder rejected valid packet: {e:?}"))?;
    summary.audio_steps += 1;

    let (expected_meta, expected_left, expected_right) = oracle.apply(seq, sample_rate_hz, samples);
    if decoded != expected_meta {
        return Err(format!(
            "{label}: DecodedAudio mismatch got={decoded:?} expected={expected_meta:?}"
        ));
    }
    if dec.last_seq() != seq
        || dec.sample_rate_hz() != sample_rate_hz
        || dec.last_frames() != expected_meta.frames
        || dec.discontinuity() != expected_meta.discontinuity
        || dec.total_frames() != oracle.total_frames
    {
        return Err(format!(
            "{label}: AudioDecoder getters disagree with oracle"
        ));
    }

    let left = dec.left();
    let right = dec.right();
    if left.len() != expected_left.len() || right.len() != expected_right.len() {
        return Err(format!(
            "{label}: planar len mismatch ({}, {}) vs expected {}",
            left.len(),
            right.len(),
            expected_left.len()
        ));
    }

    for (idx, ((&gl, &gr), (&el, &er))) in left
        .iter()
        .zip(right.iter())
        .zip(expected_left.iter().zip(expected_right.iter()))
        .enumerate()
    {
        if !gl.is_finite() || !gr.is_finite() {
            return Err(format!(
                "{label}: non-finite sample at frame {idx}: ({gl}, {gr})"
            ));
        }
        if !(-1.0..=1.0).contains(&gl) || !(-1.0..=1.0).contains(&gr) {
            return Err(format!(
                "{label}: out-of-range sample at frame {idx}: ({gl}, {gr})"
            ));
        }
        if (gl - el).abs() > AUDIO_ORACLE_EPSILON || (gr - er).abs() > AUDIO_ORACLE_EPSILON {
            return Err(format!(
                "{label}: sample {idx} mismatch got=({gl}, {gr}) expected=({el}, {er})"
            ));
        }
    }

    digest.write_u8(0x50);
    digest.write_u32(decoded.seq);
    digest.write_u32(decoded.sample_rate_hz);
    digest.write_u64(decoded.frames as u64);
    digest.write_u8(u8::from(decoded.discontinuity));
    if let (Some(&fl), Some(&fr)) = (left.first(), right.first()) {
        digest.write_u32(fl.to_bits());
        digest.write_u32(fr.to_bits());
    }
    if let (Some(&ll), Some(&lr)) = (left.last(), right.last()) {
        digest.write_u32(ll.to_bits());
        digest.write_u32(lr.to_bits());
    }
    Ok(())
}

fn run_audio_calm_phase(
    dec: &mut AudioDecoder,
    oracle: &mut AudioOracle,
    rng: &mut SimRng,
    digest: &mut Fnv1a64,
    summary: &mut SimSummary,
    start_seq_and_rate: (u32, u32),
    label: &str,
) -> Result<(), String> {
    let (start_seq, rate) = start_seq_and_rate;
    dec.reset();
    oracle.reset();

    // First packet after reset -> discontinuity == true + 64-sample fade-in.
    let first_pcm = gen_interleaved_pcm(128, rng);
    verify_audio_valid_packet(
        dec,
        oracle,
        AudioPacket {
            seq: start_seq,
            sample_rate_hz: rate,
            samples: &first_pcm,
        },
        digest,
        summary,
        &format!("{label}_start"),
    )?;
    if !dec.discontinuity() {
        return Err(format!(
            "{label}: first calm packet must flag discontinuity"
        ));
    }

    // 4 consecutive packets (including u32::MAX -> 0 when start_seq near MAX) -> continuity.
    for offset in 1u32..=4 {
        let seq = start_seq.wrapping_add(offset);
        let frames = AUDIO_FRAME_COUNTS[(offset as usize) % AUDIO_FRAME_COUNTS.len()].max(1);
        let pcm = gen_interleaved_pcm(frames, rng);
        verify_audio_valid_packet(
            dec,
            oracle,
            AudioPacket {
                seq,
                sample_rate_hz: rate,
                samples: &pcm,
            },
            digest,
            summary,
            &format!("{label}_cont_{offset}"),
        )?;
        if dec.discontinuity() {
            return Err(format!(
                "{label}: continuous calm packet offset {offset} flagged discontinuity"
            ));
        }
    }
    Ok(())
}

fn run_audio_sim(
    rng: &mut SimRng,
    digest: &mut Fnv1a64,
    summary: &mut SimSummary,
    include_max_packet_boundary: bool,
) -> Result<(), String> {
    let mut dec = AudioDecoder::new();
    let mut oracle = AudioOracle::new();
    let mut seq = rng.next_u32();
    let mut rate = SAMPLE_RATES[rng.gen_range_usize(0, SAMPLE_RATES.len())];

    // Explicit `u32::MAX -> 0` sequence wraparound continuity check.
    let wrap_pcm1 = gen_interleaved_pcm(65, rng);
    verify_audio_valid_packet(
        &mut dec,
        &mut oracle,
        AudioPacket {
            seq: u32::MAX,
            sample_rate_hz: rate,
            samples: &wrap_pcm1,
        },
        digest,
        summary,
        "audio_wrap_max",
    )?;
    let wrap_pcm2 = gen_interleaved_pcm(64, rng);
    verify_audio_valid_packet(
        &mut dec,
        &mut oracle,
        AudioPacket {
            seq: 0,
            sample_rate_hz: rate,
            samples: &wrap_pcm2,
        },
        digest,
        summary,
        "audio_wrap_zero",
    )?;
    if dec.discontinuity() {
        return Err("audio u32::MAX -> 0 wraparound erroneously flagged discontinuity".to_owned());
    }

    // Explicit `96_000` (max valid) and `96_001` (`PacketTooLarge`) boundary (`PROG-020`).
    if include_max_packet_boundary {
        let mut max_pcm = vec![0i16; MAX_AUDIO_FRAMES * 2];
        for (idx, chunk) in max_pcm.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let v = ((idx as u32).wrapping_mul(251) & 0x7FFF) as i16;
            chunk[0] = v;
            chunk[1] = v.wrapping_neg();
        }
        verify_audio_valid_packet(
            &mut dec,
            &mut oracle,
            AudioPacket {
                seq: 1,
                sample_rate_hz: 96_000,
                samples: &max_pcm,
            },
            digest,
            summary,
            "audio_max_96000",
        )?;
        seq = 1;
        rate = 96_000;

        let before = AudioSnapshot::capture(&dec);
        let mut oversized_wire = vec![0u8; AUDIO_FRAME_HEADER_LEN + (MAX_AUDIO_FRAMES + 1) * 4];
        if let Some(hdr) = oversized_wire.get_mut(..AUDIO_FRAME_HEADER_LEN) {
            let (seq_bytes, rate_bytes) = hdr.split_at_mut(4);
            seq_bytes.copy_from_slice(&2u32.to_le_bytes());
            rate_bytes.copy_from_slice(&96_000u32.to_le_bytes());
        }
        let err = dec.decode_slice(&oversized_wire);
        summary.audio_steps += 1;
        summary.audio_faults += 1;
        if err != Err(AudioError::PacketTooLarge) {
            return Err(format!(
                "96_001 audio frames expected Err(PacketTooLarge), got {err:?}"
            ));
        }
        if AudioSnapshot::capture(&dec) != before {
            return Err("PacketTooLarge mutated AudioDecoder state".to_owned());
        }
        digest.write_u8(0x51);
    }

    for step in 0..AUDIO_STEPS_PER_SEED {
        let step_label = format!("audio_step_{step}");
        match rng.gen_range_usize(0, 10) {
            // 0..=3: Valid packet covering all required frame counts, rates, jumps, duplicates, resets.
            0..=3 => {
                let frames = AUDIO_FRAME_COUNTS[rng.gen_range_usize(0, AUDIO_FRAME_COUNTS.len())];
                match rng.gen_range_usize(0, 6) {
                    0 | 1 => seq = seq.wrapping_add(1), // continuous
                    2 => {}                             // duplicate seq
                    3 => seq = seq.wrapping_add(rng.gen_range_u32(2, 50)), // forward jump
                    4 => seq = 0,                       // reset to 0
                    _ => {
                        seq = seq.wrapping_add(1);
                        rate = SAMPLE_RATES[rng.gen_range_usize(0, SAMPLE_RATES.len())];
                    }
                }
                let pcm = gen_interleaved_pcm(frames, rng);
                verify_audio_valid_packet(
                    &mut dec,
                    &mut oracle,
                    AudioPacket {
                        seq,
                        sample_rate_hz: rate,
                        samples: &pcm,
                    },
                    digest,
                    summary,
                    &step_label,
                )?;
            }

            // 4: Truncated header (0..8 bytes).
            4 => {
                let len = rng.gen_range_usize(0, AUDIO_FRAME_HEADER_LEN);
                let mut buf = vec![0u8; len];
                rng.fill_bytes(&mut buf);
                let before = AudioSnapshot::capture(&dec);
                let res = dec.decode_slice(&buf);
                summary.audio_steps += 1;
                summary.audio_faults += 1;
                if res != Err(AudioError::TruncatedHeader) {
                    return Err(format!(
                        "{step_label}: {len}B header expected TruncatedHeader, got {res:?}"
                    ));
                }
                if AudioSnapshot::capture(&dec) != before {
                    return Err(format!("{step_label}: TruncatedHeader mutated audio state"));
                }
                digest.write_u8(0x52);
            }

            // 5: `input_len > reserved` via `process_input`.
            5 => {
                // `reserve_input` only grows `dec.input`; ensure `oversized` exceeds the
                // largest packet ever buffered on `dec` (up to `MAX_AUDIO_FRAMES + 1`).
                let reserved = rng.gen_range_usize(0, 16);
                let _ptr = dec.reserve_input(reserved);
                let before = AudioSnapshot::capture(&dec);
                let oversized = AUDIO_FRAME_HEADER_LEN
                    + (MAX_AUDIO_FRAMES + 2) * 4
                    + rng.gen_range_usize(1, 64);
                let res = dec.process_input(oversized);
                summary.audio_steps += 1;
                summary.audio_faults += 1;
                if res != Err(AudioError::TruncatedHeader) {
                    return Err(format!(
                        "{step_label}: input_len>reserved expected TruncatedHeader, got {res:?}"
                    ));
                }
                if AudioSnapshot::capture(&dec) != before {
                    return Err(format!(
                        "{step_label}: input_len>reserved mutated audio state"
                    ));
                }
                digest.write_u8(0x53);
            }

            // 6: Unaligned PCM payload (+1, +2, +3 stray bytes).
            6 => {
                let base_frames = rng.gen_range_usize(0, 32);
                let stray = rng.gen_range_usize(1, 4);
                let mut wire = vec![0u8; AUDIO_FRAME_HEADER_LEN + base_frames * 4 + stray];
                if let Some(hdr) = wire.get_mut(..AUDIO_FRAME_HEADER_LEN) {
                    let (seq_bytes, rate_bytes) = hdr.split_at_mut(4);
                    seq_bytes.copy_from_slice(&seq.wrapping_add(1).to_le_bytes());
                    rate_bytes.copy_from_slice(&rate.to_le_bytes());
                }
                let before = AudioSnapshot::capture(&dec);
                let res = dec.decode_slice(&wire);
                summary.audio_steps += 1;
                summary.audio_faults += 1;
                if res != Err(AudioError::UnalignedPcmPayload) {
                    return Err(format!(
                        "{step_label}: +{stray}B unaligned PCM expected UnalignedPcmPayload, got {res:?}"
                    ));
                }
                if AudioSnapshot::capture(&dec) != before {
                    return Err(format!(
                        "{step_label}: UnalignedPcmPayload mutated audio state"
                    ));
                }
                digest.write_u8(0x54);
            }

            // 7: Out-of-bounds `sample_rate_hz` -> `InvalidSampleRate` without mutating state.
            7 => {
                let bad_rates = [
                    0u32,
                    MIN_AUDIO_SAMPLE_RATE_HZ - 1,
                    MAX_AUDIO_SAMPLE_RATE_HZ + 1,
                    u32::MAX,
                ];
                let bad_rate = bad_rates[rng.gen_range_usize(0, bad_rates.len())];
                let frames = rng.gen_range_usize(0, 16);
                let pcm = gen_interleaved_pcm(frames, rng);
                let wire = ws::encode_audio_frame(u64::from(seq.wrapping_add(1)), bad_rate, &pcm);
                let before = AudioSnapshot::capture(&dec);
                let res = dec.decode_slice(&wire);
                summary.audio_steps += 1;
                summary.audio_faults += 1;
                if res != Err(AudioError::InvalidSampleRate) {
                    return Err(format!(
                        "{step_label}: rate={bad_rate} expected InvalidSampleRate, got {res:?}"
                    ));
                }
                if AudioSnapshot::capture(&dec) != before {
                    return Err(format!(
                        "{step_label}: InvalidSampleRate mutated audio state"
                    ));
                }
                digest.write_u8(0x55);
            }

            // 8: `dec.reset()` mid-stream.
            8 => {
                dec.reset();
                oracle.reset();
                summary.audio_steps += 1;
                summary.audio_faults += 1;
                if dec.last_frames() != 0 || !dec.discontinuity() || !dec.left().is_empty() {
                    return Err(format!("{step_label}: audio reset() left stale state"));
                }
                digest.write_u8(0x56);
            }

            // 9: Rate switch on consecutive sequence number -> must trigger discontinuity + fade-in.
            _ => {
                seq = seq.wrapping_add(1);
                let mut next_rate = SAMPLE_RATES[rng.gen_range_usize(0, SAMPLE_RATES.len())];
                if next_rate == rate {
                    next_rate = if rate == 44_100 { 48_000 } else { 44_100 };
                }
                rate = next_rate;
                let pcm = gen_interleaved_pcm(80, rng);
                verify_audio_valid_packet(
                    &mut dec,
                    &mut oracle,
                    AudioPacket {
                        seq,
                        sample_rate_hz: rate,
                        samples: &pcm,
                    },
                    digest,
                    summary,
                    &step_label,
                )?;
                if !dec.discontinuity() {
                    return Err(format!(
                        "{step_label}: sample-rate switch failed to trigger discontinuity"
                    ));
                }
            }
        }
    }

    // End-of-seed audio calm phase (`PROG-007`), crossing `u32::MAX -> 0`.
    run_audio_calm_phase(
        &mut dec,
        &mut oracle,
        rng,
        digest,
        summary,
        (u32::MAX.wrapping_sub(1), 44_100),
        "audio_seed_end_calm",
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// `stage_coords` & cursor visibility boundary / monotonicity probes
// ---------------------------------------------------------------------------

type StageCase = (f64, f64, f64, f64, f64, f64, u32, u32);

fn check_stage_clamped(
    res: Option<(i32, i32)>,
    fw: u32,
    fh: u32,
    label: &str,
) -> Result<(), String> {
    if let Some((gx, gy)) = res {
        if fw == 0 || fh == 0 {
            return Err(format!(
                "{label}: stage_coords returned Some(({gx}, {gy})) for zero frame dim {fw}x{fh}"
            ));
        }
        let max_x = i32::try_from(fw.saturating_sub(1)).unwrap_or(i32::MAX);
        let max_y = i32::try_from(fh.saturating_sub(1)).unwrap_or(i32::MAX);
        if gx < 0 || gx > max_x || gy < 0 || gy > max_y {
            return Err(format!(
                "{label}: ({gx}, {gy}) out of bounds [0..={max_x}, 0..={max_y}] for {fw}x{fh}"
            ));
        }
    }
    Ok(())
}

fn run_stage_and_cursor_probes(
    rng: &mut SimRng,
    digest: &mut Fnv1a64,
    summary: &mut SimSummary,
) -> Result<(), String> {
    // 1. Exhaustive cursor visibility parity against `CursorModel::overlay_visible`.
    for shown in [false, true] {
        for blank in [false, true] {
            let wasm_vis = cursor_overlay_visible(shown, blank);
            let core_vis = CursorModel::overlay_visible(shown, blank);
            if wasm_vis != core_vis {
                return Err(format!(
                    "cursor_overlay_visible({shown}, {blank})={wasm_vis} != core {core_vis}"
                ));
            }
            for takeover in [false, true] {
                let hide = should_hide_os_cursor(takeover, shown, wasm_vis);
                let expected_hide = takeover && (!shown || !wasm_vis);
                if hide != expected_hide {
                    return Err(format!(
                        "should_hide_os_cursor({takeover}, {shown}, {wasm_vis})={hide} != {expected_hide}"
                    ));
                }
                digest.write_u8(u8::from(hide));
                summary.stage_probes += 1;
            }
        }
    }

    // 2. Hostile / invalid geometry cases must return `None` without panicking.
    let invalid_cases: [StageCase; 16] = [
        (f64::NAN, 0.0, 0.0, 0.0, 640.0, 480.0, 640, 480),
        (0.0, f64::NAN, 0.0, 0.0, 640.0, 480.0, 640, 480),
        (0.0, 0.0, f64::NAN, 0.0, 640.0, 480.0, 640, 480),
        (0.0, 0.0, 0.0, f64::NAN, 640.0, 480.0, 640, 480),
        (0.0, 0.0, 0.0, 0.0, f64::NAN, 480.0, 640, 480),
        (0.0, 0.0, 0.0, 0.0, 640.0, f64::NAN, 640, 480),
        (f64::INFINITY, 0.0, 0.0, 0.0, 640.0, 480.0, 640, 480),
        (0.0, f64::NEG_INFINITY, 0.0, 0.0, 640.0, 480.0, 640, 480),
        (0.0, 0.0, 0.0, 0.0, f64::INFINITY, 480.0, 640, 480),
        (0.0, 0.0, 0.0, 0.0, 0.0, 480.0, 640, 480),
        (0.0, 0.0, 0.0, 0.0, -0.0, 480.0, 640, 480),
        (0.0, 0.0, 0.0, 0.0, -10.0, 480.0, 640, 480),
        (0.0, 0.0, 0.0, 0.0, 640.0, -1e-320, 640, 480),
        (0.0, 0.0, 0.0, 0.0, 640.0, 480.0, 0, 480),
        (0.0, 0.0, 0.0, 0.0, 640.0, 480.0, 640, 0),
        (0.0, 0.0, 0.0, 0.0, 1e-323, 1e-323, 640, 480),
    ];
    for (idx, (cx, cy, rl, rt, rw, rh, fw, fh)) in invalid_cases.into_iter().enumerate() {
        let res = stage_coords(cx, cy, rl, rt, rw, rh, fw, fh);
        summary.stage_probes += 1;
        if res.is_some() {
            return Err(format!(
                "invalid stage case {idx} unexpectedly returned {res:?}"
            ));
        }
        digest.write_u8(0x60);
    }

    // 3. Valid boundary dimensions, -0.0, subnormals, extreme aspect ratios, u32::MAX.
    let boundary_rects: [(f64, f64, f64, f64, u32, u32); 13] = [
        (0.0, 0.0, 1.0, 1.0, 1, 1),
        (-0.0, -0.0, 1e-320, 1e-320, 1, 1),
        (-0.0, -0.0, 1e-320, 1e-320, 640, 480),
        (0.0, 0.0, f64::MIN_POSITIVE, f64::MIN_POSITIVE, 1, 1),
        (0.0, 0.0, 4096.0, 4096.0, 4096, 4096),
        (-100.0, -50.0, 4096.0, 1.0, 4096, 1),
        (50.0, 100.0, 1.0, 4096.0, 1, 4096),
        (0.0, 0.0, 10_000.0, 1.0, 640, 480),
        (0.0, 0.0, 1.0, 10_000.0, 640, 480),
        (0.0, 0.0, 1920.0, 1080.0, u32::MAX, 1),
        (0.0, 0.0, 1920.0, 1080.0, 1, u32::MAX),
        (0.0, 0.0, 1920.0, 1080.0, u32::MAX, u32::MAX),
        (0.0, 0.0, f64::MAX, f64::MAX, 49, 49),
    ];
    let probe_fracs: [f64; 7] = [-1.0, -0.0, 0.0, 0.25, 0.5, 0.75, 2.0];
    for (idx, (rl, rt, rw, rh, fw, fh)) in boundary_rects.into_iter().enumerate() {
        let mut prev_x: Option<i32> = None;
        for &fx in &probe_fracs {
            let cx = rl + rw * fx;
            let cy = rt + rh * 0.5;
            let res = stage_coords(cx, cy, rl, rt, rw, rh, fw, fh);
            summary.stage_probes += 1;
            check_stage_clamped(res, fw, fh, &format!("boundary_rect_{idx}_x"))?;
            if let Some((gx, gy)) = res {
                if let Some(px) = prev_x {
                    if gx < px {
                        return Err(format!(
                            "boundary_rect_{idx}: X monotonicity violated ({gx} < {px})"
                        ));
                    }
                }
                prev_x = Some(gx);
                digest.write_i32(gx);
                digest.write_i32(gy);
            }
        }
        let mut prev_y: Option<i32> = None;
        for &fy in &probe_fracs {
            let cx = rl + rw * 0.5;
            let cy = rt + rh * fy;
            let res = stage_coords(cx, cy, rl, rt, rw, rh, fw, fh);
            summary.stage_probes += 1;
            check_stage_clamped(res, fw, fh, &format!("boundary_rect_{idx}_y"))?;
            if let Some((gx, gy)) = res {
                if let Some(py) = prev_y {
                    if gy < py {
                        return Err(format!(
                            "boundary_rect_{idx}: Y monotonicity violated ({gy} < {py})"
                        ));
                    }
                }
                prev_y = Some(gy);
                digest.write_i32(gx);
                digest.write_i32(gy);
            }
        }
    }

    // 4. Seeded random valid rectangles checking clamping, monotonicity, and edge pinning.
    for batch in 0..STAGE_RANDOM_BATCHES {
        let rl = (rng.next_f64_unit() - 0.5) * 4000.0;
        let rt = (rng.next_f64_unit() - 0.5) * 4000.0;
        let rw = 0.5 + rng.next_f64_unit() * 4000.0;
        let rh = 0.5 + rng.next_f64_unit() * 4000.0;
        let fw = rng.gen_range_u32(1, MAX_VIDEO_DIM + 1);
        let fh = rng.gen_range_u32(1, MAX_VIDEO_DIM + 1);

        let mut xs = [0.0f64; 8];
        let mut ys = [0.0f64; 8];
        for slot in &mut xs {
            *slot = rl + (rng.next_f64_unit() * 2.0 - 0.5) * rw;
        }
        for slot in &mut ys {
            *slot = rt + (rng.next_f64_unit() * 2.0 - 0.5) * rh;
        }
        xs.sort_by(f64::total_cmp);
        ys.sort_by(f64::total_cmp);

        let fixed_y = ys[4];
        let mut last_gx = 0i32;
        for (i, &cx) in xs.iter().enumerate() {
            let res = stage_coords(cx, fixed_y, rl, rt, rw, rh, fw, fh);
            summary.stage_probes += 1;
            let (gx, gy) = res.ok_or_else(|| {
                format!("random stage batch {batch} returned None for finite positive rect")
            })?;
            check_stage_clamped(Some((gx, gy)), fw, fh, &format!("random_stage_x_{batch}"))?;
            if i > 0 && gx < last_gx {
                return Err(format!(
                    "random stage batch {batch}: X monotonicity violated ({gx} < {last_gx})"
                ));
            }
            last_gx = gx;
            digest.write_i32(gx);
            digest.write_i32(gy);
        }

        let fixed_x = xs[4];
        let mut last_gy = 0i32;
        for (i, &cy) in ys.iter().enumerate() {
            let res = stage_coords(fixed_x, cy, rl, rt, rw, rh, fw, fh);
            summary.stage_probes += 1;
            let (gx, gy) = res.ok_or_else(|| {
                format!("random stage batch {batch} returned None for finite positive rect")
            })?;
            check_stage_clamped(Some((gx, gy)), fw, fh, &format!("random_stage_y_{batch}"))?;
            if i > 0 && gy < last_gy {
                return Err(format!(
                    "random stage batch {batch}: Y monotonicity violated ({gy} < {last_gy})"
                ));
            }
            last_gy = gy;
            digest.write_i32(gx);
            digest.write_i32(gy);
        }

        // Far outside left/top must clamp to (0, 0); far right/bottom must clamp to (fw-1, fh-1).
        let top_left = stage_coords(rl - rw * 10.0, rt - rh * 10.0, rl, rt, rw, rh, fw, fh)
            .ok_or_else(|| format!("random stage batch {batch}: far top-left returned None"))?;
        let bot_right = stage_coords(rl + rw * 11.0, rt + rh * 11.0, rl, rt, rw, rh, fw, fh)
            .ok_or_else(|| format!("random stage batch {batch}: far bottom-right returned None"))?;
        summary.stage_probes += 2;
        if top_left != (0, 0) {
            return Err(format!(
                "random stage batch {batch}: far top-left got {top_left:?}, expected (0, 0)"
            ));
        }
        let max_x = i32::try_from(fw - 1).unwrap_or(i32::MAX);
        let max_y = i32::try_from(fh - 1).unwrap_or(i32::MAX);
        if bot_right != (max_x, max_y) {
            return Err(format!(
                "random stage batch {batch}: far bottom-right got {bot_right:?}, expected ({max_x}, {max_y})"
            ));
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Seed driver
// ---------------------------------------------------------------------------

fn run_seed(seed: u64) -> Result<SimSummary, String> {
    let mut rng = SimRng::new(seed);
    let mut digest = Fnv1a64::new();
    digest.write_u64(seed);
    // Derive the full-second 96,000 / 96,001 audio boundary switch purely from
    // `seed` so `LEGO_WASM_SIM_SEED=<seed>` replays identically to multi-seed
    // suite runs (`PROG-007`).
    let include_max_audio_boundary =
        matches!(seed, 0 | 1 | u64::MAX | REPLAY_CHECK_SEED) || seed.is_multiple_of(25);

    let mut summary = SimSummary {
        seed,
        video_steps: 0,
        video_faults: 0,
        video_recoveries: 0,
        audio_steps: 0,
        audio_faults: 0,
        stage_probes: 0,
        trace_digest: 0,
        ok: false,
    };

    if let Err(err) = run_video_sim(&mut rng, &mut digest, &mut summary) {
        summary.trace_digest = digest.finish();
        eprintln!("{}", summary.to_error_json(&err));
        return Err(format!(
            "seed={seed} (0x{seed:016x}) failed in video: {err}"
        ));
    }

    if let Err(err) = run_audio_sim(
        &mut rng,
        &mut digest,
        &mut summary,
        include_max_audio_boundary,
    ) {
        summary.trace_digest = digest.finish();
        eprintln!("{}", summary.to_error_json(&err));
        return Err(format!(
            "seed={seed} (0x{seed:016x}) failed in audio: {err}"
        ));
    }

    if let Err(err) = run_stage_and_cursor_probes(&mut rng, &mut digest, &mut summary) {
        summary.trace_digest = digest.finish();
        eprintln!("{}", summary.to_error_json(&err));
        return Err(format!(
            "seed={seed} (0x{seed:016x}) failed in stage: {err}"
        ));
    }

    summary.trace_digest = digest.finish();
    summary.ok = true;
    Ok(summary)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn seeded_wasm_protocol_sim_suite() -> Result<(), String> {
    let seeds = load_seed_schedule()?;
    let mut suite_digest = Fnv1a64::new();
    let mut total_video_steps = 0u64;
    let mut total_video_faults = 0u64;
    let mut total_video_recoveries = 0u64;
    let mut total_audio_steps = 0u64;
    let mut total_audio_faults = 0u64;
    let mut total_stage_probes = 0u64;

    for &seed in &seeds {
        let summary = run_seed(seed)?;
        eprintln!("{}", summary.to_json());

        suite_digest.write_u64(summary.trace_digest);
        total_video_steps += summary.video_steps;
        total_video_faults += summary.video_faults;
        total_video_recoveries += summary.video_recoveries;
        total_audio_steps += summary.audio_steps;
        total_audio_faults += summary.audio_faults;
        total_stage_probes += summary.stage_probes;
    }

    eprintln!(
        "{{\"suite\":\"wasm_sim\",\"seeds\":{},\"video_steps\":{},\"video_faults\":{},\"video_recoveries\":{},\"audio_steps\":{},\"audio_faults\":{},\"stage_probes\":{},\"suite_digest\":\"0x{:016x}\",\"ok\":true}}",
        seeds.len(),
        total_video_steps,
        total_video_faults,
        total_video_recoveries,
        total_audio_steps,
        total_audio_faults,
        total_stage_probes,
        suite_digest.finish(),
    );

    if total_video_recoveries < (seeds.len() as u64) * ((VIDEO_FAULT_BURSTS + 1) as u64) {
        return Err("insufficient calm-phase video recoveries recorded".to_owned());
    }
    Ok(())
}

#[test]
fn same_seed_replays_bit_exact_trace_and_json_summary() -> Result<(), String> {
    let run_a = run_seed(REPLAY_CHECK_SEED)?;
    let run_b = run_seed(REPLAY_CHECK_SEED)?;
    if run_a != run_b {
        return Err(format!(
            "same seed replay diverged:\n  run_a={run_a:?}\n  run_b={run_b:?}"
        ));
    }
    if run_a.to_json() != run_b.to_json() {
        return Err(format!(
            "same seed JSON diverged:\n  a={}\n  b={}",
            run_a.to_json(),
            run_b.to_json()
        ));
    }

    let run_alt = run_seed(REPLAY_ALT_SEED)?;
    if run_alt.trace_digest == run_a.trace_digest {
        return Err(format!(
            "distinct seeds produced identical trace_digest 0x{:016x}",
            run_a.trace_digest
        ));
    }

    // Verify seed parser handles both decimal and 0x-hex forms identically.
    let dec_seed = parse_seed_str("42")?;
    let hex_seed = parse_seed_str("0x2a")?;
    if dec_seed != 42 || hex_seed != 42 {
        return Err(format!(
            "parse_seed_str mismatch: dec={dec_seed}, hex={hex_seed}"
        ));
    }
    if parse_seed_str("not-a-seed").is_ok() {
        return Err("parse_seed_str accepted non-numeric string".to_owned());
    }

    eprintln!("{}", run_a.to_json());
    Ok(())
}

// ---------------------------------------------------------------------------
// Serialized `extern "C"` WASM ABI parity test
// ---------------------------------------------------------------------------

fn assert_video_abi_matches_rust(rust: &VideoDecoder, step: &str) -> Result<(), String> {
    if lego_tv_wasm::video_frame_width() != rust.width()
        || lego_tv_wasm::video_frame_height() != rust.height()
        || lego_tv_wasm::video_pending_width() != rust.pending_width()
        || lego_tv_wasm::video_pending_height() != rust.pending_height()
        || lego_tv_wasm::video_payload_len() != rust.payload_len()
        || lego_tv_wasm::video_framebuffer_len() != rust.framebuffer_len()
        || lego_tv_wasm::video_last_flip() != rust.last_flip()
        || (lego_tv_wasm::video_has_pointer() != 0) != rust.has_pointer()
        || lego_tv_wasm::video_pointer_x() != rust.pointer_x()
        || lego_tv_wasm::video_pointer_y() != rust.pointer_y()
        || lego_tv_wasm::video_pointer_flags() != u32::from(rust.pointer_flags())
        || (lego_tv_wasm::video_pointer_shown() != 0) != rust.pointer_shown()
        || (lego_tv_wasm::video_cursor_blank() != 0) != rust.cursor_blank()
        || (lego_tv_wasm::video_cursor_visible() != 0) != rust.cursor_visible()
        || lego_tv_wasm::video_fps_x10() != rust.fps_x10()
        || lego_tv_wasm::video_kbps() != rust.kbps()
        || lego_tv_wasm::video_total_frames() != (rust.total_frames() as u32)
    {
        return Err(format!(
            "{step}: video WASM ABI getter mismatch vs Rust API"
        ));
    }

    let fb_len = lego_tv_wasm::video_framebuffer_len();
    let fb_ptr = lego_tv_wasm::video_framebuffer_ptr();
    let abi_fb: &[u8] = if fb_len == 0 {
        &[]
    } else if fb_ptr.is_null() {
        return Err(format!(
            "{step}: video_framebuffer_ptr is null with len {fb_len}"
        ));
    } else {
        // SAFETY: `ABI_TEST_LOCK` holds exclusive access to `ENGINE`; no other
        // thread can reallocate `e.video.framebuffer` while this slice is read,
        // and `fb_ptr` points to `fb_len` initialized bytes returned by
        // `VideoDecoder::framebuffer_ptr`/`framebuffer_len`.
        unsafe { core::slice::from_raw_parts(fb_ptr, fb_len) }
    };
    if abi_fb != rust.framebuffer() {
        return Err(format!("{step}: video WASM ABI framebuffer bytes mismatch"));
    }
    Ok(())
}

fn abi_video_process(bytes: &[u8], now_ms: f64) -> Result<i32, String> {
    let ptr = lego_tv_wasm::video_input_reserve(bytes.len());
    if !bytes.is_empty() {
        if ptr.is_null() {
            return Err("video_input_reserve returned null for non-empty input".to_owned());
        }
        // SAFETY: `ABI_TEST_LOCK` serializes access to `ENGINE`; `video_input_reserve`
        // resized `e.video.input` to at least `bytes.len()` bytes, so `ptr` is valid
        // for writing `bytes.len()` non-overlapping bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
        }
    }
    Ok(lego_tv_wasm::video_process_frame(bytes.len(), now_ms))
}

fn abi_video_decode_png_raw(bytes: &[u8]) -> Result<i32, String> {
    let ptr = lego_tv_wasm::video_input_reserve(bytes.len());
    if !bytes.is_empty() {
        if ptr.is_null() {
            return Err("video_input_reserve returned null for non-empty PNG input".to_owned());
        }
        // SAFETY: `ABI_TEST_LOCK` serializes access to `ENGINE`; `video_input_reserve`
        // resized `e.video.input` to at least `bytes.len()` bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
        }
    }
    let len_u32 =
        u32::try_from(bytes.len()).map_err(|_| "PNG input length exceeded u32::MAX".to_owned())?;
    Ok(lego_tv_wasm::video_decode_png_raw(len_u32))
}

fn abi_video_commit_rgba(width: u32, height: u32, rgba: &[u8]) -> Result<i32, String> {
    let ptr = lego_tv_wasm::video_framebuffer_reserve(width, height);
    if ptr.is_null() {
        return Ok(VideoError::InvalidDimensions.as_code());
    }
    let fb_len = lego_tv_wasm::video_framebuffer_len();
    if fb_len != rgba.len() {
        return Err(format!(
            "abi_video_commit_rgba: reserved {fb_len} != rgba {}",
            rgba.len()
        ));
    }
    // SAFETY: `ABI_TEST_LOCK` serializes access to `ENGINE`; `video_framebuffer_reserve`
    // resized `e.video.framebuffer` to `fb_len == rgba.len()` bytes and returned a
    // non-null writable pointer.
    unsafe {
        core::ptr::copy_nonoverlapping(rgba.as_ptr(), ptr, rgba.len());
    }
    Ok(lego_tv_wasm::video_commit_keyframe(width, height))
}

fn assert_audio_abi_matches_rust(rust: &AudioDecoder, step: &str) -> Result<(), String> {
    if lego_tv_wasm::audio_last_frames() != (rust.last_frames() as u32)
        || lego_tv_wasm::audio_sample_rate() != rust.sample_rate_hz()
        || lego_tv_wasm::audio_last_seq() != rust.last_seq()
        || (lego_tv_wasm::audio_discontinuity() != 0) != rust.discontinuity()
    {
        return Err(format!(
            "{step}: audio WASM ABI getter mismatch vs Rust API"
        ));
    }

    let frames = lego_tv_wasm::audio_last_frames() as usize;
    let (abi_left, abi_right): (&[f32], &[f32]) = if frames == 0 {
        (&[], &[])
    } else {
        let lp = lego_tv_wasm::audio_left_ptr();
        let rp = lego_tv_wasm::audio_right_ptr();
        if lp.is_null() || rp.is_null() {
            return Err(format!(
                "{step}: audio channel pointer null with frames={frames}"
            ));
        }
        // SAFETY: `ABI_TEST_LOCK` serializes access to `ENGINE`; `e.audio.left` and
        // `e.audio.right` each hold `frames` initialized `f32` samples and are not
        // mutated while these slices are read.
        unsafe {
            (
                core::slice::from_raw_parts(lp, frames),
                core::slice::from_raw_parts(rp, frames),
            )
        }
    };
    if abi_left != rust.left() || abi_right != rust.right() {
        return Err(format!(
            "{step}: audio WASM ABI planar f32 samples mismatch"
        ));
    }
    Ok(())
}

fn abi_audio_process(bytes: &[u8]) -> Result<i32, String> {
    let ptr = lego_tv_wasm::audio_input_reserve(bytes.len());
    if !bytes.is_empty() {
        if ptr.is_null() {
            return Err("audio_input_reserve returned null for non-empty input".to_owned());
        }
        // SAFETY: `ABI_TEST_LOCK` serializes access to `ENGINE`; `audio_input_reserve`
        // resized `e.audio.input` to at least `bytes.len()` bytes, so `ptr` is valid
        // for writing `bytes.len()` non-overlapping bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
        }
    }
    Ok(lego_tv_wasm::audio_process_frame(bytes.len()))
}

#[test]
fn wasm_c_abi_matches_rust_decoder_and_cursor_oracle() -> Result<(), String> {
    let _guard = match ABI_TEST_LOCK.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };

    // Reset global ABI engine to match fresh Rust decoders.
    lego_tv_wasm::video_reset();
    lego_tv_wasm::audio_reset();

    let mut rng = SimRng::new(0xC0DE_AB10_0473_2026);
    let mut rust_video = VideoDecoder::new();
    let mut rust_audio = AudioDecoder::new();

    // Align initial state via a clean keyframe commit, then verify full parity across
    // valid frames, faults, resets, audio packets, stage mapping, and cursor exports.
    let (w, h) = (16u32, 12u32);
    let mut bgra = vec![0u8; (w * h * 4) as usize];
    rng.fill_bytes(&mut bgra);

    // 1. Pre-keyframe delta -> NeedsKeyframe (code 2).
    let bgra2 = mutate_bgra_frame(&bgra, &mut rng, 1);
    let rle =
        ws::encode_xor_rle(&bgra, &bgra2).map_err(|e| format!("abi test encode_xor_rle: {e}"))?;
    let pre_delta = ws::encode_binary_frame_with_pointer_state(
        ws::FRAME_FLAG_XOR_RLE_DELTA,
        1,
        w,
        h,
        (10, 20),
        true,
        false,
        &rle,
    );
    let r_code = match rust_video.process_slice(&pre_delta, 100.0) {
        Ok(o) => o.as_code(),
        Err(e) => e.as_code(),
    };
    let a_code = abi_video_process(&pre_delta, 100.0)?;
    if a_code != r_code || a_code != ProcessOutcome::NeedsKeyframe.as_code() {
        return Err(format!(
            "abi pre-delta mismatch: abi={a_code} rust={r_code}"
        ));
    }

    // 2. Valid v2 synchronous PNG keyframe + payload pointer verification + standalone raw PNG decode.
    let kf_png = core_png::encode(w, h, &bgra);
    let kf_wire = ws::encode_binary_frame_with_pointer_state(
        ws::FRAME_FLAG_PNG_KEYFRAME,
        2,
        w,
        h,
        (-12, 234),
        true,
        true,
        &kf_png,
    );
    let r_kf = match rust_video.process_slice(&kf_wire, 120.0) {
        Ok(o) => o.as_code(),
        Err(e) => e.as_code(),
    };
    let a_kf = abi_video_process(&kf_wire, 120.0)?;
    if a_kf != r_kf || a_kf != 0 {
        return Err(format!("abi keyframe mismatch: abi={a_kf} rust={r_kf}"));
    }
    let plen = lego_tv_wasm::video_payload_len();
    let pptr = lego_tv_wasm::video_payload_ptr();
    if plen != kf_png.len() || pptr.is_null() {
        return Err(format!("abi payload ptr/len mismatch: len={plen}"));
    }
    // SAFETY: `ABI_TEST_LOCK` holds exclusive access to `ENGINE`; `video_payload_ptr`
    // points to `plen` initialized payload bytes inside `e.video.input`.
    let abi_payload = unsafe { core::slice::from_raw_parts(pptr, plen) };
    if abi_payload != kf_png.as_slice() {
        return Err("abi video_payload_ptr bytes disagree with wire payload".to_owned());
    }
    assert_video_abi_matches_rust(&rust_video, "after_sync_png_kf")?;

    // Standalone `video_decode_png_raw` C-ABI parity (malformed then valid).
    let r_raw_bad = rust_video
        .decode_png_raw_slice(b"bad-raw-png")
        .err()
        .map_or(0, VideoError::as_code);
    let a_raw_bad = abi_video_decode_png_raw(b"bad-raw-png")?;
    if a_raw_bad != r_raw_bad || a_raw_bad != VideoError::MalformedPng.as_code() {
        return Err(format!(
            "abi video_decode_png_raw bad mismatch: abi={a_raw_bad} rust={r_raw_bad}"
        ));
    }
    let r_raw_ok = match rust_video.decode_png_raw_slice(&kf_png) {
        Ok(_) => 0,
        Err(e) => e.as_code(),
    };
    let a_raw_ok = abi_video_decode_png_raw(&kf_png)?;
    if a_raw_ok != r_raw_ok || a_raw_ok != 0 {
        return Err(format!(
            "abi video_decode_png_raw ok mismatch: abi={a_raw_ok} rust={r_raw_ok}"
        ));
    }
    assert_video_abi_matches_rust(&rust_video, "after_decode_png_raw")?;

    // Legacy `commit_keyframe` path remains ABI-compatible (normalizing hostile alpha).
    let rgba1 = bgra_to_rgba_hostile_alpha(&bgra, &mut rng);
    rust_video
        .commit_keyframe_rgba(w, h, &rgba1)
        .map_err(|e| format!("rust commit_keyframe_rgba: {e:?}"))?;
    let a_commit = abi_video_commit_rgba(w, h, &rgba1)?;
    if a_commit != 0 {
        return Err(format!("abi commit_keyframe returned {a_commit}"));
    }
    assert_video_abi_matches_rust(&rust_video, "after_kf_commit")?;

    // 3. Valid delta + NOP-injected delta + v1 frame + faults (truncated, unknown kind, OOB, malformed delta).
    let video_sequence: Vec<(&str, Vec<u8>, f64)> = vec![
        ("valid_delta", pre_delta, 136.0),
        (
            "v1_delta_nop",
            {
                let bgra3 = mutate_bgra_frame(&bgra2, &mut rng, 2);
                let rle2 =
                    ws::encode_xor_rle(&bgra2, &bgra3).map_err(|e| format!("abi rle2: {e}"))?;
                let nop_rle = inject_packbits_nops(&rle2, &mut rng)?;
                ws::encode_binary_frame(ws::FRAME_FLAG_XOR_RLE_DELTA, 3, w, h, &nop_rle)
            },
            700.0,
        ),
        ("truncated_hdr", vec![0u8; 5], 716.0),
        (
            "unknown_kind",
            ws::encode_binary_frame(9, 4, w, h, &[0; 4]),
            732.0,
        ),
        (
            "oob_dims",
            ws::encode_binary_frame(ws::FRAME_FLAG_PNG_KEYFRAME, 5, 4097, 1, b"x"),
            748.0,
        ),
        (
            "malformed_delta",
            ws::encode_binary_frame(ws::FRAME_FLAG_XOR_RLE_DELTA, 6, w, h, &[10, 1, 2]),
            764.0,
        ),
        (
            "dim_mismatch_delta",
            ws::encode_binary_frame(ws::FRAME_FLAG_XOR_RLE_DELTA, 7, 8, 8, &[0, 0]),
            780.0,
        ),
    ];

    for (label, wire, now_ms) in &video_sequence {
        let r_code = match rust_video.process_slice(wire, *now_ms) {
            Ok(o) => o.as_code(),
            Err(e) => e.as_code(),
        };
        let a_code = abi_video_process(wire, *now_ms)?;
        if a_code != r_code {
            return Err(format!(
                "abi video `{label}` return code mismatch: abi={a_code} rust={r_code}"
            ));
        }
        assert_video_abi_matches_rust(&rust_video, label)?;
    }

    // Mismatched reserve/commit & OOB reserve through C ABI.
    if !lego_tv_wasm::video_framebuffer_reserve(0, 10).is_null() {
        return Err("video_framebuffer_reserve(0, 10) must return null".to_owned());
    }
    if !lego_tv_wasm::video_framebuffer_reserve(4097, 1).is_null() {
        return Err("video_framebuffer_reserve(4097, 1) must return null".to_owned());
    }
    let bad_commit = lego_tv_wasm::video_commit_keyframe(1, 1);
    if bad_commit != VideoError::FramebufferSizeMismatch.as_code() {
        return Err(format!(
            "video_commit_keyframe(1,1) on 16x12 fb returned {bad_commit}"
        ));
    }

    // Video reset parity.
    rust_video.reset();
    lego_tv_wasm::video_reset();
    assert_video_abi_matches_rust(&rust_video, "after_video_reset")?;

    // 4. Audio C-ABI parity (valid packets, wraparound, rate switch, errors, reset).
    let audio_packets: Vec<(&str, Vec<u8>)> = vec![
        (
            "audio_first_fade",
            ws::encode_audio_frame(
                u64::from(u32::MAX),
                22_050,
                &gen_interleaved_pcm(80, &mut rng),
            ),
        ),
        (
            "audio_wrap_cont",
            ws::encode_audio_frame(0, 22_050, &gen_interleaved_pcm(32, &mut rng)),
        ),
        ("audio_truncated", vec![1, 2, 3]),
        (
            "audio_unaligned",
            vec![1, 0, 0, 0, 0x22, 0x56, 0, 0, 0xAA, 0xBB],
        ),
        (
            "audio_zero_rate",
            ws::encode_audio_frame(1, 0, &gen_interleaved_pcm(4, &mut rng)),
        ),
        (
            "audio_low_rate",
            ws::encode_audio_frame(
                1,
                MIN_AUDIO_SAMPLE_RATE_HZ - 1,
                &gen_interleaved_pcm(4, &mut rng),
            ),
        ),
        (
            "audio_high_rate",
            ws::encode_audio_frame(
                1,
                MAX_AUDIO_SAMPLE_RATE_HZ + 1,
                &gen_interleaved_pcm(4, &mut rng),
            ),
        ),
        (
            "audio_rate_switch",
            ws::encode_audio_frame(1, 48_000, &gen_interleaved_pcm(64, &mut rng)),
        ),
        ("audio_empty_frames", ws::encode_audio_frame(2, 48_000, &[])),
    ];
    for (label, pkt) in &audio_packets {
        let r_code = match rust_audio.decode_slice(pkt) {
            Ok(d) => i32::try_from(d.frames).unwrap_or(i32::MAX),
            Err(e) => e.as_code(),
        };
        let a_code = abi_audio_process(pkt)?;
        if a_code != r_code {
            return Err(format!(
                "abi audio `{label}` return code mismatch: abi={a_code} rust={r_code}"
            ));
        }
        assert_audio_abi_matches_rust(&rust_audio, label)?;
    }

    rust_audio.reset();
    lego_tv_wasm::audio_reset();
    assert_audio_abi_matches_rust(&rust_audio, "after_audio_reset")?;

    // 0-frame packet after audio_reset must keep fade-in armed for seq+1 through C ABI too.
    let post_reset_empty = ws::encode_audio_frame(10, 44_100, &[]);
    let post_reset_pcm = ws::encode_audio_frame(11, 44_100, &gen_interleaved_pcm(80, &mut rng));
    for (label, pkt) in [
        ("post_reset_empty", &post_reset_empty),
        ("post_reset_fade_in", &post_reset_pcm),
    ] {
        let r_code = match rust_audio.decode_slice(pkt) {
            Ok(d) => i32::try_from(d.frames).unwrap_or(i32::MAX),
            Err(e) => e.as_code(),
        };
        let a_code = abi_audio_process(pkt)?;
        if a_code != r_code {
            return Err(format!(
                "abi audio `{label}` return code mismatch: abi={a_code} rust={r_code}"
            ));
        }
        assert_audio_abi_matches_rust(&rust_audio, label)?;
    }
    if lego_tv_wasm::audio_discontinuity() == 0 {
        return Err("abi post_reset_fade_in lost discontinuity after 0-frame packet".to_owned());
    }

    // 5. Stage coordinate & cursor C-ABI parity.
    let stage_cases: [StageCase; 6] = [
        (240.0, 0.0, 0.0, 0.0, 1920.0, 1080.0, 640, 480),
        (960.0, 540.0, 0.0, 0.0, 1920.0, 1080.0, 640, 480),
        (-50.0, 9999.0, 100.0, 50.0, 640.0, 480.0, 640, 480),
        (f64::NAN, 10.0, 0.0, 0.0, 640.0, 480.0, 640, 480),
        (10.0, 10.0, 0.0, 0.0, 0.0, 480.0, 640, 480),
        (10.0, 10.0, 0.0, 0.0, 640.0, 480.0, 0, 480),
    ];
    for (idx, (cx, cy, rl, rt, rw, rh, fw, fh)) in stage_cases.into_iter().enumerate() {
        let rust_res = stage_coords(cx, cy, rl, rt, rw, rh, fw, fh);
        let abi_ok = lego_tv_wasm::stage_map_point(cx, cy, rl, rt, rw, rh, fw, fh);
        match rust_res {
            Some((rx, ry)) => {
                if abi_ok != 1
                    || lego_tv_wasm::stage_mapped_x() != rx
                    || lego_tv_wasm::stage_mapped_y() != ry
                {
                    return Err(format!(
                        "abi stage case {idx} mismatch: abi=({abi_ok}, {}, {}) rust=Some(({rx}, {ry}))",
                        lego_tv_wasm::stage_mapped_x(),
                        lego_tv_wasm::stage_mapped_y()
                    ));
                }
            }
            None => {
                if abi_ok != 0 {
                    return Err(format!(
                        "abi stage case {idx} expected 0 (None), got {abi_ok}"
                    ));
                }
            }
        }
    }

    for shown in [false, true] {
        for blank in [false, true] {
            let core_vis = CursorModel::overlay_visible(shown, blank);
            let abi_vis =
                lego_tv_wasm::cursor_is_overlay_visible(u32::from(shown), u32::from(blank)) != 0;
            if abi_vis != core_vis {
                return Err(format!(
                    "abi cursor_is_overlay_visible({shown}, {blank})={abi_vis} != core {core_vis}"
                ));
            }
            for takeover in [false, true] {
                let rust_hide = should_hide_os_cursor(takeover, shown, core_vis);
                let abi_hide = lego_tv_wasm::cursor_should_hide_native(
                    u32::from(takeover),
                    u32::from(shown),
                    u32::from(core_vis),
                ) != 0;
                if abi_hide != rust_hide {
                    return Err(format!(
                        "abi cursor_should_hide_native({takeover}, {shown}, {core_vis})={abi_hide} != {rust_hide}"
                    ));
                }
            }
        }
    }

    Ok(())
}

#[test]
fn video_decoder_png_parity_across_standard_resolutions_and_malformed_fuzzing() -> Result<(), String>
{
    let mut rng = SimRng::new(0x504E_475F_0487_2026);
    let mut dec = VideoDecoder::new();

    for (idx, (w, h)) in [(1u32, 1u32), (300, 150), (640, 480), (800, 600)]
        .into_iter()
        .enumerate()
    {
        let mut bgra1 = vec![0u8; (w * h * 4) as usize];
        rng.fill_bytes(&mut bgra1);
        let bgra2 = mutate_bgra_frame(&bgra1, &mut rng, idx + 1);
        let png1 = core_png::encode(w, h, &bgra1);

        // 1. Standalone raw PNG decode (`video_decode_png_raw` path).
        let raw_dims = dec
            .decode_png_raw_slice(&png1)
            .map_err(|e| format!("{w}x{h} decode_png_raw_slice failed: {e:?}"))?;
        if raw_dims != (w, h) || dec.framebuffer() != bgra_to_rgba_opaque(&bgra1).as_slice() {
            return Err(format!("{w}x{h} decode_png_raw_slice parity mismatch"));
        }

        // 2. Synchronous WS keyframe decode followed immediately by XOR-RLE delta.
        let kf_wire = ws::encode_binary_frame_with_pointer_state(
            ws::FRAME_FLAG_PNG_KEYFRAME,
            (idx as u64) * 2 + 1,
            w,
            h,
            (10, 20),
            true,
            false,
            &png1,
        );
        let kf_out = dec
            .process_slice(&kf_wire, 1000.0 + (idx as f64) * 33.0)
            .map_err(|e| format!("{w}x{h} WS keyframe failed: {e:?}"))?;
        if kf_out
            != (ProcessOutcome::Keyframe {
                width: w,
                height: h,
            })
            || !dec.has_keyframe()
        {
            return Err(format!("{w}x{h} WS keyframe did not sync: {kf_out:?}"));
        }
        verify_video_invariants(&dec, Some(&bgra_to_rgba_opaque(&bgra1)), "std_res_kf")?;

        let rle = ws::encode_xor_rle(&bgra1, &bgra2)
            .map_err(|e| format!("{w}x{h} encode_xor_rle failed: {e}"))?;
        let delta_wire = ws::encode_binary_frame_with_pointer_state(
            ws::FRAME_FLAG_XOR_RLE_DELTA,
            (idx as u64) * 2 + 2,
            w,
            h,
            (11, 21),
            true,
            false,
            &rle,
        );
        let d_out = dec
            .process_slice(&delta_wire, 1016.0 + (idx as f64) * 33.0)
            .map_err(|e| format!("{w}x{h} WS delta failed: {e:?}"))?;
        if d_out != ProcessOutcome::DeltaApplied {
            return Err(format!(
                "{w}x{h} WS delta expected DeltaApplied, got {d_out:?}"
            ));
        }
        verify_video_invariants(&dec, Some(&bgra_to_rgba_opaque(&bgra2)), "std_res_delta")?;
    }

    // 3. Seeded malformed PNG fuzzing (bit flips, truncations, and random bytes) must never panic
    //    and must always invalidate `has_keyframe` while leaving framebuffer bytes intact.
    let base_bgra = vec![0x33u8; 16 * 12 * 4];
    let base_png = core_png::encode(16, 12, &base_bgra);
    for round in 0..64usize {
        dec.decode_png_raw_slice(&base_png)
            .map_err(|e| format!("fuzz reset {round}: {e:?}"))?;
        let saved_fb = dec.framebuffer().to_vec();

        let mut mutant = base_png.clone();
        match round % 4 {
            0 => {
                let cut = rng.gen_range_usize(0, mutant.len());
                mutant.truncate(cut);
            }
            1 => {
                let pos = rng.gen_range_usize(0, mutant.len());
                if let Some(slot) = mutant.get_mut(pos) {
                    *slot ^= rng.next_u8().max(1);
                }
            }
            2 => {
                let len = rng.gen_range_usize(0, 128);
                mutant = vec![0u8; len];
                rng.fill_bytes(&mut mutant);
            }
            _ => {
                // Corrupt CRC or Adler trailer bytes specifically.
                let tail_off = mutant.len().saturating_sub(rng.gen_range_usize(1, 24));
                if let Some(slot) = mutant.get_mut(tail_off) {
                    *slot ^= 0x55;
                }
            }
        }

        let res = dec.decode_png_raw_slice(&mutant);
        if res.is_ok() {
            return Err(format!("fuzz round {round} unexpectedly succeeded"));
        }
        if dec.has_keyframe() {
            return Err(format!("fuzz round {round} left has_keyframe = true"));
        }
        if dec.framebuffer() != saved_fb.as_slice() {
            return Err(format!("fuzz round {round} mutated framebuffer on error"));
        }
    }

    Ok(())
}
