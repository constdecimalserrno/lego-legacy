//! Tier 2 (`PROG-006`) compiled `tv.wasm` + `tv.html` ABI and JS/WASM VM
//! integration tests (#474).
//!
//! Verifies the actual compiled `lego_tv::server::TV_WASM` binary artifact
//! (zero imports, 100% export parity with every `wasm.<ident>` reference in
//! `TV_HTML`) and executes `TV_HTML`'s `<script>` syntax check plus real video,
//! audio, and stage-coordinate round-trips inside a real JS/WASM VM (`jsc` or
//! `node`).

use lego_legacy_core::control::json::write_json_str;
use lego_legacy_core::control::ws::{
    encode_audio_frame, encode_binary_frame_with_pointer_state, encode_xor_rle,
    FRAME_FLAG_PNG_KEYFRAME, FRAME_FLAG_XOR_RLE_DELTA,
};
use lego_tv::server::{TV_HTML, TV_WASM};
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

const WASM_MAGIC_AND_VERSION: [u8; 8] = [0x00, b'a', b's', b'm', 0x01, 0x00, 0x00, 0x00];
const WASM_SECTION_IMPORT: u8 = 2;
const WASM_SECTION_EXPORT: u8 = 7;

static VM_SCRATCH_SEQ: AtomicU64 = AtomicU64::new(1);

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(label: &str) -> Result<Self, String> {
        let base = std::env::var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let seq = VM_SCRATCH_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("lego-tv-vm-{label}-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("create scratch {}: {e}", dir.display()))?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn read_byte(bytes: &[u8], cursor: &mut usize) -> Result<u8, String> {
    let b = bytes
        .get(*cursor)
        .copied()
        .ok_or_else(|| format!("unexpected EOF in WASM at offset {}", *cursor))?;
    *cursor += 1;
    Ok(b)
}

fn read_leb128_u32(bytes: &[u8], cursor: &mut usize) -> Result<u32, String> {
    let mut result: u32 = 0;
    let mut shift: u32 = 0;
    for _ in 0..5 {
        let byte = read_byte(bytes, cursor)?;
        let low = u32::from(byte & 0x7f);
        if shift == 28 && (byte & 0x70) != 0 {
            return Err(format!(
                "LEB128 u32 overflow at WASM offset {}",
                cursor.saturating_sub(1)
            ));
        }
        result |= low << shift;
        if (byte & 0x80) == 0 {
            return Ok(result);
        }
        shift += 7;
    }
    Err(format!(
        "unterminated LEB128 u32 at WASM offset {}",
        *cursor
    ))
}

fn parse_wasm_imports_and_exports(wasm: &[u8]) -> Result<(u32, BTreeSet<String>), String> {
    if wasm.get(..WASM_MAGIC_AND_VERSION.len()) != Some(WASM_MAGIC_AND_VERSION.as_slice()) {
        return Err("TV_WASM does not start with valid WebAssembly v1 magic header".to_owned());
    }

    let mut cursor = WASM_MAGIC_AND_VERSION.len();
    let mut import_count: u32 = 0;
    let mut exports = BTreeSet::new();

    while cursor < wasm.len() {
        let section_id = read_byte(wasm, &mut cursor)?;
        let section_len = usize::try_from(read_leb128_u32(wasm, &mut cursor)?)
            .map_err(|_| "WASM section length overflow".to_owned())?;
        let end = cursor
            .checked_add(section_len)
            .ok_or_else(|| "WASM section offset overflow".to_owned())?;
        let payload = wasm.get(cursor..end).ok_or_else(|| {
            format!(
                "WASM section {section_id} claims {section_len}B past EOF ({}B)",
                wasm.len()
            )
        })?;
        cursor = end;

        match section_id {
            WASM_SECTION_IMPORT => {
                let mut pos = 0usize;
                let count = read_leb128_u32(payload, &mut pos)?;
                import_count = import_count.saturating_add(count);
            }
            WASM_SECTION_EXPORT => {
                let mut pos = 0usize;
                let count = read_leb128_u32(payload, &mut pos)?;
                for _ in 0..count {
                    let name_len = usize::try_from(read_leb128_u32(payload, &mut pos)?)
                        .map_err(|_| "WASM export name length overflow".to_owned())?;
                    let name_end = pos
                        .checked_add(name_len)
                        .ok_or_else(|| "WASM export name offset overflow".to_owned())?;
                    let name_bytes = payload
                        .get(pos..name_end)
                        .ok_or_else(|| "WASM export name past section end".to_owned())?;
                    let name = std::str::from_utf8(name_bytes)
                        .map_err(|e| format!("invalid UTF-8 WASM export name: {e}"))?;
                    pos = name_end;
                    let _kind = read_byte(payload, &mut pos)?;
                    let _index = read_leb128_u32(payload, &mut pos)?;
                    exports.insert(name.to_owned());
                }
                if pos != payload.len() {
                    return Err(format!(
                        "WASM export section had trailing bytes ({pos} != {})",
                        payload.len()
                    ));
                }
            }
            _ => {}
        }
    }

    Ok((import_count, exports))
}

fn is_js_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn is_js_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$'
}

