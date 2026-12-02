# LEGO Stunt Rally (`lego-stunt-rally`)

Agent playbook for driving `_msr.exe` (original US pressing `stunt-rally`, v0.351, single-file InstallShield 5.0 `data1.cab`, invoked with declared `default_guest_args: "/FROMLAUNCHER"`) via `lego-ctrl` or `lego-mcp`. For generic CLI/MCP commands and session setup, see [`docs/agent-play.md`](../../docs/agent-play.md). Every control, coordinate, clamp bound, hazard, racing/track-building tactic, and save path below is empirically verified from primary sources (`_msr.exe` disassembly, `ReadMeUS.txt`, `Manual.pdf`) and live real-disc gameplay (#446–#451).

## Runtime Facts

- **Display:** `640×480`, 16bpp RGB565 (also supports `800×600×16` in `GAME OPTIONS`, which shifts hotspots — keep `640×480`), DirectDraw 7 + Direct3D 7 HAL, 60 Hz (`FlipCost::Refresh(60)` — `_msr.exe` runs an uncapped vsync `Flip()` loop scaling 3D physics by `30.0f / CTimer::GetFPS()`, locking exact `60.0` guest/intended FPS with `0` stalls and `0` audio underruns across City Race 1), declared Pentium II 450 MHz / 128 MB RAM / Windows 98 SE, Joliet CDFS mandatory (`_avi_/` trailing-space filenames).
- **Audio:** Zero Red Book tracks; mixes unmodified guest `QMDX.dll` cooperative DirectSound SFX/speech (`res\SPEECH0001.RFD`) alongside DirectMusic (`moto.dlp` + 11 `.sgp` segments).
- **Mouse regime:** `SoftwareAbsolute { requires_poll_release: false }` with `pointer_speed = (1.0, 1.0)`:
  - `_msr.exe` never imports `ShowCursor`, `SetCursorPos`, or `ClipCursor`, and acquires DirectInput keyboard/mouse with `DISCL_NONEXCLUSIVE | DISCL_FOREGROUND` (`0x6`, `0x464b99` / `0x4661e9`), so `pointer_shown` remains `true` throughout runtime.
  - On every `WM_MOUSEMOVE` (`0x4bec07..0x4becdc`), `_msr.exe` calls `SetCursor(NULL)` (`0x4bec09`), clamps `(x, y)` to `[0..620, 0..460]` in `640×480` (`0x4bec5a..0x4bec7a`; `[0..770, 0..570]` in `800×600`), stores `(x, y)` in `[this+0x8, this+0xc]` (`0x4bf080`), and renders its own `44×60` 3D/software white LEGO hand sprite (`0x4c1e41..0x4c1f5c`) anchored at the pointing index-finger tip `(x, y)` (`dx ∈ [-11..32]`, `dy ∈ [0..59]`, top row `dy = 0, dx ∈ [-4..-1]`).
  - Before the first `WM_MOUSEMOVE`, the guest's `.bss` hand sits at `(0, 0)` while `status.pointer_pos == (320, 240)`, `cursor_blank == false`, and `cursor_visible == true`. Immediately on the first `WM_MOUSEMOVE`, `SetCursor(NULL)` sets `cursor_blank == true` and `cursor_visible == false` (suppressing `--cursor` crosshairs and `/watch` `#reticle` while `_msr.exe`'s own white LEGO hand is drawn) while `status.pointer_pos` and WS v2 `pointer_pos` track exact commanded coordinates (`0 px` error inside `[0..620, 0..460]`).
  - Standard clicks (`hold_flips: 2`, `settle_flips: 1`) trigger every UI button on the first click (`requires_poll_release: false`).
- **Intros & skipping:** Unflagged cold boot (`_msr.exe /FROMLAUNCHER`) plays `legospin.avi` (`320×240` IV50 @ 15 fps, 280 frames, flips `20..299`, **unskippable**), then the LEGO Media copyright splash (`300..507`), then `intro.avi` (`320×240` IV50 @ 15 fps, flips `508+`, **skippable natively** via `Space`, `Escape`, `Return`, or left click; `click_in_a_movie: None`). Sending `Space` at flip `550` lands on the animated Main Menu settled by flip `~575`. Do not pass `/NOINTROVIDEO` in committed routes.
- **Cadence:** `PauseToThink { settle_ms: 500, settle_flips: 15 }` for menus and Construction Mode; during 3D races, hold `Up` continuously (`key Up down`) with `Left`/`Right` lane-change bursts and `Return` power-up taps.
- **Exit guard:** `escape_quits: false` — `Escape` opens the in-race `RACE OPTIONS` pause menu (`RESTART RACE` / `QUIT RACE` / `RETURN TO RACE`) and never hard-exits.

