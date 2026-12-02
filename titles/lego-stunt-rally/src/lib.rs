//! LEGO Stunt Rally: the roster's ninth title (#446).

use lego_legacy_core::clock::FlipCost;
use lego_legacy_core::cpu::Processor;
use lego_legacy_core::title::{
    AgentCadence, ControlHint, Declared, EntryImage, Goal, Installed, Kept, Milestone, MouseMode,
    TitleGuide, WINDOWS_98_SE,
};
use lego_legacy_core::Title;

/// What this title declares about itself and the machine it runs on.
///
/// Every value here is a declared value: chosen for this title, carried with
/// its reason, never measured from the host.
pub const LEGO_STUNT_RALLY: Title = Title {
    key: "lego-stunt-rally",
    name: "LEGO Stunt Rally",
    version: env!("CARGO_PKG_VERSION"),
    // `_msr.exe` runs an uncapped vsync `Flip()` loop (`DDFLIP_WAIT`) and scales
    // 3D animation/physics dynamically by `30.0f / CTimer::GetFPS()` (`CApp+0x80`
    // = `30.0f` reference speed base, not an FPS cap). Measured live 3D racing
    // telemetry across City Race 1 (`championship-race-1.route`) at 60 Hz locks
    // `guest_fps = 60.0` / `intended_fps = 60.0`, `host_fps = 111.9` (`1.87x`),
    // `p50 = 8.57 ms`, `p95 = 11.00 ms`, `p99 = 15.69 ms`, `stalls = 0`,
    // `underruns = none`, and completes 3 laps in ~52s declared time (#450).
    flip_cost: FlipCost::Refresh(60),
    image: EntryImage {
        disc_dir: "stunt-rally",
        pressing: "stunt-rally",
        // Packed inside the pressing's single-file InstallShield 5.0 cabinet
        // (`data1.cab`, version `0x0100_0004`, embedded header with no
        // `DATA1.HDR`, 186 valid entries after skipping 54 `FILE_INVALID`
        // directory placeholders). `StuntRally.exe` is an MFC launcher that
        // spawns `_msr.exe /FROMLAUNCHER` (`--guest-args "/FROMLAUNCHER"` when
        // needed during bringup); `_msr.exe` is the real game executable (#446).
        path: "_msr.exe",
        kept: Kept::SingleCabinet(""),
        sha256: "4a96c74bf72cac450ff826cb8394eac45314508a416d32160d29c13047fc6a6f",
        why: "both pressings ship _msr.exe unwrapped with zero copy protection and no Red Book \
              audio; the original US pressing (v0.351) carries a clean single-language English \
              InstallShield 5.0 data1.cab (186 valid files, zero language collisions, includes \
              bonus desert track and MIDI files, 41/41 AVIs identical between disc and cabinet), \
              whereas Masterpiece (v0.381) interleaves 10 languages into the same res/ and \
              GameTracks/ paths (ADR-0006)",
    },
    // No Red Book audio tracks: music and SFX ship inside `data1.cab`
    // (`QMDX.dll`, `res\SPEECH0001.RFD`, DirectMusic/MIDI assets).
    red_book: None,
    bank: &[],
    declared: Declared {
        // LEGO Stunt Rally (2000) targets Windows 98 SE and DirectX 7.0.
        windows: WINDOWS_98_SE,
        hz: lego_legacy_core::clock::DECLARED_HZ,
        processor: Processor::PentiumII,
        megabytes: 128,
        // ReadMeUS.txt documents 640x480x16 (default) and 800x600x16.
        modes: &[(640, 480, 16), (800, 600, 16)],
        // Mandatory: `_avi_/` carries 23 space-named Indeo 5 AVI files
        // (including trailing spaces such as `out city .avi` and `out main .avi`)
        // that are mangled to 8.3 in the ISO-9660 primary tree.
        joliet: true,
        computer: "LEGO-LEGACY",
        absent_libraries: &[],
        floppy: false,
        why: "Windows 98 SE, Pentium II 450, 128 MB RAM, 640x480x16 and 800x600x16 DirectX 7 \
              display modes (ReadMeUS.txt), and C:/D: with Joliet mandatory for space-named \
              _avi_/*.avi movies (#446)",
    },
    installed: Installed::SingleCabinet(""),
    // `_msr.exe` reads all LEGO Stunt Rally registry values strictly as
    // `REG_SZ` (`Path`, `Avis_Installed = "1"` for full-install HD `ART\video\*`
    // playback), alongside DirectX 7.0 version metadata.
    registry: &[
        (
            r"HKLM\Software\LEGO Media\LEGO Stunt Rally",
            "Path",
            r"C:\Program Files\LEGO Media\LEGO Stunt Rally",
        ),
        (
            r"HKLM\Software\LEGO Media\LEGO Stunt Rally",
            "Avis_Installed",
            "1",
        ),
        (
            r"HKLM\SOFTWARE\Microsoft\DirectX",
            "Version",
            "4.07.00.0700",
        ),
    ],
    install_dir: r"C:\Program Files\LEGO Media\LEGO Stunt Rally",
    // `StuntRally.exe` spawns `_msr.exe /FROMLAUNCHER`; without it `_msr.exe`
    // posts quit on frame 1 (#447).
    default_guest_args: "/FROMLAUNCHER",
    // `_msr.exe` handles left-click and `Space`/`Escape`/`Return` natively on
    // skippable FMVs (`intro.avi`), while `legospin.avi` is unskippable (#449).
    click_in_a_movie: None,
    // One for one: `_msr.exe` reads absolute `WM_MOUSEMOVE` `(x, y)` directly
    // (`0x4bec0f..0x4bec7a`, clamped to `[0..620, 0..460]` in 640x480 mode) and
    // draws its own white LEGO hand cursor at those coordinates (#451).
    pointer_speed: (1.0, 1.0),
    guide: TitleGuide {
        summary: "Arcade-style 3D stunt racing and track-builder game across City, Desert, Jungle, Ice, and X Stadium on Stunt Island.",
        resolution: (640, 480),
        bpp: 16,
        refresh_hz: 60,
        // `_msr.exe` never imports `ShowCursor`/`SetCursorPos`/`ClipCursor`,
        // acquires DirectInput mouse with `DISCL_NONEXCLUSIVE | DISCL_FOREGROUND`
        // (`0x6`, `0x464b99`/`0x4661e9`), hides the OS cursor via `SetCursor(NULL)`
        // on every `WM_MOUSEMOVE` (`0x4bec09`), and renders its own 44x60 white
        // LEGO hand sprite (`0x4c1e41..0x4c1f5c`) at clamped absolute coordinates
        // `[0..620, 0..460]`; standard clicks work without poll-release (#451).
        mouse_mode: MouseMode::SoftwareAbsolute {
            requires_poll_release: false,
        },
        escape_quits: false,
        skip_keys: &["Space", "Escape", "Return"],
        cadence: AgentCadence::PauseToThink {
            settle_ms: 500,
            settle_flips: 15,
        },
        controls: &[
            ControlHint {
                input: "Up / Down / Left / Right",
                action: "Accelerate / Brake / Lane Change",
                notes: "Default Keyboard 1 racing controls (`Manual.pdf`); slot-car style AI-assisted track steering where Left/Right influence lane selection.",
            },
            ControlHint {
                input: "Return",
                action: "Car Horn / Activate Power-Up Pickup / Confirm",
                notes: "Triggers held pickups (Turbo Rocket Boost, Mega Handling, Bumper Car, Freeze Ray), dismisses Victory Parade, and confirms prompts.",
            },
            ControlHint {
                input: "Space",
                action: "Skip Intro FMV / Dismiss Victory Parade",
                notes: "Skips `intro.avi` natively (`legospin.avi` flips 20..299 is unskippable) and advances past `WINNER` Victory Parade screens.",
            },
            ControlHint {
                input: "Escape",
                action: "In-Race Pause Menu (`RACE OPTIONS`)",
                notes: "Opens `RESTART RACE` `(182, 164)` / `QUIT RACE` `(182, 222)` / `RETURN TO RACE` `(182, 280)` and restores the menu cursor; does not hard-quit (`escape_quits: false`).",
            },
            ControlHint {
                input: "Mouse Move & Left Click",
                action: "Navigate Menus & Pick / Place Construction Tiles",
                notes: "44x60 white LEGO hand sprite anchored at its index-finger tip `(x, y)` (`dx=-11..32, dy=0..59`), clamped to `[0..620, 0..460]` in 640x480 (`0x4bec5a..0x4bec7a`). Standard `click` (`hold_flips: 2`, `settle_flips: 1`) triggers every button on first click.",
            },
            ControlHint {
                input: "Right Click",
                action: "Rotate Track Piece (Construction Mode)",
                notes: "Rotates the currently held track piece 90 degrees clockwise before left-clicking to place it on the grid.",
            },
            ControlHint {
                input: "Mouse Wheel",
                action: "Scroll Track & Menu Lists",
                notes: "Handled via `WM_MOUSEWHEEL` (`0x4bee81`) to scroll track lists on Choose a Track and Load/Save screens.",
            },
            ControlHint {
                input: "WM_CHAR Text Entry / Backspace",
                action: "Name Custom Tracks (`SAVE TRACK`)",
                notes: "Types custom track names in the top-right `SAVE TRACK` field `(566, 44)`; `Backspace` deletes characters.",
            },
            ControlHint {
                input: "Alternate Player 2-4 Controls (`GAME OPTIONS`)",
                action: "Keyboard 2 / Keypad 3 / Mouse Racing Schemes",
                notes: "Keyboard 2: `Q`/`A`/`S`/`D`/`F` (accel/brake/left/right/pickup). Keypad 3: `Numpad8`/`2`/`4`/`6`/`+`. Mouse: LMB accel, MMB brake, RMB horn/pickup, horizontal motion lane change.",
            },
            ControlHint {
                input: "Main Menu, Race & Dialog Hotspots (`640x480`)",
                action: "Verified Menu & Championship Click Coordinates",
                notes: "Main Menu: Exit `(36, 36)` -> Cancel `(280, 335)` / Confirm Yes `(360, 335)`, Options `(604, 36)`, Mr. X Help `(24, 452)`, `RACING` `(168, 412)`, `CONSTRUCTION` `(390, 412)`. Select Race: `QUICK RACE` `(82, 138)`, `CHAMPIONSHIP` `(112, 220)`, `SINGLE PLAYER` `(144, 295)`, `MULTI PLAYER` `(176, 375)`, Back `(36, 36)`. Championship Map: City Race 1 `(161, 404)`. Character Select Next `(566, 360)`; Workshop Next `(566, 336)`; Ready to Race Start `(566, 412)`. Choose a Track Next `(566, 336)`.",
            },
            ControlHint {
                input: "Construction Mode & Save/Load Hotspots (`640x480`)",
                action: "Palette, Tools, Test Drive & Hard-Drive Save",
                notes: "Palette 3x5 grid: cols `x=534/568/602`, rows `y=92/128/164/200/236` (straight `(534, 92)`, Next Page arrow `(602, 236)`). Tabs: Track `(528, 282)`, Buildings `(568, 282)`, Scenery `(606, 282)`. Theme `(552, 38)`, Day/Night `(600, 38)`, Test Drive `(566, 336)`. Tools: Eraser `(528, 396)`, Map `(568, 396)`, Zoom `(606, 396)`, New Map `(528, 438)`, Save/Load `(566, 438)`. Save/Load dialog: `LOAD TRACK` `(202, 166)`, `SAVE TRACK` `(202, 224)`, `DELETE TRACK` `(202, 282)`, `CANCEL` `(202, 340)`. Save Track: Save button `(566, 336)`, Hard Drive `(600, 418)`.",
            },
        ],
        hazards: &[
            "Cold boot plays unskippable `legospin.avi` (flips 20..299, 280 frames @ 15 fps) and the LEGO Media copyright splash (flips 300..507) before `intro.avi` (flips 508+, skippable via Space/Escape/Return/click) reaches the Main Menu around flip 575.",
            "Windows Print (`LPT1`) traps: never click Print buttons in Construction Mode `(606, 438)`, Workshop `(604, 414)`, or Character Select `(566, 434)` (they invoke Windows default LPT1 printing and minimize fullscreen DirectDraw; truthfully show a red X when no printer exists).",
            "Floppy Drive (`A:`) trap: never click the Floppy Drive button `(534, 418)` on Load/Save Track or Track Select screens (`floppy: false`); always leave Hard Drive `(600, 418)` selected.",
            "640x480 cursor clamp & pre-move origin (`0x4bec5a..0x4bec7a`): `_msr.exe` initializes its software white LEGO hand at `(0, 0)` until the first `WM_MOUSEMOVE` and clamps coordinates to `[0..620, 0..460]` in 640x480 (`[0..770, 0..570]` in 800x600); issue a move first and keep targets inside `[0..620, 0..460]`.",
            "`SetCursor(NULL)` without `ShowCursor(FALSE)` (`0x4bec09`): `_msr.exe` blanks the OS cursor on every `WM_MOUSEMOVE` while keeping `pointer_shown == true`, which sets `cursor_blank == true` and `cursor_visible == false` (suppressing `--cursor` crosshairs and `/watch` `#reticle` once moved while `_msr.exe`'s own 44x60 white LEGO hand is drawn).",
            "Resolution toggle hazard: keep `640X480` selected in `GAME OPTIONS` `(360, 278)`; switching to `800X600` `(438, 278)` shifts all 640x480 hotspots and cursor clamp bounds.",
            "Active 3D racing hides the white LEGO hand cursor; press `Escape` to open `RACE OPTIONS` and restore menu cursor interaction.",
        ],
        goals: &[
            Goal {
                id: "boot-main-menu",
                name: "Boot to Main Menu",
                milestone: Milestone::FirstLight,
                description: "Boot _msr.exe from the original US pressing single-file IS5.0 cabinet past intro FMVs to the Main Menu.",
            },
            Goal {
                id: "championship-race-1",
                name: "Win Championship City Race 1 & Save",
                milestone: Milestone::Playable,
                description: "Enter Championship City Race 1, finish the race and Victory Parade, persist campaign progress, and reload cleanly.",
            },
            Goal {
                id: "construction-mode",
                name: "Build, Save & Test Drive a Track",
                milestone: Milestone::Playable,
                description: "Open Construction Mode, place and rotate track pieces, save to Hard Drive, and test drive the custom circuit.",
            },
            Goal {
                id: "defeat-mr-x",
                name: "Win LEGO Stunt Rally World Championship (-> Credits)",
                milestone: Milestone::Credits,
                description: "Defeat all four zone bosses (Radium, Baron Flambo, Snake, Glacia) and Mr. X at X Stadium to reach Credits.",
            },
        ],
        save_files: &[
            "registry.llreg",
            "SavedTracks/*.trk",
            "SavedTracks/Images/*.tga",
        ],
    },
};