fn extract_tv_html_wasm_symbols(html: &str) -> BTreeSet<String> {
    let bytes = html.as_bytes();
    let needle = b"wasm.";
    let mut found = BTreeSet::new();
    let mut i = 0usize;
    while i + needle.len() < bytes.len() {
        if bytes.get(i..i + needle.len()) == Some(needle.as_slice()) {
            let prev_is_ident = i
                .checked_sub(1)
                .and_then(|p| bytes.get(p).copied())
                .is_some_and(is_js_ident_continue);
            let start = i + needle.len();
            if !prev_is_ident && bytes.get(start).copied().is_some_and(is_js_ident_start) {
                let mut end = start + 1;
                while bytes.get(end).copied().is_some_and(is_js_ident_continue) {
                    end += 1;
                }
                if let Some(ident) = html.get(start..end) {
                    found.insert(ident.to_owned());
                }
                i = end;
                continue;
            }
        }
        i += 1;
    }
    found
}

fn extract_tv_html_script(html: &str) -> Result<&str, String> {
    let start_tag = "<script>";
    let end_tag = "</script>";
    let start = html
        .find(start_tag)
        .ok_or_else(|| "tv.html missing <script> tag".to_owned())?
        + start_tag.len();
    let rest = html
        .get(start..)
        .ok_or_else(|| "tv.html <script> slice out of bounds".to_owned())?;
    let end = rest
        .find(end_tag)
        .ok_or_else(|| "tv.html missing </script> tag".to_owned())?;
    rest.get(..end)
        .ok_or_else(|| "tv.html </script> slice out of bounds".to_owned())
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut i = 0usize;
    while i < input.len() {
        let b0 = input.get(i).copied().unwrap_or(0);
        let b1 = input.get(i + 1).copied();
        let b2 = input.get(i + 2).copied();

        let idx0 = usize::from(b0 >> 2);
        let idx1 = usize::from(((b0 & 0x03) << 4) | (b1.unwrap_or(0) >> 4));
        out.push(char::from(TABLE.get(idx0).copied().unwrap_or(b'A')));
        out.push(char::from(TABLE.get(idx1).copied().unwrap_or(b'A')));

        if let Some(v1) = b1 {
            let idx2 = usize::from(((v1 & 0x0f) << 2) | (b2.unwrap_or(0) >> 6));
            out.push(char::from(TABLE.get(idx2).copied().unwrap_or(b'A')));
        } else {
            out.push('=');
        }

        if let Some(v2) = b2 {
            let idx3 = usize::from(v2 & 0x3f);
            out.push(char::from(TABLE.get(idx3).copied().unwrap_or(b'A')));
        } else {
            out.push('=');
        }
        i += 3;
    }
    out
}

fn probe_js_vm(program: &str) -> bool {
    Command::new(program)
        .args([
            "-e",
            "if (typeof WebAssembly !== 'object') throw new Error('no wasm');",
        ])
        .output()
        .is_ok_and(|out| out.status.success())
}

fn find_js_vm() -> Option<String> {
    const CANDIDATES: &[&str] = &[
        "/System/Library/Frameworks/JavaScriptCore.framework/Versions/Current/Helpers/jsc",
        "jsc",
        "node",
    ];
    for &cand in CANDIDATES {
        if cand.starts_with('/') && !Path::new(cand).is_file() {
            continue;
        }
        if probe_js_vm(cand) {
            return Some(cand.to_owned());
        }
    }
    None
}

fn require_wasm_vm() -> bool {
    std::env::var("LEGO_LEGACY_REQUIRE_WASM_VM").is_ok_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

fn bgra_to_rgba(bgra: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bgra.len());
    let (chunks, _) = bgra.as_chunks::<4>();
    for &[b, g, r, _] in chunks {
        out.extend_from_slice(&[r, g, b, 255]);
    }
    out
}