## Object of the Game & Progression Goals

Race stunt cars across four themed Stunt Island zones (**City**, **Desert**, **Jungle**, **Ice**) plus **X Stadium** in the LEGO Stunt Rally World Championship, or build and test-drive custom circuits in Construction Mode.

1. **Boot to Main Menu (`boot-main-menu`, FirstLight):** Boot `_msr.exe /FROMLAUNCHER` unflagged through `legospin.avi` (natural end), copyright splash, and `intro.avi` (`Space` skip at flip `550`) to the animated 3D Main Menu.
2. **Win Championship City Race 1 & Save (`championship-race-1`, Playable):** Enter `RACING -> CHAMPIONSHIP -> City Race 1` `(161, 404)`, advance through Character / Workshop / Ready to Race, win the 3-lap 3D race (`#1 CHIP`), dismiss `WINNER CHIP` Victory Parade (`Space` / `Return`), persist `Campaign_Progress = "1"` into `profile/registry.llreg`, and cold-reload to verify City Race 2 unlocked.
3. **Build, Save & Test Drive a Track (`construction-mode`, Playable):** Enter `CONSTRUCTION` `(390, 412)`, pick and rotate (`RMB`) track tiles, place (`LMB`) on the grid, save to Hard Drive (`SavedTracks\*.trk` `65,576 B` `"LEGO MOTO"` + `SavedTracks\Images\*.tga` `307,218 B`), and Test Drive (`(566, 336)`).
4. **Win LEGO Stunt Rally World Championship (`defeat-mr-x`, Credits):** Defeat all four zone bosses (**Radium** in City, **Baron Flambo** in Desert, **Snake** in Jungle, **Glacia** in Ice) and **Mr. X** at X Stadium to reach Credits.

## Verified Controls (`_msr.exe`, `Manual.pdf` & `GAME OPTIONS`)

### Keyboard Controls (Default Player 1 — Keyboard 1)

| Input | Action | Verified behavior |
| --- | --- | --- |
| `Up` | Accelerate | Drives car forward on the slot-car spline; holding `Up` cleanly completes City Race 1 in 1st place. |
| `Down` | Brake / Reverse | Slows for tight turns or timed traps. |
| `Left` / `Right` | Lane Change | Influences the car's lateral lane choice on the AI-assisted slot-car track (useful for hitting power-ups or dodging hazards/spills). |
| `Return` | Car Horn / Activate Power-Up / Confirm | Fires held power-up pickups (**Turbo Rocket Boost**, **Mega Handling**, **Bumper Car**, **Freeze Ray**), skips `intro.avi`, and dismisses `WINNER` Victory Parade. |
| `Space` | Skip FMV / Dismiss Victory Parade | Skips `intro.avi` natively (flip `550+`) and advances past post-race `WINNER` screens. |
| `Escape` | In-Race Pause Menu (`RACE OPTIONS`) | Opens `RESTART RACE` / `QUIT RACE` / `RETURN TO RACE` during 3D racing and restores the white LEGO hand cursor; also skips `intro.avi`. Never hard-exits (`escape_quits: false`). |
| `WM_CHAR` / `Backspace` | Track Name Text Entry | Types/edits custom track names in the top-right `SAVE TRACK` box `(566, 44)`. |

> **Alternate Player 2–4 schemes (`GAME OPTIONS`):** Keyboard 2 (`Q`/`A`/`S`/`D`/`F`), Keypad 3 (`Numpad8`/`Numpad2`/`Numpad4`/`Numpad6`/`NumpadAdd`), Mouse (`LMB` accel, `MMB` brake, `RMB` horn/pickup, horizontal motion lane change).

### Mouse Controls (Menus & Construction Mode)

