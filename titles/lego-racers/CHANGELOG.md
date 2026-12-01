# Changelog: lego-racers

One heading per version, newest first. What each part of a title's version means is in
[ADR-0007](../../docs/adr/0007-every-crate-carries-its-own-version.md).

## 0.1.0 — 2026-11-26

Initializes `Title::default_guest_args` (`""`) for `core` 2.0.0 (#447). Strictly outside guest state; no route moved.

Updates `Kept::Cabinet` / `Installed::Cabinet` to `Cabinet("")` for `core` 2.0.0's generalized subdirectory cabinet API (#427). No route moved.

Takes `lego-legacy-core` `=2.0.0` (#407): folds `name`, `bank`, `image`, `red_book`, and `guide` inline onto `LEGO_RACERS`, drops the standalone `GUIDE` constant and `core::roster` import, moves the wrapped-disc pressing fixture into `tests/lego_racers.rs`, and calls `run::main(&LEGO_RACERS)` / `ControlRig::in_process(&LEGO_RACERS, ...)`. Strictly outside guest state; no route moved.

Migrates `tests/cursor_alignment.rs` onto `lego_legacy_core::testkit::spectator` (`ControlRig::in_process`, draining `SpectatorClient`, `crosshair_center`, `count_diff_pixels`), deleting duplicated PNG decoding, crosshair detection, HTTP/1.1, RFC 6455 WS v2 / XOR-RLE, and RAII rig boilerplate while preserving every `/api/{meta,controls,goals}`, Main Menu, `/watch` Human Take Over Circuit Select/Build Menu, and post-race reset alignment assertion (#411). Strictly outside guest state; no route moved.

Bounded guest heap across multi-hour racing runs (#385): adds real-disc regression test `imperial_grand_prix_keeps_live_heap_bounded_across_sustained_racing` in `titles/lego-racers/tests/lego_racers.rs` verifying guest heap extent and live bytes stay bounded (`<= 256 KiB` over 3,000 active racing flips `2500 -> 5500` with verified non-silent PCM audio, plateauing at `+0 B` steady-state growth across `4500 -> 6500` vs. `+2,045,592 B` / `+61.4 KB/s` before `core`'s `IDirectSoundBuffer` reclamation; `first-race.route` live heap drops from `19,276,608 B` to `13,772,840 B` with identical instruction cursors).

ADR-0009 performance profiling and Layer-2 `LEGO_LEGACY_ARCH=rust` parity coverage (#375): profiles `first-race.route` (`99.934%` of `5.03B` instructions in Rung 4 `naked_asm!` `run_fast_block`, `0.33%` CPU fallback wall time; `99.98%` of `3.65B` pixels in 4-pixel NEON/SSE2 spans after `core` dead-texture `Combine::Diffuse`, vectorized `BilinearPaletted8`, and colour-keyed `Paletted8` SIMD kernels — improving `first-race.route` `[1745..6067]` from `18.95s` / `3.80x` / `228.0 FPS` / `p50=4.36ms` to `16.83s` / `4.28x` / `256.8 FPS` / `p50=3.73ms` and `build-racer.route` from `3.96s` / `9.46x` to `3.00s` / `12.50x` on native AArch64) and adds `build_racer_and_first_race_match_pure_rust_tier_bit_exact` in `titles/lego-racers/tests/lego_racers.rs` proving bit-exact `outcome`, `cursor`, `flips`, `declared_millis`, `Machine::state_digest()`, mid-run 3D frame SHA-256 (`[1012, 1285, 1485]` and `[1572, 2182, 2619, 4851, 6067, 6368]`), and mixed PCM audio SHA-256 parity between native SIMD/asm and `LEGO_LEGACY_ARCH=rust`.

Calibrated `TitleGuide`, complete `AGENTS.md` playbook, and real-disc headless + `/watch` WS v2 cursor alignment proof (#374): sets `GUIDE.mouse_mode` to `MouseMode::SoftwareRelative { virtual_span: (640, 480), start_pos: (0, 0) }`, updates `GUIDE` controls, hazards, goals, and unit tests for `/api/{meta,controls,goals}` and `ControlBus`, completes `titles/lego-racers/AGENTS.md` with empirically verified `640×480` menu hotspots, racing tactics, power-up matrix, Car Builder hotkeys, `Save\0\LEGORac1` persistence notes, and reference routes, and adds disc-gated `titles/lego-racers/tests/cursor_alignment.rs` proving `<= 2 px` `MENUDATA/ARROW.BMP` tip alignment headlessly, on `--cursor` crosshairs, and over live `/api/stream?fps=60` WebSocket v2 (`pointer_shown == false`) across Main Menu, `/watch` Human Take Over Circuit Select, Build Menu, and post-race return to Main Menu.

Playable Car Builder, `Save\0\LEGORac1` persistence, Imperial Grand Prix Single Race, measured `FlipCost::Refresh(60)`, and committed deterministic routes (#373): commits `routes/build-racer.route` (unflagged boot -> `BUILD` -> `NEW RACER` -> `MIX` driver -> `MAKE LICENSE` `"ADA"` -> `QUICK BUILD` -> 3D Brick Builder -> DirectInput relative mouse click on Exit Door -> `FINISH` -> persists `Save\0\LEGORac1` (`1,792` B, `LR\x01\x80\x04`, UTF-16LE `"ADA"`) and cleanly reloads on a second cold boot) and `routes/first-race.route` (unflagged boot -> `SINGLE RACE` -> Imperial Grand Prix -> 3-2-1-GO -> Turbo Start -> full 3D Lap 1 with Red Cannonball fire, Blue Shield activation, White Power-Plus upgrade, and Power Slides -> `LAP 2` (`BEST 1:10:41`) -> Pause -> `EXIT` -> Main Menu -> clean exit 0 at 6,371 flips). Verifies exact 60.0 Hz lap-timer cadence with zero clock-spin stalls (`FlipCost::Refresh(60)` at `4.06x` uncapped pace / `243.7` host FPS across the 72 s race lap), raises `BOOT_BUDGET` to `200_000` for real DirectInput `EnumObjects` 104-key keyboard enumeration, and adds real-disc integration tests proving `Save\0\LEGORac1` save/reload persistence, non-uniform 3D race rendering + non-silent circuit audio, side-by-side determinism (`assert_same_machine`), and bit-exact mid-race `LLSNAP v2` cold snapshot/restore parity at flip 2620.

Unflagged DirectShow intro movies (`lmicmp.avi`, `hvscmp.avi`, `introcmp.avi`) through Main Menu (#372): sets `click_in_a_movie: Some(0x39)` (Space `WM_KEYUP` skip for mouse clicks during movies), updates `routes/first-light.route` to run unflagged without `-novideo` (playing unskippable `lmicmp.avi`, skipping `hvscmp.avi` via Space and `introcmp.avi` via click, reaching the animated 3D Captain Redbeard Main Menu with live `theme.tun` music and exiting 0 at 581 flips), and adds real-disc integration tests verifying full unflagged playback of all 3 intro AVIs (including 1,080 scalable-mode IV50 frames of `introcmp.avi`), non-silent PCM intro + Main Menu audio, exact replay determinism, and bit-exact `LLSNAP v2` cold snapshot round-trips both mid-movie (flip 100) and on Main Menu (flip 555).

Deterministic `.tun` ADPCM music streaming on the declared clock via `WINMM!timeSetEvent` / `timeKillEvent` (#371): real-disc integration tests in `titles/lego-racers/tests/lego_racers.rs` prove non-silent stereo PCM (`theme.tun`, 28,672 samples, RMS 5,216.4, peak 27,562 across 11 active blocks on `first-light.route`), fresh decoded PCM past the 2.04 s (`0x2c000` B) circular DirectSound buffer wrap (`26` 100 ms periodic callbacks over 461 flips, `22,045/22,050` distinct samples vs. lap 1), bit-exact audio determinism across independent runs, clean `timeKillEvent` teardown, and bit-exact `LLSNAP v2` cold snapshot/restore parity including audio.

First light to rendered Main Menu under `--guest-args -novideo` (#370): commits
`routes/first-light.route` (`flip 330 close`, exiting 0 cleanly at 331 flips after the LEGO Media
splash fades into the animated 3D Captain Redbeard Main Menu) alongside real-disc integration tests
proving non-uniform splash + animated 3D Main Menu rendering, exact replay determinism
(`assert_same_machine`), and bit-exact `LLSNAP v2` cold snapshot round-trip at flip 305. Default
unflagged boot stops deterministically at `ole32.dll!CoCreateInstance` for DirectShow
`CLSID_FilterGraph` (owned by #372); multimedia timer callback dispatch for `.tun` music follows in
#371. Observed software cursor (`MENUDATA/ARROW.BMP`) starting at `(0, 0)` on Main Menu for #374.

On the roster (#369): `LEGORacers.exe` (`987,222` B, linked 2001-01-12, unwrapped, statically
linked CRT) out of the Masterpiece pressing's InstallShield 5 cabinet (`DATA1.HDR` + `DATA1.CAB`,
56 entries at the install root, `C:\Program Files\LEGO Media\Games\LEGO Racers`), beside
`GolDP.dll` (`413,696` B), `LEGO.JAM` (`19,642,024` B), 50 `.tun` ADPCM music tracks, and 3 intro
`.avi` movies. Neither pressing carries Red Book audio (`red_book: None`, `bank: &[]`). The
original 1999 pressing (`racers`) packs a SafeDisc v1 wrapper (`LEGORacers.exe` with `.txt` /
`.txt2` sections beside encrypted `LEGORacers.icd`) and is recognised and refused as
`Wrapped("SafeDisc")` per Golden Rule 6 and ADR-0006.

Declares the roster's baseline machine (Windows 98 SE, Pentium II 450, 128 MB, 640x480x16, 60 Hz
`FlipCost::Refresh(60)`, C:/D: without Joliet or a floppy drive) and initial `GUIDE: TitleGuide`
plus `titles/lego-racers/AGENTS.md` sourced from `MANUAL.PDF`, `README.TXT`, and `LEGORacers.exe`
disassembly. Started, its statically linked C runtime initializes and its window comes up before
stopping at its first wall, `USER32.dll!BringWindowToTop`, called from `0x0048ADF7` at cursor
50,273 with nothing presented; first-light Win32/D3D3 bringup follows in #370. Untagged until its
release.
