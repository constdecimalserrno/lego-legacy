//! LEGO Island 2, run headless from the player's rip: the launcher finding the
//! original pressing, its Joliet subdirectory InstallShield 6.22 cabinet tree
//! (`LEGO Island 2/data1.hdr`, `data1.cab`, `data2.cab`), Joliet disc sentinel
//! and movie paths, and deterministic first-light replay to the animated 3D
//! Main Menu, interactive `QUIT` -> `OK` clean exit 0, and `LLSNAP v2` cold
//! snapshot round-trip parity (#427, #428).
//!
//! Disc tests need the player's own rip under `game-data/`. Without it the
//! disc tests print a skip line and pass, which is a gate that did not run
//! rather than one that held: `LEGO_LEGACY_REQUIRE_DISC=1` turns the skip into
//! a failure.

use std::path::PathBuf;

use lego_island_2::LEGO_ISLAND_2;
use lego_legacy_core::cli::{Cli, Trace};
use lego_legacy_core::guest::GuestMem;
use lego_legacy_core::host::headless::Headless;
use lego_legacy_core::machine::{Machine, Outcome};
use lego_legacy_core::roster::{self, Found};
use lego_legacy_core::route::Route;
use lego_legacy_core::runlog::RunLog;
use lego_legacy_core::title::EntryImage;
use lego_legacy_core::{disc, hash, pe, testkit, Title};

const ROOT: &str = LEGO_ISLAND_2.install_dir;
const FIRST_LIGHT_BUDGET: u64 = 2_000_000_000;

fn pcm_rms_peak(samples: &[i16]) -> (f64, i16) {
    if samples.is_empty() {
        return (0.0, 0);
    }
    let mut sum_sq = 0.0f64;
    let mut peak = 0i32;
    for &s in samples {
        let v = i32::from(s);
        sum_sq += f64::from(v) * f64::from(v);
        peak = peak.max(v.abs());
    }
    ((sum_sq / samples.len() as f64).sqrt(), peak as i16)
}

fn pcm_in_flip_window(host: &Headless, min_flip: u64, max_flip: u64) -> Vec<i16> {
    host.audio_blocks
        .iter()
        .zip(&host.audio_flips)
        .filter(|(_, &flip)| flip >= min_flip && flip <= max_flip)
        .flat_map(|(block, _)| block.iter().copied())
        .collect()
}

fn route_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("routes")
        .join(name)
}

/// Keep run directories out of the checkout.
fn runs() {
    std::env::set_var("LEGO_LEGACY_RUNS", env!("CARGO_TARGET_TMPDIR"));
}

/// Point the run at the checkout's rips and keep run directories out of it.
fn scratch() -> bool {
    runs();
    testkit::rips(&LEGO_ISLAND_2.image)
}

fn first_light() -> Option<&'static testkit::Ran> {
    static RAN: std::sync::OnceLock<Option<testkit::Ran>> = std::sync::OnceLock::new();
    let cli = Cli {
        route: Some(route_path("first-light.route")),
        trace: Trace::Off,
        ..Cli::default()
    };
    testkit::replay(
        &RAN,
        scratch,
        &LEGO_ISLAND_2,
        &cli,
        &[1_450, 1_500, 1_542],
        FIRST_LIGHT_BUDGET,
    )
}

#[test]
fn a_missing_rip_names_the_path_it_looked_at() {
    runs();
    const ABSENT: Title = Title {
        image: EntryImage {
            pressing: "no-such-pressing",
            ..LEGO_ISLAND_2.image
        },
        ..LEGO_ISLAND_2
    };
    let err = testkit::try_run_headless(&ABSENT, &Cli::default(), 1_000)
        .expect_err("there is no such pressing");

    assert!(
        err.contains("no-such-pressing"),
        "the refusal names the path: {err}"
    );
    assert!(
        err.contains("ripped from your own disc"),
        "and says what to do: {err}"
    );

    match roster::look_for(&ABSENT) {
        Found::Absent { looked_at } => {
            assert!(looked_at.contains("no-such-pressing"), "{looked_at}")
        }
        other => panic!("expected Found::Absent, got {other}"),
    }
}

