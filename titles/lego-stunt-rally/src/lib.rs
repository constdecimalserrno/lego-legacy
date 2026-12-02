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
    pointer_speed: (1.0, 1.0),
    guide: TitleGuide {
        summary: "Arcade-style 3D stunt racing and track-builder game across City, Desert, Jungle, Ice, and X Stadium on Stunt Island.",
        resolution: (640, 480),
        bpp: 16,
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
                action: "Accelerate / Brake / Lane Change",
                notes: "Default Keyboard 1 racing controls (`Manual.pdf`); slot-car style AI-assisted track steering where Left/Right influence lane selection.",
            },
            ControlHint {
                input: "Return",
                action: "Car Horn / Activate Power-Up Pickup",
                notes: "Triggers held pickups (Turbo Rocket Boost, Mega Handling, Bumper Car, Freeze Ray) and confirms dialogs.",
            },
            ControlHint {
                input: "Mouse Left / Right Click",
                action: "Menu Navigation & Construction Mode Placement / Rotation",
                notes: "Left click selects UI buttons and places tiles in Construction Mode; right click rotates the selected track piece before placement.",
            },
            ControlHint {
                input: "Escape",
                action: "In-Game Pause Menu",
                notes: "Opens Restart Race / Exit Race / Return to Race pause menu; does not hard-quit (`escape_quits: false`).",
            },
        ],
        hazards: &[
            "Avoid Print buttons in Construction Mode, Workshop, and Character screens (they invoke Windows printing and minimize fullscreen DirectDraw).",
            "Avoid the Floppy Drive button on Load/Save Track screens (`floppy: false`); always use Hard Drive.",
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

    #[test]
    fn title_guide_serializes_valid_json_and_declares_initial_metadata() {
        assert!(!LEGO_STUNT_RALLY.guide.is_empty());
        const { assert!(!LEGO_STUNT_RALLY.guide.escape_quits) };

        let meta = parse_json(&format_meta_json(&LEGO_STUNT_RALLY)).expect("valid meta JSON");
        let meta_obj = meta.as_object().expect("meta object");
        assert_eq!(meta_obj["ok"].as_bool(), Some(true));
        assert_eq!(meta_obj["title"].as_str(), Some("lego-stunt-rally"));
        let declared = meta_obj["declared"].as_object().expect("declared object");
        assert_eq!(declared["megabytes"].as_u64(), Some(128));
        assert_eq!(declared["joliet"].as_bool(), Some(true));

        let guide_json = meta_obj["guide"].as_object().expect("guide object");
        assert_eq!(
            guide_json["display_name"].as_str(),
            Some("LEGO Stunt Rally")
        );
        assert_eq!(guide_json["bpp"].as_u64(), Some(16));
        assert_eq!(guide_json["refresh_hz"].as_u64(), Some(60));

        let controls =
            parse_json(&format_controls_json(&LEGO_STUNT_RALLY)).expect("valid controls JSON");
        let ctrl_obj = controls.as_object().expect("controls object");
        assert_eq!(ctrl_obj["ok"].as_bool(), Some(true));
        assert_eq!(ctrl_obj["escape_quits"].as_bool(), Some(false));
        assert!(!ctrl_obj["controls"]
            .as_array()
            .expect("controls array")
            .is_empty());

        let goals = parse_json(&format_goals_json(&LEGO_STUNT_RALLY)).expect("valid goals JSON");
        let goals_obj = goals.as_object().expect("goals object");
        assert_eq!(goals_obj["ok"].as_bool(), Some(true));
        assert_eq!(goals_obj["goals"].as_array().expect("goals array").len(), 4);
    }

    #[test]
    fn control_bus_initializes_and_allows_escape_without_force() {
        let bus = ControlBus::new(ControlConfig {
            title: &LEGO_STUNT_RALLY,
            mode: ExecMode::Step,
            owner: InputOwner::Agent,
            ..ControlConfig::default()
        });
        assert_eq!(bus.title().key, "lego-stunt-rally");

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