#[cfg(test)]
mod tests {
    use super::*;
    use lego_legacy_core::control::json::parse_json;
    use lego_legacy_core::control::{
        format_controls_json, format_goals_json, format_meta_json, Action, Command, ControlBus,
        ControlConfig, ExecMode, InputOwner,
    };
    use std::collections::BTreeSet;

    #[test]
    fn title_guide_serializes_valid_json_and_declares_calibrated_metadata() -> Result<(), String> {
        assert!(!LEGO_STUNT_RALLY.guide.is_empty());
        const { assert!(!LEGO_STUNT_RALLY.guide.escape_quits) };
        assert_eq!(LEGO_STUNT_RALLY.guide.resolution, (640, 480));
        assert_eq!(LEGO_STUNT_RALLY.guide.bpp, 16);
        assert_eq!(LEGO_STUNT_RALLY.guide.refresh_hz, 60);
        assert_eq!(
            LEGO_STUNT_RALLY.guide.mouse_mode,
            MouseMode::SoftwareAbsolute {
                requires_poll_release: false,
            }
        );

        let meta = parse_json(&format_meta_json(&LEGO_STUNT_RALLY))
            .map_err(|e| format!("valid meta JSON: {e}"))?;
        let meta_obj = meta
            .as_object()
            .ok_or_else(|| "meta JSON must be an object".to_owned())?;
        assert_eq!(meta_obj.get("ok").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(
            meta_obj.get("title").and_then(|v| v.as_str()),
            Some("lego-stunt-rally")
        );
        let declared = meta_obj
            .get("declared")
            .and_then(|v| v.as_object())
            .ok_or_else(|| "meta JSON missing declared object".to_owned())?;
        assert_eq!(
            declared.get("megabytes").and_then(|v| v.as_u64()),
            Some(128)
        );
        assert_eq!(declared.get("joliet").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(
            declared.get("floppy").and_then(|v| v.as_bool()),
            Some(false)
        );
        let speed = meta_obj
            .get("pointer_speed")
            .and_then(|v| v.as_array())
            .ok_or_else(|| "meta JSON missing pointer_speed array".to_owned())?;
        let speed_x = speed
            .first()
            .and_then(|v| v.as_f64())
            .ok_or_else(|| "meta JSON missing pointer_speed[0] f64".to_owned())?;
        let speed_y = speed
            .get(1)
            .and_then(|v| v.as_f64())
            .ok_or_else(|| "meta JSON missing pointer_speed[1] f64".to_owned())?;
        assert!((speed_x - 1.0).abs() < 1e-9);
        assert!((speed_y - 1.0).abs() < 1e-9);

        let guide_json = meta_obj
            .get("guide")
            .and_then(|v| v.as_object())
            .ok_or_else(|| "meta JSON missing guide object".to_owned())?;
        assert_eq!(
            guide_json.get("display_name").and_then(|v| v.as_str()),
            Some("LEGO Stunt Rally")
        );
        let res = guide_json
            .get("resolution")
            .and_then(|v| v.as_array())
            .ok_or_else(|| "guide JSON missing resolution array".to_owned())?;
        assert_eq!(res.first().and_then(|v| v.as_u64()), Some(640));
        assert_eq!(res.get(1).and_then(|v| v.as_u64()), Some(480));
        assert_eq!(guide_json.get("bpp").and_then(|v| v.as_u64()), Some(16));
        assert_eq!(
            guide_json.get("refresh_hz").and_then(|v| v.as_u64()),
            Some(60)
        );
        let mm = guide_json
            .get("mouse_mode")
            .and_then(|v| v.as_object())
            .ok_or_else(|| "guide JSON missing mouse_mode object".to_owned())?;
        assert_eq!(
            mm.get("kind").and_then(|v| v.as_str()),
            Some("software_absolute")
        );
        assert_eq!(
            mm.get("requires_poll_release").and_then(|v| v.as_bool()),
            Some(false)
        );
        assert_eq!(mm.get("is_relative").and_then(|v| v.as_bool()), Some(false));
        assert_eq!(
            mm.get("click_requires_poll_release")
                .and_then(|v| v.as_bool()),
            Some(false)
        );

        let controls = parse_json(&format_controls_json(&LEGO_STUNT_RALLY))
            .map_err(|e| format!("valid controls JSON: {e}"))?;
        let ctrl_obj = controls
            .as_object()
            .ok_or_else(|| "controls JSON must be an object".to_owned())?;
        assert_eq!(ctrl_obj.get("ok").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(
            ctrl_obj.get("escape_quits").and_then(|v| v.as_bool()),
            Some(false)
        );
        assert_eq!(
            ctrl_obj
                .get("mouse_mode")
                .and_then(|v| v.as_object())
                .and_then(|o| o.get("kind"))
                .and_then(|v| v.as_str()),
            Some("software_absolute")
        );
        let controls_arr = ctrl_obj
            .get("controls")
            .and_then(|v| v.as_array())
            .ok_or_else(|| "controls JSON missing controls array".to_owned())?;
        assert!(controls_arr.len() >= 10);
        let hazards = ctrl_obj
            .get("hazards")
            .and_then(|v| v.as_array())
            .ok_or_else(|| "controls JSON missing hazards array".to_owned())?;
        assert!(hazards.len() >= 6);
        assert!(
            hazards
                .iter()
                .any(|h| h.as_str().is_some_and(|s| s.contains("LPT1"))),
            "hazards must warn about Print LPT1 trap"
        );
        assert!(
            hazards
                .iter()
                .any(|h| h.as_str().is_some_and(|s| s.contains("Floppy Drive"))),
            "hazards must warn about Floppy Drive button"
        );
        assert!(
            hazards
                .iter()
                .any(|h| h.as_str().is_some_and(|s| s.contains("legospin.avi"))),
            "hazards must document unskippable legospin.avi intro"
        );

        let goals = parse_json(&format_goals_json(&LEGO_STUNT_RALLY))
            .map_err(|e| format!("valid goals JSON: {e}"))?;
        let goals_obj = goals
            .as_object()
            .ok_or_else(|| "goals JSON must be an object".to_owned())?;
        assert_eq!(goals_obj.get("ok").and_then(|v| v.as_bool()), Some(true));
        let goal_list = goals_obj
            .get("goals")
            .and_then(|v| v.as_array())
            .ok_or_else(|| "goals JSON missing goals array".to_owned())?;
        assert_eq!(goal_list.len(), 4);
        let mut ids = BTreeSet::new();
        for g in goal_list {
            let obj = g
                .as_object()
                .ok_or_else(|| format!("goal entry must be object, got {g:?}"))?;
            let id = obj
                .get("id")
                .and_then(|v| v.as_str())
                .ok_or_else(|| format!("goal entry missing string id: {obj:?}"))?;
            assert!(ids.insert(id), "duplicate goal id {id}");
        }
        assert!(ids.contains("boot-main-menu"));
        assert!(ids.contains("championship-race-1"));
        assert!(ids.contains("construction-mode"));
        assert!(ids.contains("defeat-mr-x"));

        let saves: Vec<&str> = goals_obj
            .get("save_files")
            .and_then(|v| v.as_array())
            .ok_or_else(|| "goals JSON missing save_files array".to_owned())?
            .iter()
            .map(|v| {
                v.as_str()
                    .ok_or_else(|| format!("save_files entry must be string, got {v:?}"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(
            saves,
            [
                "registry.llreg",
                "SavedTracks/*.trk",
                "SavedTracks/Images/*.tga",
            ]
        );
        Ok(())
    }

    #[test]
    fn control_bus_initializes_software_absolute_and_allows_escape_and_moves() {
        let bus = ControlBus::new(ControlConfig {
            title: &LEGO_STUNT_RALLY,
            mode: ExecMode::Step,
            owner: InputOwner::Agent,
            ..ControlConfig::default()
        });
        assert_eq!(bus.title().key, "lego-stunt-rally");

        let st = bus.status();
        assert_eq!(st.pointer_pos, (320, 240));
        assert_eq!(st.hw_pointer_pos, (320, 240));
        assert!(!st.pointer_shown);
        assert!(!st.cursor_blank);
        assert!(st.cursor_visible);

        let mv = bus.dispatch(Command::Act {
            action: Action::Move {
                x: 168,
                y: 412,
                glide_flips: 1,
            },
            auto_step: false,
        });
        assert!(
            mv.ok,
            "SoftwareAbsolute Move should schedule cleanly: {:?}",
            mv.error
        );

        let esc = bus.dispatch(Command::Act {
            action: Action::KeyHold {
                key: "Escape".to_owned(),
                hold_flips: 2,
                hold_ms: None,
            },
            auto_step: false,
        });
        assert!(
            esc.ok,
            "escape_quits=false must allow Escape without force=true: {:?}",
            esc.error
        );
    }
}
