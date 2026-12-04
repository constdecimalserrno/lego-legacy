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

struct Frame640x480Fixture {
    kf_png: Vec<u8>,
    kf_wire: Vec<u8>,
    delta_wire: Vec<u8>,
    rgba1: Vec<u8>,
    rgba2: Vec<u8>,
}

fn build_640x480_fixture() -> Result<Frame640x480Fixture, String> {
    let (w, h) = (640u32, 480u32);
    let pixels = (w * h) as usize;
    let mut bgra1 = Vec::with_capacity(pixels * 4);
    for y in 0..h {
        for x in 0..w {
            let b = ((x.wrapping_mul(3) ^ y.wrapping_mul(5)).wrapping_add(17)) as u8;
            let g = ((x.wrapping_mul(7).wrapping_add(y.wrapping_mul(11))) ^ 0x5a) as u8;
            let r = ((x.wrapping_mul(13) ^ y.wrapping_mul(2)).wrapping_add(91)) as u8;
            bgra1.extend_from_slice(&[b, g, r, 0xff]);
        }
    }
    let mut bgra2 = bgra1.clone();
    // Mutate representative pixels across the entire 640x480 frame, including
    // both inside and outside the legacy 300x150 default canvas box.
    for &(x, y) in &[
        (0u32, 0u32),
        (299, 149),
        (300, 150),
        (450, 320),
        (600, 440),
        (639, 479),
    ] {
        let base = ((y * w + x) as usize) * 4;
        if let Some(chunk) = bgra2.get_mut(base..base + 4) {
            chunk[0] = chunk[0].wrapping_add(41);
            chunk[1] = chunk[1].wrapping_add(73);
            chunk[2] = chunk[2].wrapping_add(109);
            chunk[3] = 0xff;
        }
    }
    let rgba1 = bgra_to_rgba(&bgra1);
    let rgba2 = bgra_to_rgba(&bgra2);
    let kf_png = lego_legacy_core::png::encode(w, h, &bgra1);
    let kf_wire = encode_binary_frame_with_pointer_state(
        FRAME_FLAG_PNG_KEYFRAME,
        100,
        w,
        h,
        (320, 240),
        true,
        false,
        &kf_png,
    );
    let delta_payload = encode_xor_rle(&bgra1, &bgra2)?;
    let delta_wire = encode_binary_frame_with_pointer_state(
        FRAME_FLAG_XOR_RLE_DELTA,
        101,
        w,
        h,
        (600, 440),
        true,
        false,
        &delta_payload,
    );
    Ok(Frame640x480Fixture {
        kf_png,
        kf_wire,
        delta_wire,
        rgba1,
        rgba2,
    })
}

fn run_js_harness(label: &str, js: &str, sentinel: &str) -> Result<(), String> {
    let Some(vm_bin) = find_js_vm() else {
        if require_wasm_vm() {
            return Err(
                "LEGO_LEGACY_REQUIRE_WASM_VM=1 is set, but neither jsc nor node with WebAssembly was found"
                    .to_owned(),
            );
        }
        eprintln!("skipping {label}: no jsc/node found");
        return Ok(());
    };
    let scratch = ScratchDir::new(label)?;
    let harness_path = scratch.path().join(format!("{label}.js"));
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
        "JS/WASM VM `{vm_bin}` failed for {label} (status {}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status
    );
    assert!(
        stdout.contains(sentinel),
        "expected {sentinel} sentinel from `{vm_bin}` for {label}, got:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    Ok(())
}

#[test]
fn tv_html_removes_decode_canvas_and_uses_webgpu_sync_wasm_path() {
    for forbidden in [
        "decodeCanvas",
        "decodeCtx",
        "decodePngBlob",
        "createImageBitmap",
        "frameQueue",
        "drainVideoQueue",
        "MAX_QUEUED_DELTAS",
    ] {
        assert!(
            !TV_HTML.contains(forbidden),
            "tv.html must not contain legacy async JS decode symbol `{forbidden}`"
        );
    }
    for required in [
        "navigator.gpu",
        "writeTexture",
        "video_decode_png_raw",
        "getContext('webgpu')",
    ] {
        assert!(
            TV_HTML.contains(required),
            "tv.html must contain WebGPU / synchronous WASM symbol `{required}`"
        );
    }
    // Variant A ASCII 4-stud LEGO brick + LEGACY block logo must be present (zero generic flat bars).
    assert!(
        TV_HTML.contains("ascii-logo")
            && TV_HTML.contains("▄▄  ▄▄  ▄▄  ▄▄")
            && TV_HTML.contains("LEGO")
            && TV_HTML.contains("logo-legacy"),
        "tv.html must include Variant A's ASCII 4-stud LEGO brick + LEGACY logo"
    );
    assert!(
        !TV_HTML.contains("brand-bricks"),
        "tv.html must not contain generic flat .brand-bricks bars"
    );
}

