# Changelog: lego-tv

One heading per version, newest first. What each part of a tool's version means is in
[ADR-0007](../../docs/adr/0007-every-crate-carries-its-own-version.md).

## 0.1.0 — 2026-12-01

Initial zero-crate `lego-tv` daemon (`tools/tv`, #461):

- Live-scanned + bundled route playlist discovery merging disk roots (`--routes-dir`, `./titles/<key>/routes/`, `~/.local/share/lego-legacy/routes/<key>/`) over `lego_legacy_catalog::BUNDLED_ROUTES`, longest-first ranking, 0-event stub filtering (`--include-short`), `all`/`longest`/`shuffle` channel modes, `--title`/`--route` filters, and live playlist refresh on wrap or `POST /api/tv/refresh-playlist`.
- Child supervisor spawning headless paced title binaries (`--headless --control 127.0.0.1:0 --control-mode live --pace-route --no-session-registry --data-root <ephemeral-dir> --route <file>`) via constructor-injected `ChildLauncher` (keeping zero `--stub` / `--stub-child` simulator code in the shipped `lego-tv` binary, #474), with background stdout/stderr draining, status monitoring, linger/max-duration cycling, and RAII child + ephemeral directory cleanup.
- 3-mode state machine (`Script`, `Agent`, `Human`) supporting explicit and automatic non-human mutating `/api/*` agent claim with route abort, human takeover mid-script or mid-agent with restoration on release, and configurable agent idle timeout.
- Persistent single-port HTTP/1.1 + RFC 6455 WebSocket (`/api/stream`, `/api/audio`) + unified SSE (`/api/tv/events`) server with transparent `/api/*` HTTP proxying, seamless upstream WebSocket re-dial across channel switches, TV control endpoints (`/api/tv/*`), and atomic single-session registry updates for zero-change `lego-ctrl` / `lego-mcp` discovery.
- Embedded zero-crate Rust-to-WASM `/tv` browser client (`tools/tv-wasm`, compiled at build time by `tools/tv/build.rs` and served at `GET/HEAD /tv.wasm` with `application/wasm` and `Cache-Control: no-cache`, #462): zero-GC WS v2 XOR-RLE delta decoding straight into linear-memory `ImageData`, gapless WebAudio `/api/audio` `i16 -> f32` live stereo playback with click-free discontinuity fades, letterbox-safe stage coordinate mapping, auto-hiding broadcast HUD, collapsible Channel Guide with live disk route refresh and Free Play / Agent Stage launchers, 1-click Human Take Over (`Esc` release, `Ctrl+Esc` forward) with `source: "human"` isolation, live Agent panel with Coach Hint, and `--open` browser launch.
- Tier 2 verification suites (#474): binary WASM section walk + real JS/WASM VM round-trip tests (`tests/tv_wasm_vm.rs`) and real-disc `lego-tv` + `lego-ctrl` end-to-end & sim-vs-real contract drift tests (`tests/tv_real_disc.rs`).