| Input | Action | Verified behavior |
| --- | --- | --- |
| `Mouse Move` | Move `44×60` White LEGO Hand | Updates absolute cursor `[this+0x8, this+0xc]` clamped to `[0..620, 0..460]` in `640×480` (`0x4bec5a..0x4bec7a`) and calls `SetCursor(NULL)` (`0x4bec09`). |
| `Left Click` (`LMB`) | Activate UI / Pick & Place Tile | Triggers menu/dialog buttons on first click (`hold_flips: 2`, `settle_flips: 1`), picks pieces from the Construction Mode palette, and places/repositions tiles on the grid. |
| `Right Click` (`RMB`) | Rotate Track Piece | Rotates the currently selected Construction Mode tile 90° clockwise before placement. |
| `Mouse Wheel` | Scroll Track / Menu Lists | Handled via `WM_MOUSEWHEEL` (`0x4bee81`) to scroll track lists on `CHOOSE A TRACK` and `LOAD/SAVE TRACK`. |

## Verified `640×480` Hotspots (`_msr.exe` & Live Real-Disc Runs)

| Screen | Element | Safe Click `(x, y)` | Notes |
| --- | --- | --- | --- |
| **Global (all menus)** | Back / Exit Door (top-left) | `(36, 36)` | Returns to previous menu; on Main Menu opens Exit Confirmation Dialog. |
| **Global (all menus)** | Mr. X Spoken Help `?` (bottom-left) | `(24, 452)` | Toggles Mr. X audio/help commentary. |
| **Main Menu** | `RACING` | `(168, 412)` | Opens `SELECT RACE`. |
| **Main Menu** | `CONSTRUCTION` | `(390, 412)` | Opens Construction Mode (`NEW TRACK`). |
| **Main Menu** | `GAME OPTIONS` (top-right gear) | `(604, 36)` | Opens `GAME OPTIONS`. |
| **Exit / Unsaved-Track Dialog** | Cancel (red `X`) / Confirm Yes (green checkmark) | `(280, 335)` / `(360, 335)` | On Main Menu Exit, `(360, 335)` triggers clean `ExitProcess(0)`; on Construction Mode Back with unsaved edits (`TRACK NOT SAVED!`), `(360, 335)` discards and returns to Main Menu. |
| **Game Options** | SFX Volume / Music Volume sliders | `(320..480, 96)` / `(320..480, 152)` | Drag or click horizontally along slider track. |
| **Game Options** | Video Effects (`LOW` / `MED` / `HIGH`) | `(346, 222)` / `(398, 222)` / `(450, 222)` | Default `LOW`. |
| **Game Options** | Resolution (`640X480` / `800X600`) | `(360, 278)` / `(438, 278)` | **Keep `640X480` selected** (switching shifts all hotspots). |
| **Game Options** | Player 1–4 Control Circles | `(198/278/358/438, 386)` | Default: Keyboard 1, Keyboard 2, Keypad 3, Mouse. |
| **Select Race** | `QUICK RACE` / `CHAMPIONSHIP` / `SINGLE PLAYER` / `MULTI PLAYER` | `(82, 138)`, `(112, 220)`, `(144, 295)`, `(176, 375)` | Staggered diagonal icon buttons + horizontal black bars. |
| **Championship Map** | City Race 1 (green pulsing start node) | `(161, 404)` | Launches City Race 1 -> Character Select. |
| **Choose a Track** | Scroll Up / Track Rows / Scroll Down | `(566, 66)` / `(566, 88..252)` / `(566, 282)` | Lists built-in (`FORMULA FUN`, `CANYON`, `DIRT TRAP`, etc.) + saved `.trk` tracks. |
| **Choose a Track** | Next (blue steering-wheel oval) | `(566, 336)` | Advances to `CHOOSE YOUR CHARACTER`. |
| **Choose a Track** | Floppy Drive (`A:`) / Hard Drive (`C:`) | **DO NOT CLICK** `(534, 418)` / `(600, 418)` | Hard Drive is selected by default; Floppy is absent (`floppy: false`). |
| **Choose Your Character** | Cycle Hero Emblem / Next (blue oval) | `(566, 148)` / `(566, 360)` | Cycles Chip, Barney, Lucky, Wrench; avoid Print `(566, 434)`. |
| **Choose Your Car (Workshop)** | Chassis / Decal / Tyres / Random Car / Next | `(530, 162)`, `(604, 162)`, `(566, 224)`, `(542, 414)`, `(566, 336)` | Tyres adjust Grip vs Top Speed; avoid Print `(604, 414)`. |
| **Ready to Race** | Start Race (blue steering-wheel oval) | `(566, 412)` | Loads 3D track and starts countdown lights. |
| **In-Race Pause (`RACE OPTIONS`)** | `RESTART RACE` / `QUIT RACE` / `RETURN TO RACE` | `(182, 164)` / `(182, 222)` / `(182, 280)` | Opened via `Escape` during 3D racing. |
| **Construction Mode** | Theme Globe / Day-Night Sun | `(552, 38)` / `(600, 38)` | Cycles City, Desert, Jungle, Ice and Day/Night lighting. |
| **Construction Mode** | Piece Palette (3×5 grid) & Next Page Arrow | cols `534/568/602`, rows `92/128/164/200/236` | Straight track `(534, 92)`; Next Page yellow arrow `(602, 236)`. |
| **Construction Mode** | Category Tabs (Track / Buildings / Scenery) | `(528, 282)` / `(568, 282)` / `(606, 282)` | Switches palette contents. |
| **Construction Mode** | Test Drive (blue steering-wheel oval) | `(566, 336)` | Launches immediate test drive (works even on incomplete tracks). |
| **Construction Mode** | Eraser / Map View / Zoom | `(528, 396)` / `(568, 396)` / `(606, 396)` | Bottom tools row 1. |
| **Construction Mode** | New Map / Load-Save-Delete / Print *(HAZARD)* | `(528, 438)` / `(566, 438)` / **DO NOT CLICK** `(606, 438)` | Print shows red `X` when no printer exists. |
| **Construction Mode** | Track Grid Canvas | `(40..480, 60..440)` | `RMB` rotates held tile 90°; `LMB` places (e.g. `(340, 220)`). |
| **Load / Save / Delete Dialog** | `LOAD TRACK` / `SAVE TRACK` / `DELETE TRACK` / `CANCEL` | `(202, 166)` / `(202, 224)` / `(202, 282)` / `(202, 340)` | Opened via Save/Load `(566, 438)`. |
| **Save Track** | Name Field / Save (blue floppy oval) / Hard Drive | `(566, 44)` / `(566, 336)` / `(600, 418)` | Avoid Floppy Drive `(534, 418)`. |

