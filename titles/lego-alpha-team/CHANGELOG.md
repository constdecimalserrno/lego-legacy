# Changelog: lego-alpha-team

One heading per version, newest first. What each part of a title's version means is in
[ADR-0007](../../docs/adr/0007-every-crate-carries-its-own-version.md).

## 1.0.1 — 2026-10-18

Initializes `Title::default_guest_args` (`""`) for `core` 2.0.0 (#447). Strictly outside guest state; no route moved.

Updates `Kept::Cabinet` / `Installed::Cabinet` to `Cabinet("")` for `core` 2.0.0's generalized subdirectory cabinet API (#427). No route moved.

Takes `lego-legacy-core` `=2.0.0` (#407): folds `name`, `bank`, `image`, `red_book`, and `guide` inline onto `LEGO_ALPHA_TEAM`, drops the standalone `GUIDE` constant and `core::roster` import, and calls `run::main(&LEGO_ALPHA_TEAM)` / `ControlRig::in_process(&LEGO_ALPHA_TEAM, ...)`. Strictly outside guest state; no route moved.

Re-pinned `adventure-mission-1.route`'s instruction cursor in `tests/alpha_team.rs` (`14,885,345,496` -> `14,885,364,203`, +18,707 instructions / +0.00013%; digest `c91a388b…` -> `700f297c…`) after `core` 1.2.0 (#406) reclaimed `lmiintro.avi`'s `IDirectDrawStreamSample` COM slot at flip 1,631, shifting subsequent guest heap addresses by `-0x18` bytes (final live heap `24,325,048` -> `24,325,040` bytes) and adding one NetImmerse pointer-hash probe step per gameplay frame from `M1010.PUZ` load (flip 3,037) onward. Verified 100% bit-exact parity across `flips` (`4,847`), `declared_millis` (`227,086`), `exited 0`, all 33 sampled PNG screenshots (`--screenshot-every 200` + all 7 `ADV1_KEPT` landmarks + final flip 4,846), every audio check, and `Game.txt` (127 bytes). Crate is already past its `v1.0.0` tag and stays at `1.0.1` until release.

Migrated `tests/cursor_alignment.rs` onto `lego_legacy_core::testkit::spectator` (`ControlRig::in_process`, continuously draining `SpectatorClient`, `crosshair_center`, `count_diff_pixels`), upgrading the suite to keep one live draining WebSocket v2 stream open across Main Menu, Single Missions, and `M0010` Training Area transitions while deleting duplicated PNG decoding, crosshair detection, HTTP/1.1, and RFC 6455 WS v2 boilerplate with zero weakened assertions (#411). Strictly outside guest state; no route moved.

Added `routes/adventure-mission-1.route` (#299, #300): a deterministic route from a fresh `--data-root` that creates Adventure Slot 1, skips the `M0010` Training Area into Adventure Mode Mission 1 (`M1010`, "Mission One", writing `P0Space M1010`), skips Ogel's intro cutscene (`Escape` at flip 3,588), cycles to `Cam 2` (`Tab` ×2 at flips 3,711 & 3,744), opens Direction Tile `Actor19387`'s Unit Menu (flip 3,781) and clicks `RotateCW` (flip 3,813) to point East toward the bridge, launches live execution (`Space` GO at flip 3,860) so Dash hits Plunger Lock `OG0019B` (flip 4,079, opening Skull Door `OG0019A` and writing 127-byte `Game.txt` with `HighSpace M1010` and `P0Space M1020`), plays `T0011_VICTORY.dds` (flip 4,081) to the `"We did it!"` reward screen (`Reward_EN.dds` at flip 4,351), returns to HQ (flip 4,488), and exits cleanly via `Exit Game -> Yes` (flips 4,710 & 4,770, unblocked by `core`'s true-to-Windows `USER32!PostMessageA(WM_DESTROY)` fix, ending `exited 0` at flip 4,847, cursor `14,885,345,496`, `227,086` declared ms, digest `c91a388b…`). Measured `--headless --fps-report --fps-window 3591..4480` at `2.98x` real-time pace (`89.3` host FPS, `30.0` guest FPS, `300.9` MIPS, `p50=10.78ms`, `p95=17.49ms`, `p99=20.64ms`, `max=28.16ms`, `0` over-budget, `0` stalls, `0` uniform, `underruns=none`; full run `4.90x` pace, `104.6` host FPS). Added regression and parallel `assert_same_machine` determinism tests in `tests/alpha_team.rs` and updated `AGENTS.md` reference routes. No existing route moved; crate is already past its `v1.0.0` tag and stays at `1.0.1` until release.

Verifies `#327`'s `RelativeSteered` cursor tracking against the real retail disc (headless `ControlHost`, `--cursor` crosshair overlay, and live loopback `/api/stream` WebSocket v2 binary frames + `/watch` Take Over clicks across Main Menu, large single-call `mouse_delta` owed-delta chunking, edge-clamp recovery, Single Missions, and `M0010` Training Area), updates stale `#332` `GUIDE`/`AGENTS.md` cursor hazards, and adds disc-gated `tests/cursor_alignment.rs` (#332). Strictly outside guest state; no route moved.

Documents explicit `flip +N` relative pipe syntax, absolute bare `flip N` default, `--relative`, and `lego-ctrl clear` (`POST /api/clear-queue`) in `AGENTS.md` (#346). Strictly outside guest state; no route moved.

Fixes live-verified playbook and `GUIDE` inaccuracies (#351): `R` rotates 90° counter-clockwise (CCW) and needs `~0.5s` settle after opening the Unit Menu; `Z` zooms out cleanly (`PageDown` does not zoom out), `Q`/`W` orbit, arrows pan, and camera keys recenter the cursor; `Escape` opens the Mission Menu in normal missions (`M1010`/`M1020`) but is disabled during `M0010` Training Area (click Menu `(61, 430)`); documents piped relative-drag math (`0.5 px/raw_x`, `0.375 px/raw_y`; carry Action Bricks at `<= 8 screen px/flip` = `16 raw px/flip`). Strictly outside guest state; no route moved.

Adds `AGENTS.md` agent playbook and enriches `GUIDE` (`controls`, `hazards`, `goals`) with verified `RelativeSteered` cursor clamping/in-place-click rules, Unit Menu & brick-drag controls, right-drag/keyboard/edge-scroll camera controls, HUD coordinates, specialist roster, and a 5-stage progression ladder (#337). Strictly outside guest state; no route moved.

Declares static `GUIDE: TitleGuide` metadata (`RelativeSteered` `(1280,1280)` / `(320,240)` / `(0,480)` with automatic `mouse_delta` scaling, 30 Hz, `PauseToThink`, `Tab`/`R`/`Space` controls, Training Area & Adventure Mission 1 `M1010` goals, and `Game.txt` save path) and threads it through `run::main_with_guide` for `/api/meta`, `/api/controls`, and `/api/goals` (#311, core 1.2.0). Strictly outside guest state; no route moved.

Took core 1.1.0, which the Windows (#107) and Linux (#108) backends joined, written but untested on those systems. No route moved.

Core's `GetVersion` answers as Windows 98 SE did, with the top bit that says it is not NT (#129).
The title's runtime only stores the word, and what it and its engine read of `GetVersionExA` is
unchanged, so no route takes a different turn, and every run's digest moves; core's changelog
lists them.

Core's `RaiseException` puts `EFlags` and `Esp` in the context where `winnt.h` has them (#133).
No handler on the title's chain reads its C++ throws' context, so no route takes a different
turn, and the digest of every run that throws moves; core's changelog lists them.

Took core 1.2.0 (#140), in which closing its window tells it, as Windows does, where the run
stopped at once without telling it: at its menu or in a mission it posts its quit, writes
`Game.txt`, shuts NetImmerse down and exits 0. A second close stops the run at once. No committed
route closes, and the title never destroys its window in one, so no route moved.

Its declared machine lacks no library (`absent_libraries`, #146): in every gate run it asks `LoadLibraryA` only for libraries it ships and the two of Microsoft's core writes, so no route moves.

Took core 1.2.0's mouse (#141): a player clicks on the picture to give the title the mouse, and
Escape frees it, neither reaching the game. No route records either, so no route moved.

Declares core 1.2.0's `joliet` as `false` (#144), by #142's rule: Joliet is LEGO Chess's alone,
because this title's runs move with it, until the maintainer decides. Its disc is read by the
primary tree's names alone, as before, so no route moved. Read through its Joliet tree, as Windows
98 SE's CDFS reads it, the disc also answers `D:\Strings_EN.txt`, which the primary tree calls
`STR_0012.TXT` and the title's `MSVCRT.dll` opens at boot, and every route moves, and every boot
run past 2,000,000 instructions: `first-mission.route` ends at 8,053 flips and 331,937 declared
milliseconds where it ends at 8,054 and 331,967. Core's changelog lists each run. Core's
`FindFirstFileA` on the CD is now a wall; this title searches only relative to its install
directory on C:, and no route moves.

Minimizing its window on macOS, or hiding the application, no longer closes it (#173, core 1.2.0):
it is told nothing new beyond the keys and buttons it held let go, runs on unseen but heard, and is
shown again on restore. No route moved.

Closing its window on macOS with its button no longer leaves the run messaging a window macOS may
have freed while the title leaves (#175, core 1.2.0): the object behind the window is kept until the
process ends. No route moved.

Switching to another Space on macOS frees a captured mouse, as losing the front does, and keys
pressed there no longer reach the game (#176, core 1.2.0). No route moved.

On macOS, quitting from the Dock, logging out or restarting closes it as the window's button does
(#178, core 1.2.0), where the process ended at once; a logout or restart is interrupted, and asked
again once the title has left. No route moved.

On Windows, signing out, shutting down or restarting closes it as the window's button does (#184,
core 1.2.0), where the process ended at once; Windows holds the sign-out, shutdown or restart on
its screen, saying "The game is closing.", while the title leaves, and whether it then goes on by
itself, Microsoft does not say. "Sign out anyway" there ends it at once. No route moved.

A long run on macOS no longer grows the process's memory (#180, core 1.2.0): what macOS hands back
to be let go later is now let go at every pump, twice a flip. No route moved.

Closing its window on macOS with its button no longer takes the window off the screen at once: it
stays until the title has left, as on Windows (#183, core 1.2.0). No route moved.

Built for an Intel Mac, it no longer reads garbage or crashes at any press on its window or a move
of the free mouse over it (#186, core 1.2.0): built and clippy-clean for Intel, and the struct path
run as x86_64 under Rosetta, not played on an Intel Mac. No route moved.

Declares no floppy drive (#145), core's new required `Declared::floppy` (unreleased; core's next
release is 2.0.0, #163), which is the machine it has always had: C: and D: only. Nothing it sees
moves.

Core's declared tree stops the run at a wall naming the file when a rip's cabinet holds a file that
will not unpack, or unpacks to another size than its header gives (#169, core 1.2.0). The title was told the
file was missing and ran on. A good rip unpacks every file, so no route moves.

Took core 1.2.0's activation (#196): its window procedure is told, after `WM_ACTIVATEAPP`, that its
window is active (`WM_ACTIVATE`) and has the keyboard (`WM_SETFOCUS`), as Windows tells it. On
`WM_ACTIVATE` its own procedure sets its active flag, clips the pointer to its window (which the
machine keeps for `GetClipCursor`, and the host does not enforce), stamps its frame clock again and
resumes the sounds it paused, of which there are none at boot; `WM_SETFOCUS` goes to
`DefWindowProcA`. Every flip of its intro comes 606 instructions later, and from the menu's load at
flip 1634 its runs diverge, so its runs held to a budget end elsewhere:
`first-mission.route` with 8,053 flips and 331,938 declared milliseconds where it had 8,054 and
331,967, `select-adventure.route` with 4,455 and 214,138 where it had 4,454 and 214,104, and
`menu.route` at 139,469 declared milliseconds where it had 139,471, its flips unchanged. Every other
run with a window ends in another state at the same flip; core's changelog lists the digests. Its
two moved routes still reach the states they are named for, the first mission played and Select
Adventure open, which is why ADR-0007 makes this a patch. A move the maintainer blessed on
2026-10-22. A person should play it on the MacBook before its next release.

Took core 1.2.0's input between flips (#215): at a window, what a person does while a frame stands
core's `ASK_BETWEEN_FLIPS_MILLIS` or more of declared time reaches it at the frame's next input poll
rather than at its flip. Its ordinary frames poll at their start and are never asked; a load might
be, if it polls late, which is untraced. There core's put-back ceiling applies, since it puts its
pointer back every flip: the move heard at the ask is lost, or the frame's first is read twice, and
the hand is held at the screen's edge until the flip. A person should move the mouse through the
load after flip 1633 on the MacBook. No route moved.

Took core 1.2.0's clock-spin pass (#217): it reads the clock in straight-line code, or in loops
that call out as well, so nothing of it is passed, and no route moved.

Took core 1.2.0's `WM_CHAR` (#157). The title translates its keys, so its window procedure is now
handed a space after Space, and an escape after the Escape a click in its intro is (#66): it asks a
handler of its own (0x00404B10), which answers that it is not its, and hands each to
`DefWindowProcA`. Each of its runs that presses one, `menu.route`, `select-adventure.route`,
`first-mission.route` and the two clicks in the intro, ends at the same cursor, flips and declared
time with another digest. The maintainer blessed the move on 2026-11-23.

## 1.0.0 — 2026-10-18

Playable. `routes/first-mission.route` plays the Training Area to its end and back to the main
menu, taken at the pace of the coach's narration (#61, #92).

Signed off 2026-10-18 on `c770a73`, on the release build, played by the maintainer: the Training
Area.
