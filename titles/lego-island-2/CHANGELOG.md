# Changelog: lego-island-2

One heading per version, newest first. What each part of a title's version means is in
[ADR-0007](../../docs/adr/0007-every-crate-carries-its-own-version.md).

## 0.1.0 — 2026-11-30

First light for LEGO Island 2 (`titles/lego-island-2`, #428), running on `lego-legacy-core` `=2.0.0`:

- Adds committed `routes/first-light.route`: cold boot from `original.iso` through Miles Sound System (`mss32.dll` + 35 `.ASI`/`.M3D`/`.FLT` plugins), DirectDraw7/Direct3D7 HAL (`640x480x32` per `_data\Settings.set`), DirectInput8, DirectShow `MSFMV.cpp` (3 intro `.mpg` files), DirectSound, and DirectMusic (`MENU.SGT` + `MENU.DLS`), past the CD-ROM & spinning Pizza `LOADING` screens to the live animated 3D LEGO Island `MAIN MENU`, interactive navigation (`Down` x 3 -> `Return` -> `QUIT` dialog -> `Down` -> `OK` -> `Return`), and clean `ExitProcess(0)` (`cursor 1,426,406,923`, `flips 1,618`, `declared-ms 29,497`, `state_digest` `2fc7ead9596b60fe…`).
- Updates `TitleGuide` metadata (`resolution: (640, 480)`, `save_files: &["_data\\SaveDef.lgo"]`, verified menu controls and hazards) and replaces the initial boot-wall test with real-disc `first-light.route` replay, deterministic `state_digest()` (`assert_same_machine`), non-black frame assertions across loading/main menu/quit dialog, and `LLSNAP v2` cold snapshot round-trip parity at flip `1,500`.

Initial roster crate for LEGO Island 2 (`titles/lego-island-2`, #427), running on `lego-legacy-core` `=2.0.0`:

- Declares `LEGO_ISLAND_2` for the unwrapped `original` 2001 pressing (`LEGO Island 2.exe`, SHA-256 `117c111d8de6ce6179c70b2ff88f74766a3417b9997e83b186e1c56fca873198`) packed inside the Joliet subdirectory InstallShield 6.22 cabinet (`LEGO Island 2/data1.hdr`, `data1.cab`, `data2.cab`, `3,153` entries).
- Declares Windows 98 SE, Pentium II 450, 128 MB RAM (accommodating the executable's `90.54 MiB` PE image / `85.33 MiB` `.data` BSS section), `640x480`/`800x600`/`1024x768` at 16/32 bpp (`_data\GameSetup.txt` defaults to `800x600x32`), Joliet CDFS (`D:\LEGOMEDIA` and `D:\LEGO Island 2\Movies\*.mpg`), `registry: &[]`, `install_dir: "C:\\Program Files\\LEGO Media\\LEGO Island 2"` (no `.`), and initial `TitleGuide` metadata.
- Adds disc-less and real-disc integration tests covering pressing lookup, wrong-digest refusal, Joliet disc visibility, IS6.22 cabinet extraction (`LEGO Island 2.exe`, `mss32.dll`, `_data\GameSetup.txt`, `redist\win32\Mp3dec.asi`), and deterministic cold boot to the first unimplemented Win32 wall (`KERNEL32.dll!GetWindowsDirectoryA` called from `0x40001d12` inside `mss32.dll`, cursor `14,352`, flips `0`, `state_digest` `5876729df0b29ead…`).
