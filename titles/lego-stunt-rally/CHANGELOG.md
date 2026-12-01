# Changelog: lego-stunt-rally

One heading per version, newest first. What each part of a title's version means is in
[ADR-0007](../../docs/adr/0007-every-crate-carries-its-own-version.md).

## 0.1.0 — 2026-12-01

Real-disc DirectMusic `.sgp`/`.dlp` corpus & live `QMDX.dll` DirectSound + DirectMusic audio verification (`titles/lego-stunt-rally/tests/audio.rs`, #448):

- Adds `art0001_corpus_parses_all_eleven_sgp_segments_and_both_dlp_soundbanks` verifying `res\ART0001.RFH`/`ART0001.RFD` decompression and parsing of all 11 `.sgp` segments (`7,006` `seqt.curl` curves total, including `3,637` in `iceslow.sgp`, `793` in `mrx2.sgp`, and `35` in `frontend.sgp`) and both `.dlp` soundbanks (`moto.dlp`: 62 instruments / 62 waves; `yello.dlp`: 7 instruments / 7 waves with `wsmp` `ulType == 255`), deterministic measure rendering, and `LLSNAP v2` `Segment::snap` round-trip parity.
- Adds `first_light_mixes_audible_qmdx_directsound_and_directmusic_with_replay_and_snapshot_parity` verifying unmodified guest `QMDX.dll` DirectSound initialization on Main Menu (live primary + secondary buffers, zero `waveOut` fallback), audible stereo PCM mixing from both DirectMusic (`moto.dlp` + `frontend.sgp`) and `QMDX.dll` DirectSound UI SFX across unflagged `first-light.route`, bit-exact PCM audio determinism across replays, and bit-exact `LLSNAP v2` cold snapshot/restore parity including audio blocks.

Unflagged `CLSID_AMMultiMediaStream` Indeo 5 + PCM intro FMV playback (`titles/lego-stunt-rally/{src/lib.rs,routes/first-light.route,tests/lego_stunt_rally.rs}`, #449):

- Retires `--guest-args "/NOINTROVIDEO"`: `routes/first-light.route` now boots `_msr.exe /FROMLAUNCHER` completely unflagged through unskippable `legospin.avi` (`320x240` IV50 @ 15 fps, 280 frames, flips `20..299`), the LEGO Media copyright splash (`300..507`), and `intro.avi` (`320x240` IV50 @ 15 fps, 1110 frames, skipped natively via `Space` at flip `550`; `click_in_a_movie: None` confirmed truthful as `_msr.exe` handles left-click/Space/Escape/Return natively on skippable FMVs) to the animated Main Menu, Exit `(36, 36)` -> checkmark `(360, 335)` -> clean `ExitProcess(0)` (`cursor 1,165,267,724`, `flips 605`, `declared_millis 32,649`, `state_digest` `9d802c6539686c2c…`).
- Updates real-disc `first-light.route` tests to verify zero `/NOINTROVIDEO`, distinct non-black frames across both intro FMVs, splash, Main Menu, and Exit dialog, non-silent intro FMV PCM audio (`legospin.avi` RMS `4366.4` / peak `29,952`; `intro.avi` RMS `1442.3` / peak `11,776`), bit-exact replay + audio determinism, and `LLSNAP v2` cold snapshot/restore parity both mid-FMV (`flip 57` `legospin.avi`, `flip 513` `intro.avi`) and on Main Menu (`flip 570`).
- Adds real-disc AVI decode test verifying all 41/41 retail `_avi_/*.avi` movies on `stunt-rally.iso` (`27` landscape `320x240`, `14` portrait `240x320` `sz_idx=15`, `39` PCM-audio + `2` video-only, including trailing-space Joliet `out city .avi`, `5,020` total IV50 frames).

First Light milestone (`titles/lego-stunt-rally/routes/first-light.route`, #447):

- Declares `default_guest_args: "/FROMLAUNCHER"` on `LEGO_STUNT_RALLY` (matching `StuntRally.exe`'s invocation of `_msr.exe /FROMLAUNCHER`).
- Commits `routes/first-light.route` booting `_msr.exe /FROMLAUNCHER /NOINTROVIDEO` through `dsetup.dll`, `Balonxb.ttf` TrueType fonts, DirectInput, `QMDX.dll` cooperative mixer threads, DirectSound + DirectMusic (`moto.dlp` + `frontend.sgp`), and DirectDraw7/Direct3D7 HAL (`640x480x16`) to the rendered animated Main Menu, interactively clicking Exit `(36, 36)` -> green checkmark `(360, 335)` -> clean `ExitProcess(0)` (`cursor 1,007,210,736`, `flips 52`, `declared_millis 7,150`).
- Replaces the T1 boot-wall test with real-disc First Light tests proving `ExitProcess(0)`, non-black distinct rendered Main Menu and Exit dialog frames, replay determinism (`assert_same_machine`), and bit-exact `LLSNAP v2` cold snapshot/restore parity on Main Menu (flip 20).

Initial roster crate for LEGO Stunt Rally (`titles/lego-stunt-rally`, #446), running on `lego-legacy-core` `=2.0.0`:

- Declares `LEGO_STUNT_RALLY` for the unwrapped original US pressing `stunt-rally` (v0.351, `_msr.exe`, SHA-256 `4a96c74bf72cac450ff826cb8394eac45314508a416d32160d29c13047fc6a6f`) packed inside the root single-file InstallShield 5.0 cabinet (`data1.cab`, version `0x0100_0004`, embedded header with no `DATA1.HDR`, `186` valid entries after skipping `54` `FILE_INVALID` empty-name directory placeholders; `184` case-insensitive declared tree files).
- Declares Windows 98 SE, Pentium II 450, 128 MB RAM, `640x480x16` and `800x600x16` display modes, Joliet CDFS (`D:\_avi_\` space-named Indeo 5 movies including `out city .avi`), `floppy: false`, `red_book: None`, `REG_SZ` registry keys under `HKLM\Software\LEGO Media\LEGO Stunt Rally` (`Path`, `Avis_Installed = "1"`) and `HKLM\SOFTWARE\Microsoft\DirectX` (`Version = "4.07.00.0700"`), `install_dir: "C:\\Program Files\\LEGO Media\\LEGO Stunt Rally"`, and initial `TitleGuide` metadata.
- Adds disc-less and real-disc integration tests covering pressing lookup, wrong-digest refusal, Joliet `_avi_/` visibility, IS5.0 single-file `data1.cab` extraction (`_msr.exe`, `QMDX.dll`, `resource.cfg`, `MOTO.rtb`, `res\ART0001.RFD`), and deterministic cold boot to the first unimplemented Win32 wall (`USER32.dll!CreateDialogParamA` called from `0x0041209d`, cursor `99,947`, flips `0`, `state_digest` `58c5322ec725d5fb…`, after loading unmodified guest `QMDX.dll` at `0x40000000` and `dsetup.dll` -> `DirectXSetupGetVersion`).
