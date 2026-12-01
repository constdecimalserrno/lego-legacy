# LEGO Island 2 (`lego-island-2`)

Agent playbook for driving `LEGO Island 2.exe` (`original` 2001 retail pressing, InstallShield 6.22 cabinet under `LEGO Island 2/`) via `lego-ctrl` or `lego-mcp`. For generic CLI/MCP commands and session setup, see [`docs/agent-play.md`](../../docs/agent-play.md). Every control, coordinate, sensitivity constant, hazard, 3D hub landmark, and save path below is empirically verified from primary sources (`LEGO Island 2.exe` disassembly, `_data\Settings.set`, `_data\GameSetup.txt`) and live real-disc gameplay (#427–#433).

## Runtime Facts

- **Display:** `640×480`, 32bpp (`_data\Settings.set` active runtime default; `_data\GameSetup.txt` lists `Mode 800x600x32` only for the separate setup utility), DirectDraw 7 + Direct3D 7 HAL, 60 Hz (`FlipCost::Refresh(60)` — verified at exact `60.0 Hz` in the live 3D LEGO Island hub `z02LGI` with `0` stalls / `0` `instructions_passed`, and exact `60` flips/s on the Skate Park `2:00` countdown timer), declared Pentium II 450 MHz / 128 MB RAM / Windows 98 SE.
- **Mouse regime:** `RelativeSteered { virtual_span: (256, 192), recenter: (200, 100), start_corner: (200, 100) }` with `pointer_speed = (0.4, 0.4)` (`256/640`, `192/480`):
  - `LEGO Island 2.exe` creates `GUID_SysMouse` via `DirectInput8Create` (`0x0041e30d`) with `SetCooperativeLevel(hwnd, DISCL_NONEXCLUSIVE | DISCL_FOREGROUND)` (`0x6`), hides the OS cursor via `SetCursor(NULL)` (`0x0040887b`) + `ShowCursor(FALSE)` (`cursor_show_count = -7`), keeping `pointer_shown == false`, `cursor_blank == true`, and `cursor_visible == true` (`CursorModel::overlay_visible(false, true) == true`).
  - On every flip while active (`0x0041f9cf..0x0041fa29`), calls `ClientToScreen` + `SetCursorPos(200, 100)`.
  - Scales raw `DIMOUSESTATE2` `(lX, lY)` deltas by `(setting[0x14] + 5) * 0.05` (`0x0041f5a2`, truncated toward zero via `_ftol`). Default Mouse Sensitivity `45` yields exact `2.5×`, so `pointer_speed = (0.4, 0.4)` provides 1:1 tracking (`<= 2 px`, typically `0–1 px` on `glide_flips: 1`).
  - Menu cursor coordinates `[0x00899850, 0x00899854]` start at `(200, 100)`, clamp to `[0..600, 0..440]` (`width - 40`, `height - 40`), never reset across submenus/Pause/post-game returns, and draw the `40×40` yellow-with-red-outline arrow (plus `+4 px` drop shadow) with `(0, 0)` top-left origin (`0x00414e86`).
- **Intros & loading:** Cold boot plays three `640×480 @ 25 fps` MPEG-1 + MP2 intro FMVs from `D:\LEGO Island 2\Movies\`: `LegoSoftware.mpg` (flips `1..563`, unskippable), `SDLogo.mpg` (flips `564+`, skippable via `Space`/`Return`/`Escape`/click), and `IntroFMV.mpg` (skippable via `Space`/`Return`/`Escape`/click via `click_in_a_movie: Some(0x39)`), followed by ~`1,451` flips of CD-ROM & spinning Pizza `LOADING` screens before the animated 3D Main Menu settles by flip `~2,105`.
- **Cadence:** `PauseToThink { settle_ms: 500, settle_flips: 15 }` for menus and hub navigation; use `MicroStep` bursts (4–15 flips) for Skate Park half-pipe carving and jumping.
- **Exit guard:** `escape_quits: false` — `Escape` opens the in-game `PAUSE` menu or backs out of submenus (never hard-exits).

## Object of the Game & Progression Goals

Play as Pepper Roni across four islands (LEGO Island, Castle Island, Adventurers' Island, Ogel Island) to collect Constructopedia pages, complete island minigames, rebuild LEGO Island, and stop the Brickster.

1. **Boot to Main Menu (`boot-main-menu`, FirstLight):** Clear `LegoSoftware.mpg` (natural end), skip `SDLogo.mpg` and `IntroFMV.mpg`, pass the CD/Pizza loading screens, and reach the animated 3D `MAIN MENU` (`Menu.dls`).
2. **Explore LEGO Island Hub & Save/Reload (`lego-island-hub-and-save`, Playable):** Enter `START -> NEW GAME` into `z02LGI` (`LI2 Town Custom.dls`), talk to the Infomaniac (`LeftShift`), save `_data\Save00.lgo` (`334,988` B) via `PAUSE -> SAVE -> Slot 1 -> OK`, and cold-reload Slot 1 via `START -> LOAD GAME` directly into `z02LGI` (skipping the opening cutscene).
3. **Play Skate Park Half-Pipe (`skate-park-minigame`, Playable):** Walk left from the Information Center spawn through the Skate Park glass doors (`z01BPK`, `Skate Park.dls`), dismiss `SKATE YOUR BEST 2 MINUTE RUN`, and carve / launch mid-air tricks (`Up`, `LeftControl`, `LeftAlt`, `Left`/`Right`) on the 2:00 timer.
4. **Complete Opening Pizza Delivery (`pizza-delivery`, Playable):** Follow the Infomaniac's directions to deliver pizzas around LEGO Island and unlock the Brickster storyline.
5. **Recover Constructopedia Pages (`defeat-brickster`, Credits):** Complete LEGO Island, Castle Island, Adventurers' Island, and Ogel Island to defeat the Brickster and reach Credits.

## Verified Controls (`LEGO Island 2.exe` & `OPTIONS -> CONTROLS`)

### Keyboard Controls (Default Bindings)

| Input | Action | Verified behavior |
| --- | --- | --- |
| `Up` / `Down` / `Left` / `Right` | Move Pepper / Steer / Menu Nav | Walks/runs in 3D hubs (`z02LGI`), carves/steers in Skate Park (`z01BPK`) and vehicles, and moves menu selection row-by-row. |
| `LeftControl` | Action 1 (`LCTRL`): Jump / Action / Throw Pizza | Jumps on foot, launches off the half-pipe lip in Skate Park, or throws pizzas during delivery/combat. |
| `LeftAlt` | Action 2 (`LALT`): Dive / Roll / Tricks | Performs mid-air tricks in the Skate Park and dive/roll actions in hubs. |
| `LeftShift` | Action 3: **Talk to Citizens / Skate Push** | On foot near a citizen (when the bottom-left speech-bubble icon appears), initiates dialogue (`MP3` speech); on the skateboard, kick-pushes for speed. |
| `Space` | Action 4: **Toggle Skateboard** / Skip FMVs | Mounts or dismounts Pepper's skateboard in 3D hubs; skips `SDLogo.mpg` and `IntroFMV.mpg`. |
| `Z` / `X` | Action 6 / 7: Rotate Camera Left / Right | Orbits the 3D hub camera without touching the mouse (preferred over mouse-look in automated runs). |
| `Return` | Confirm Menu / Dismiss Prompt | Confirms highlighted menu items, `OK`/`CANCEL` dialogs, and minigame prompts (`PRESS ANY KEY TO CONTINUE...`). |
| `Escape` | Pause Menu / Back | Opens in-game `PAUSE` menu (`RESUME`, `LOAD GAME`, `SAVE`, `OPTIONS`, `PEPPER'S HOUSE`, `QUIT`) or backs out of submenus. |
| `F10` | In-Game BMP Screenshot | Saves a BMP screenshot (`PHOTOS\Lego0000.bmp` in the install tree); prefer `lego-ctrl screenshot` / `/api/frame.png` in automated runs to avoid writing BMPs into the profile. |

### Mouse Controls (Menus & Sliders)

| Input | Action | Verified behavior |
| --- | --- | --- |
| `Mouse Move` | Move `40×40` Yellow-Red Arrow | Moves cursor `[0x00899850, 0x00899854]` within `[0..600, 0..440]`. Highlights a menu item when moved `> 4 px` from the last hover position (`0x00418031`). |
| `Left Click` (`LMB`) | Activate Highlighted Item / Set Slider | Triggers the highlighted menu item immediately (`buttons & 0x10`, `0x0041809c`), or jumps volume/fog/sensitivity sliders directly to the clicked column (`0x004180ba`). Also skips `SDLogo.mpg` / `IntroFMV.mpg` via `click_in_a_movie: Some(0x39)`. |

## Verified `640×480` Menu Hotspots (`0x00417c6a..0x00417d49`)

Every standard `N`-item menu (`type == 0`, `num_rows = 2*N + 4`) computes `menu_top_y = 240 - 12*(2*N + 4) = 192 - 24*N` and hit-tests `row = (cursor_y - menu_top_y) / 24 + 1` against `row_table_0` (`0x00899754`), placing item `k` (`1..=N`, `row = 2*k + 2`) in exact band `y ∈ [264 - 24*N + 48*(k-1) .. +23]` with safe center **`y = 276 - 24*N + 48*(k-1)`** (`±11 px` vertical margin). Note that this hitbox sits **`12 px` above each rendered bar's visual center** (the upper half of each bar) — clicking the visual center (e.g. `y = 192` on `START`) misses by `1 px` into the gap!

| Screen | `N` | Item (`k`) | Hitbox `y` Band | Safe Click `(x, y)` |
| --- | --- | --- | --- | --- |
| **Main Menu** | 4 | `START` (1) / `OPTIONS` (2) / `GAME CREDITS` (3) / `QUIT` (4) | `168..191`, `216..239`, `264..287`, `312..335` | `(320, 180)`, `(320, 228)`, `(320, 276)`, `(320, 324)` |
| **Start Submenu** | 4 | `NEW GAME` (1) / `LOAD GAME` (2) / `ERASE GAME` (3) / `BACK` (4) | `168..191`, `216..239`, `264..287`, `312..335` | `(320, 180)`, `(320, 228)`, `(320, 276)`, `(320, 324)` |
| **Options** | 5 | `CONTROLS` (1) / `GRAPHICS` (2) / `SOUND` (3) / `CUT SCENES` (4) / `BACK` (5) | `144..167`, `192..215`, `240..263`, `288..311`, `336..359` | `(320, 156)`, `(320, 204)`, `(320, 252)`, `(320, 300)`, `(320, 348)` |
| **Options → Sound** | 4 | `MUSIC VOLUME` (1) / `SOUND VOLUME` (2) / `SPEECH VOLUME` (3) / `BACK` (4) | `168..191`, `216..239`, `264..287`, `312..335` | `(320, 180)`, `(320, 228)`, `(320, 276)`, `(320, 324)` |
| **Options → Controls** | 4 | `KEYS` (1) / `JOYSTICK` (2) / `MOUSE SENSITIVITY` (3) / `BACK` (4) | `168..191`, `216..239`, `264..287`, `312..335` | `(320, 180)`, `(320, 228)`, `(320, 276)`, `(320, 324)` |
| **Options → Graphics** | 5 | `FOG DISTANCE` (1) / `HIGH DETAIL` (2) / `DRIVER` (3) / `RESOLUTION` (4) / `BACK` (5) | `144..167`, `192..215`, `240..263`, `288..311`, `336..359` | `(320, 156)`, `(320, 204)`, `(320, 252)`, `(320, 300)`, `(320, 348)` |
| **Confirm Dialog** (`QUIT`/`SAVE`/`LOAD`) | 2 | `CANCEL` (1) / `OK` (2) | `216..239`, `264..287` | `(320, 228)`, `(320, 276)` |
| **In-Game Pause** | 6 | `RESUME` (1) / `LOAD GAME` (2) / `SAVE` (3) / `OPTIONS` (4) / `PEPPER'S HOUSE` (5) / `QUIT` (6) | `120..143`, `168..191`, `216..239`, `264..287`, `312..335`, `360..383` | `(320, 132)`, `(320, 180)`, `(320, 228)`, `(320, 276)`, `(320, 324)`, `(320, 372)` |
| **Save / Load Slots** | 8 | Slots 1–7 (`1..7`) / `BACK` (8) | `72..95`..`360..383` (step `48`), `408..431` | `(320, 84)`, `(320, 132)`, `(320, 180)`, `(320, 228)`, `(320, 276)`, `(320, 324)`, `(320, 372)`, `(320, 420)` |

## 3D Hub & Minigame Tactics

- **Information Center spawn (`z02LGI`):** After `START -> NEW GAME` and the opening Infomaniac cutscene (live control begins around flip `~8,600`), Pepper spawns facing the Infomaniac in front of the Information Center. Walk forward (`Up`) and press `LeftShift` on foot when the speech-bubble icon appears at bottom-left to trigger dialogue.
- **Entering the Skate Park (`z01BPK`):** From the Information Center courtyard spawn, turn left (`Left` for ~40 flips) and run straight (`Up` for ~50 flips) toward the glass double doors of the Skate Park building — the doors swing open automatically as Pepper approaches and transition directly into `z01BPK` (`Skate Park.dls`).
- **Skate Park half-pipe (`z01BPK`):** Press `Return` to dismiss `SKATE YOUR BEST 2 MINUTE RUN`, then hold `Up` to build speed up the red half-pipe walls, tap `LeftControl` near the lip to launch, and combine `Left`/`Right` + `LeftAlt` mid-air for tricks. Press `Escape` to pause or quit back to `MAIN MENU`.
- **Fast cold-restart testing with saves:** Save once via `PAUSE -> SAVE -> Slot 1 -> OK` (`_data\Save00.lgo`), then on later sessions choose `MAIN MENU -> START -> LOAD GAME -> Slot 1 -> OK` to jump straight into `z02LGI` without replaying the ~6,500-flip opening cutscene.

## Input Hazards & Workarounds

- **`-12 px` menu hitbox offset (`0x00417d29`):** Never aim at a menu bar's visual vertical center (`y = 192 / 240 / 288 / 336` on 4-item menus); always use the upper-half safe coordinates (`y = 180 / 228 / 276 / 324`, `y = 276 - 24*N + 48*(k-1)`).
- **`> 4 px` hover-activation deadzone (`0x00418031`):** When entering a submenu (e.g. `MAIN MENU -> START`, where `START` and `NEW GAME` share `(320, 180)`, or `OPTIONS`, where item 1 `CONTROLS` highlights by default), clicking without moving `> 4 px` activates whatever row is already highlighted. Move `> 4 px` onto your target row (e.g. `(320, 180)` then `(340, 180)`) or use keyboard arrows + `Return`.
- **Mouse sensitivity, resolution & `_ftol` truncation (`0x0041f5a2`):** Default `MOUSE SENSITIVITY = 45` (`5/10` yellow blocks) scales raw deltas by `2.5×` with truncation toward zero (`trunc(raw * 2.5)`). Single-flip moves (`glide_flips: 1`) stay within `0–1 px` (`<= 2 px` worst case); multi-flip glides split into odd raw steps can accumulate `0.5 px` truncation per odd flip. Do **not** alter `MOUSE SENSITIVITY` in `OPTIONS -> CONTROLS` or `RESOLUTION` in `OPTIONS -> GRAPHICS` (switching away from `_data\Settings.set`'s `640×480×32` default to `800×600` or `1024×768` shifts all `640×480` menu hotspots and cursor calibration), and stay inside the guest clamp `[0..600, 0..440]`.
- **Frozen menu cursor during 3D hub play:** `[0x00899850, 0x00899854]` stops updating while menus are closed (raw mouse deltas instead go to `0x00870b13` for 3D camera/aiming), while `ControlHost` still integrates emitted moves. Keep mouse movement inside menus and rotate the 3D camera with `Z` / `X` so `status.pointer_pos` and `/watch` remain locked when you press `Escape` to open `PAUSE`.
- **On-foot vs. skateboard `LeftShift`:** Dismount (`Space`) before pressing `LeftShift` to talk to citizens; on the skateboard `LeftShift` kick-pushes instead.
- **Install directory must not contain `.`:** Post-`SDLogo.mpg` path handling splits on the first dot in the install path (`C:\Program Files\LEGO Media\LEGO Island 2`).

## Save Files & Reference Routes

- **Save & settings files:** Under `C:\Program Files\LEGO Media\LEGO Island 2\_data\` (persisted in `<data-root>/profile/C/PROGRAM FILES/LEGO MEDIA/LEGO ISLAND 2/_DATA/`):
  - `_data\SaveDef.lgo`: default profile state written on boot/exit.
  - `_data\Save00.lgo`..`Save06.lgo`: manual `PAUSE -> SAVE` slots (`334,988` bytes each, magic `66 6a 03 00`).
  - `_data\Settings.set`: `92` bytes, written when changing options under `OPTIONS` (contains Mouse Sensitivity at index `20` / `0x14`, default `45`).
- **Committed reference routes:**
  - [`routes/first-light.route`](routes/first-light.route): unflagged cold boot through `LegoSoftware.mpg` (563 frames natural end), `SDLogo.mpg` (`Space` skip), `IntroFMV.mpg` (click skip via `click_in_a_movie`) -> CD/Pizza loading -> animated 3D `MAIN MENU` (`Menu.dls`) -> `QUIT -> OK` -> clean exit `0` (`2,218` flips).
  - [`routes/lego-island-hub.route`](routes/lego-island-hub.route): unflagged cold boot -> `MAIN MENU -> START -> NEW GAME` -> `z02LGI` LEGO Island 3D hub (`LI2 Town Custom.dls`) -> Infomaniac dialogue (`LeftShift`, MP3 speech) -> `PAUSE -> SAVE -> Slot 1 -> OK` (`_data\Save00.lgo`) -> Skate Park (`z01BPK`, `Skate Park.dls`) half-pipe gameplay -> `PAUSE -> QUIT -> OK` -> `MAIN MENU` -> `QUIT -> OK` -> clean exit `0` (`13,264` flips).
  - [`routes/reload-save.route`](routes/reload-save.route): cold-restart reload of `_data\Save00.lgo` via `MAIN MENU -> START -> LOAD GAME -> Slot 1 -> OK` directly into `z02LGI` (skipping opening cutscene) -> movement -> `PAUSE -> QUIT -> OK` -> `MAIN MENU -> QUIT -> OK` -> clean exit `0` (`8,435` flips).
