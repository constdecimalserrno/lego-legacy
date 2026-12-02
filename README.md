# lego-legacy

An emulator that runs the original Windows releases of four late-90s games on any computer,
from your own discs. It is OS-agnostic by design: everything it touches on the host sits behind
one seam, and each operating system is one backend. macOS has its backend today; Windows
([#107](https://github.com/constdecimalserrno/lego-legacy/issues/107)) and Linux
([#108](https://github.com/constdecimalserrno/lego-legacy/issues/108)) are next.

| Title | Status |
|---|---|
| LEGO Rock Raiders | **Playable**: a person has played the first mission through |
| Hot Wheels Stunt Track Driver | **Playable**: a person has driven the first race to the finish |
| LEGO Alpha Team | **Playable**: the Training Area plays to its end, and a person has signed it off |
| LEGO Island | **Playable**: Nick Brick's pizza delivery plays from the intro to a save and its own exit, and a person has signed it off |
| LEGO Chess | In progress ([#142](https://github.com/constdecimalserrno/lego-legacy/issues/142)): a route reaches its throne room, where the King speaks; typing a name waits on [#157](https://github.com/constdecimalserrno/lego-legacy/issues/157) |
| LEGO Racers | In progress ([#369](https://github.com/constdecimalserrno/lego-legacy/issues/369)): on the roster with its crate (`masterpiece-racers` pressing); first-light bringup is next |
| LEGOLAND | In progress ([#393](https://github.com/constdecimalserrno/lego-legacy/issues/393)): on the roster with its crate (`masterpiece-legoland` pressing); first-light bringup is next |
| LEGO Island 2 | In progress ([#427](https://github.com/constdecimalserrno/lego-legacy/issues/427)): bringup complete (`original` pressing) — playable 3D hub (`z02LGI`) + Skate Park (`z01BPK`) with `Save00.lgo` cold-reload, MPEG-1+MP2 FMVs, Miles WAV+MP3 audio, custom-DLS DirectMusic, ADR-0009 NEON/SSE2 (`1.93×` hub / `5.07×` full pace), `<= 2 px` cursor alignment, and live `/watch` TAS verified; pending human sign-off for release |
| LEGO Stunt Rally | In progress ([#446](https://github.com/constdecimalserrno/lego-legacy/issues/446)): bringup complete (`stunt-rally` US v0.351 pressing) — playable 3D Championship City Race 1 + Construction Mode track builder with `registry.llreg` & `SavedTracks\*.trk`/`.tga` cold-reload, unflagged Indeo 5 + PCM FMVs (`41/41` movies), `QMDX.dll` DirectSound + `.sgp`/`.dlp` DirectMusic, ADR-0009 NEON/SSE2 (`3.72×` race / `4.13×` full pace), `<= 2 px` cursor alignment, and live `/watch` TAS verified; pending human sign-off for release |

It is not a reimplementation of any game and not a general PC emulator. It runs each title's own
retail executable: an x86 interpreter for the guest's code, and the Win32 and DirectX calls the
title makes answered in Rust. The machine it presents is declared per title (processor, clock,
display, drives, install state) and the title cannot see the host. When a title asks for
something the emulator does not have, the run stops at a named **wall** instead of guessing.

The vocabulary is in [`CONTEXT.md`](CONTEXT.md), the decisions behind it are in
[`docs/adr/`](docs/adr/), and what v1 is and what comes after it are in [`path-to-v1.md`](path-to-v1.md).
A comment tagged `ponytail:` marks a deliberate simplification with a known ceiling, and says
what the ceiling is and the way past it.

## Golden rules

lego-legacy is a preservation effort, and eight rules outrank everything else in it
([the full text](GOLDEN-RULES.md)):

1. Everything is deterministic, and the machine is a state machine we control completely.
2. The game runs exactly as it shipped.
3. Extras sit on top, never inside.
4. A per-title emulator, true to Windows.
5. Runs anywhere, depends on nothing.
6. Bring your own disc.
7. Nothing is released until it is proven three ways.
8. Everything is written down so anyone can pick it up.

## What you need

- A Mac, for now. The window, sound and input have a macOS backend (AppKit, Core Graphics and
  AudioToolbox, reached at run time). Every released title is played on Apple silicon. Built for an
  Intel Mac it passes clippy, and the backend's tests pass as x86_64 under Rosetta, but no title has
  been played on one (#186). Windows (#107) and Linux (#108) backends have been run by machine but
  **not yet played by a person**, so neither is released (golden rule 7).
- Windows 10 or 11. A Windows backend (user32, gdi32 and winmm's `waveOut`, reached at run time
  from Windows' own System32) passes the full suite on x86-64 Windows Server 2022, and its
  window, keys, pointer, console and launcher were checked on that machine's desktop. Sound
  (that machine had no audio device), Arm64 and a person playing it are what
  [#107](https://github.com/constdecimalserrno/lego-legacy/issues/107) still waits on. The suite
  there needs Git for Windows, for `git` and the Git Bash that runs `scripts/ci.sh`.
- Linux. A backend passes the full suite on x86-64 and aarch64 Ubuntu, and its window and keys
  were checked under Xvfb. A real desktop (Xorg and Wayland), sound through PipeWire or
  PulseAudio, the pointer's feel and a person playing it are what
  [#108](https://github.com/constdecimalserrno/lego-legacy/issues/108) still waits on. It
  reaches X11 for the window, input and pointer (on a Wayland desktop, through XWayland) and ALSA
  for sound, at run time, and needs `libX11.so.6` and `libasound.so.2`, which a desktop install
  almost always has: on Debian and Ubuntu the packages `libx11-6` and `libasound2`
  (`libasound2t64` from Debian 13 and Ubuntu 24.04), on Fedora `libX11` and `alsa-lib`. On a
  desktop, ALSA's default output is PipeWire's or PulseAudio's ALSA plugin (`pipewire-alsa`).
- Rust. `rust-toolchain.toml` pins 1.98.0 (with `wasm32-unknown-unknown` for `lego-tv`) and rustup
  picks it up on its own; if building without rustup auto-install, run
  `rustup target add wasm32-unknown-unknown`. There are no dependencies: the workspace uses zero
  external crates, by design ([ADR-0001](docs/adr/0001-zero-crates-and-one-host-seam.md)).
- Your own discs. No game data is in this repository and none ever will be.

## Supplying your discs

Each disc is read as a 2048-byte-sector ISO-9660 image of its data track, placed at
`game-data/<disc>/<pressing>/<pressing>.iso` under the directory you run from (or under
`$LEGO_LEGACY_GAME_DATA`). Only the executable inside is checked, by its SHA-256, so any tool
that makes a plain ISO of the data track works (for example `dd if=/dev/rdiskN of=… bs=2048`
on an unmounted disc).

| Title | Image | Notes |
|---|---|---|
| Rock Raiders | `game-data/rock-raiders/masterpiece-rock-raiders/masterpiece-rock-raiders.iso` | The **Masterpiece** re-release. The original pressing's executable is wrapped in SafeDisc copy protection, which is recognised and refused, never bypassed ([ADR-0006](docs/adr/0006-a-title-may-be-two-pressings.md)). |
| Rock Raiders music (optional) | `game-data/rock-raiders/rock-raiders/rock-raiders.cue` and `.bin` | The original pressing's audio tracks, as one raw 2352-byte-sector `.bin` with its `.cue`. Without it the game runs without music. |
| Rock Raiders original (tests only) | `game-data/rock-raiders/rock-raiders/rock-raiders.iso` | The original pressing's data track. Needed only by the tests that check its wrapped executable is named and refused; the game never runs from it. |
| Hot Wheels Stunt Track Driver | `game-data/hotwheels-stunt-track-driver/hotwheels-stunt-track-driver/hotwheels-stunt-track-driver.iso` | |
| Alpha Team | `game-data/alpha-team/alpha-team/alpha-team.iso` | The original pressing. |
| LEGO Island | `game-data/lego-island/lego-island/lego-island.iso` | The original 1997 pressing. |
| LEGO Chess | `game-data/chess/masterpiece-chess/masterpiece-chess.iso` | The **Masterpiece** re-release, whose game is V2.06. The original pressing's V2.05 is a different executable and is not accepted. |
| LEGO Chess & LEGOLAND music (optional) | `game-data/racers/masterpiece-racers/masterpiece-racers.iso` or `game-data/racers/racers/racers.iso`, or either Rock Raiders image above | Roland's General MIDI bank, `GM16.DLS`, which LEGO Chess's MIDI and LEGOLAND's DirectMusic soundtrack are played with. It lies loose on both pressings of LEGO Racers (`REDIST/DIRECTX6/DIRECTX/GM16.DLS`) and of Rock Raiders (`DIRECTX6/DIRECTX6/DIRECTX/GM16.DLS`), and is read there, checked by its SHA-256, and never copied out. Without it both games run without music. |
| LEGO Racers | `game-data/racers/masterpiece-racers/masterpiece-racers.iso` | The **Masterpiece** re-release. The original 1999 pressing's cabinet-packed executable is wrapped in SafeDisc v1 copy protection beside `LEGORacers.icd`, which is recognised and refused, never bypassed ([ADR-0006](docs/adr/0006-a-title-may-be-two-pressings.md)). |
| LEGO Racers original (tests only) | `game-data/racers/racers/racers.iso` | The original 1999 pressing's data track. Needed only by the tests that check its cabinet-packed SafeDisc wrapper is named and refused; the game never runs from it. |
| LEGOLAND | `game-data/legoland/masterpiece-legoland/masterpiece-legoland.iso` | The **Masterpiece** re-release. Unwrapped `Legoland.exe` is unpacked from InstallShield 3 `main.z` (`331` members); `Legoland.res`, `Graphics1.res`, `Graphics2.res`, `Speech\*.wav`, and fullscreen `.avi` movies are read from disc through Joliet. |
| LEGO Island 2 | `game-data/lego-island-2/original/original.iso` | The original 2001 retail pressing. Unwrapped `LEGO Island 2.exe` and game data are unpacked from the Joliet subdirectory InstallShield 6.22 cabinet (`LEGO Island 2/data1.hdr`, `data1.cab`, `data2.cab`, `3,153` entries); `D:\LEGOMEDIA` and `D:\LEGO Island 2\Movies\*.mpg` are read from disc through Joliet. |
| LEGO Stunt Rally | `game-data/stunt-rally/stunt-rally/stunt-rally.iso` | The original US retail pressing (v0.351). Unwrapped `_msr.exe`, `QMDX.dll`, and game data are unpacked from the root single-file InstallShield 5.0 cabinet (`data1.cab`, `186` entries); `D:\_avi_\*.avi` Indeo 5 movies (including space-named `out city .avi`) are read from disc through Joliet. |

Roland licenses `GM16.DLS` "under Microsoft's End User License Agreement for use with Microsoft
operating system products only. All other uses require a separate written license from Roland."
(its `GMREADME.TXT`, beside it on each disc). The copy played is the one on your own disc; what
the licence means for your use of it is for you to read.

Running the launcher with no arguments lists each title and says whether its image was found
and is the right one, and where Rock Raiders', LEGO Chess's and LEGOLAND's music comes from. Saves land
beside the rip, in `game-data/<disc>/profile/`.

## Playing

```sh
cargo build --release
cargo run --release -p lego-legacy-launcher            # lists the titles, asks which one
cargo run --release -p lego-rock-raiders -- --audio    # or start a title directly
```

Run from the repository root. Each run writes a directory under `runs/` holding its log (and,
with `--record`, the inputs you gave, as a route that replays the same run). A run that stops at a
wall also leaves a `wall` report there: what was asked for, where, and the inputs that reached it,
with a snapshot taken at the wall. Useful flags, all listed by `--help`:

| Flag | |
|---|---|
| `--audio` | let the sound reach your speakers (off by default) |
| `--record` | keep this run's inputs as a replayable route |
| `--route <file>` | replay a route; committed ones are in `titles/<title>/routes/` |
| `--screenshot <flip,…>` | write those frames as PNGs into the run directory |
| `--headless` | no window, uncapped |
| `--data-root <dir>` | keep saves in `<dir>/profile` instead of beside the rip |

In every title, click on the picture to play, even on a window behind others. Until you do, the
mouse is yours and the game sees none of it, and the click that captures it does not reach the game
either. Escape frees the mouse again, and while the mouse is captured Escape does not reach the
game: the next one, with the mouse free, does. Cmd-Tab, or anything else that takes the window out
of the front, frees it too, and the window's title says which it is. In LEGO Island, whose pointer
is yours in the game's shape, the captured pointer is kept on the picture; on macOS it is put back
each time the window is pumped, twice a frame, so it can stray past the edge for an instant. Cmd-Q,
Cmd-W or the window's close button asks the game to close, as Windows does, and the run ends when it
leaves; a second close stops the run at once. The Linux backend is written to do the same, freeing
the mouse when another window takes the keyboard and closing on Ctrl-Q or the window's close button;
it has not yet been run on Linux. In Hot Wheels, Space gets past the splash screens and Escape
quits, once the mouse is free. In LEGO Island, closing the window saves the game as it leaves, as
the quit door does. If the host cannot keep up, the game runs in slow motion with its sound
stretched to match, rather than skipping.

## LEGO TV

`lego-tv` (also started via `lego-legacy tv [flags...]`) runs a persistent single-port broadcast server (`http://127.0.0.1:7777/tv`) cycling playable titles and routes in the background on a second screen, powered by a zero-crate Rust-to-WASM browser client (`tools/tv-wasm`, served at `/tv.wasm`):

```sh
lego-legacy tv --open                        # start LEGO TV and open http://127.0.0.1:7777/tv
lego-tv --channel shuffle --open             # shuffle discovered routes longest-first
lego-tv --title racers --bind 127.0.0.1:7777 # focus on one title
```

- **Three live modes:** **Script** (unattended longest-first route cycling with seamless zero-reload channel switches), **Agent Playing** (any `lego-ctrl` / `lego-mcp` agent automatically claims live control, aborts the active route, and surfaces live goal/thought/commentary/Coach Hint telemetry), and **Human Control** (1-click **Take Over** from `/tv`, press `Esc` to release back to Agent or Script without ever quitting an `escape_quits` title).
- **Custom routes:** Drop `.route` files into `~/.local/share/lego-legacy/routes/<title>/` (or pass `--routes-dir <dir>`) and click **Refresh Routes** in the Channel Guide (or let the playlist wrap) to pick them up live without restarting.
- **Zero-crate Rust-to-WASM media engine:** `/tv` decodes WS v2 XOR-RLE video deltas straight into a linear-memory `ImageData` framebuffer at up to 60 fps and converts `/api/audio` stereo PCM (`i16 -> f32`) with click-free fade-ins on channel switches. Building `lego-tv` compiles `tools/tv-wasm` for `wasm32-unknown-unknown` (`rustup target add wasm32-unknown-unknown`, declared in `rust-toolchain.toml`).

## Tests

```sh
./scripts/ci.sh                      # formatting, clippy, the suite, then the unit tests with overflow checks
./scripts/fetch-corpus.sh            # the x86 conformance corpus (about 1.1 GB, fetched, never committed)
LEGO_LEGACY_REQUIRE_DISC=1 LEGO_LEGACY_REQUIRE_CORPUS=1 ./scripts/ci.sh
```

Tests that need a disc or the corpus skip when it is absent; the two variables turn a skip into
a failure. The disc tests replay the committed routes and check that every replay reaches the
same machine.

Each crate's version is in its own `Cargo.toml` and what changed is in the `CHANGELOG.md` beside
it; a crate that changed since its tag without moving its version fails the suite ([ADR-0007](docs/adr/0007-every-crate-carries-its-own-version.md)).

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT),
at your option, except the Indeo Video 5 decoder (`core/src/iv50.rs` and `core/src/iv50/`), which
is derived from FFmpeg's Indeo 5 decoder and is licensed under the
[GNU Lesser General Public License, version 2.1 or later](LICENSE-LGPL-2.1). See [NOTICE](NOTICE).

Much of this code was written with Claude, an AI assistant; commits it co-wrote say so.

## Not affiliated

This project is not affiliated with, endorsed by or sponsored by the LEGO Group, Mattel,
Microsoft or any other owner of the games or interfaces it works with. LEGO, Rock Raiders and
Alpha Team are trademarks of the LEGO Group. Hot Wheels and Stunt Track Driver are trademarks of
Mattel. Windows and DirectX are trademarks of Microsoft. Indeo, InstallShield, SafeDisc and A3D
belong to their respective owners. No game data, copyrighted game content or Microsoft binaries
are distributed here, and no copy protection is circumvented: you need your own discs.
