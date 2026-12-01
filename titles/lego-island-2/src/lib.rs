//! LEGO Island 2: the roster's eighth title (#427).

use lego_legacy_core::clock::FlipCost;
use lego_legacy_core::cpu::Processor;
use lego_legacy_core::title::{
    AgentCadence, ControlHint, Declared, EntryImage, Goal, Installed, Kept, Milestone, MouseMode,
    TitleGuide, WINDOWS_98_SE,
};
use lego_legacy_core::Title;

/// Joliet subdirectory holding the pressing's InstallShield 6.22 cabinet
/// (`data1.hdr`, `data1.cab`, `data2.cab`).
const CABINET_DIR: &str = "LEGO Island 2";

/// What this title declares about itself and the machine it runs on.
///
/// Every value here is a declared value: chosen for this title, carried with
/// its reason, never measured from the host.
pub const LEGO_ISLAND_2: Title = Title {
    key: "lego-island-2",
    name: "LEGO Island 2",
    version: env!("CARGO_PKG_VERSION"),
    // Verified empirically across live 3D LEGO Island hub (`z02LGI`, flips
    // `8600..9000`: 400 flips in 6.67 s declared time, `guest_fps = 60.0`,
    // `stalls = 0`, `instructions_passed = 0`, ~2.34 M insns/flip vs Pentium II
    // 450's 7.5 M/flip budget) and Skate Park minigame (`z01BPK`: 2:00 timer
    // ticks at exact 60-flip / 1.00 s intervals, #432). Cold-boot MPEG-1 FMVs
    // pace at 25 fps (40 ms/flip) and unpatched CD/Pizza loading screens pace
    // on the guest's own `GetTickCount` per-read loop (Golden Rule 2).
    flip_cost: FlipCost::Refresh(60),
    image: EntryImage {
        disc_dir: "lego-island-2",
        pressing: "original",
        // Packed inside the pressing's InstallShield 6.22 cabinet under
        // `LEGO Island 2/` (`data1.hdr` + `data1.cab` + `data2.cab`, 3,153
        // entries): `LEGO Island 2.exe`, `mss32.dll`, `_data\GameSetup.txt`,
        // `redist\win32\Mp3dec.asi`, and game data are unpacked from there,
        // while the MPEG cutscenes stay under `D:\LEGO Island 2\Movies\` (#427).
        path: "LEGO Island 2.exe",
        kept: Kept::Cabinet(CABINET_DIR),
        sha256: "117c111d8de6ce6179c70b2ff88f74766a3417b9997e83b186e1c56fca873198",
        why: "the original 2001 retail pressing ships the unwrapped LEGO Island 2.exe \
              (6,406,196 B, zero copy-protection wrapper) in the Joliet subdirectory \
              InstallShield 6.22 cabinet LEGO Island 2/data2.cab, in a clean ISO with \
              a Joliet tree (ADR-0006)",
    },
    // No Red Book audio tracks: audio ships inside the cabinet (Miles Sound
    // System `mss32.dll` + `redist\win32\Mp3dec.asi` and `_data\sounds\`).
    red_book: None,
    bank: &[],
    declared: Declared {
        // The roster's baseline: LEGO Island 2 (2001) targets Windows 98 SE and
        // DirectX 8.
        windows: WINDOWS_98_SE,
        hz: lego_legacy_core::clock::DECLARED_HZ,
        processor: Processor::PentiumII,
        // `LEGO Island 2.exe` has a 90.54 MiB PE image (`0x05a8a000`, with an
        // 85.33 MiB `.data` BSS section), so the declared machine needs at
        // least 128 MB of RAM.
        megabytes: 128,
        // Standard 16-bit and 32-bit modes offered by the setup dialog and
        // `_data\GameSetup.txt` (which defaults to `Mode 800x600x32`).
        modes: &[
            (640, 480, 16),
            (640, 480, 32),
            (800, 600, 16),
            (800, 600, 32),
            (1024, 768, 16),
            (1024, 768, 32),
        ],
        // Mandatory: the cabinet directory (`LEGO Island 2`), disc sentinel
        // (`D:\LEGOMEDIA`), and MPEG movie paths (`D:\LEGO Island 2\Movies\*.mpg`)
        // differ between ISO-9660 8.3 (`LEGO_ISL`, `LEGOMEDI`) and Joliet.
        joliet: true,
        computer: "LEGO-LEGACY",
        absent_libraries: &[],
        floppy: false,
        why: "Windows 98 SE and Pentium II 450, 128 MB RAM (accommodating the executable's \
              90.54 MiB PE image / 85.33 MiB .data BSS section), 640x480/800x600/1024x768 at \
              16/32 bpp matching _data\\GameSetup.txt (default 800x600x32), and C:/D: with \
              Joliet for LEGO Island 2/, D:\\LEGOMEDIA, and Movies/*.mpg (#427)",
    },
    installed: Installed::Cabinet(CABINET_DIR),
    // `LEGO Island 2.exe` imports zero `ADVAPI32.dll` / `Reg*` functions.
    registry: &[],
    // Where the installer places the game under Program Files. Must never
    // contain `.`: post-`SdLogo.mpg` path handling splits on the first dot in
    // the install path.
    install_dir: r"C:\Program Files\LEGO Media\LEGO Island 2",
    default_guest_args: "",
    // `MSFMV.cpp` skips skippable FMVs (`SDLogo.mpg`, `IntroFMV.mpg`) on
    // `Space`/`Return`/`Escape` (`WM_KEYDOWN`), not mouse clicks, while
    // refusing skips during `LegoSoftware.mpg`. Translating clicks to Space
    // (`0x39`) lets players click through skippable movies under the title's
    // own rules (#430).
    click_in_a_movie: Some(0x39),
    // `0x0041f5a2` scales raw DirectInput8 mouse `(lX, lY)` deltas by
    // `(setting[0x14] + 5) * 0.05` (`_ftol` toward zero); default Mouse
    // Sensitivity (`45` in `_data\Settings.set`) yields exact `2.5x`, so the
    // 1:1 inverse raw-to-guest speed is `1.0 / 2.5 = 0.4` (`256/640`, `192/480`).
    pointer_speed: (256.0 / 640.0, 192.0 / 480.0),
    guide: TitleGuide {
        summary: "3D action-adventure sequel starring Pepper Roni across LEGO Island, Castle Island, Adventurers' Island, and Ogel Island to recover the Constructopedia pages from the Brickster.",
        resolution: (640, 480),
        bpp: 32,
        refresh_hz: 60,
        // `GUID_SysMouse` (`DISCL_NONEXCLUSIVE | DISCL_FOREGROUND`), OS cursor
        // hidden via `SetCursor(NULL)` + `ShowCursor(FALSE)`, per-flip hardware
        // recenter `ClientToScreen` + `SetCursorPos(200, 100)` (`0x0041f9cf`),
        // software cursor `[0x00899850, 0x00899854]` initialized once at
        // `(200, 100)` with `2.5x` default scaling (`virtual_span = (256, 192)`).
        mouse_mode: MouseMode::RelativeSteered {
            virtual_span: (256, 192),
            recenter: (200, 100),
            start_corner: (200, 100),
        },
        escape_quits: false,
        skip_keys: &["Space", "Escape", "Return"],
        cadence: AgentCadence::PauseToThink {
            settle_ms: 500,
            settle_flips: 15,
        },
        controls: &[
            ControlHint {
                input: "Mouse Move & Left Click",
                action: "Navigate Menus, Adjust Sliders & Confirm Selections",
                notes: "40x40 yellow-red arrow drawn at `(cursor_x, cursor_y)` starting at `(200, 100)` (clamped `[0..600, 0..440]`). Standard N-item menu hitboxes sit at `y = 276 - 24*N + 48*(k-1)` (±11 px, upper half of each bar): Main Menu START `(320, 180)`, OPTIONS `(320, 228)`, GAME CREDITS `(320, 276)`, QUIT `(320, 324)`; Start NEW GAME `(320, 180)`, LOAD GAME `(320, 228)`, ERASE GAME `(320, 276)`, BACK `(320, 324)`; Options CONTROLS `(320, 156)`, GRAPHICS `(320, 204)`, SOUND `(320, 252)`, CUT SCENES `(320, 300)`, BACK `(320, 348)`; Confirm CANCEL `(320, 228)`, OK `(320, 276)`; Pause RESUME `(320, 132)`, LOAD GAME `(320, 180)`, SAVE `(320, 228)`, OPTIONS `(320, 276)`, PEPPER'S HOUSE `(320, 324)`, QUIT `(320, 372)`; Save/Load Slots 1-7 `(320, 84..372 step 48)`, BACK `(320, 420)`.",
            },
            ControlHint {
                input: "Up / Down / Left / Right",
                action: "Move Pepper Roni / Navigate Menus / Steer Skateboard & Vehicles",
                notes: "Moves Pepper in 3D hubs (`z02LGI`), carves the Skate Park half-pipe (`z01BPK`), and steps through menu rows without relying on mouse hover.",
            },
            ControlHint {
                input: "LeftShift",
                action: "Action 3: Talk to Citizens / Skate Push",
                notes: "On foot near a citizen (when the bottom-left speech-bubble icon appears), talks/interacts; on the skateboard, kick-pushes for speed.",
            },
            ControlHint {
                input: "LeftControl",
                action: "Action 1: Jump / Action / Throw Pizza",
                notes: "Default Action 1 binding (`LCTRL` in OPTIONS -> CONTROLS -> KEYS). Launches mid-air jumps/tricks in the Skate Park.",
            },
            ControlHint {
                input: "LeftAlt",
                action: "Action 2: Dive / Roll / Tricks",
                notes: "Default Action 2 binding (`LALT` in OPTIONS -> CONTROLS -> KEYS). Performs spin/grab tricks in the Skate Park.",
            },
            ControlHint {
                input: "Space",
                action: "Action 4: Toggle Skateboard / Skip Intro FMVs",
                notes: "Mounts or dismounts Pepper's skateboard in the 3D hub; skips `SDLogo.mpg` and `IntroFMV.mpg`.",
            },
            ControlHint {
                input: "Z / X",
                action: "Action 6 / 7: Rotate Camera Left / Right",
                notes: "Default camera rotation bindings in OPTIONS -> CONTROLS -> KEYS.",
            },
            ControlHint {
                input: "Return",
                action: "Confirm Menu / Dismiss Minigame Prompt",
                notes: "Confirms highlighted menu items, SAVE/LOAD/QUIT OK dialogs, and minigame start prompts (`PRESS ANY KEY TO CONTINUE...`).",
            },
            ControlHint {
                input: "Escape",
                action: "Pause Menu / Menu Back",
                notes: "Opens in-game PAUSE menu (`RESUME`, `LOAD GAME`, `SAVE`, `OPTIONS`, `PEPPER'S HOUSE`, `QUIT`) or backs out of submenus. Does not hard-quit (`escape_quits: false`).",
            },
            ControlHint {
                input: "F10",
                action: "In-Game BMP Screenshot",
                notes: "Saves an in-game screenshot (`PHOTOS\\Lego0000.bmp` in the install tree); prefer `lego-ctrl screenshot` / `/api/frame.png` in automated runs to avoid writing BMPs into the profile.",
            },
            ControlHint {
                input: "Mouse Move (3D Hub)",
                action: "Orbit 3D Camera (Menu Cursor Stays Frozen)",
                notes: "While menus are closed in 3D hubs, `0x00870b13` reads raw mouse deltas for 3D camera/aiming while `[0x00899850, 0x00899854]` remains frozen; use `Z`/`X` for camera rotation in automated runs so `ControlHost` stays locked to the menu cursor.",
            },
        ],
        hazards: &[
            "Cold boot plays three MPEG-1 intro FMVs (`LegoSoftware.mpg` 563 flips unskippable, then `SDLogo.mpg` and `IntroFMV.mpg` skippable via Space/Return/Escape/click) before ~1,451 flips of CD/Pizza loading screens at 640x480x32 (`_data\\Settings.set`; `_data\\GameSetup.txt` lists `800x600x32` only for the separate setup utility) reach the 3D Main Menu.",
            "Menu hitboxes are shifted `-12 px` above visual bar centers (`0x00417d29`): clicking the visual center of a Main Menu bar (e.g. `y=192` on START or `y=336` on QUIT) misses by 1 px into the inter-row gap. Always click the upper half (`y = 276 - 24*N + 48*(k-1)`).",
            "Hover-activation deadzone (`> 4 px`, `0x00418031`): opening a submenu defaults selection to item 1 even if the cursor sits over another row; move more than `4 px` onto the desired item (or use `Up`/`Down` + `Return`) so hover latches before clicking.",
            "Mouse sensitivity & resolution calibration (`0x0041f5a2`): default Mouse Sensitivity `45` (`5/10` blocks) gives `2.5x` delta scaling matching `pointer_speed = (0.4, 0.4)` (`trunc(raw * 2.5)` -> `<= 1 px` per single-flip move) at `640x480x32`. Changing `OPTIONS -> CONTROLS -> MOUSE SENSITIVITY` or `OPTIONS -> GRAPHICS -> RESOLUTION` shifts the `640x480` hotspots and cursor calibration; keep both at default and prefer `glide_flips: 1` inside `[0..600, 0..440]`.",
            "In-game 3D mouse movement desyncs the frozen menu cursor: `[0x00899850, 0x00899854]` is only updated while a menu is open, whereas `ControlHost` integrates every emitted move. Avoid sending mouse moves during 3D hub gameplay (use `Z`/`X` and arrows instead).",
            "Talking to citizens requires pressing `LeftShift` (Action 3) on foot when the bottom-left speech-bubble icon appears; on the skateboard `LeftShift` kick-pushes instead.",
            "Minigame buildings (such as the Skate Park `z01BPK` immediately left of the Information Center spawn) open their double doors as Pepper approaches; walk straight through the open doors to transition zones.",
            "Manual saves live under `PAUSE -> SAVE` (7 slots, writing `_data\\Save00.lgo`..`Save06.lgo`, 334,988 bytes each) and reload from `MAIN MENU -> START -> LOAD GAME` or `PAUSE -> LOAD GAME`, skipping the opening cutscene.",
        ],
        goals: &[
            Goal {
                id: "boot-main-menu",
                name: "Boot to Main Menu",
                milestone: Milestone::FirstLight,
                description: "Boot LEGO Island 2.exe past `LegoSoftware.mpg`, `SDLogo.mpg`, `IntroFMV.mpg`, and CD/Pizza loading screens to the animated 3D Main Menu (`Menu.dls`).",
            },
            Goal {
                id: "lego-island-hub-and-save",
                name: "Explore LEGO Island Hub & Save/Reload",
                milestone: Milestone::Playable,
                description: "Start a new game into `z02LGI` (`LI2 Town Custom.dls`), talk to the Infomaniac (`LeftShift`), save `_data\\Save00.lgo` (334,988 B) via `PAUSE -> SAVE`, and cold-reload Slot 1 directly into `z02LGI`.",
            },
            Goal {
                id: "skate-park-minigame",
                name: "Play Skate Park Half-Pipe (`z01BPK`)",
                milestone: Milestone::Playable,
                description: "Walk through the Skate Park glass doors left of Information Center spawn, dismiss the prompt, and carve/perform mid-air tricks (`Up`, `LeftControl`, `LeftAlt`, `Left`/`Right`) during the 2-minute half-pipe run (`Skate Park.dls`).",
            },
            Goal {
                id: "pizza-delivery",
                name: "Complete Opening Pizza Delivery on LEGO Island",
                milestone: Milestone::Playable,
                description: "Follow the Infomaniac's briefing to deliver pizzas around LEGO Island, complete the opening delivery mission, and advance toward the Brickster storyline.",
            },
            Goal {
                id: "defeat-brickster",
                name: "Recover Constructopedia Pages (-> Credits)",
                milestone: Milestone::Credits,
                description: "Clear LEGO Island, Castle Island, Adventurers' Island, and Ogel Island to recover all Constructopedia pages, defeat the Brickster, and reach Credits.",
            },
        ],
        // `_data\SaveDef.lgo` is written on boot/exit, `_data\Save00.lgo`..`Save06.lgo`
        // on manual `PAUSE -> SAVE` (7 slots), and `_data\Settings.set` (92 B) when
        // changing options under `OPTIONS` (stays read-only when options are untouched).
        save_files: &[
            "_data\\SaveDef.lgo",
            "_data\\Save00.lgo",
            "_data\\Save01.lgo",
            "_data\\Save02.lgo",
            "_data\\Save03.lgo",
            "_data\\Save04.lgo",
            "_data\\Save05.lgo",
            "_data\\Save06.lgo",
            "_data\\Settings.set",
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

    #[test]
    fn title_guide_serializes_valid_json_and_declares_calibrated_metadata() {
        assert!(!LEGO_ISLAND_2.guide.is_empty());
        const { assert!(!LEGO_ISLAND_2.guide.escape_quits) };
        assert!(!LEGO_ISLAND_2.install_dir.contains('.'));

        let meta = parse_json(&format_meta_json(&LEGO_ISLAND_2)).expect("valid meta JSON");
        let meta_obj = meta.as_object().unwrap();
        assert_eq!(meta_obj["ok"].as_bool(), Some(true));
        assert_eq!(meta_obj["title"].as_str(), Some("lego-island-2"));
        assert_eq!(
            meta_obj["declared"].as_object().unwrap()["megabytes"].as_u64(),
            Some(128)
        );
        assert_eq!(
            meta_obj["declared"].as_object().unwrap()["joliet"].as_bool(),
            Some(true)
        );
        let speed = meta_obj["pointer_speed"].as_array().unwrap();
        assert!((speed[0].as_f64().unwrap() - 0.4).abs() < 1e-9);
        assert!((speed[1].as_f64().unwrap() - 0.4).abs() < 1e-9);

        let guide_json = meta_obj["guide"].as_object().unwrap();
        assert_eq!(guide_json["display_name"].as_str(), Some("LEGO Island 2"));
        assert_eq!(guide_json["bpp"].as_u64(), Some(32));
        assert_eq!(guide_json["refresh_hz"].as_u64(), Some(60));
        let mm = guide_json["mouse_mode"].as_object().unwrap();
        assert_eq!(mm["kind"].as_str(), Some("relative_steered"));
        assert_eq!(mm["recenter_every_flip"].as_bool(), Some(true));
        assert_eq!(mm["is_relative"].as_bool(), Some(true));
        assert_eq!(mm["click_requires_poll_release"].as_bool(), Some(false));
        assert_eq!(
            mm["virtual_span"].as_array().unwrap()[0].as_u64(),
            Some(256)
        );
        assert_eq!(
            mm["virtual_span"].as_array().unwrap()[1].as_u64(),
            Some(192)
        );
        assert_eq!(mm["recenter"].as_array().unwrap()[0].as_i64(), Some(200));
        assert_eq!(mm["recenter"].as_array().unwrap()[1].as_i64(), Some(100));
        assert_eq!(
            mm["start_corner"].as_array().unwrap()[0].as_i64(),
            Some(200)
        );
        assert_eq!(
            mm["start_corner"].as_array().unwrap()[1].as_i64(),
            Some(100)
        );
        let rel_scale = guide_json["relative_steered_scale"].as_array().unwrap();
        assert!((rel_scale[0].as_f64().unwrap() - 0.4).abs() < 1e-9);
        assert!((rel_scale[1].as_f64().unwrap() - 0.4).abs() < 1e-9);

        let controls =
            parse_json(&format_controls_json(&LEGO_ISLAND_2)).expect("valid controls JSON");
        let ctrl_obj = controls.as_object().unwrap();
        assert_eq!(ctrl_obj["ok"].as_bool(), Some(true));
        assert_eq!(ctrl_obj["escape_quits"].as_bool(), Some(false));
        assert_eq!(ctrl_obj["click_in_a_movie"].as_u64(), Some(0x39));
        assert!(ctrl_obj["controls"].as_array().unwrap().len() >= 10);
        assert!(ctrl_obj["hazards"].as_array().unwrap().len() >= 6);

        let goals = parse_json(&format_goals_json(&LEGO_ISLAND_2)).expect("valid goals JSON");
        let goals_obj = goals.as_object().unwrap();
        assert_eq!(goals_obj["ok"].as_bool(), Some(true));
        let goal_list = goals_obj["goals"].as_array().unwrap();
        assert_eq!(goal_list.len(), 5);
        let ids: Vec<&str> = goal_list
            .iter()
            .map(|g| g.as_object().unwrap()["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            [
                "boot-main-menu",
                "lego-island-hub-and-save",
                "skate-park-minigame",
                "pizza-delivery",
                "defeat-brickster",
            ]
        );
        let saves: Vec<&str> = goals_obj["save_files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(
            saves,
            [
                "_data\\SaveDef.lgo",
                "_data\\Save00.lgo",
                "_data\\Save01.lgo",
                "_data\\Save02.lgo",
                "_data\\Save03.lgo",
                "_data\\Save04.lgo",
                "_data\\Save05.lgo",
                "_data\\Save06.lgo",
                "_data\\Settings.set",
            ]
        );
    }

    #[test]
    fn control_bus_initializes_at_recenter_origin_and_allows_escape_and_relative_moves() {
        let bus = ControlBus::new(ControlConfig {
            title: &LEGO_ISLAND_2,
            mode: ExecMode::Step,
            owner: InputOwner::Agent,
            ..ControlConfig::default()
        });
        assert_eq!(bus.title().key, "lego-island-2");
        let st = bus.status();
        assert_eq!(st.pointer_pos, (200, 100));
        assert_eq!(st.hw_pointer_pos, (200, 100));
        assert!(!st.pointer_shown);

        let mv = bus.dispatch(Command::Act {
            action: Action::Move {
                x: 320,
                y: 228,
                glide_flips: 1,
            },
            auto_step: false,
        });
        assert!(
            mv.ok,
            "relative move should schedule cleanly: {:?}",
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