#[test]
fn a_pressing_that_is_not_the_declared_one_is_refused_by_its_own_digest() {
    if !scratch() {
        return;
    }
    const PATCHED: Title = Title {
        image: EntryImage {
            sha256: "0000000000000000000000000000000000000000000000000000000000000000",
            ..LEGO_ISLAND_2.image
        },
        ..LEGO_ISLAND_2
    };
    match roster::look_for(&PATCHED) {
        Found::WrongBytes { found, .. } => {
            assert!(
                found.starts_with("117c111d"),
                "look_for names what it found: {found}"
            );
        }
        other => panic!("expected Found::WrongBytes, got {other}"),
    }

    let err = testkit::try_run_headless(&PATCHED, &Cli::default(), 1_000)
        .expect_err("a title is the bytes it is made of");
    assert!(
        err.contains("117c111d"),
        "the refusal names what it found: {err}"
    );
}

#[test]
fn the_launcher_finds_the_rip_ready_to_start() {
    if !scratch() {
        return;
    }
    assert_eq!(
        roster::look_for(&LEGO_ISLAND_2),
        Found::Runnable {
            pressing: "original".to_owned()
        }
    );
}

#[test]
fn its_disc_carries_the_label_and_joliet_sentinel_and_movies() {
    if !scratch() {
        return;
    }
    let iso = disc::open_pressing(LEGO_ISLAND_2.image.disc_dir, LEGO_ISLAND_2.image.pressing)
        .expect("the pressing opens");
    assert_eq!(iso.label, "LEGO_ISLAND_2");

    let mut tree = testkit::tree(&LEGO_ISLAND_2);
    assert_eq!(
        tree.lies("D:\\LEGOMEDIA").map(|(_, l)| l),
        Some(0),
        "D:\\LEGOMEDIA sentinel is visible through Joliet"
    );
    for (movie, len) in [
        ("LegoSoftware.mpg", 6_502_404),
        ("SdLogo.mpg", 6_021_124),
        ("IntroFmv.mpg", 21_997_572),
        ("outroFmv.mpg", 23_234_564),
    ] {
        assert_eq!(
            tree.lies(&format!("D:\\LEGO Island 2\\Movies\\{movie}"))
                .map(|(_, l)| l),
            Some(len),
            "D:\\LEGO Island 2\\Movies\\{movie} is visible through Joliet"
        );
    }
    assert!(
        tree.wall().is_none(),
        "Joliet disc lookups must not raise a primary-tree wall"
    );
}

#[test]
fn the_declared_tree_unpacks_is6_cabinet_and_verifies_key_files() {
    if !scratch() {
        return;
    }
    let mut tree = testkit::tree(&LEGO_ISLAND_2);
    assert_eq!(tree.declared_files().len(), 3_149);

    let exe = tree
        .read(&format!("{ROOT}\\LEGO Island 2.exe"))
        .expect("LEGO Island 2.exe unpacks from LEGO Island 2/data2.cab");
    assert_eq!(exe.len(), 6_406_196);
    assert_eq!(hash::sha256_hex(&exe), LEGO_ISLAND_2.image.sha256);

    let exe_pe = pe::inspect(&exe).expect("LEGO Island 2.exe is a 32-bit PE");
    assert_eq!(pe::wrapper_scheme(&exe_pe.sections), None);
    assert_eq!(exe_pe.preferred_base, 0x0040_0000);
    assert_eq!(exe_pe.entry, 0x0044_0370);
    assert_eq!(exe_pe.size, 0x05a8_a000);

    for (rel, len, sha) in [
        (
            "mss32.dll",
            352_256usize,
            "1c63f238077e5136f978ec1d0e74231ef08c06dc362f10bb24b7b8a9878ce249",
        ),
        (
            "_data\\GameSetup.txt",
            229,
            "f587f07fb3293adb5cd234a9c0b04dd86d6d60046babb6149c77cce67d9c9d25",
        ),
        (
            "redist\\win32\\Mp3dec.asi",
            126_976,
            "9bd23f741d04ada08143f3215168910ed252ca90c0787c4ca3e43c1b1abbbc71",
        ),
    ] {
        let bytes = tree
            .read(&format!("{ROOT}\\{rel}"))
            .unwrap_or_else(|| panic!("{rel} unpacks from cabinet"));
        assert_eq!(bytes.len(), len, "{rel} length");
        assert_eq!(hash::sha256_hex(&bytes), sha, "{rel} sha256");
        if rel == "_data\\GameSetup.txt" {
            let text = String::from_utf8_lossy(&bytes);
            assert!(
                text.contains("Mode 800x600x32"),
                "GameSetup.txt should declare default mode: {text}"
            );
        }
    }
    assert!(tree.wall().is_none(), "clean cabinet reads must not wall");
}

