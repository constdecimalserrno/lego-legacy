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
    // `MSFMV.cpp` skips skippable FMVs (`SDLogo.mpg`, `IntroFMV.mpg`) on
    // `Space`/`Return`/`Escape` (`WM_KEYDOWN`), not mouse clicks, while
    // refusing skips during `LegoSoftware.mpg`. Translating clicks to Space
    // (`0x39`) lets players click through skippable movies under the title's
    // own rules (#430).
    click_in_a_movie: Some(0x39),
    pointer_speed: (1.0, 1.0),
    guide: TitleGuide {
        summary: "3D action-adventure sequel starring Pepper Roni across LEGO Island, Castle Island, Adventurers' Island, and Ogel Island to recover the Constructopedia pages from the Brickster.",
        resolution: (640, 480),
        bpp: 32,
        refresh_hz: 60,
        mouse_mode: MouseMode::AbsoluteKept,
        escape_quits: false,
        skip_keys: &["Space", "Escape", "Return"],
        cadence: AgentCadence::PauseToThink {
            settle_ms: 500,
            settle_flips: 15,
        },
        controls: &[
            ControlHint {
                input: "Up / Down / Left / Right",
                action: "Move Pepper Roni / Navigate Menus / Steer Skateboard & Vehicles",
                notes: "Main Menu uses Up/Down to select between START, OPTIONS, GAME CREDITS, and QUIT.",
            },
            ControlHint {
                input: "LeftShift",
                action: "Action 3: Talk to Citizens / Skate Push",
                notes: "On foot near a citizen (when the bottom-left speech-bubble icon appears), talks/interacts; on the skateboard, kick-pushes for speed.",
            },
            ControlHint {
                input: "LeftControl",
                action: "Action 1: Jump / Action / Throw Pizza",
                notes: "Default Action 1 binding (`LCTRL` in OPTIONS -> CONTROLS -> KEYS).",
            },
            ControlHint {
                input: "LeftAlt",
                action: "Action 2: Dive / Roll / Tricks",
                notes: "Default Action 2 binding (`LALT` in OPTIONS -> CONTROLS -> KEYS).",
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
        ],
        hazards: &[
            "Cold boot plays three MPEG-1 intro FMVs (`LegoSoftware.mpg` 563 flips unskippable, then `SDLogo.mpg` and `IntroFMV.mpg` skippable via Space/Return/Escape/click) before ~1,451 flips of CD/Pizza loading screens at 640x480x32 (`_data\\Settings.set`) reach the 3D Main Menu.",
            "Talking to citizens requires pressing `LeftShift` (Action 3) on foot when the bottom-left speech-bubble icon appears; on the skateboard `LeftShift` kick-pushes instead.",
            "Minigame buildings (such as the Skate Park `z01BPK` immediately left of the Information Center spawn) open their double doors as Pepper approaches; walk straight through the open doors to transition zones.",
            "Manual saves live under `PAUSE -> SAVE` (7 slots, writing `_data\\Save00.lgo`..`Save06.lgo`, 334,988 bytes each) and reload from `MAIN MENU -> START -> LOAD GAME` or `PAUSE -> LOAD GAME`, skipping the opening cutscene.",
        ],
        goals: &[
            Goal {
                id: "boot-main-menu",
                name: "Boot to Main Menu",
                milestone: Milestone::FirstLight,
                description: "Boot LEGO Island 2.exe from the original pressing cabinet past opening logos to the title screen.",
            },
            Goal {
                id: "first-minigame",
                name: "Complete Opening Delivery on LEGO Island",
                milestone: Milestone::Playable,
                description: "Start a new save as Pepper Roni, deliver pizzas on LEGO Island, and reach the first checkpoint.",
            },
            Goal {
                id: "defeat-brickster",
                name: "Recover Constructopedia Pages (-> Credits)",
                milestone: Milestone::Credits,
                description: "Clear LEGO Island, Castle Island, Adventurers' Island, and Ogel Island to defeat the Brickster and reach Credits.",
            },
        ],
        // `_data\SaveDef.lgo` is written on boot/exit, `_data\Save00.lgo`..`Save06.lgo`
        // on manual `PAUSE -> SAVE`, and `_data\Settings.set` (92 B) when changing
        // options under `OPTIONS` (stays read-only when options are untouched).
        save_files: &["_data\\SaveDef.lgo", "_data\\Save00.lgo", "_data\\Settings.set"],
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
    fn title_guide_serializes_valid_json_and_declares_initial_metadata() {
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
        let guide_json = meta_obj["guide"].as_object().unwrap();
        assert_eq!(guide_json["display_name"].as_str(), Some("LEGO Island 2"));
        assert_eq!(guide_json["bpp"].as_u64(), Some(32));
        assert_eq!(guide_json["refresh_hz"].as_u64(), Some(60));

        let controls =
            parse_json(&format_controls_json(&LEGO_ISLAND_2)).expect("valid controls JSON");
        let ctrl_obj = controls.as_object().unwrap();
        assert_eq!(ctrl_obj["ok"].as_bool(), Some(true));
        assert_eq!(ctrl_obj["escape_quits"].as_bool(), Some(false));
        assert!(!ctrl_obj["controls"].as_array().unwrap().is_empty());

        let goals = parse_json(&format_goals_json(&LEGO_ISLAND_2)).expect("valid goals JSON");
        let goals_obj = goals.as_object().unwrap();
        assert_eq!(goals_obj["ok"].as_bool(), Some(true));
        assert_eq!(goals_obj["goals"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn control_bus_initializes_and_allows_escape_without_force() {
        let bus = ControlBus::new(ControlConfig {
            title: &LEGO_ISLAND_2,
            mode: ExecMode::Step,
            owner: InputOwner::Agent,
            ..ControlConfig::default()
        });
        assert_eq!(bus.title().key, "lego-island-2");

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
