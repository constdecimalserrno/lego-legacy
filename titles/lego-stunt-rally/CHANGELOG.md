# Changelog: lego-stunt-rally

One heading per version, newest first. What each part of a title's version means is in
[ADR-0007](../../docs/adr/0007-every-crate-carries-its-own-version.md).

## 0.1.0 — 2026-12-01

First Light milestone (`titles/lego-stunt-rally/routes/first-light.route`, #447):

- Declares `default_guest_args: "/FROMLAUNCHER"` on `LEGO_STUNT_RALLY` (matching `StuntRally.exe`'s invocation of `_msr.exe /FROMLAUNCHER`).
- Commits `routes/first-light.route` booting `_msr.exe /FROMLAUNCHER /NOINTROVIDEO` through `dsetup.dll`, `Balonxb.ttf` TrueType fonts, DirectInput, `QMDX.dll` cooperative mixer threads, DirectSound + DirectMusic (`moto.dlp` + `frontend.sgp`), and DirectDraw7/Direct3D7 HAL (`640x480x16`) to the rendered animated Main Menu, interactively clicking Exit `(36, 36)` -> green checkmark `(360, 335)` -> clean `ExitProcess(0)` (`cursor 1,007,210,736`, `flips 52`, `declared_millis 7,150`).
- Replaces the T1 boot-wall test with real-disc First Light tests proving `ExitProcess(0)`, non-black distinct rendered Main Menu and Exit dialog frames, replay determinism (`assert_same_machine`), and bit-exact `LLSNAP v2` cold snapshot/restore parity on Main Menu (flip 20).

Initial roster crate for LEGO Stunt Rally (`titles/lego-stunt-rally`, #446), running on `lego-legacy-core` `=2.0.0`:

- Declares `LEGO_STUNT_RALLY` for the unwrapped original US pressing `stunt-rally` (v0.351, `_msr.exe`, SHA-256 `4a96c74bf72cac450ff826cb8394eac45314508a416d32160d29c13047fc6a6f`) packed inside the root single-file InstallShield 5.0 cabinet (`data1.cab`, version `0x0100_0004`, embedded header with no `DATA1.HDR`, `186` valid entries after skipping `54` `FILE_INVALID` empty-name directory placeholders; `184` case-insensitive declared tree files).
- Declares Windows 98 SE, Pentium II 450, 128 MB RAM, `640x480x16` and `800x600x16` display modes, Joliet CDFS (`D:\_avi_\` space-named Indeo 5 movies including `out city .avi`), `floppy: false`, `red_book: None`, `REG_SZ` registry keys under `HKLM\Software\LEGO Media\LEGO Stunt Rally` (`Path`, `Avis_Installed = "1"`) and `HKLM\SOFTWARE\Microsoft\DirectX` (`Version = "4.07.00.0700"`), `install_dir: "C:\\Program Files\\LEGO Media\\LEGO Stunt Rally"`, and initial `TitleGuide` metadata.
- Adds disc-less and real-disc integration tests covering pressing lookup, wrong-digest refusal, Joliet `_avi_/` visibility, IS5.0 single-file `data1.cab` extraction (`_msr.exe`, `QMDX.dll`, `resource.cfg`, `MOTO.rtb`, `res\ART0001.RFD`), and deterministic cold boot to the first unimplemented Win32 wall (`USER32.dll!CreateDialogParamA` called from `0x0041209d`, cursor `99,947`, flips `0`, `state_digest` `58c5322ec725d5fb…`, after loading unmodified guest `QMDX.dll` at `0x40000000` and `dsetup.dll` -> `DirectXSetupGetVersion`).