#[test]
fn compiled_tv_wasm_exports_every_tv_html_symbol_with_zero_imports() -> Result<(), String> {
    let (import_count, exports) = parse_wasm_imports_and_exports(TV_WASM)?;
    assert_eq!(
        import_count, 0,
        "compiled tv.wasm must have zero imports so browser instantiate({{}}) never fails"
    );
    assert!(
        exports.contains("memory"),
        "compiled tv.wasm must export linear memory"
    );

    let html_symbols = extract_tv_html_wasm_symbols(TV_HTML);
    assert!(
        html_symbols.len() >= 15,
        "expected tv.html to reference at least 15 wasm.* symbols, found {}: {html_symbols:?}",
        html_symbols.len()
    );
    assert!(
        html_symbols.contains("memory"),
        "expected tv.html to reference wasm.memory"
    );

    let missing: Vec<&String> = html_symbols
        .iter()
        .filter(|sym| !exports.contains(*sym))
        .collect();
    assert!(
        missing.is_empty(),
        "tv.html references wasm.* symbols missing from compiled tv.wasm exports: {missing:?}\nexports: {exports:?}"
    );
    Ok(())
}

#[test]
fn compiled_tv_wasm_and_tv_html_script_execute_in_js_vm() -> Result<(), String> {
    let Some(vm_bin) = find_js_vm() else {
        if require_wasm_vm() {
            return Err(
                "LEGO_LEGACY_REQUIRE_WASM_VM=1 is set, but neither jsc nor node with WebAssembly was found"
                    .to_owned(),
            );
        }
        eprintln!(
            "skipping compiled_tv_wasm_and_tv_html_script_execute_in_js_vm: no jsc/node found"
        );
        return Ok(());
    };

    let tv_script = extract_tv_html_script(TV_HTML)?;

    // Build real WS video keyframe + XOR-RLE delta packets with pointer state.
    let (w, h) = (32u32, 24u32);
    let pixels = (w * h) as usize;
    let mut bgra1 = Vec::with_capacity(pixels * 4);
    for i in 0..pixels {
        bgra1.extend_from_slice(&[
            (i as u8).wrapping_mul(11),
            (i as u8).wrapping_mul(17),
            (i as u8).wrapping_mul(23),
            0xff,
        ]);
    }
    let mut bgra2 = bgra1.clone();
    for px in (0..pixels).step_by(5) {
        let base = px * 4;
        if let Some(chunk) = bgra2.get_mut(base..base + 4) {
            for b in chunk {
                *b = b.wrapping_add(37);
            }
        }
    }
    let rgba1 = bgra_to_rgba(&bgra1);
    let rgba2 = bgra_to_rgba(&bgra2);

    let kf_png = lego_legacy_core::png::encode(w, h, &bgra1);
    let kf_wire = encode_binary_frame_with_pointer_state(
        FRAME_FLAG_PNG_KEYFRAME,
        10,
        w,
        h,
        (12, 18),
        true,
        false,
        &kf_png,
    );
    let delta_payload = encode_xor_rle(&bgra1, &bgra2)?;
    let delta_wire = encode_binary_frame_with_pointer_state(
        FRAME_FLAG_XOR_RLE_DELTA,
        11,
        w,
        h,
        (15, 20),
        true,
        true,
        &delta_payload,
    );

    // Build real WS audio packets: seq=1 (discontinuity fade-in) and seq=2 (continuous).
    let samples: [i16; 4] = [16_384, -16_384, 8_192, -8_192];
    let audio_wire_1 = encode_audio_frame(1, lego_legacy_core::sound::RATE, &samples);
    let audio_wire_2 = encode_audio_frame(2, lego_legacy_core::sound::RATE, &samples);

    let mut js = String::with_capacity(TV_WASM.len() * 2 + tv_script.len() + 8192);
    js.push_str("'use strict';\n");
    js.push_str("function assertEq(actual, expected, label) {\n");
    js.push_str("  if (actual !== expected) throw new Error(label + ': expected ' + expected + ', got ' + actual);\n");
    js.push_str("}\n");
    js.push_str("function assertNear(actual, expected, eps, label) {\n");
    js.push_str("  if (Math.abs(actual - expected) > eps) throw new Error(label + ': expected ~' + expected + ', got ' + actual);\n");
    js.push_str("}\n");
    js.push_str("function decodeBase64(str) {\n");
    js.push_str(
        "  const alpha = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';\n",
    );
    js.push_str("  const lut = new Int16Array(128).fill(-1);\n");
    js.push_str("  for (let i = 0; i < alpha.length; i++) lut[alpha.charCodeAt(i)] = i;\n");
    js.push_str("  const clean = str.replace(/=+$/, '');\n");
    js.push_str("  const out = new Uint8Array(Math.floor(clean.length * 3 / 4));\n");
    js.push_str("  let o = 0, buf = 0, bits = 0;\n");
    js.push_str("  for (let i = 0; i < clean.length; i++) {\n");
    js.push_str("    const v = lut[clean.charCodeAt(i)];\n");
    js.push_str("    if (v < 0) throw new Error('invalid base64 char');\n");
    js.push_str("    buf = (buf << 6) | v;\n");
    js.push_str("    bits += 6;\n");
    js.push_str("    if (bits >= 8) { bits -= 8; out[o++] = (buf >> bits) & 0xff; }\n");
    js.push_str("  }\n");
    js.push_str("  return out;\n");
    js.push_str("}\n");

    js.push_str("const TV_SCRIPT = ");
    write_json_str(&mut js, tv_script);
    js.push_str(";\n");
    // 1. Validate that the entire <script> block in tv.html parses cleanly in strict JS.
    js.push_str("new Function(TV_SCRIPT);\n");

    let _ = writeln!(
        js,
        "const WASM_BYTES = decodeBase64('{}');",
        encode_base64(TV_WASM)
    );
    let _ = writeln!(
        js,
        "const KF_PNG = decodeBase64('{}');",
        encode_base64(&kf_png)
    );
    let _ = writeln!(
        js,
        "const KF_WIRE = decodeBase64('{}');",
        encode_base64(&kf_wire)
    );
    let _ = writeln!(
        js,
        "const DELTA_WIRE = decodeBase64('{}');",
        encode_base64(&delta_wire)
    );
    let _ = writeln!(
        js,
        "const RGBA1 = decodeBase64('{}');",
        encode_base64(&rgba1)
    );
    let _ = writeln!(
        js,
        "const RGBA2 = decodeBase64('{}');",
        encode_base64(&rgba2)
    );
    let _ = writeln!(
        js,
        "const AUDIO1 = decodeBase64('{}');",
        encode_base64(&audio_wire_1)
    );
    let _ = writeln!(
        js,
        "const AUDIO2 = decodeBase64('{}');",
        encode_base64(&audio_wire_2)
    );
    let _ = writeln!(js, "const FRAME_W = {w}, FRAME_H = {h};");

    js.push_str(
        r#"
// 2. Instantiate actual compiled tv.wasm with empty imports {}.
const mod = new WebAssembly.Module(WASM_BYTES);
const inst = new WebAssembly.Instance(mod, {});
const wasm = inst.exports;

// 3. Video synchronous PNG keyframe -> framebuffer parity -> XOR-RLE delta -> video_decode_png_raw.
const kfInPtr = wasm.video_input_reserve(KF_WIRE.length) >>> 0;
new Uint8Array(wasm.memory.buffer, kfInPtr, KF_WIRE.length).set(KF_WIRE);
assertEq(wasm.video_process_frame(KF_WIRE.length, 1000.0), 0, 'keyframe rc');
assertEq(wasm.video_pending_width(), FRAME_W, 'pending width');
assertEq(wasm.video_pending_height(), FRAME_H, 'pending height');
assertEq(wasm.video_frame_width(), FRAME_W, 'sync keyframe width');
assertEq(wasm.video_frame_height(), FRAME_H, 'sync keyframe height');
assertEq(wasm.video_payload_len(), KF_PNG.length, 'keyframe payload len');
const payloadPtr = wasm.video_payload_ptr() >>> 0;
const payloadBytes = new Uint8Array(wasm.memory.buffer, payloadPtr, KF_PNG.length);
for (let i = 0; i < KF_PNG.length; i++) {
  if (payloadBytes[i] !== KF_PNG[i]) {
    throw new Error('keyframe payload mismatch at byte ' + i);
  }
}
// Synchronous WASM PNG decode populated the framebuffer immediately (no commit_keyframe needed).
assertEq(wasm.video_framebuffer_len(), RGBA1.length, 'sync keyframe fb byte len');
const kfFbActual = new Uint8Array(wasm.memory.buffer, wasm.video_framebuffer_ptr() >>> 0, RGBA1.length);
for (let i = 0; i < RGBA1.length; i++) {
  if (kfFbActual[i] !== RGBA1[i]) {
    throw new Error('sync keyframe fb mismatch at byte ' + i + ': expected ' + RGBA1[i] + ', got ' + kfFbActual[i]);
  }
}
assertEq(wasm.video_last_flip(), 10, 'keyframe flip');
assertEq(wasm.video_has_pointer(), 1, 'keyframe has_pointer');
assertEq(wasm.video_pointer_x(), 12, 'keyframe pointer_x');
assertEq(wasm.video_pointer_y(), 18, 'keyframe pointer_y');
assertEq(wasm.video_pointer_shown(), 1, 'keyframe pointer_shown');
assertEq(wasm.video_cursor_blank(), 0, 'keyframe cursor_blank');
assertEq(wasm.video_cursor_visible(), 1, 'keyframe cursor_visible');

// Apply XOR-RLE delta directly onto the synchronously decoded PNG keyframe.
const deltaInPtr = wasm.video_input_reserve(DELTA_WIRE.length) >>> 0;
new Uint8Array(wasm.memory.buffer, deltaInPtr, DELTA_WIRE.length).set(DELTA_WIRE);
assertEq(wasm.video_process_frame(DELTA_WIRE.length, 1016.0), 1, 'delta rc');
assertEq(wasm.video_frame_width(), FRAME_W, 'frame width');
assertEq(wasm.video_frame_height(), FRAME_H, 'frame height');
assertEq(wasm.video_framebuffer_len(), RGBA2.length, 'framebuffer byte len');
const fbPtr = wasm.video_framebuffer_ptr() >>> 0;
const fbActual = new Uint8Array(wasm.memory.buffer, fbPtr, RGBA2.length);
for (let i = 0; i < RGBA2.length; i++) {
  if (fbActual[i] !== RGBA2[i]) {
    throw new Error('framebuffer mismatch at byte ' + i + ': expected ' + RGBA2[i] + ', got ' + fbActual[i]);
  }
}
assertEq(wasm.video_last_flip(), 11, 'delta flip');
assertEq(wasm.video_pointer_x(), 15, 'delta pointer_x');
assertEq(wasm.video_pointer_y(), 20, 'delta pointer_y');
assertEq(wasm.video_pointer_shown(), 1, 'delta pointer_shown');
assertEq(wasm.video_cursor_blank(), 1, 'delta cursor_blank');
assertEq(wasm.video_cursor_visible(), 0, 'delta cursor_visible');

// Standalone video_decode_png_raw round-trip (valid PNG then malformed PNG).
const rawInPtr = wasm.video_input_reserve(KF_PNG.length) >>> 0;
new Uint8Array(wasm.memory.buffer, rawInPtr, KF_PNG.length).set(KF_PNG);
assertEq(wasm.video_decode_png_raw(KF_PNG.length), 0, 'video_decode_png_raw rc');
assertEq(wasm.video_frame_width(), FRAME_W, 'raw png width');
assertEq(wasm.video_frame_height(), FRAME_H, 'raw png height');
const rawFbActual = new Uint8Array(wasm.memory.buffer, wasm.video_framebuffer_ptr() >>> 0, RGBA1.length);
for (let i = 0; i < RGBA1.length; i++) {
  if (rawFbActual[i] !== RGBA1[i]) {
    throw new Error('raw png fb mismatch at byte ' + i);
  }
}
new Uint8Array(wasm.memory.buffer, wasm.video_input_reserve(4) >>> 0, 4).set([1, 2, 3, 4]);
assertEq(wasm.video_decode_png_raw(4), -6, 'video_decode_png_raw bad rc');

// Backwards-compatible reserve_framebuffer + commit_keyframe path still works for tv.html.
const fbReservePtr = wasm.video_framebuffer_reserve(FRAME_W, FRAME_H) >>> 0;
if (fbReservePtr === 0) throw new Error('video_framebuffer_reserve returned null');
new Uint8Array(wasm.memory.buffer, fbReservePtr, RGBA1.length).set(RGBA1);
assertEq(wasm.video_commit_keyframe(FRAME_W, FRAME_H), 0, 'commit_keyframe rc');

assertEq(wasm.cursor_is_overlay_visible(1, 0), 1, 'cursor_is_overlay_visible shown+nonblank');
assertEq(wasm.cursor_is_overlay_visible(1, 1), 0, 'cursor_is_overlay_visible shown+blank');
assertEq(wasm.cursor_should_hide_native(1, 1, 0), 1, 'cursor_should_hide_native takeover+hidden');
assertEq(wasm.cursor_should_hide_native(0, 1, 0), 0, 'cursor_should_hide_native not takeover');

// 4. Audio seq=1 discontinuity + seq=2 continuous round-trip.
const a1Ptr = wasm.audio_input_reserve(AUDIO1.length) >>> 0;
new Uint8Array(wasm.memory.buffer, a1Ptr, AUDIO1.length).set(AUDIO1);
assertEq(wasm.audio_process_frame(AUDIO1.length), 2, 'audio1 frames');
assertEq(wasm.audio_sample_rate(), 22050, 'audio1 rate');
assertEq(wasm.audio_last_seq(), 1, 'audio1 seq');
assertEq(wasm.audio_discontinuity(), 1, 'audio1 discontinuity');
const a1Left = new Float32Array(wasm.memory.buffer, wasm.audio_left_ptr() >>> 0, 2);
const a1Right = new Float32Array(wasm.memory.buffer, wasm.audio_right_ptr() >>> 0, 2);
// 2-sample fade-in ramp: gain[0]=0.5 -> 0.5*0.5=0.25, gain[1]=1.0 -> 0.25*1.0=0.25.
assertNear(a1Left[0], 0.25, 1e-5, 'audio1 left[0]');
assertNear(a1Right[0], -0.25, 1e-5, 'audio1 right[0]');
assertNear(a1Left[1], 0.25, 1e-5, 'audio1 left[1]');
assertNear(a1Right[1], -0.25, 1e-5, 'audio1 right[1]');

const a2Ptr = wasm.audio_input_reserve(AUDIO2.length) >>> 0;
new Uint8Array(wasm.memory.buffer, a2Ptr, AUDIO2.length).set(AUDIO2);
assertEq(wasm.audio_process_frame(AUDIO2.length), 2, 'audio2 frames');
assertEq(wasm.audio_last_seq(), 2, 'audio2 seq');
assertEq(wasm.audio_discontinuity(), 0, 'audio2 continuous');
const a2Left = new Float32Array(wasm.memory.buffer, wasm.audio_left_ptr() >>> 0, 2);
const a2Right = new Float32Array(wasm.memory.buffer, wasm.audio_right_ptr() >>> 0, 2);
assertNear(a2Left[0], 0.5, 1e-5, 'audio2 left[0]');
assertNear(a2Right[0], -0.5, 1e-5, 'audio2 right[0]');
assertNear(a2Left[1], 0.25, 1e-5, 'audio2 left[1]');
assertNear(a2Right[1], -0.25, 1e-5, 'audio2 right[1]');

// 5. stage_map_point round-trips (1:1, letterboxed 16:9->4:3, pillarbox clamp, degenerate rect).
assertEq(wasm.stage_map_point(420, 290, 100, 50, 640, 480, 640, 480), 1, 'stage_map 1:1 center');
assertEq(wasm.stage_mapped_x(), 320, 'stage_map 1:1 center x');
assertEq(wasm.stage_mapped_y(), 240, 'stage_map 1:1 center y');

assertEq(wasm.stage_map_point(240, 0, 0, 0, 1920, 1080, 640, 480), 1, 'stage_map letterbox origin');
assertEq(wasm.stage_mapped_x(), 0, 'stage_map letterbox origin x');
assertEq(wasm.stage_mapped_y(), 0, 'stage_map letterbox origin y');

assertEq(wasm.stage_map_point(50, 540, 0, 0, 1920, 1080, 640, 480), 1, 'stage_map pillarbox clamp');
assertEq(wasm.stage_mapped_x(), 0, 'stage_map pillarbox clamp x');
assertEq(wasm.stage_mapped_y(), 240, 'stage_map pillarbox clamp y');

assertEq(wasm.stage_map_point(10, 10, 0, 0, 0, 480, 640, 480), 0, 'stage_map degenerate rect');

const log = typeof print === 'function' ? print : console.log;
log('WASM_VM_OK');
"#,
    );

    let scratch = ScratchDir::new("wasm-vm")?;
    let harness_path = scratch.path().join("tv_wasm_vm_check.js");
    std::fs::write(&harness_path, js.as_bytes())
        .map_err(|e| format!("write {}: {e}", harness_path.display()))?;

    let out = Command::new(&vm_bin)
        .arg(&harness_path)
        .output()
        .map_err(|e| format!("run JS/WASM VM `{vm_bin}`: {e}"))?;

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "JS/WASM VM `{vm_bin}` failed (status {}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status
    );
    assert!(
        stdout.contains("WASM_VM_OK"),
        "expected WASM_VM_OK sentinel from `{vm_bin}`, got:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    Ok(())
}
