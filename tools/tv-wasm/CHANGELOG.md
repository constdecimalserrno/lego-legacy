# Changelog: lego-tv-wasm

One heading per version, newest first. What each part of a crate's version means is in
[ADR-0007](../../docs/adr/0007-every-crate-carries-its-own-version.md).

## 0.2.0 — 2026-12-03

Audio, video, and telemetry polish (`#495`):

- Fixed `AudioDecoder` fade-in tracking (`needs_fade_in`) so a valid 0-frame audio packet after `reset()`, a sequence gap, or a sample-rate change keeps the 64-sample click-free fade-in armed until a non-zero-frame packet actually applies it.
- Validated `/api/audio` `sample_rate_hz` against WebAudio bounds (`8_000..=192_000` Hz) before mutating any decoder state, returning `AudioError::InvalidSampleRate` (`-3`) cleanly on out-of-range rates.
- Cleared stale pointer (`pointer_x`, `pointer_y`, `pointer_flags`, `pointer_shown`, `cursor_blank`, `cursor_visible`) and telemetry (`fps_x10`, `kbps`, `window_start_ms`, `window_frames`, `window_bytes`) state in `VideoDecoder::reset()`, and cleared stale pointer state in `VideoDecoder::decode_png_raw_input()` so channel switches and `/api/frame.png` fallbacks never leak stale cursors or stats.
- Fixed `VideoDecoder::record_telemetry` initial-window off-by-one (`window_frames` / `window_bytes` starting at `0` consistently with rolled windows) and switched `window_start_ms` to `Option<f64>` so `now_ms == 0.0` does not repeatedly reset the window.

## 0.1.0 — 2026-12-01

Initial zero-crate Rust-to-WASM browser media engine for LEGO TV (`tools/tv-wasm`, #462):

- Zero-GC WS v2 binary video frame parser and single-pass BGRA PackBits-RLE XOR delta decoder applying directly onto a persistent linear-memory `RGBA8888` framebuffer (with O(1) zero-run skipping, pre-application stream validation, clean resolution/channel-switch reset, frame-locked pointer metadata, and rolling FPS/bandwidth telemetry).
- Zero-GC `/api/audio` binary PCM parser and `i16 LE` stereo de-interleaver into planar `f32` Left/Right linear-memory buffers with sequence-discontinuity detection and click-free fade-in ramping.
- Aspect-preserving letterboxed stage coordinate mapper (`<= 1 px`) and `CursorModel`-parity reticle/OS-cursor visibility helpers.
- Tier 3 seeded deterministic protocol & fault simulation suite (`tests/wasm_sim.rs`, #473) testing `VideoDecoder`, `AudioDecoder`, `stage_coords`, and the `extern "C"` WASM ABI against the real `lego-legacy-core` `ws` / `CursorModel` oracles, with `LEGO_WASM_SIM_SEED` / `LEGO_WASM_SIM_SEEDS` controls, FNV-1a replay digests, and machine-readable JSON summaries.
- Fixed `VideoDecoder::apply_header_metadata` leaving stale `pointer_shown` / `cursor_blank` flags when a v1 (no-pointer) frame follows a v2 frame (caught by `wasm_sim.rs`, #473).
- Added zero-crate pure-Rust RFC 1951 DEFLATE (`src/inflate.rs`) and RFC 2083 PNG (`src/png.rs`) decoders for synchronous in-WASM keyframe decoding directly into `VideoDecoder`'s persistent linear-memory `RGBA8888` framebuffer with reusable zero-alloc steady-state scratch buffers (`#487`), plus standalone `video_decode_png_raw(len: u32) -> i32` export for `/api/frame.png` fallbacks.
