# LEGOLAND (`legoland`)

Agent playbook for driving `Legoland.exe` (Masterpiece pressing) via `lego-ctrl` or `lego-mcp`. For generic CLI/MCP commands and session setup, see [`docs/agent-play.md`](../../docs/agent-play.md). Every control, coordinate, hazard, park-building tactic, and save path below is empirically verified from primary sources (`Legoland.exe` disassembly, `Graphics1.res`, `Graphics2.res`, `Legoland.res`, `strings/stab.str`, `readme.txt`) and live real-disc gameplay (#394–#397).

## Runtime Facts

- **Display:** `640×480`, 16bpp RGB565 (8bpp fallback), pure 2D software rasterizer + Z-buffer compositor over DirectDraw2 (`FlipFullscreen` / `FlipWindowed` spin on a `28 ms` / `~35.7 Hz` floor via `timeGetTime()`/`GetTickCount()` at `0x4661d0`; declared at `FlipCost::Refresh(36)` / `27.78 ms` per flip matching the guest's `35.0–35.3` measured guest FPS), declared Pentium II 450 MHz / Windows 98 SE.
- **Mouse regime:** `SoftwareRelative { virtual_span: (640, 480), start_pos: (320, 240) }` (`1.0×` scale, `recenter_every_flip: false`): `Legoland.exe` imports no `GetCursorPos`/`SetCursorPos`/`ClipCursor`, sets `SetCooperativeLevel(hwnd, DISCL_EXCLUSIVE | DISCL_FOREGROUND)` (`0x5`) on `GUID_SysMouse` (acquiring lazily on `ScanMouse`'s first `DIERR_NOTACQUIRED`), calls `SetCursor(NULL)` in `ProcessSystemEvents`, keeps `pointer_shown == false` and `cursor_visible == true` across all menus and active park play, initializes its software pointer once at `(320, 240)` (`0x4589a0`) with no menu-transition reset, integrates relative `(lX, lY)` deltas clamped to `[0..639, 0..479]`, and blits software cursor sprites (`rab over icon.lls`, `rab over icon2.lls`, `yes/no build.lls`, `erase it.lls`, `question it.lls`) with a `(0, 0)` top-left hotspot.
- **Intros & skipping:** Unflagged boot plays `D:\lmi.avi` (`0x45956b`, skips only via `LeftControl+Q` or `RightControl+Q`) followed by `D:\Intro.avi` (`0x4595e7`, skips on `Space` or any mouse button). Committed routes must run unflagged (do not use `-nointro` / `-nomusic`).
- **Cadence:** `PauseToThink { settle_ms: 800, settle_flips: 16 }` — isometric park management and release-edge UI menus respond best to settled clicks (`settle_flips >= 1`) and `wait-change` / `wait-settled`.
- **Exit guard:** `escape_quits: false` — `Escape` closes `PopUpInfo`, drops a held worker, opens Pause/Options in-game, backs out of sub-menus, or opens the Exit Yes/No dialog on Title Screen (never hard-exits).

## Object of the Game & Progression Goals

Build and manage themed LEGO parks across 5 Tutorials, 10 Miniland Campaign Levels, and Free Play: place rides, shops, power stations, and scenery, link paths to the park entrance, direct Mechanics and Gardeners, and pass Mr. Bimble's Park Inspector appraisals.

1. **Boot to Title Screen (`boot-main-menu`, FirstLight):** Clear `lmi.avi` and `Intro.avi`, create/select a profile on `Player Details` (`InitListProfiles`), click `Accept` `(562, 402)`, and reach the `Title Screen` with `Start Game` unlocked.
2. **Clear Tutorial 1 (`tutorial-1-first-park`, Playable):** Enter `Start Game` → Tutorial Select → Lesson 1 (`ObjList1.txt`, map `"one"`), place `SPACE TOWER RIDE`, drag-link `LEGO SHOP 1` with `Path`, demolish `LEGO SHOP 1` with `Erase`, and complete the lesson.
3. **Clear Level 1 San Francisco & Save/Reload (`level-1-san-francisco`, Playable):** Complete Tutorials 1–5 to unlock the Progress Map, beat `ObjList6.txt` (Money Master, map `"GLONE"`) across LEGOLAND and Western themes while holding power, ride access, savings, and all Inspector food/scenery/visitor metrics, and verify `profiles\1save1.sav` save/reload across a cold restart.
4. **Free Play Sandbox (`free-play-sandbox`, Playable):** Enter `Free Play` `(233, 82)` (`FreePlayTest.txt`), confirm all 4 theme tabs populate, place a ride, path, and power station, and exit cleanly.
5. **Complete All 10 Miniland Levels (`all-10-minilands`, Credits):** Clear Campaign Levels 1–10 (`ObjList6.txt`–`ObjList15.txt`) to reach the Credits and Certificate screen (never click `Print_On_Certificate.lls`).

## Verified Controls (`Legoland.exe` & `readme.txt`)

### Mouse, Camera & Keyboard Controls

| Input | Action | Verified behavior |
| --- | --- | --- |
| `Left click` (`LMB`) | Activate UI / Place / Drag / Pick Up | UI icons fire on **button release** (`test arg, 2`) after hover latches (`[0x6687d0]`). Places selected ride/scenery/power, drag-paints paths/roads/fences, erases in Erase mode, picks up/drops Mechanics and Gardeners, and opens `PopUpInfo` in Normal mode. |
| `Right click` (`RMB`) | Cancel Build / Erase / Query / Zoom | Cancels active Build, Erase, or Query mode back to the Normal cursor (`[0x8119b0] = 0`) and exits `LoadZoomer`. |
| `Middle click` (`MMB`) | Inspect (`PopUpInfo`) | Opens `PopUpInfo` directly on the hovered tile or attraction. |
| `Mouse Wheel` | Scroll Build Tray | Scrolls the active build/category tray (`DIMOUSESTATE.lZ` threshold `±60`). |
| `Left` / `Right` / `Up` / `Down` | Pan Park Map | Pans the isometric camera (`±8192` X, `±4096` Y) when no popup is open. |
| Screen-edge hover (`< 8 px`) | Edge Auto-Scroll | Moving within `8 px` of any screen edge (`x < 8`, `x > 631`, `y < 8`, `y > 471`) outside HUD icons scrolls the camera. |
| `Space` | Skip `Intro.avi` / FMVs | Skips `Intro.avi` and in-campaign FMVs (`Spider.avi`, `Western.avi`); mouse buttons also skip `Intro.avi`. |
| `LeftControl+Q` / `RightControl+Q` | Skip `lmi.avi` | Skips the opening `lmi.avi` logo movie (`0x4767b7`); stagger `LeftControl down` one flip ahead of `Q down` (`lead_flips: 1`). |
| `Return` | Confirm Text Entry | Submits typed profile names (`Player Details`) and save descriptions (`Save Game`) via `WM_CHAR`. |
| `Backspace` | Text Delete / Erase Cursor | Deletes characters in text entry (`WM_CHAR`); switches to Erase/default cursor in-game. |
| `Escape` | Back / Close Popup / Pause | Closes open `PopUpInfo`, drops a held worker, opens Pause/Options in-game, backs out of Options/Progress/Profile, or opens the Exit Yes/No dialog on Title Screen. |

> **Absent controls (do not invent):** No camera rotation, no continuous zoom, no building/ride rotation, no in-game fast-forward key (use `--pace`), and no dedicated pause hotkey outside `Escape` / Options `(359, 445)`.

## Verified `640×480` Hotspots (`Legoland.exe`, `Graphics1.res` & Real-Disc Runs)

Use coordinate `click` (`settle_flips >= 1`) so the 2-flip hover-arrival latches `[0x6687d0]` before button release and fires every button on the first click:

| Screen / Element | Asset / Purpose | Top-Left `(x, y)` | Size `[w×h]` | Safe Click `(x, y)` |
| --- | --- | --- | --- | --- |
| **Profile Details:** Slot 1 (`EMPTY`) | `RegProfileON/Off_*.lls` | `(128, 172)` | — | `(260, 187)` |
| **Profile Details:** Accept | `Accept_On_Reg.lls` | `(495, 335)` | `135×135` | `(562, 402)` |
| **Title:** Player Details | `Reg_on_Title.lls` | `(24, 113)` | `158×145` | `(103, 185)` |
| **Title:** Free Play | `Free_on_Title.lls` | `(154, 8)` | `158×148` | `(233, 82)` |
| **Title:** Start Game *(needs active profile)* | `New_on_Title.lls` | `(202, 312)` | — | `(275, 385)` |
| **Title:** Load Game | `Load_on_Title.lls` | `(25, 280)` | `158×158` | `(104, 359)` |
| **Title:** Movie / Adverts | `MovieOn_On_Title.lls` | `(270, 161)` | `105×90` | `(322, 206)` |
| **Title:** Exit Game | `Exit_On_Title.lls` | `(481, 19)` | `153×149` | `(557, 93)` |
| **Exit Dialog:** Confirm Yes (green checkmark) | `InitExitCheckBox` | — | — | `(395, 173)` |
| **Movie / Adverts:** California / Windsor / Billund | Park advert buttons | — | — | `(115, 75)`, `(320, 75)`, `(525, 75)` |
| **Movie / Adverts:** Go Back | Purple orb | — | — | `(88, 395)` |
| **Progress Map:** Tutorial Screen toggle | `Tutorial_On_Progress.lls` | `(372, 365)` | — | `(430, 415)` |
| **Progress Map:** Accept / Play | `Accept_on_Progress.lls` | `(526, 367)` | `103×103` | `(577, 419)` |
| **Progress Map:** Go Back | `GoBack_on_Progress.lls` | `(520, 11)` | `112×112` | `(576, 67)` |
| **Tutorial Screen:** Accept / Continue / Finish Door | `Accept_On_Report.lls` | `(522, 364)` | `110×110` | `(577, 419)` |
| **Tutorial Screen:** Go Back (purple orb) | `GoBack_on_Tut.lls` | `(522, 245)` | — | `(577, 300)` |
| **Options:** Exit | `Exit_on_Options.lls` | `(480, 6)` | `153×149` | `(556, 80)` |
| **Options:** Save | `Save_on_Options.lls` | `(479, 189)` | `158×145` | `(558, 261)` |
| **Save / Load Screen:** Slot 1 / Accept | `Save/Load` | — | — | `(220, 165)` / `(550, 400)` |
| **New Object Popup:** Close `X` | `PopUpInfo` | — | — | `(558, 245)` |
| **Certificate:** Go Back | `GoBack_On_Certificate.lls` | `(12, 14)` | `110×110` | `(67, 69)` |
| **Certificate:** Print *(HAZARD)* | `Print_On_Certificate.lls` | `(519, 14)` | `110×110` | **DO NOT CLICK** |
| **HUD Control Tools:** Path / Query / Erase / Map / Options | Bottom action buttons | `(12..332, 418)` step `80` | `54×54` | `(39,445)`, `(119,445)`, `(199,445)`, `(279,445)`, `(359,445)` |
| **HUD Theme Tabs:** LEGOLAND / Wild West / Castle / Adv | Bottom category tabs | `(8,379)`, `(105,379)`, `(202,379)`, `(299,379)` | — | `(52,395)`, `(150,395)`, `(248,395)`, `(345,395)` |
| **HUD Build Tray:** Up / Slots 1–4 / Down | Left slide-out tray | — | — | `(60,48)`, `(60,105)`, `(60,170)`, `(60,235)`, `(60,300)`, `(60,355)` |
| **HUD Advisor:** Briefing Phone | `BriefIcon2.lls` | `(522, 378)` | `100×100` | `(572, 428)` |

## Park-Building Tactics

- **Dismissing `New Object` popups:** Newly unlocked attractions and level intros show a `PopUpInfo` overlay that blocks arrow-key panning and placement; click its Close `X` at `(558, 245)` (or press `Escape`) before selecting tray items.
- **Selecting & canceling tools:** Click a theme tab `(52/150/248/345, 395)` to slide out the left build tray, scroll via Up `(60, 48)` / Down `(60, 355)` or mouse wheel, and click a tray slot `(60, 105/170/235/300)` to enter Build mode (`yes/no build.lls`). Right-click anywhere in the park to drop Build or Erase mode back to the Normal cursor (`rab over icon.lls`) before inspecting or picking up workers.
- **Fast camera jumps & path linking:** Click Map `(279, 445)` to open the 50%-scale park overview, double-click within `500 ms` / `<= 5 px` to jump the camera directly to a target sector, then click Path `(39, 445)` and left-drag (`drag`) along isometric diagonals to connect rides and shops back to the park entrance.
- **Power, workers & Inspector appraisals:** Keep every ride powered (`POWER 100`) and path-connected (`RIDE_ACCESS 100`), hire and place Mechanics near high-wear rides and Gardeners near scenery/plants, and diversify food stalls and scenery varieties ahead of Mr. Bimble's 10-minute appraisal (`APPRAISAL 10`).
- **Saving mid-level:** Click Options `(359, 445)` → Save `(558, 261)` → Slot 1 `(220, 165)` → type a lowercase label (e.g. `park`, `sf`) + `Return` → Accept `(550, 400)`.

## Input Hazards & Workarounds

- **Windows Print Trap (`0x451660..0x451770`):** Clicking `Print_On_Certificate.lls` `(519, 14)` invokes `EnumPrintersA`/`CreateDCA`/`StartDocA` and attempts to minimize fullscreen DirectDraw. Never click Print in automated runs.
- **8 px Screen-Edge Auto-Scroll (`0x4614f0`):** Leaving the cursor inside `x < 8`, `x > 631`, `y < 8`, or `y > 471` over non-HUD pixels pans the park camera. Park the idle cursor inside `[64..576, 64..370]`.
- **Release-Edge & Hover-Lock UI:** UI icons trigger on button release (`test arg, 2`) and swap sprites on hover (`[0x6687d0]`); always settle hover (`settle_flips >= 1`) before clicking.
- **Same-Flip `LeftShift` Ignored by `WM_CHAR` Text Fields (`#396`):** `lego-ctrl type` with uppercase letters (e.g. `lego-ctrl type ADA --flip-gap 1`) emits `LeftShift down` and the letter `down` on the same flip, which `Legoland.exe`'s `WM_CHAR` text fields (`Player Details`, `Save Game`) drop. Use **lowercase** text with `type_text` / `lego-ctrl type` (e.g. `ada`, `park`, `sf`) or stagger `LeftShift down` one flip before the letter key (as in `routes/first-light.route`).
- **AVI Skip Asymmetry:** `lmi.avi` skips only via `LeftControl+Q` / `RightControl+Q` (with `LeftControl` held at least 1 flip before `Q`), whereas `Intro.avi` skips on `Space` or mouse click.
- **Appraisal Failure (`APPRAISAL 10` → `Lose.txt`):** Leaving rides unlinked or unpowered, or missing Inspector food/scenery/visitor metrics, triggers repeated failed appraisals and closes the park.
- **Debug Cheats Forbidden:** Typed `:` cheat codes (`:COLDHARDCASH`, `:PRAISEME`, `:ILIKETOTRAVEL*`, etc.) exist in `0x473c10` and must never be used in genuine routes.

## Save Files & Reference Routes

- **Save directory:** `C:\Program Files\LEGO Media\Games\LEGOLAND\profiles\` (`profiles\Profile1.txt`, `profiles\1save1.sav`, `profiles\1save1.sh` with header `"00002 LEGOLAND Save Game V0.02 \x1a"`, persisted under `<data-root>/profile/C/PROGRAM FILES/LEGO MEDIA/GAMES/LEGOLAND/PROFILES/`).
- **Committed reference routes:**
  - [`routes/first-light.route`](routes/first-light.route): unflagged cold boot through `D:\lmi.avi` (`LeftControl+Q`) and `D:\Intro.avi` (`Space`) → `Player Details` → create profile `"ADA"` (`profiles\Profile1.txt`) → `Accept` → animated `Title Screen` → `Exit Game` → `Yes` → clean exit `0` (`145` flips).
  - [`routes/tutorial-1.route`](routes/tutorial-1.route): unflagged fresh-profile completion of Tutorial 1 (`ObjList1.txt`, Space Tower Ride + Path/Map link + Erase LEGO Toy Shop) → `Options` → `Save` (`profiles\1save1.sav`, `150,734` B) → Finish door → Congratulations → Lesson 2 unlocked → clean exit `0` (`946` flips).
  - [`routes/level-1.route`](routes/level-1.route): unflagged fresh-profile campaign progression through Tutorials 1–5 (including `Spider.avi` and `Western.avi` FMVs) → Progress Map → Campaign Level 1 San Francisco (`ObjList6.txt`, LEGOLAND + Wild West zones, Driving School road loop, 100% power & ride access, all 6 food types & 9 scenery varieties) → `Options` → `Save` (`profiles\1save1.sav`, `177,797` B) → Mr. Bimble 8/8 100% green Appraisal victory → Paris Level 2 unlocked → clean exit `0` (`31,715` flips).