#[test]
fn first_light_reaches_main_menu_and_exits_cleanly() {
    let Some(ran) = first_light() else {
        return;
    };
    ran.assert_exited(0)
        .assert_flips(1_618)
        .assert_logged("image LEGO Island 2.exe")
        .assert_logged("base 0x00400000")
        .assert_logged("entry 0x00840370")
        .assert_logged("imports 202")
        .assert_logged("installed 3150 files")
        .assert_logged("module mss32.dll base 0x40000000")
        .assert_logged("display mode 640x480x32 refresh 0")
        .assert_logged("dmusic: PlaySegment \"Menu\"");

    assert_eq!(ran.finish.cursor, 1_426_406_955);
    assert_eq!(ran.finish.declared_millis, 29_497);
    assert_eq!(
        ran.digest,
        "a9066060eabd5c1b55ddf3f22cc974e867a85e4c064d6edf092a892c1fff0be0"
    );

    // Unmodified guest mss32.dll mixes real PCM .wav menu SFX (UpDown1..4.wav,
    // Select.wav) during interactive menu navigation on flips 1505..1585.
    let menu_pcm = pcm_in_flip_window(&ran.host, 1_510, 1_590);
    let (menu_rms, menu_peak) = pcm_rms_peak(&menu_pcm);
    assert!(
        menu_rms > 400.0 && menu_peak > 4_000,
        "menu WAV SFX should produce non-silent PCM (rms={menu_rms:.2}, peak={menu_peak})"
    );

    let loading = ran.host.frame(1_450).expect("loading flip 1450 kept");
    let menu = ran.host.frame(1_500).expect("main menu flip 1500 kept");
    let quit_dialog = ran.host.frame(1_542).expect("quit dialog flip 1542 kept");
    for (label, frame) in [
        ("loading", loading),
        ("main menu", menu),
        ("quit dialog", quit_dialog),
    ] {
        assert_eq!((frame.width, frame.height), (640, 480), "{label} size");
        assert!(!frame.is_uniform(), "{label} frame must be non-black");
    }
    assert_ne!(
        loading.pixels, menu.pixels,
        "loading screen transitions into rendered 3D main menu"
    );
    assert_ne!(
        menu.pixels, quit_dialog.pixels,
        "interactive Down x3 + Return opens the QUIT confirmation dialog"
    );
}

#[test]
fn first_light_replays_to_the_same_machine_every_time() {
    let Some(first) = first_light() else {
        return;
    };
    let cli = Cli {
        route: Some(route_path("first-light.route")),
        trace: Trace::Off,
        ..Cli::default()
    };
    let second = testkit::run_headless(&LEGO_ISLAND_2, &cli, FIRST_LIGHT_BUDGET);
    first.assert_same_machine(&second);
}