#[test]
fn compiled_tv_wasm_decodes_full_640x480_keyframe_and_delta_bit_exact() -> Result<(), String> {
    let Frame640x480Fixture {
        kf_wire,
        delta_wire,
        rgba1,
        rgba2,
        ..
    } = build_640x480_fixture()?;

    let mut js = String::with_capacity(TV_WASM.len() * 2 + rgba1.len() * 3 + 8192);
    js.push_str("'use strict';\n");
    js.push_str("function assertEq(a, b, lbl) { if (a !== b) throw new Error(lbl + ': expected ' + b + ', got ' + a); }\n");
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
    js.push_str("    if (v < 0) throw new Error('invalid base64');\n");
    js.push_str("    buf = (buf << 6) | v; bits += 6;\n");
    js.push_str("    if (bits >= 8) { bits -= 8; out[o++] = (buf >> bits) & 0xff; }\n");
    js.push_str("  }\n");
    js.push_str("  return out;\n");
    js.push_str("}\n");

    let _ = writeln!(
        js,
        "const WASM_BYTES = decodeBase64('{}');",
        encode_base64(TV_WASM)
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

    js.push_str(
        r#"
const inst = new WebAssembly.Instance(new WebAssembly.Module(WASM_BYTES), {});
const wasm = inst.exports;

function checkFullFrame(actual, expected, tag) {
  assertEq(actual.length, 640 * 480 * 4, tag + ' len');
  const spots = [[0, 0], [299, 149], [300, 150], [600, 440], [639, 479]];
  for (const [x, y] of spots) {
    const off = (y * 640 + x) * 4;
    for (let c = 0; c < 4; c++) {
      assertEq(actual[off + c], expected[off + c], tag + ' px(' + x + ',' + y + ')[' + c + ']');
    }
  }
  for (let i = 0; i < expected.length; i++) {
    if (actual[i] !== expected[i]) {
      throw new Error(tag + ' mismatch at byte ' + i + ': expected ' + expected[i] + ', got ' + actual[i]);
    }
  }
}

const kfPtr = wasm.video_input_reserve(KF_WIRE.length) >>> 0;
new Uint8Array(wasm.memory.buffer, kfPtr, KF_WIRE.length).set(KF_WIRE);
assertEq(wasm.video_process_frame(KF_WIRE.length, 1000.0), 0, '640x480 keyframe rc');
assertEq(wasm.video_frame_width(), 640, '640x480 kf width');
assertEq(wasm.video_frame_height(), 480, '640x480 kf height');
checkFullFrame(
  new Uint8Array(wasm.memory.buffer, wasm.video_framebuffer_ptr() >>> 0, wasm.video_framebuffer_len()),
  RGBA1,
  '640x480 keyframe'
);

const dPtr = wasm.video_input_reserve(DELTA_WIRE.length) >>> 0;
new Uint8Array(wasm.memory.buffer, dPtr, DELTA_WIRE.length).set(DELTA_WIRE);
assertEq(wasm.video_process_frame(DELTA_WIRE.length, 1016.0), 1, '640x480 delta rc');
checkFullFrame(
  new Uint8Array(wasm.memory.buffer, wasm.video_framebuffer_ptr() >>> 0, wasm.video_framebuffer_len()),
  RGBA2,
  '640x480 delta'
);

const log = typeof print === 'function' ? print : console.log;
log('WASM_640X480_OK');
"#,
    );

    run_js_harness("wasm-640x480", &js, "WASM_640X480_OK")
}

#[test]
fn tv_html_script_webgpu_2d_fallback_and_tuning_races_in_js_vm() -> Result<(), String> {
    let tv_script = extract_tv_html_script(TV_HTML)?;
    let Frame640x480Fixture {
        kf_png,
        kf_wire,
        delta_wire,
        rgba1,
        rgba2,
    } = build_640x480_fixture()?;
    // Smaller 320x240 keyframe to prove WebGPU recreates texture & bindGroup cleanly on resize.
    let small_bgra = vec![0x44u8; 320 * 240 * 4];
    let small_png = lego_legacy_core::png::encode(320, 240, &small_bgra);
    let small_wire = encode_binary_frame_with_pointer_state(
        FRAME_FLAG_PNG_KEYFRAME,
        99,
        320,
        240,
        (160, 120),
        true,
        false,
        &small_png,
    );

    let mut js =
        String::with_capacity(TV_WASM.len() * 2 + tv_script.len() + rgba1.len() * 3 + 16384);
    js.push_str("'use strict';\n");
    js.push_str("function assertEq(a, b, lbl) { if (a !== b) throw new Error(lbl + ': expected ' + b + ', got ' + a); }\n");
    js.push_str("function assertTrue(cond, lbl) { if (!cond) throw new Error('assertion failed: ' + lbl); }\n");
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
    js.push_str("    if (v < 0) throw new Error('invalid base64');\n");
    js.push_str("    buf = (buf << 6) | v; bits += 6;\n");
    js.push_str("    if (bits >= 8) { bits -= 8; out[o++] = (buf >> bits) & 0xff; }\n");
    js.push_str("  }\n");
    js.push_str("  return out;\n");
    js.push_str("}\n");

    js.push_str("const TV_SCRIPT = ");
    write_json_str(&mut js, tv_script);
    js.push_str(";\n");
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
        "const SMALL_WIRE = decodeBase64('{}');",
        encode_base64(&small_wire)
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

    js.push_str(
        r#"
function assertFull640x480(actual, expected, tag) {
  assertEq(actual.length, 640 * 480 * 4, tag + ' byte length');
  const spots = [[0, 0], [299, 149], [300, 150], [600, 440], [639, 479]];
  for (const [x, y] of spots) {
    const off = (y * 640 + x) * 4;
    for (let c = 0; c < 4; c++) {
      assertEq(actual[off + c], expected[off + c], tag + ' px(' + x + ',' + y + ')[' + c + ']');
    }
  }
  for (let i = 0; i < expected.length; i++) {
    if (actual[i] !== expected[i]) {
      throw new Error(tag + ' byte mismatch at ' + i + ': expected ' + expected[i] + ', got ' + actual[i]);
    }
  }
}

function makeClassList(initial) {
  const set = new Set(initial || []);
  return {
    add(...cls) { for (const c of cls) set.add(c); },
    remove(...cls) { for (const c of cls) set.delete(c); },
    contains(c) { return set.has(c); },
    toggle(c, force) {
      if (force === undefined) {
        if (set.has(c)) { set.delete(c); return false; }
        set.add(c); return true;
      }
      if (force) set.add(c); else set.delete(c);
      return Boolean(force);
    }
  };
}

function makeMockElement(id, tag, initialClasses) {
  const listeners = new Map();
  const children = [];
  let textContentVal = '';
  let lockedContextKind = null;
  let lastPutImageData = null;
  const el = {
    id: id || '',
    tagName: (tag || 'DIV').toUpperCase(),
    width: 640,
    height: 480,
    clientWidth: 800,
    clientHeight: 600,
    value: '80',
    get textContent() { return textContentVal; },
    set textContent(v) { textContentVal = String(v == null ? '' : v); children.length = 0; },
    innerHTML: '',
    title: '',
    tabIndex: 0,
    dataset: {},
    style: {},
    parentNode: null,
    className: (initialClasses || []).join(' '),
    classList: makeClassList(initialClasses),
    children,
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(fn);
    },
    dispatch(type, ev) {
      for (const fn of (listeners.get(type) || [])) fn(ev);
    },
    getBoundingClientRect() { return { left: 0, top: 0, width: el.width, height: el.height }; },
    focus() {},
    click() { if (el.disabled) return; if (typeof el.onclick === 'function') el.onclick(); },
    append(...nodes) { for (const n of nodes) { children.push(n); n.parentNode = el; } },
    appendChild(n) { children.push(n); n.parentNode = el; return n; },
    replaceWith(replacement) {
      if (el._onReplace) el._onReplace(replacement);
    },
    getLastPutImageData() { return lastPutImageData; },
    getLockedContextKind() { return lockedContextKind; },
    getContext(kind) {
      // Enforce the real HTML5 Canvas rule: once a context kind is locked, a different kind returns null.
      if (lockedContextKind && lockedContextKind !== kind) return null;
      lockedContextKind = kind;
      if (kind === '2d') {
        return {
          clearRect() {}, save() {}, restore() {}, beginPath() {}, moveTo() {}, lineTo() {},
          stroke() {}, fillRect() {}, arc() {},
          putImageData(imgData, dx, dy) {
            assertEq(dx, 0, '2d putImageData dx');
            assertEq(dy, 0, '2d putImageData dy');
            lastPutImageData = {
              width: imgData.width,
              height: imgData.height,
              data: new Uint8Array(imgData.data.buffer, imgData.data.byteOffset, imgData.data.byteLength).slice()
            };
          }
        };
      }
      if (kind === 'webgpu') {
        return {
          configured: null,
          configure(cfg) { this.configured = cfg; },
          getCurrentTexture() { return { createView() { return { _kind: 'swapView' }; } }; }
        };
      }
      return null;
    }
  };
  return el;
}

function createBrowserEnv(opts) {
  let nowMs = 1000;
  let nextTimerId = 1;
  const timers = new Map();
  const elements = new Map();
  const wsSockets = [];
  const sseSources = [];
  const fetchCalls = [];
  const fetchPosts = [];
  const windowListeners = new Map();
  let createdWebGpu = null;
  let createdAudioCtx = null;
  let createdGainNode = null;
  let resolveDeviceLost = null;
  let adapterAvailable = Boolean(opts.webgpu);
  let throwOnWriteTexture = Boolean(opts.throwOnWriteTexture);

  const ids = [
    ['tvRoot', 'DIV', []], ['stageArea', 'MAIN', []], ['viewport', 'DIV', ['viewport']],
    ['stage', 'CANVAS', []], ['overlay', 'CANVAS', []], ['inputStrip', 'DIV', []],
    ['tuningOverlay', 'DIV', ['tuning-overlay', 'visible']], ['tuningTitle', 'DIV', []],
    ['tuningSub', 'DIV', []], ['modePill', 'SPAN', []], ['modeLabel', 'SPAN', []],
    ['wasmChip', 'SPAN', ['chip', 'wasm-ok']], ['streamChip', 'SPAN', []], ['streamLabel', 'SPAN', []],
    ['npTitle', 'SPAN', []], ['npRoute', 'SPAN', []], ['npFlip', 'SPAN', []],
    ['npClock', 'SPAN', []], ['npPace', 'SPAN', []], ['npSource', 'SPAN', []],
    ['progressFill', 'DIV', []], ['upNextBox', 'DIV', []], ['upNextVal', 'SPAN', []],
    ['btnPrev', 'BUTTON', []], ['btnNext', 'BUTTON', []], ['btnShuffle', 'BUTTON', []],
    ['btnPinShow', 'BUTTON', []], ['btnSound', 'BUTTON', []], ['volSlider', 'INPUT', []],
    ['btnTakeover', 'BUTTON', []], ['btnGuide', 'BUTTON', []], ['btnAgentPanel', 'BUTTON', []],
    ['btnReticle', 'BUTTON', []], ['btnPinHud', 'BUTTON', []], ['btnFullscreen', 'BUTTON', []],
    ['guideDrawer', 'SECTION', ['deck-pane', 'open']], ['agentDrawer', 'SECTION', ['deck-pane']], ['humanStrip', 'DIV', []],
    ['btnPauseResume', 'BUTTON', []], ['btnSendEsc', 'BUTTON', []], ['coordReadout', 'SPAN', []],
    ['btnReleaseAgent', 'BUTTON', []], ['toast', 'DIV', []], ['btnCloseGuide', 'BUTTON', []],
    ['btnRefreshPlaylist', 'BUTTON', []], ['btnCloseAgent', 'BUTTON', []],
    ['hintForm', 'FORM', []], ['hintInput', 'INPUT', []], ['btnClearHint', 'BUTTON', []],
    ['runnableCount', 'SPAN', []], ['routeCount', 'SPAN', []], ['titleLaunchList', 'DIV', []],
    ['routeList', 'UL', []], ['agentOwnerBadge', 'SPAN', []], ['agentQueued', 'SPAN', []],
    ['goalText', 'DIV', []], ['subgoalList', 'UL', []], ['thoughtBox', 'DIV', []],
    ['commentaryBox', 'DIV', []], ['activeHint', 'DIV', []], ['actionFeed', 'UL', []],
    // Docked Broadcast Deck & EPG interactive elements (#498)
    ['controlDeck', 'ASIDE', []], ['tabPlayRoutes', 'BUTTON', []], ['tabLiveAgent', 'BUTTON', []],
    ['epgBar', 'FOOTER', []], ['epgRail', 'DIV', []], ['epgSummary', 'SPAN', []],
    ['btnCrt', 'BUTTON', []], ['hostAudioBadge', 'SPAN', []], ['btnPlayNative', 'BUTTON', []],
    ['btnPlayFree', 'BUTTON', []],
    ['btnAgentStage', 'BUTTON', []], ['btnRouteScope', 'BUTTON', []], ['deckChannelBadge', 'SPAN', []],
    ['deckStatusTag', 'SPAN', []], ['deckPressing', 'SPAN', []], ['deckAudioNotes', 'DIV', []],
    ['deckDiagBox', 'DIV', []], ['signalCard', 'DIV', []], ['signalTag', 'SPAN', []],
    ['signalTitle', 'DIV', []], ['signalReason', 'DIV', []], ['signalPath', 'DIV', []],
    ['signalActionBtn', 'BUTTON', []]
  ];
  for (const [id, tag, cls] of ids) {
    const el = makeMockElement(id, tag, cls);
    elements.set(id, el);
  }
  const registerStageReplace = el => {
    el._onReplace = replacement => {
      replacement.id = 'stage';
      elements.set('stage', replacement);
      registerStageReplace(replacement);
    };
  };
  registerStageReplace(elements.get('stage'));

  class MockWebSocket {
    constructor(url) {
      this.url = url;
      this.binaryType = 'blob';
      this.closed = false;
      wsSockets.push(this);
    }
    close() { this.closed = true; }
  }

  class MockEventSource {
    constructor(url) {
      this.url = url;
      this.listeners = new Map();
      sseSources.push(this);
    }
    addEventListener(type, fn) {
      if (!this.listeners.has(type)) this.listeners.set(type, []);
      this.listeners.get(type).push(fn);
    }
    emit(type, payload) {
      const fns = this.listeners.get(type) || [];
      for (const fn of fns) fn({ data: JSON.stringify(payload) });
    }
    close() {}
  }

  class MockImageData {
    constructor(data, w, h) {
      this.data = data;
      this.width = w;
      this.height = h;
    }
  }

  class MockAudioContext {
    constructor() {
      this.state = 'running';
      this.currentTime = 0;
      this.destination = { _kind: 'dest' };
      this.resumeCalls = 0;
      createdAudioCtx = this;
    }
    resume() {
      this.resumeCalls++;
      this.state = 'running';
      return Promise.resolve();
    }
    createGain() {
      const gainParam = {
        value: 1,
        ramps: [],
        cancelScheduledValues() {},
        setValueAtTime(v) { this.value = v; },
        linearRampToValueAtTime(v) { this.value = v; this.ramps.push(v); },
        setTargetAtTime(v) { this.value = v; }
      };
      const node = { gain: gainParam, connect() {} };
      createdGainNode = node;
      return node;
    }
    createBuffer(channels, frames, rate) {
      return { channels, frames, rate, copyToChannel() {} };
    }
    createBufferSource() {
      return {
        buffer: null,
        onended: null,
        connect() {},
        start() {},
        stop() { if (typeof this.onended === 'function') this.onended(); },
        disconnect() {}
      };
    }
  }

  const gpuMock = opts.webgpu ? {
    getPreferredCanvasFormat() { return 'bgra8unorm'; },
    async requestAdapter() {
      if (!adapterAvailable) return null;
      return {
        async requestDevice() {
          const writes = [];
          const textures = [];
          const samplers = [];
          const pipelines = [];
          let submits = 0;
          const lost = new Promise(resolve => { resolveDeviceLost = resolve; });
          const device = {
            lost,
            createShaderModule(desc) { return { _kind: 'shader', code: desc.code }; },
            createSampler(desc) { samplers.push(desc); return { _kind: 'sampler', desc }; },
            createRenderPipeline(desc) {
              pipelines.push(desc);
              return { _kind: 'pipeline', getBindGroupLayout(i) { return { _kind: 'bgl', index: i }; } };
            },
            createTexture(desc) {
              const t = { _kind: 'texture', desc, destroyed: false, createView() { return { _kind: 'texView', desc }; }, destroy() { this.destroyed = true; } };
              textures.push(t);
              return t;
            },
            createBindGroup(desc) { return { _kind: 'bg', desc }; },
            createCommandEncoder() {
              return {
                beginRenderPass() {
                  return { setPipeline() {}, setBindGroup() {}, draw(v) { assertEq(v, 3, 'fullscreen tri draw(3)'); }, end() {} };
                },
                finish() { return { _kind: 'cmdbuf' }; }
              };
            },
            queue: {
              writeTexture(dst, data, layout, size) {
                if (throwOnWriteTexture) throw new Error('simulated transient WebGPU upload error');
                const copy = new Uint8Array(data.buffer, data.byteOffset, data.byteLength).slice();
                writes.push({ dst, layout, size, bytes: copy });
              },
              submit(cmds) { submits += cmds.length; }
            }
          };
          createdWebGpu = { device, writes, textures, samplers, pipelines, getSubmits: () => submits };
          return device;
        }
      };
    }
  } : undefined;

  const mockFetch = async (url, init) => {
    fetchCalls.push(url);
    if (init && init.method === 'POST') {
      fetchPosts.push({ url, body: init.body ? JSON.parse(init.body) : null });
    }
    if (url === '/tv.wasm') {
      if (opts.failWasmStatus) {
        return { ok: false, status: opts.failWasmStatus, arrayBuffer: async () => new ArrayBuffer(0) };
      }
      const makeWasmRes = () => {
        const ab = WASM_BYTES.buffer.slice(WASM_BYTES.byteOffset, WASM_BYTES.byteOffset + WASM_BYTES.byteLength);
        return {
          ok: true,
          status: 200,
          clone: makeWasmRes,
          arrayBuffer: async () => ab
        };
      };
      return makeWasmRes();
    }
    if (url === '/api/tv/status') {
      if (opts.failInitialStatus) return { ok: false, json: async () => ({}) };
      if (opts.statusPayload) return { ok: true, json: async () => opts.statusPayload };
      return { ok: true, json: async () => ({ ok: true, generation: 1, mode: 'script', local_audio: Boolean(opts.localAudio), now_playing: { title: 'legoland', title_name: 'LEGOLAND', route: 'intro', flips: 1, max_flip: 100, declared_ms: 100 } }) };
    }
    if (url === '/api/frame.png') {
      const ab = KF_PNG.buffer.slice(KF_PNG.byteOffset, KF_PNG.byteOffset + KF_PNG.byteLength);
      return { ok: true, arrayBuffer: async () => ab };
    }
    if (url === '/api/tv/playlist') {
      if (opts.playlistPayload) return { ok: true, json: async () => opts.playlistPayload };
      return { ok: true, json: async () => ({ runnable_titles: [], entries: [], roster: [] }) };
    }
    if (url === '/api/meta') {
      return { ok: true, json: async () => ({ guide: {} }) };
    }
    return { ok: true, json: async () => ({ ok: true }) };
  };

  const env = {
    document: {
      hidden: false,
      activeElement: null,
      fullscreenElement: null,
      documentElement: { requestFullscreen: async () => {} },
      exitFullscreen: async () => {},
      getElementById(id) { return elements.get(id) || null; },
      createElement(tag) { return makeMockElement('', tag, []); },
      querySelectorAll() { return []; },
      addEventListener() {}
    },
    window: {
      AudioContext: MockAudioContext,
      addEventListener(type, fn) {
        if (!windowListeners.has(type)) windowListeners.set(type, []);
        windowListeners.get(type).push(fn);
      }
    },
    Date: { now() { return nowMs; } },
    location: { protocol: 'http:', host: '127.0.0.1:8080' },
    navigator: { gpu: gpuMock },
    GPUTextureUsage: { COPY_DST: 0x02, TEXTURE_BINDING: 0x04 },
    getComputedStyle() { return { paddingLeft: '0', paddingRight: '0', paddingTop: '0', paddingBottom: '0', borderLeftWidth: '0', borderRightWidth: '0', borderTopWidth: '0', borderBottomWidth: '0' }; },
    localStorage: { getItem() { return null; }, setItem() {} },
    performance: { now() { return nowMs; } },
    requestAnimationFrame() { return 1; },
    setTimeout(fn, delay) {
      const id = nextTimerId++;
      timers.set(id, { fn, due: nowMs + Math.max(0, delay || 0), interval: null });
      return id;
    },
    clearTimeout(id) { timers.delete(id); },
    setInterval(fn, delay) {
      const id = nextTimerId++;
      timers.set(id, { fn, due: nowMs + Math.max(1, delay || 1), interval: Math.max(1, delay || 1) });
      return id;
    },
    clearInterval(id) { timers.delete(id); },
    fetch: mockFetch,
    WebSocket: MockWebSocket,
    EventSource: MockEventSource,
    ImageData: MockImageData,
    WebAssembly: {
      instantiateStreaming: opts.failStreamingWasm
        ? () => Promise.reject(new Error('bad wasm mime type'))
        : undefined,
      instantiate(bytes, imports) {
        const mod = new WebAssembly.Module(new Uint8Array(bytes));
        const instance = new WebAssembly.Instance(mod, imports || {});
        return Promise.resolve({ module: mod, instance });
      }
    },
    // Test helpers
    getElement(id) { return elements.get(id); },
    getVideoWs() { return wsSockets.find(s => s.url.includes('/api/stream')); },
    getAudioWsSockets() { return wsSockets.filter(s => s.url.includes('/api/audio')); },
    getAudioCtx() { return createdAudioCtx; },
    getGainNode() { return createdGainNode; },
    getSse() { return sseSources[0]; },
    getGpu() { return createdWebGpu; },
    getFetchCalls() { return fetchCalls; },
    getFetchPosts() { return fetchPosts; },
    disableAdapterForRetry() { adapterAvailable = false; },
    setThrowOnWriteTexture(flag) { throwOnWriteTexture = Boolean(flag); },
    dispatchWindowEvent(type, ev) {
      for (const fn of (windowListeners.get(type) || [])) fn(ev);
    },
    triggerDeviceLost(reason) { if (resolveDeviceLost) resolveDeviceLost({ reason: reason || 'unknown' }); },
    advanceTime(ms) {
      const target = nowMs + ms;
      while (true) {
        let nextId = null;
        let nextDue = Infinity;
        for (const [id, t] of timers.entries()) {
          if (t.due <= target && t.due < nextDue) {
            nextDue = t.due;
            nextId = id;
          }
        }
        if (nextId === null) break;
        const t = timers.get(nextId);
        nowMs = t.due;
        if (t.interval !== null) {
          t.due = nowMs + t.interval;
        } else {
          timers.delete(nextId);
        }
        t.fn();
      }
      nowMs = target;
    }
  };
  return env;
}

function runTvScriptInEnv(env) {
  const argNames = [
    'document', 'window', 'Date', 'location', 'navigator', 'GPUTextureUsage', 'getComputedStyle',
    'localStorage', 'performance', 'requestAnimationFrame', 'setTimeout', 'clearTimeout',
    'setInterval', 'clearInterval', 'fetch', 'WebSocket', 'EventSource', 'ImageData',
    'WebAssembly'
  ];
  const fn = new Function(...argNames, TV_SCRIPT);
  fn(...argNames.map(k => env[k]));
}

async function flushMicrotasks() {
  for (let i = 0; i < 12; i++) await Promise.resolve();
}

async function runTests() {
  // === Scenario 1: WebGPU renderer + WS-before-SSE initial load + channel switch fallback ===
  const envGpu = createBrowserEnv({ webgpu: true, failInitialStatus: true });
  runTvScriptInEnv(envGpu);
  await flushMicrotasks();

  const gpu = envGpu.getGpu();
  assertTrue(gpu !== null, 'WebGPU device initialized');
  assertEq(gpu.samplers.length, 1, 'one nearest-neighbor sampler created');
  assertEq(gpu.samplers[0].magFilter, 'nearest', 'sampler magFilter nearest');
  assertEq(gpu.samplers[0].minFilter, 'nearest', 'sampler minFilter nearest');
  assertEq(gpu.pipelines.length, 1, 'render pipeline created');
  assertEq(envGpu.getElement('stage').getLockedContextKind(), 'webgpu', 'stage locked to webgpu');
  assertTrue(envGpu.getElement('wasmChip').textContent.includes('WebGPU'), 'wasmChip reports WebGPU on boot');

  // 1a. Deliver a 320x240 keyframe then resize to 640x480 over WS BEFORE SSE arrives (currentGeneration === -1).
  const wsGpu = envGpu.getVideoWs();
  assertTrue(wsGpu !== undefined, 'video WebSocket connected');
  wsGpu.onmessage({ data: SMALL_WIRE.buffer.slice(SMALL_WIRE.byteOffset, SMALL_WIRE.byteOffset + SMALL_WIRE.byteLength) });
  assertEq(gpu.textures.length, 1, 'WebGPU texture created on first 320x240 frame');
  assertEq(gpu.textures[0].desc.size.width, 320, 'initial texture width 320');
  assertEq(gpu.textures[0].desc.size.height, 240, 'initial texture height 240');

  const kfAb = KF_WIRE.buffer.slice(KF_WIRE.byteOffset, KF_WIRE.byteOffset + KF_WIRE.byteLength);
  wsGpu.onmessage({ data: kfAb });

  assertEq(gpu.textures.length, 2, 'WebGPU texture recreated on 320x240 -> 640x480 resize');
  assertTrue(gpu.textures[0].destroyed, 'previous 320x240 WebGPU texture destroyed on resize');
  assertEq(gpu.textures[1].desc.format, 'rgba8unorm', 'WebGPU texture format rgba8unorm');
  assertEq(gpu.textures[1].desc.size.width, 640, 'WebGPU texture width 640');
  assertEq(gpu.textures[1].desc.size.height, 480, 'WebGPU texture height 480');
  assertEq(gpu.writes.length, 2, 'writeTexture called for 320x240 and 640x480 keyframes');
  assertEq(gpu.writes[1].layout.bytesPerRow, 640 * 4, 'writeTexture bytesPerRow');
  assertEq(gpu.writes[1].layout.rowsPerImage, 480, 'writeTexture rowsPerImage');
  assertFull640x480(gpu.writes[1].bytes, RGBA1, 'WebGPU keyframe upload');
  assertTrue(!envGpu.getElement('tuningOverlay').classList.contains('visible'), 'tuningOverlay hidden after WS keyframe');
  assertTrue(envGpu.getElement('wasmChip').textContent.includes('WASM • WebGPU •'), 'wasmChip shows WASM • WebGPU •');

  // 1b. Now SSE delivers initial generation (1): must NOT wipe rendered frame or re-show tuningOverlay!
  const sseGpu = envGpu.getSse();
  assertTrue(sseGpu !== undefined, 'SSE connected');
  sseGpu.emit('tv', {
    ok: true,
    generation: 1,
    mode: 'script',
    now_playing: { title: 'legoland', title_name: 'LEGOLAND', route: 'intro', flips: 100, max_flip: 3273, declared_ms: 5000 }
  });
  assertTrue(!envGpu.getElement('tuningOverlay').classList.contains('visible'), 'WS-before-SSE must not re-show tuningOverlay');

  // 1c. Deliver 640x480 XOR-RLE delta immediately after initial SSE: must apply cleanly (proves video_reset was NOT called!).
  const deltaAb = DELTA_WIRE.buffer.slice(DELTA_WIRE.byteOffset, DELTA_WIRE.byteOffset + DELTA_WIRE.byteLength);
  wsGpu.onmessage({ data: deltaAb });
  assertEq(gpu.writes.length, 3, 'writeTexture called for XOR-RLE delta');
  assertFull640x480(gpu.writes[2].bytes, RGBA2, 'WebGPU delta upload');

  // 1d. Simulate real channel switch (generation 1 -> 2) with NO WS frames (e.g. paused Agent Stage).
  sseGpu.emit('tv', {
    ok: true,
    generation: 2,
    mode: 'agent',
    now_playing: { title: 'lego-island', title_name: 'LEGO Island', route: '', flips: 1, max_flip: 0, declared_ms: 100 }
  });
  assertTrue(envGpu.getElement('tuningOverlay').classList.contains('visible'), 'real channel switch shows tuningOverlay');

  // Advance timer past fallback timeout so /api/frame.png -> wasm.video_decode_png_raw recovers cleanly.
  envGpu.advanceTime(600);
  await flushMicrotasks();
  assertTrue(envGpu.getFetchCalls().includes('/api/frame.png'), 'fallback fetched /api/frame.png');
  assertEq(gpu.writes.length, 4, 'writeTexture called after /api/frame.png fallback decode');
  assertFull640x480(gpu.writes[3].bytes, RGBA1, 'WebGPU fallback PNG upload');
  assertTrue(!envGpu.getElement('tuningOverlay').classList.contains('visible'), 'tuningOverlay cleared after /api/frame.png fallback');

  // 1e. Device loss when WebGPU re-init fails must safely replace <canvas id="stage"> and fall back to 2D.
  envGpu.disableAdapterForRetry();
  envGpu.triggerDeviceLost('unknown');
  await flushMicrotasks();
  assertEq(envGpu.getElement('stage').getLockedContextKind(), '2d', 'device.lost fallback replaces canvas with 2d context');
  assertTrue(envGpu.getElement('wasmChip').textContent.includes('2D'), 'wasmChip reports 2D after device.lost fallback');
  assertTrue(envGpu.getElement('stage').getLastPutImageData() !== null, 'device.lost fallback re-presents current frame via 2D');

  // === Scenario 2: Automatic 2D Canvas fallback when navigator.gpu is undefined ===
  const env2d = createBrowserEnv({ webgpu: false, failInitialStatus: false });
  runTvScriptInEnv(env2d);
  await flushMicrotasks();

  assertEq(env2d.getElement('stage').getLockedContextKind(), '2d', '2D fallback locks stage to 2d');
  assertTrue(env2d.getElement('wasmChip').textContent.includes('2D'), '2D fallback wasmChip reports 2D');

  const ws2d = env2d.getVideoWs();
  ws2d.onmessage({ data: KF_WIRE.buffer.slice(KF_WIRE.byteOffset, KF_WIRE.byteOffset + KF_WIRE.byteLength) });
  const img1 = env2d.getElement('stage').getLastPutImageData();
  assertTrue(img1 !== null, '2D fallback putImageData called on keyframe');
  assertEq(img1.width, 640, '2D fallback keyframe width 640');
  assertEq(img1.height, 480, '2D fallback keyframe height 480');
  assertFull640x480(img1.data, RGBA1, '2D fallback keyframe');
  assertTrue(!env2d.getElement('tuningOverlay').classList.contains('visible'), '2D fallback hides tuningOverlay');
  assertTrue(env2d.getElement('wasmChip').textContent.includes('WASM • 2D •'), '2D fallback wasmChip shows WASM • 2D •');

  ws2d.onmessage({ data: DELTA_WIRE.buffer.slice(DELTA_WIRE.byteOffset, DELTA_WIRE.byteOffset + DELTA_WIRE.byteLength) });
  const img2 = env2d.getElement('stage').getLastPutImageData();
  assertFull640x480(img2.data, RGBA2, '2D fallback delta');

  // === Scenario 3: /tv.wasm loader checks res.ok and does NOT double-fetch on streaming fallback ===
  const envWasm500 = createBrowserEnv({ webgpu: false, failWasmStatus: 500 });
  runTvScriptInEnv(envWasm500);
  await flushMicrotasks();
  assertEq(envWasm500.getElement('wasmChip').textContent, 'WASM ERR', 'HTTP 500 on /tv.wasm reports WASM ERR');
  assertEq(envWasm500.getFetchCalls().filter(u => u === '/tv.wasm').length, 1, 'HTTP 500 fetches /tv.wasm once');

  const envStreamFallback = createBrowserEnv({ webgpu: false, failStreamingWasm: true });
  runTvScriptInEnv(envStreamFallback);
  await flushMicrotasks();
  assertEq(envStreamFallback.getFetchCalls().filter(u => u === '/tv.wasm').length, 1, 'instantiateStreaming fallback uses res.clone() without double-fetching /tv.wasm');
  assertTrue(envStreamFallback.getElement('wasmChip').textContent.includes('WASM • 2D'), 'instantiateStreaming fallback still boots WASM cleanly');

  // === Scenario 4: WebGPU transient writeTexture error immediately falls back to 2D without stalling ===
  const envTransient = createBrowserEnv({ webgpu: true, throwOnWriteTexture: true });
  runTvScriptInEnv(envTransient);
  await flushMicrotasks();
  assertEq(envTransient.getElement('stage').getLockedContextKind(), 'webgpu', 'transient test starts on WebGPU');
  const wsTrans = envTransient.getVideoWs();
  wsTrans.onmessage({ data: KF_WIRE.buffer.slice(KF_WIRE.byteOffset, KF_WIRE.byteOffset + KF_WIRE.byteLength) });
  assertEq(envTransient.getElement('stage').getLockedContextKind(), '2d', 'transient WebGPU upload error falls back to 2D canvas');
  assertTrue(!envTransient.getElement('tuningOverlay').classList.contains('visible'), 'transient WebGPU fallback clears tuningOverlay instead of stalling');
  const transImg = envTransient.getElement('stage').getLastPutImageData();
  assertTrue(transImg !== null, 'transient WebGPU fallback renders frame via 2D putImageData');
  assertFull640x480(transImg.data, RGBA1, 'transient WebGPU fallback frame pixels');

  // === Scenario 5: EPG renders CH 00 LEGO TV + all 9 roster titles, local_audio badge, & Cmd+R pass-through in Human mode ===
  const sampleRoster = [
    { index: 1, key: 'lego-rock-raiders', short_key: 'rock-raiders', name: 'LEGO Rock Raiders', pressing: 'usa-1999', expected_path: 'game-data/rock-raiders/usa-1999/usa-1999.iso', status: 'ready', status_detail: 'usa-1999', binary_available: true, route_count: 1, audio_notes: [] },
    { index: 2, key: 'hotwheels-stunt-track-driver', short_key: 'hotwheels-stunt-track-driver', name: 'Hot Wheels Stunt Track Driver', pressing: 'usa-1998', expected_path: 'game-data/hotwheels-stunt-track-driver/usa-1998/usa-1998.iso', status: 'missing', status_detail: 'no rip', binary_available: true, route_count: 0, audio_notes: [] },
    { index: 3, key: 'lego-alpha-team', short_key: 'alpha-team', name: 'LEGO Alpha Team', pressing: 'usa-2000', expected_path: 'game-data/alpha-team/usa-2000/usa-2000.iso', status: 'ready', status_detail: 'usa-2000', binary_available: true, route_count: 0, audio_notes: [] },
    { index: 4, key: 'lego-island', short_key: 'island', name: 'LEGO Island', pressing: 'usa-1.1', expected_path: 'game-data/lego-island/usa-1.1/usa-1.1.iso', status: 'missing', status_detail: 'no rip', binary_available: true, route_count: 0, audio_notes: [] },
    { index: 5, key: 'lego-chess', short_key: 'chess', name: 'LEGO Chess', pressing: 'usa-1998', expected_path: 'game-data/lego-chess/usa-1998/usa-1998.iso', status: 'wrapped', status_detail: 'SafeDisc detected', binary_available: true, route_count: 0, audio_notes: [{ text: 'music: needs GM16.DLS', missing: true }] },
    { index: 6, key: 'lego-racers', short_key: 'racers', name: 'LEGO Racers', pressing: 'usa-1999', expected_path: 'game-data/lego-racers/usa-1999/usa-1999.iso', status: 'ready', status_detail: 'usa-1999', binary_available: true, route_count: 2, audio_notes: [] },
    { index: 7, key: 'legoland', short_key: 'legoland', name: 'LEGOLAND', pressing: 'usa-2000', expected_path: 'game-data/legoland/usa-2000/usa-2000.iso', status: 'ready', status_detail: 'usa-2000', binary_available: true, route_count: 1, audio_notes: [] },
    { index: 8, key: 'lego-island-2', short_key: 'island-2', name: 'LEGO Island 2', pressing: 'usa-2001', expected_path: 'game-data/lego-island-2/usa-2001/usa-2001.iso', status: 'missing', status_detail: 'no rip', binary_available: true, route_count: 0, audio_notes: [] },
    { index: 9, key: 'lego-stunt-rally', short_key: 'stunt-rally', name: 'LEGO Stunt Rally', pressing: 'usa-2000', expected_path: 'game-data/lego-stunt-rally/usa-2000/usa-2000.iso', status: 'mismatch', status_detail: 'different bytes', binary_available: true, route_count: 0, audio_notes: [] }
  ];
  const envDeck = createBrowserEnv({
    webgpu: false,
    localAudio: true,
    playlistPayload: {
      ok: true,
      playlist_len: 1,
      runnable_titles: ['lego-rock-raiders', 'lego-alpha-team', 'lego-racers', 'legoland'],
      entries: [{ index: 0, title: 'legoland', title_name: 'LEGOLAND', route: 'intro', source: 'bundled', max_flip: 100, events: 5 }],
      roster: sampleRoster
    }
  });
  runTvScriptInEnv(envDeck);
  await flushMicrotasks();

  const rail = envDeck.getElement('epgRail');
  assertEq(rail.children.length, 10, 'EPG rail renders CH 00 LEGO TV + 9 roster titles');
  assertEq(rail.children[0].id, 'epgCh00', 'first EPG tile is CH 00 LEGO TV');
  assertEq(rail.children[1].dataset.key, 'lego-rock-raiders', 'CH 01 is LEGO Rock Raiders');
  assertEq(rail.children[9].dataset.key, 'lego-stunt-rally', 'CH 09 is LEGO Stunt Rally');
  assertTrue(envDeck.getElement('hostAudioBadge').classList.contains('visible'), 'local_audio=true shows Host Audio badge');

  // Switch into Human mode via SSE and verify Cmd+R (metaKey: true) is NOT prevented while plain KeyW IS prevented.
  envDeck.getSse().emit('tv', {
    ok: true,
    generation: 1,
    mode: 'human',
    local_audio: true,
    now_playing: { title: 'legoland', title_name: 'LEGOLAND', route: '', flips: 10, max_flip: 0, declared_ms: 500 }
  });
  let cmdRPrevented = false;
  envDeck.dispatchWindowEvent('keydown', {
    code: 'KeyR', metaKey: true, ctrlKey: false, altKey: false, repeat: false,
    preventDefault() { cmdRPrevented = true; }
  });
  assertTrue(!cmdRPrevented, 'Cmd+R must NOT be prevented in Human mode');

  let plainWPrevented = false;
  envDeck.dispatchWindowEvent('keydown', {
    code: 'KeyW', metaKey: false, ctrlKey: false, altKey: false, repeat: false,
    preventDefault() { plainWPrevented = true; }
  });
  assertTrue(plainWPrevented, 'normal gameplay KeyW must be prevented and forwarded in Human mode');

  // === Scenario 6: Play Native button posts /api/tv/launch-native, WebAudio pause/restore, live clock, EPG badges & 0-route exit ===
  const btnPlayNative = envDeck.getElement('btnPlayNative');
  const btnPlayFree = envDeck.getElement('btnPlayFree');
  const btnTakeover = envDeck.getElement('btnTakeover');
  const btnAgentStage = envDeck.getElement('btnAgentStage');
  const btnPrev = envDeck.getElement('btnPrev');
  const btnNext = envDeck.getElement('btnNext');
  const btnShuffle = envDeck.getElement('btnShuffle');
  const btnPinShow = envDeck.getElement('btnPinShow');
  const btnSound = envDeck.getElement('btnSound');
  assertTrue(btnPlayNative !== null, 'btnPlayNative element exists');
  assertTrue(!btnPlayNative.disabled, 'btnPlayNative enabled when ready title active');

  // Enable browser WebAudio and simulate an active audio packet so gain ramps down when native starts.
  btnSound.click();
  await flushMicrotasks();
  assertEq(envDeck.getAudioWsSockets().length, 1, 'enabling sound opens one /api/audio WS');
  const audioWsBefore = envDeck.getAudioWsSockets()[0];
  assertTrue(envDeck.getGainNode() !== null, 'AudioContext gainNode created');
  assertEq(envDeck.getGainNode().gain.value, 0.8, 'initial gain matches 80% slider');
  // Feed a valid 1-frame stereo audio WS packet (seq=1, rate=22050, 2 i16 samples) so activeAudioSources is non-empty.
  const pkt = new Uint8Array(12);
  new DataView(pkt.buffer).setUint32(0, 1, true);
  new DataView(pkt.buffer).setUint32(4, 22050, true);
  new DataView(pkt.buffer).setInt16(8, 1000, true);
  new DataView(pkt.buffer).setInt16(10, -1000, true);
  audioWsBefore.onmessage({ data: pkt.buffer });

  // Pointerdown on btnPlayNative must not crash or unlock extra audio; clicking posts /api/tv/launch-native.
  envDeck.dispatchWindowEvent('pointerdown', { target: btnPlayNative });
  btnPlayNative.click();
  await flushMicrotasks();
  const nativePost = envDeck.getFetchPosts().find(p => p.url === '/api/tv/launch-native');
  assertTrue(nativePost !== undefined, 'clicking btnPlayNative posts /api/tv/launch-native');
  assertEq(nativePost.body.title, 'legoland', 'launch-native posts active ready title');
  assertEq(nativePost.body.audio, true, 'launch-native posts audio: true');

  // SSE delivers active native_playing: hides tuningOverlay, shows native signal card, disables buttons, closes /api/audio.
  envDeck.getSse().emit('tv', {
    ok: true,
    generation: 2,
    mode: 'script',
    local_audio: true,
    playlist_len: 1,
    now_playing: null,
    native_playing: { title: 'legoland', title_name: 'LEGOLAND', pid: 4321, started_secs: 65 }
  });
  assertTrue(audioWsBefore.closed, 'native_playing disconnects active /api/audio WS');
  assertTrue(!envDeck.getElement('tuningOverlay').classList.contains('visible'), 'native_playing hides tuningOverlay');
  assertTrue(envDeck.getElement('signalCard').classList.contains('visible'), 'native_playing shows signalCard');
  assertTrue(envDeck.getElement('signalCard').classList.contains('is-native'), 'native_playing applies .is-native styling');
  assertEq(envDeck.getElement('modeLabel').textContent, 'NATIVE WINDOW', 'modeLabel shows NATIVE WINDOW');
  assertTrue(envDeck.getElement('modePill').className.includes('mode-native'), 'modePill uses mode-native class');
  assertEq(envDeck.getElement('signalTitle').textContent, 'LEGOLAND', 'native signal card shows title name');
  assertTrue(envDeck.getElement('signalPath').textContent.includes('4321'), 'native signal card shows PID');
  assertTrue(envDeck.getElement('signalPath').textContent.includes('01:05'), 'native signal card shows initial elapsed clock');
  assertTrue(btnPlayNative.disabled, 'btnPlayNative disabled while native window active');
  assertTrue(btnPlayFree.disabled, 'btnPlayFree disabled while native window active');
  assertTrue(btnTakeover.disabled, 'btnTakeover disabled while native window active');
  assertTrue(btnAgentStage.disabled, 'btnAgentStage disabled while native window active');
  assertTrue(btnPrev.disabled && btnNext.disabled && btnShuffle.disabled && btnPinShow.disabled, 'transport buttons disabled during native_playing');

  // Verify CH 00 shows PAUSED and CH 07 (LEGOLAND) shows NATIVE.
  assertEq(rail.children[0].children[0].children[1].children[1].textContent, 'PAUSED', 'CH 00 pip shows PAUSED during native');
  assertEq(rail.children[7].children[0].children[1].children[1].textContent, 'NATIVE', 'running native title tile shows NATIVE');

  // Browser WebAudio MUST NOT connect/reconnect during native_playing even if toggled or retried.
  const audioCountDuringNative = envDeck.getAudioWsSockets().length;
  btnSound.click(); // disable
  await flushMicrotasks();
  btnSound.click(); // re-enable while native active -> must NOT open /api/audio yet
  await flushMicrotasks();
  assertEq(envDeck.getAudioWsSockets().length, audioCountDuringNative, 'WebAudio must not open /api/audio while native_playing is active');

  // Live 1s elapsed clock ticks forward while native_playing is active.
  envDeck.advanceTime(2000);
  assertTrue(envDeck.getElement('signalPath').textContent.includes('01:07'), 'native signal card elapsed clock ticks live');
  assertEq(envDeck.getElement('npClock').textContent, '01:07', 'deck npClock ticks live during native');

  // Simulate gain having been ramped to 0.0001 on pause, then SSE clears native_playing:
  // gain MUST restore to slider volume (0.8) and /api/audio WS MUST reconnect!
  envDeck.getGainNode().gain.value = 0.0001;
  envDeck.getAudioCtx().state = 'suspended';
  envDeck.getSse().emit('tv', {
    ok: true,
    generation: 3,
    mode: 'script',
    local_audio: true,
    playlist_len: 1,
    now_playing: { title: 'legoland', title_name: 'LEGOLAND', route: 'intro', flips: 1, max_flip: 100, declared_ms: 50 },
    native_playing: null
  });
  assertTrue(!envDeck.getElement('signalCard').classList.contains('visible'), 'clearing native_playing hides signalCard');
  assertTrue(!envDeck.getElement('signalCard').classList.contains('is-native'), 'clearing native_playing removes .is-native');
  assertTrue(envDeck.getElement('tuningOverlay').classList.contains('visible'), 'clearing native_playing with playlist shows tuningOverlay until resumed frame arrives');
  assertEq(envDeck.getElement('modeLabel').textContent, 'SCRIPT', 'modeLabel restores SCRIPT');
  assertEq(envDeck.getGainNode().gain.value, 0.8, 'gainNode.gain restores to slider volume (0.8) after exiting native_playing');
  assertEq(envDeck.getAudioWsSockets().length, audioCountDuringNative + 1, '/api/audio WS reconnects after exiting native_playing');
  assertTrue(!btnPlayNative.disabled, 'btnPlayNative re-enabled after native exit');
  assertTrue(!btnPlayFree.disabled, 'btnPlayFree re-enabled after native exit');
  assertTrue(!btnTakeover.disabled, 'btnTakeover re-enabled after native exit');
  assertTrue(!btnAgentStage.disabled, 'btnAgentStage re-enabled after native exit');
  assertTrue(!btnPrev.disabled && !btnNext.disabled && !btnShuffle.disabled && !btnPinShow.disabled, 'transport buttons re-enabled after native exit');

  // Verify 0-route ready title exiting native_playing does NOT leave tuningOverlay stuck visible.
  const envZeroRoute = createBrowserEnv({
    webgpu: false,
    statusPayload: {
      ok: true,
      generation: 1,
      mode: 'script',
      playlist_len: 0,
      runnable_titles: ['lego-alpha-team'],
      now_playing: null,
      native_playing: { title: 'lego-alpha-team', title_name: 'LEGO Alpha Team', pid: 5555, started_secs: 10 }
    },
    playlistPayload: {
      ok: true,
      playlist_len: 0,
      runnable_titles: ['lego-alpha-team'],
      entries: [],
      roster: sampleRoster
    }
  });
  runTvScriptInEnv(envZeroRoute);
  await flushMicrotasks();
  assertTrue(!envZeroRoute.getElement('tuningOverlay').classList.contains('visible'), '0-route native hides tuningOverlay');
  envZeroRoute.getSse().emit('tv', {
    ok: true,
    generation: 2,
    mode: 'script',
    playlist_len: 0,
    runnable_titles: ['lego-alpha-team'],
    now_playing: null,
    native_playing: null
  });
  assertTrue(!envZeroRoute.getElement('tuningOverlay').classList.contains('visible'), '0-route title exiting native must NOT leave tuningOverlay stuck visible');
}

let testErr = null;
let testDone = false;
runTests()
  .then(() => {
    testDone = true;
    const log = typeof print === 'function' ? print : console.log;
    log('TV_HTML_WEBGPU_VM_OK');
  })
  .catch(e => {
    testErr = e;
    if (typeof drainMicrotasks !== 'function') {
      console.error(e);
      if (typeof process !== 'undefined' && process.exit) process.exit(1);
    }
  });
if (typeof drainMicrotasks === 'function') {
  drainMicrotasks();
  if (testErr) throw testErr;
  if (!testDone) throw new Error('async test did not complete');
}
"#,
    );

    run_js_harness("tv-html-webgpu-vm", &js, "TV_HTML_WEBGPU_VM_OK")
}