## Racing & Track-Building Tactics

- **Slot-car steering & power-ups:** `_msr.exe` steers cars automatically around the track spline; holding `Up` carries you cleanly around City Race 1 (`3` laps in `~52 s` declared time, winning `#1 CHIP` over `#2 MEGA HURTZ`). Tap `Left`/`Right` to shift lanes onto power-up pads or around oil/jam/rubber/chemical dropper hazards, and press `Return` to trigger held pickups (**Turbo Rocket Boost** on straights, **Mega Handling** in tight curves, **Bumper Car** when overtaking, **Freeze Ray** behind rivals).
- **Post-race Victory Parade:** After `RACE OVER` (~flip `4600` on City Race 1), `WINNER CHIP` displays around flip `5020` and persists `Campaign_Progress = "1"` into `profile/registry.llreg`; press `Space` and `Return` to return cleanly to the Championship Map with City Race 2 unlocked.
- **Construction Mode building & saving:** Click a piece in the 3×5 right palette (e.g. straight track at `(534, 92)`), move over the green canvas (`(340, 220)`), right-click to rotate 90°, and left-click to place (valid auto-connected pieces glow green; invalid placements glow red). Click Save/Load `(566, 438)` -> `SAVE TRACK` `(202, 224)` -> confirm Hard Drive `(600, 418)` -> click Save `(566, 336)` to write `SavedTracks\<NAME>.trk` (`65,576 B` `"LEGO MOTO"`) and `SavedTracks\Images\<NAME>.tga` (`307,218 B`).

## Input Hazards & Workarounds