#[test]
fn first_light_main_menu_snapshot_round_trips_bit_exact() {
    let Some(baseline) = first_light() else {
        return;
    };
    let route = Route::load(&route_path("first-light.route")).expect("load route");
    let data_root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("li2-snap-main-menu-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data_root);

    let snap_flip = 1_500u64;
    let mut host_a = Headless::new();
    let mut machine_a = Machine::new(&LEGO_ISLAND_2, &mut host_a).expect("machine");
    machine_a.load_title(&LEGO_ISLAND_2).expect("load title");
    machine_a.route = Some(route.clone());
    machine_a.tree.set_profile(data_root.join("a"));
    let mut log_a = RunLog::create("lego-island-2-snap-a", Trace::Off).expect("log");
    let dir_a = log_a.dir().to_path_buf();
    while machine_a.flips() < snap_flip {
        assert!(
            machine_a
                .step(&mut host_a, &mut log_a, FIRST_LIGHT_BUDGET, true)
                .is_none(),
            "should reach main menu flip {snap_flip} without ending"
        );
    }
    let snap = machine_a.snapshot_v2().expect("capture LLSNAP v2");

    let mut host_b = Headless::new();
    let mut machine_b = Machine::new(&LEGO_ISLAND_2, &mut host_b).expect("machine");
    machine_b.load_title(&LEGO_ISLAND_2).expect("load title");
    machine_b.route = Some(route);
    machine_b.tree.set_profile(data_root.join("b"));
    machine_b.restore_v2(&snap).expect("cold restore LLSNAP v2");
    let mut log_b = RunLog::create("lego-island-2-snap-b", Trace::Off).expect("log");
    let dir_b = log_b.dir().to_path_buf();
    let finish_b = machine_b.run(&mut host_b, &mut log_b, FIRST_LIGHT_BUDGET);

    assert_eq!(finish_b.outcome, baseline.finish.outcome, "snap outcome");
    assert_eq!(finish_b.cursor, baseline.finish.cursor, "snap cursor");
    assert_eq!(finish_b.flips, baseline.finish.flips, "snap flips");
    assert_eq!(
        finish_b.declared_millis, baseline.finish.declared_millis,
        "snap declared_millis"
    );
    assert_eq!(machine_b.state_digest(), baseline.digest, "snap digest");
    host_a.audio_blocks.extend(host_b.audio_blocks);
    assert_eq!(
        host_a.audio_blocks, baseline.host.audio_blocks,
        "mixed PCM audio before + after LLSNAP v2 restore is bit-exact"
    );

    drop(log_a);
    drop(log_b);
    let _ = std::fs::remove_dir_all(dir_a);
    let _ = std::fs::remove_dir_all(dir_b);
    let _ = std::fs::remove_dir_all(&data_root);
}

#[test]
fn options_sound_speech_slider_decodes_mp3_dialogue_deterministically_and_snaps() {
    if !scratch() {
        return;
    }
    // Navigate MAIN MENU -> OPTIONS -> SOUND -> SPEECH VOLUME, adjust Left to
    // trigger real in-game RIFF-WAV MP3 (0x0055) speech playback
    // (`_Data/sounds/speech/English/LECSIN09.mp3`) through unmodified guest
    // `mss32.dll` + `redist\win32\Mp3dec.asi`, let it stream cleanly, then
    // back out to MAIN MENU -> QUIT -> OK -> ExitProcess(0).
    let route_text = "\
#lego-legacy-route 1
flip 1505 key Down down
flip 1507 key Down up
flip 1515 key Return down
flip 1517 key Return up
flip 1525 key Down down
flip 1527 key Down up
flip 1533 key Down down
flip 1535 key Down up
flip 1543 key Return down
flip 1545 key Return up
flip 1555 key Down down
flip 1557 key Down up
flip 1563 key Down down
flip 1565 key Down up
flip 1573 key Left down
flip 1575 key Left up
flip 1645 key Escape down
flip 1647 key Escape up
flip 1655 key Escape down
flip 1657 key Escape up
flip 1665 key Down down
flip 1667 key Down up
flip 1673 key Down down
flip 1675 key Down up
flip 1681 key Return down
flip 1683 key Return up
flip 1690 key Down down
flip 1692 key Down up
flip 1698 key Return down
flip 1700 key Return up
";
    let route = Route::parse(route_text).expect("parse speech options route");
    let data_root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("li2-speech-mp3-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data_root);

    let run_once =
        |tag: &str, profile: PathBuf| -> (Headless, lego_legacy_core::machine::Finish, String) {
            let mut host = Headless::new();
            let mut m = Machine::new(&LEGO_ISLAND_2, &mut host).expect("machine");
            m.load_title(&LEGO_ISLAND_2).expect("load title");
            m.route = Some(route.clone());
            m.tree.set_profile(profile);
            let mut log = RunLog::create(tag, Trace::Off).expect("log");
            let dir = log.dir().to_path_buf();
            let finish = m.run(&mut host, &mut log, FIRST_LIGHT_BUDGET);
            let digest = m.state_digest();
            drop(log);
            let _ = std::fs::remove_dir_all(dir);
            (host, finish, digest)
        };

    let (host1, finish1, digest1) = run_once("li2-speech-1", data_root.join("run1"));
    assert_eq!(finish1.outcome, Outcome::Exited { code: 0 });

    // Window after flip 1590 is strictly past the ~400ms menu click and inside
    // active MP3 speech playback (`LECSIN09.mp3` via `Mp3dec.asi`).
    let speech_pcm = pcm_in_flip_window(&host1, 1_590, 1_645);
    let (speech_rms, speech_peak) = pcm_rms_peak(&speech_pcm);
    assert!(
        speech_rms > 3_000.0 && speech_peak > 15_000,
        "MP3 speech via Mp3dec.asi must produce loud non-silent PCM (rms={speech_rms:.2}, peak={speech_peak})"
    );

    // Deterministic replay parity (state digest + bit-exact PCM audio).
    let (host2, finish2, digest2) = run_once("li2-speech-2", data_root.join("run2"));
    assert_eq!(finish1, finish2);
    assert_eq!(digest1, digest2);
    assert_eq!(host1.audio_blocks, host2.audio_blocks);

    // Cold LLSNAP v2 snapshot round-trip right in the middle of MP3 speech streaming.
    let snap_flip = 1_595u64;
    let mut host_a = Headless::new();
    let mut m_a = Machine::new(&LEGO_ISLAND_2, &mut host_a).expect("machine");
    m_a.load_title(&LEGO_ISLAND_2).expect("load title");
    m_a.route = Some(route.clone());
    m_a.tree.set_profile(data_root.join("snap_a"));
    let mut log_a = RunLog::create("li2-speech-snap-a", Trace::Off).expect("log");
    let dir_a = log_a.dir().to_path_buf();
    while m_a.flips() < snap_flip {
        assert!(
            m_a.step(&mut host_a, &mut log_a, FIRST_LIGHT_BUDGET, true)
                .is_none(),
            "should reach mid-speech flip {snap_flip} without ending"
        );
    }
    let snap = m_a.snapshot_v2().expect("capture mid-speech LLSNAP v2");

    let mut host_b = Headless::new();
    let mut m_b = Machine::new(&LEGO_ISLAND_2, &mut host_b).expect("machine");
    m_b.load_title(&LEGO_ISLAND_2).expect("load title");
    m_b.route = Some(route);
    m_b.tree.set_profile(data_root.join("snap_b"));
    m_b.restore_v2(&snap)
        .expect("cold restore mid-speech LLSNAP v2");
    let mut log_b = RunLog::create("li2-speech-snap-b", Trace::Off).expect("log");
    let dir_b = log_b.dir().to_path_buf();
    let finish_b = m_b.run(&mut host_b, &mut log_b, FIRST_LIGHT_BUDGET);

    assert_eq!(finish_b, finish1, "mid-speech snap finish");
    assert_eq!(m_b.state_digest(), digest1, "mid-speech snap digest");
    host_a.audio_blocks.extend(host_b.audio_blocks);
    assert_eq!(
        host_a.audio_blocks, host1.audio_blocks,
        "MP3 speech PCM audio before + after LLSNAP v2 restore is bit-exact"
    );

    drop(log_a);
    drop(log_b);
    let _ = std::fs::remove_dir_all(dir_a);
    let _ = std::fs::remove_dir_all(dir_b);
    let _ = std::fs::remove_dir_all(&data_root);
}

#[test]
fn miles_ds3d_provider_and_midi_dls_paths_mix_cleanly_without_walls() {
    if !scratch() {
        return;
    }

    let push_imm = |c: &mut Vec<u8>, v: u32| {
        c.push(0x68);
        c.extend_from_slice(&v.to_le_bytes());
    };
    let call_abs = |c: &mut Vec<u8>, target: u32| {
        c.push(0xb8);
        c.extend_from_slice(&target.to_le_bytes());
        c.extend_from_slice(&[0xff, 0xd0]);
    };
    let store_eax = |c: &mut Vec<u8>, addr: u32| {
        c.push(0xa3);
        c.extend_from_slice(&addr.to_le_bytes());
    };
    let push_mem = |c: &mut Vec<u8>, addr: u32| {
        c.extend_from_slice(&[0xff, 0x35]);
        c.extend_from_slice(&addr.to_le_bytes());
    };

    let mut host = Headless::new();
    let mut m = Machine::new(&LEGO_ISLAND_2, &mut host).expect("machine");
    m.load_title(&LEGO_ISLAND_2).expect("load title");

    let mut log = RunLog::create("li2-miles-3d-midi", Trace::Off).expect("log");
    let dir = log.dir().to_path_buf();
    let exe_entry = 0x0084_0370u32;
    while m.cpu.eip != exe_entry {
        assert!(m.step(&mut host, &mut log, 100_000_000, true).is_none());
    }

    let export = |m: &Machine, name: &str| -> u32 {
        m.modules
            .resolve("mss32.dll", name)
            .unwrap_or_else(|| panic!("missing mss32 export {name}"))
    };

    let code_addr = m.state.heap.alloc(8192);
    let data_addr = m.state.heap.alloc(8192);
    let redist_str = data_addr;
    m.arena.write(redist_str, b"redist\\win32\0").unwrap();
    let wav_str = data_addr + 64;
    m.arena
        .write(wav_str, b"_data\\sounds\\z00FRE\\Select.wav\0")
        .unwrap();
    let dls_str = data_addr + 128;
    m.arena
        .write(dls_str, b"_data\\sounds\\DirectMusic\\menu\\menu.dls\0")
        .unwrap();
    let mid_str = data_addr + 256;
    m.arena
        .write(mid_str, b"_data\\sounds\\z02LGI\\MIDIAMBIENT\\BIRDS.MID\0")
        .unwrap();
    let wfx_addr = data_addr + 384;
    m.arena.write_u16(wfx_addr, 1).unwrap();
    m.arena.write_u16(wfx_addr + 2, 2).unwrap();
    m.arena.write_u32(wfx_addr + 4, 22_050).unwrap();
    m.arena.write_u32(wfx_addr + 8, 88_200).unwrap();
    m.arena.write_u16(wfx_addr + 12, 4).unwrap();
    m.arena.write_u16(wfx_addr + 14, 16).unwrap();
    m.arena.write_u16(wfx_addr + 16, 0).unwrap();

    // Results layout at r:
    // +0: hdig, +4: hmdi, +8: dls_h, +12: dls_file_h, +16: mid_size, +20: mid_buf,
    // +24: xmi_buf, +28: xmi_size, +32: hseq, +36: open3d_ret, +40: h3d_list,
    // +44: h3d_samp, +48: wav_buf, +52: set3d_ret
    let r = data_addr + 512;
    let sleep_addr = m.boundary.bind_named("KERNEL32", "Sleep");
    let exit_addr = m.boundary.bind_named("KERNEL32", "ExitProcess");

    let mut code = Vec::new();
    push_imm(&mut code, redist_str);
    call_abs(&mut code, export(&m, "_AIL_set_redist_directory@4"));
    call_abs(&mut code, export(&m, "_AIL_startup@0"));
    push_imm(&mut code, wfx_addr);
    push_imm(&mut code, 0xffff_ffff);
    push_imm(&mut code, 0);
    push_imm(&mut code, r);
    call_abs(&mut code, export(&m, "_AIL_waveOutOpen@16"));

    // Zone MIDI + DLS path: _AIL_midiOutOpen, _AIL_DLS_open, _AIL_DLS_load_file, _AIL_MIDI_to_XMI.
    push_imm(&mut code, 0xffff_ffff);
    push_imm(&mut code, 0);
    push_imm(&mut code, r + 4);
    call_abs(&mut code, export(&m, "_AIL_midiOutOpen@12"));
    push_imm(&mut code, 2);
    push_imm(&mut code, 16);
    push_imm(&mut code, 22_050);
    push_imm(&mut code, 0);
    push_imm(&mut code, 0);
    push_mem(&mut code, r);
    push_mem(&mut code, r + 4);
    call_abs(&mut code, export(&m, "_AIL_DLS_open@28"));
    store_eax(&mut code, r + 8);
    push_imm(&mut code, 0);
    push_imm(&mut code, dls_str);
    push_mem(&mut code, r + 8);
    call_abs(&mut code, export(&m, "_AIL_DLS_load_file@12"));
    store_eax(&mut code, r + 12);
    push_imm(&mut code, mid_str);
    call_abs(&mut code, export(&m, "_AIL_file_size@4"));
    store_eax(&mut code, r + 16);
    push_imm(&mut code, 0);
    push_imm(&mut code, mid_str);
    call_abs(&mut code, export(&m, "_AIL_file_read@8"));
    store_eax(&mut code, r + 20);
    push_imm(&mut code, 0);
    push_imm(&mut code, r + 28);
    push_imm(&mut code, r + 24);
    push_mem(&mut code, r + 16);
    push_mem(&mut code, r + 20);
    call_abs(&mut code, export(&m, "_AIL_MIDI_to_XMI@20"));
    push_mem(&mut code, r + 4);
    call_abs(&mut code, export(&m, "_AIL_allocate_sequence_handle@4"));
    store_eax(&mut code, r + 32);
    push_imm(&mut code, 0);
    push_mem(&mut code, r + 24);
    push_mem(&mut code, r + 32);
    call_abs(&mut code, export(&m, "_AIL_init_sequence@12"));
    push_mem(&mut code, r + 32);
    call_abs(&mut code, export(&m, "_AIL_start_sequence@4"));

    // 3D positional audio via Mssds3ds.m3d ("DirectSound3D Software Emulation", handle 0xd).
    let ds3ds_prov = 0xdu32;
    push_imm(&mut code, ds3ds_prov);
    call_abs(&mut code, export(&m, "_AIL_open_3D_provider@4"));
    store_eax(&mut code, r + 36);
    push_imm(&mut code, ds3ds_prov);
    call_abs(&mut code, export(&m, "_AIL_open_3D_listener@4"));
    store_eax(&mut code, r + 40);
    push_imm(&mut code, ds3ds_prov);
    call_abs(&mut code, export(&m, "_AIL_allocate_3D_sample_handle@4"));
    store_eax(&mut code, r + 44);
    push_imm(&mut code, 0);
    push_imm(&mut code, wav_str);
    call_abs(&mut code, export(&m, "_AIL_file_read@8"));
    store_eax(&mut code, r + 48);
    push_mem(&mut code, r + 48);
    push_mem(&mut code, r + 44);
    call_abs(&mut code, export(&m, "_AIL_set_3D_sample_file@8"));
    store_eax(&mut code, r + 52);
    push_imm(&mut code, 1.0f32.to_bits());
    push_imm(&mut code, 0.0f32.to_bits());
    push_imm(&mut code, 2.0f32.to_bits());
    push_mem(&mut code, r + 44);
    call_abs(&mut code, export(&m, "_AIL_set_3D_position@16"));
    push_imm(&mut code, 1.0f32.to_bits());
    push_imm(&mut code, 100.0f32.to_bits());
    push_mem(&mut code, r + 44);
    call_abs(&mut code, export(&m, "_AIL_set_3D_sample_distances@12"));
    push_mem(&mut code, r + 44);
    call_abs(&mut code, export(&m, "_AIL_start_3D_sample@4"));

    for _ in 0..20 {
        push_imm(&mut code, 25);
        call_abs(&mut code, sleep_addr);
    }

    // Clean teardown.
    push_mem(&mut code, r + 44);
    call_abs(&mut code, export(&m, "_AIL_end_3D_sample@4"));
    push_mem(&mut code, r + 44);
    call_abs(&mut code, export(&m, "_AIL_release_3D_sample_handle@4"));
    push_imm(&mut code, ds3ds_prov);
    call_abs(&mut code, export(&m, "_AIL_close_3D_provider@4"));
    push_mem(&mut code, r + 32);
    call_abs(&mut code, export(&m, "_AIL_end_sequence@4"));
    push_mem(&mut code, r + 32);
    call_abs(&mut code, export(&m, "_AIL_release_sequence_handle@4"));
    push_imm(&mut code, 0);
    push_mem(&mut code, r + 8);
    call_abs(&mut code, export(&m, "_AIL_DLS_close@8"));
    push_mem(&mut code, r + 4);
    call_abs(&mut code, export(&m, "_AIL_midiOutClose@4"));
    push_mem(&mut code, r);
    call_abs(&mut code, export(&m, "_AIL_waveOutClose@4"));
    call_abs(&mut code, export(&m, "_AIL_shutdown@0"));
    push_imm(&mut code, 0);
    call_abs(&mut code, exit_addr);

    m.arena.write(code_addr, &code).unwrap();
    m.forget_decoded();
    m.cpu.eip = code_addr;
    let finish = m.run(&mut host, &mut log, 200_000_000);
    assert_eq!(finish.outcome, Outcome::Exited { code: 0 });
    assert_ne!(
        m.arena.read_u32(r + 4).unwrap(),
        0,
        "AIL_midiOutOpen handle"
    );
    assert_ne!(m.arena.read_u32(r + 8).unwrap(), 0, "AIL_DLS_open handle");
    assert_ne!(
        m.arena.read_u32(r + 12).unwrap(),
        0,
        "AIL_DLS_load_file handle"
    );
    assert_ne!(m.arena.read_u32(r + 32).unwrap(), 0, "XMI sequence handle");
    assert_eq!(
        m.arena.read_u32(r + 36).unwrap(),
        0,
        "Mssds3ds open succeeded"
    );
    assert_eq!(
        m.arena.read_u32(r + 52).unwrap(),
        1,
        "3D sample file loaded"
    );

    let all: Vec<i16> = host.audio_blocks.iter().flatten().copied().collect();
    let (rms, peak) = pcm_rms_peak(&all);
    assert!(
        rms > 500.0 && peak > 5_000,
        "Mssds3ds.m3d 3D WAV playback must produce non-silent PCM (rms={rms:.2}, peak={peak})"
    );

    drop(log);
    let _ = std::fs::remove_dir_all(dir);
}
