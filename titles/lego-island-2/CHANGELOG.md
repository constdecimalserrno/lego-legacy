# Changelog: lego-island-2

One heading per version, newest first. What each part of a title's version means is in
[ADR-0007](../../docs/adr/0007-every-crate-carries-its-own-version.md).

## 0.1.0 — 2026-11-30

Full MPEG-1 + MP2 DirectShow FMV playback (`titles/lego-island-2`, #430), running on `lego-legacy-core` `=2.0.0`:

- Sets `click_in_a_movie: Some(0x39)` (Space `WM_KEYDOWN` translation so mouse clicks skip `SDLogo.mpg` and `IntroFMV.mpg` under the title's own rules while `LegoSoftware.mpg` stays unskippable) and updates `TitleGuide.hazards`.
- Updates `routes/first-light.route` to play all 563 frames of `LegoSoftware.mpg` to natural `EC_COMPLETE`, skip `SDLogo.mpg` via `Space` at flip `580`, skip `IntroFMV.mpg` via click (`click_in_a_movie`) at flip `600`, load into the animated 3D Main Menu, navigate `QUIT` -> `OK`, and exit `0` (`cursor 1,423,625,458`, `flips 2,218`, `declared-ms 53,397`, `state_digest` `0db155547804f940…`).
- Adds real-disc tests verifying full video + MP2 audio decode across all four retail `.mpg` streams (`LegoSoftware.mpg`, `SdLogo.mpg`, `IntroFmv.mpg`, `outroFmv.mpg`), live mixed PCM audio energy during FMV playback, replay determinism (`assert_same_machine`), and bit-exact `LLSNAP v2` cold snapshot round-trips both mid-FMV (flip `250`) and on the Main Menu (flip `2,100`), shifting the Miles speech options and DirectMusic Main Menu flip windows past the 600-flip intro FMV sequence.

Custom-DLS DirectMusic interactive soundtrack (`titles/lego-island-2`, #431), running on `lego-legacy-core` `=2.0.0`:

- Adds real-disc full corpus parse test (`directmusic_corpus_parses_all_dls_sty_and_sgt_cleanly`) verifying all `31` custom `.dls` banks (`102.7 MB`), `229` `.sty` styles, and `50` `.sgt` segments (including all `8` `CLSID_DirectMusicSeqTrack` segments and both `3/4` `CLSID_DirectMusicTimeSigTrack` waltz segments) unpack and parse cleanly from `original.iso`.
- Adds live custom-DLS PCM verification (`first_light_synthesizes_audible_custom_dls_menu_music`) proving `MENU.DLS` (`10` instruments, `29` waves) + `MENU.SGT` / `MENU.STY` synthesize rich, deterministic, non-silent audio on the 3D Main Menu alongside Miles SFX with bit-exact `audio_blocks` across replays (`assert_same_machine`) and bit-exact `LLSNAP v2` cold snapshot round-trip parity at flip `1,500`.
- Updates `TitleGuide.hazards` to remove deferred custom-DLS DirectMusic note.

Miles Sound System audio verification (`titles/lego-island-2`, #429), running on `lego-legacy-core` `=2.0.0`:

- Refreshes `first-light.route` pinned end state (`cursor 1,426,406,955`, `flips 1,618`, `declared-ms 29,497`, `state_digest` `a9066060eabd5c1b…`, `+32` instructions from `mss32.dll`'s `DS_clear_buffer` now clearing the full DirectSound buffer via `DSBCAPS.dwBufferBytes`) and adds non-silent PCM RMS/peak assertions on the menu `.wav` SFX window (`UpDown1..4.wav`, `Select.wav`).
- Adds real-disc in-game MP3 speech test (`OPTIONS -> SOUND -> SPEECH VOLUME` triggering `_Data/sounds/speech/English/LECSIN09.mp3`, RIFF-WAV `wFormatTag = 0x0055`, decoded by unmodified guest `mss32.dll` + `redist\win32\Mp3dec.asi`, `RMS 6540.61`, `peak 22527`) verifying deterministic replay and mid-speech `LLSNAP v2` cold snapshot round-trip parity (exact `state_digest()` and bit-exact PCM audio).
- Adds real-disc test exercising unmodified `mss32.dll` + `Mssds3ds.m3d` (`DirectSound3D Software Emulation`) 3D positional `.wav` mixing (`RMS 1128.79`, `peak 14518`) and zone `.mid` + `_AIL_DLS_load_file` / `_AIL_midiOutOpen` (`BIRDS.MID`, `menu.dls`) without walls.

First light for LEGO Island 2 (`titles/lego-island-2`, #428), running on `lego-legacy-core` `=2.0.0`:

- Adds committed `routes/first-light.route`: cold boot from `original.iso` through Miles Sound System (`mss32.dll` + 35 `.ASI`/`.M3D`/`.FLT` plugins), DirectDraw7/Direct3D7 HAL (`640x480x32` per `_data\Settings.set`), DirectInput8, DirectShow `MSFMV.cpp` (3 intro `.mpg` files), DirectSound, and DirectMusic (`MENU.SGT` + `MENU.DLS`), past the CD-ROM & spinning Pizza `LOADING` screens to the live animated 3D LEGO Island `MAIN MENU`, interactive navigation (`Down` x 3 -> `Return` -> `QUIT` dialog -> `Down` -> `OK` -> `Return`), and clean `ExitProcess(0)` (`cursor 1,426,406,923`, `flips 1,618`, `declared-ms 29,497`, `state_digest` `2fc7ead9596b60fe…`).
- Updates `TitleGuide` metadata (`resolution: (640, 480)`, `save_files: &["_data\\SaveDef.lgo"]`, verified menu controls and hazards) and replaces the initial boot-wall test with real-disc `first-light.route` replay, deterministic `state_digest()` (`assert_same_machine`), non-black frame assertions across loading/main menu/quit dialog, and `LLSNAP v2` cold snapshot round-trip parity at flip `1,500`.

Initial roster crate for LEGO Island 2 (`titles/lego-island-2`, #427), running on `lego-legacy-core` `=2.0.0`:

- Declares `LEGO_ISLAND_2` for the unwrapped `original` 2001 pressing (`LEGO Island 2.exe`, SHA-256 `117c111d8de6ce6179c70b2ff88f74766a3417b9997e83b186e1c56fca873198`) packed inside the Joliet subdirectory InstallShield 6.22 cabinet (`LEGO Island 2/data1.hdr`, `data1.cab`, `data2.cab`, `3,153` entries).
- Declares Windows 98 SE, Pentium II 450, 128 MB RAM (accommodating the executable's `90.54 MiB` PE image / `85.33 MiB` `.data` BSS section), `640x480`/`800x600`/`1024x768` at 16/32 bpp (`_data\GameSetup.txt` defaults to `800x600x32`), Joliet CDFS (`D:\LEGOMEDIA` and `D:\LEGO Island 2\Movies\*.mpg`), `registry: &[]`, `install_dir: "C:\\Program Files\\LEGO Media\\LEGO Island 2"` (no `.`), and initial `TitleGuide` metadata.
- Adds disc-less and real-disc integration tests covering pressing lookup, wrong-digest refusal, Joliet disc visibility, IS6.22 cabinet extraction (`LEGO Island 2.exe`, `mss32.dll`, `_data\GameSetup.txt`, `redist\win32\Mp3dec.asi`), and deterministic cold boot to the first unimplemented Win32 wall (`KERNEL32.dll!GetWindowsDirectoryA` called from `0x40001d12` inside `mss32.dll`, cursor `14,352`, flips `0`, `state_digest` `5876729df0b29ead…`).