- **Unskippable `legospin.avi` + splash:** Cold boot spends flips `20..299` on `legospin.avi` (unskippable) and `300..507` on the LEGO Media copyright splash before `intro.avi` begins at flip `508`. Wait until flip `550` before sending `Space` to skip `intro.avi` cleanly into the Main Menu (~flip `575`).
- **Windows Print (`LPT1`) traps (`0x47b900..0x47ce00`):** Never click Print in Construction Mode `(606, 438)`, Workshop `(604, 414)`, or Character Select `(566, 434)` (they invoke Windows LPT1 printing and minimize fullscreen DirectDraw; truthfully marked with a red `X` when no printer is installed).
- **Floppy Drive (`A:`) trap:** Never click Floppy Drive `(534, 418)` on Load/Save Track or Choose a Track (`floppy: false`); always leave Hard Drive `(600, 418)` selected.
- **`[0..620, 0..460]` cursor clamp & `(0, 0)` pre-move origin (`0x4bec5a..0x4bec7a`):** Before the first `WM_MOUSEMOVE`, `_msr.exe` draws the white LEGO hand at `(0, 0)` even though `status.pointer_pos` starts at `(320, 240)`. Any coordinate past `x > 620` or `y > 460` in `640×480` mode is clamped by `_msr.exe` to `(620, 460)`. Keep targets inside `[0..620, 0..460]` and issue a move before reading visual cursor position.
- **`SetCursor(NULL)` without `ShowCursor(FALSE)` (`0x4bec09`):** Because `_msr.exe` hides the OS cursor via `SetCursor(NULL)` on `WM_MOUSEMOVE` while leaving `pointer_shown == true`, `cursor_blank` becomes `true` and `cursor_visible` becomes `false` after the first move — suppressing `--cursor` crosshairs and `/watch` `#reticle` while `_msr.exe`'s own `44×60` white LEGO hand is drawn in the framebuffer. `status.pointer_pos` and WS v2 `pointer_pos` stay exact (`0 px`).
- **Resolution switch hazard:** Never click `800X600` `(438, 278)` in `GAME OPTIONS`; keep `640X480` so all hotspots and `[0..620, 0..460]` clamp bounds remain valid.
- **Hidden cursor during 3D racing:** The white LEGO hand hides during active 3D racing; press `Escape` to open `RACE OPTIONS` whenever menu pointer control is needed.

## Save Files & Reference Routes

- **Save files:**
  - `profile/registry.llreg` (`LLREG\0\x01\0` atomic guest registry overrides storing `HKLM\Software\LEGO Media\LEGO Stunt Rally` values such as `Campaign_Progress = "1"` and `AutoSave_Track_Name`).
  - `SavedTracks/*.trk` (`65,576 B`, magic `"LEGO MOTO"`, under `<data-root>/profile/C/PROGRAM FILES/LEGO MEDIA/LEGO STUNT RALLY/SAVEDTRACKS/`, plus `SavedTracks/AutoSaved.trk`).
  - `SavedTracks/Images/*.tga` (`307,218 B` track preview thumbnails).
- **Committed reference routes:**
  - [`routes/first-light.route`](routes/first-light.route): unflagged cold boot through `legospin.avi` (`20..299`), splash (`300..507`), `intro.avi` (`Space` skip at flip `550`) -> animated Main Menu -> Exit `(36, 36)` -> green checkmark `(360, 335)` -> clean `ExitProcess(0)` (`605` flips).
  - [`routes/championship-race-1.route`](routes/championship-race-1.route): unflagged cold boot -> Main Menu -> `RACING` -> `CHAMPIONSHIP` -> City Race 1 -> win 3-lap 3D race (`#1 CHIP` over `#2 MEGA HURTZ`) -> `WINNER CHIP` Victory Parade -> persist `Campaign_Progress = "1"` -> Championship Map with City Race 2 unlocked -> Main Menu -> Exit -> Yes -> clean `ExitProcess(0)` (`5,248` flips).
  - [`routes/reload-save.route`](routes/reload-save.route): unflagged cold second boot on the same `--data-root` -> `RACING` -> `CHAMPIONSHIP` proving persisted `Campaign_Progress = "1"` unlocks City Race 2 -> Main Menu -> Exit -> Yes -> clean `ExitProcess(0)` (`763` flips).
  - [`routes/construction-mode.route`](routes/construction-mode.route): unflagged cold boot -> Main Menu -> `CONSTRUCTION` -> pick straight piece `(534, 92)` -> right-click rotate & left-click place at `(340, 220)` -> Save Track to Hard Drive (`SavedTracks/L-City1.trk` + `.tga` + `AutoSaved.trk`) -> Main Menu -> Exit -> Yes -> clean `ExitProcess(0)` (`918` flips).
