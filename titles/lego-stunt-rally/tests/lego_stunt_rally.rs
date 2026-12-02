//! LEGO Stunt Rally, run headless from the player's rip: the launcher finding
//! the original US pressing (`stunt-rally`), its single-file InstallShield 5.0
//! cabinet (`data1.cab`, version `0x0100_0004`, embedded header, no
//! `DATA1.HDR`, 186 valid entries), Joliet `_avi_/` movie paths including
//! space-named files (`out city .avi`), deterministic First Light replay to the
//! animated Main Menu and interactive Exit -> Yes -> `ExitProcess(0)`, and
//! bit-exact `LLSNAP v2` cold snapshot/restore parity (#446, #447).
//!
//! Disc tests need the player's own rip under `game-data/`. Without it the
//! disc tests print a skip line and pass, which is a gate that did not run
//! rather than one that held: `LEGO_LEGACY_REQUIRE_DISC=1` turns the skip into
//! a failure.

use std::path::PathBuf;

use lego_legacy_core::avi;
use lego_legacy_core::cabinet::Cabinet;
use lego_legacy_core::cli::{Cli, Trace};
use lego_legacy_core::host::headless::Headless;
use lego_legacy_core::iv50::{Decoder as Iv50Decoder, Picture};
use lego_legacy_core::machine::Machine;
use lego_legacy_core::roster::{self, Found};
use lego_legacy_core::route::Route;
use lego_legacy_core::runlog::RunLog;
use lego_legacy_core::title::EntryImage;
use lego_legacy_core::win32::advapi32::{load_registry_overrides, REGISTRY_FILE};
use lego_legacy_core::{disc, hash, pe, testkit, Title};
use lego_stunt_rally::LEGO_STUNT_RALLY;

const ROOT: &str = LEGO_STUNT_RALLY.install_dir;
const FIRST_LIGHT_BUDGET: u64 = 1_500_000_000;
const RACE_BUDGET: u64 = 15_000_000_000;
const RELOAD_BUDGET: u64 = 2_500_000_000;
const CONSTRUCTION_BUDGET: u64 = 3_500_000_000;
const SNAP_INTERVAL: u64 = 57;
const SNAP_FLIP_LEGOSPIN: u64 = 57;
const SNAP_FLIP_INTRO: u64 = 513;
const SNAP_FLIP_MAIN_MENU: u64 = 570;
const SNAP_FLIP_MID_RACE: u64 = 2_600;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("lsr-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn route_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("routes")
        .join(name)
}

fn route_cli(name: &str, data_root: &std::path::Path) -> Cli {
    Cli {
        route: Some(route_path(name)),
        data_root: Some(data_root.to_path_buf()),
        trace: Trace::Off,
        ..Cli::default()
    }
}

fn first_light_cli(data_root: &std::path::Path) -> Cli {
    route_cli("first-light.route", data_root)
}

fn pcm_in_window(host: &Headless, start_flip: u64, end_flip: u64) -> Vec<i16> {
    host.audio_blocks
        .iter()
        .zip(&host.audio_flips)
        .filter(|(_, &flip)| flip >= start_flip && flip < end_flip)
        .flat_map(|(block, _)| block.iter().copied())
        .collect()
}

fn pcm_rms_and_peak(samples: &[i16]) -> (f64, i32) {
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
    ((sum_sq / samples.len() as f64).sqrt(), peak)
}

/// Keep run directories out of the checkout.
fn runs() {
    std::env::set_var("LEGO_LEGACY_RUNS", env!("CARGO_TARGET_TMPDIR"));
}

/// Point the run at the checkout's rips and keep run directories out of it.
fn scratch() -> bool {
    runs();
    testkit::rips(&LEGO_STUNT_RALLY.image)
}

#[test]
fn a_missing_rip_names_the_path_it_looked_at() {
    runs();
    const ABSENT: Title = Title {
        image: EntryImage {
            pressing: "no-such-pressing",
            ..LEGO_STUNT_RALLY.image
        },
        ..LEGO_STUNT_RALLY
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
            ..LEGO_STUNT_RALLY.image
        },
        ..LEGO_STUNT_RALLY
    };
    match roster::look_for(&PATCHED) {
        Found::WrongBytes { found, .. } => {
            assert!(
                found.starts_with("4a96c74b"),
                "look_for names what it found: {found}"
            );
        }
        other => panic!("expected Found::WrongBytes, got {other}"),
    }

    let err = testkit::try_run_headless(&PATCHED, &Cli::default(), 1_000)
        .expect_err("a title is the bytes it is made of");
    assert!(
        err.contains("4a96c74b"),
        "the refusal names what it found: {err}"
    );
}

#[test]
fn the_launcher_finds_the_rip_ready_to_start() {
    if !scratch() {
        return;
    }
    assert_eq!(
        roster::look_for(&LEGO_STUNT_RALLY),
        Found::Runnable {
            pressing: "stunt-rally".to_owned()
        }
    );
}

#[test]
fn its_disc_carries_the_label_and_joliet_avi_movies() {
    if !scratch() {
        return;
    }
    let iso = disc::open_pressing(
        LEGO_STUNT_RALLY.image.disc_dir,
        LEGO_STUNT_RALLY.image.pressing,
    )
    .expect("the pressing opens");
    assert_eq!(iso.label, "STUNTRALLY");

    let mut tree = testkit::tree(&LEGO_STUNT_RALLY);
    for (movie, len) in [
        ("legospin.avi", 5_724_160),
        ("igsting.avi", 324_608),
        ("intro.avi", 26_574_848),
        ("out city .avi", 2_034_176),
    ] {
        assert_eq!(
            tree.lies(&format!("D:\\_avi_\\{movie}")).map(|(_, l)| l),
            Some(len),
            "D:\\_avi_\\{movie} is visible through Joliet"
        );
    }
    assert!(
        tree.wall().is_none(),
        "Joliet disc lookups must not raise a primary-tree wall"
    );
}

#[test]
fn the_declared_tree_unpacks_is50_single_cabinet_and_verifies_key_files() {
    if !scratch() {
        return;
    }
    let mut iso = disc::open_pressing(
        LEGO_STUNT_RALLY.image.disc_dir,
        LEGO_STUNT_RALLY.image.pressing,
    )
    .expect("the pressing opens");
    assert!(iso.read_joliet().expect("read joliet"));
    let header =
        Cabinet::read_embedded_header(&mut iso, "DATA1.CAB").expect("embedded IS5.0 header reads");
    assert!(
        header.len() < 32_768,
        "embedded header prefix should be ~21.6 KB, not full 227 MB (got {})",
        header.len()
    );
    let cabinet = Cabinet::open(&header).expect("IS5.0 single-file cabinet opens");
    assert_eq!(
        cabinet.entries().len(),
        186,
        "186 valid entries after skipping 54 FILE_INVALID empty-name placeholders"
    );
    assert!(
        cabinet.entries().iter().all(|e| !e.name.is_empty()),
        "zero empty-name placeholders remain"
    );

    let mut tree = testkit::tree(&LEGO_STUNT_RALLY);
    assert_eq!(tree.declared_files().len(), 184);

    let exe = tree
        .read(&format!("{ROOT}\\_msr.exe"))
        .expect("_msr.exe unpacks from data1.cab");
    assert_eq!(exe.len(), 1_785_913);
    assert_eq!(hash::sha256_hex(&exe), LEGO_STUNT_RALLY.image.sha256);

    let exe_pe = pe::inspect(&exe).expect("_msr.exe is a 32-bit PE");
    assert_eq!(pe::wrapper_scheme(&exe_pe.sections), None);
    assert_eq!(exe_pe.preferred_base, 0x0040_0000);
    assert_eq!(exe_pe.entry, 0x000f_fce8);
    assert_eq!(exe_pe.size, 0x001b_a000);

    for (rel, len, sha) in [
        (
            "QMDX.dll",
            183_808usize,
            "1dc420da3c9d704a454da1e47b5750bf60597f7d05fe5ab9c550cd75b7dbae29",
        ),
        (
            "resource.cfg",
            196,
            "bc5e4a3d515a5a6cd236aa8c1051a6b23e0cea0cd626d43a29c9acf1666a42b3",
        ),
        (
            "MOTO.rtb",
            254_570,
            "67794ea56abae8ea47dc63c393966c39105445928f521055122ea8aaa2ba9118",
        ),
        (
            "res\\ART0001.RFD",
            78_815_447,
            "d3d55c47f5bfd53255a97e314d72f165fdf3dcfd3acfbadd1a585b7bce06df1d",
        ),
    ] {
        let bytes = tree
            .read(&format!("{ROOT}\\{rel}"))
            .unwrap_or_else(|| panic!("{rel} unpacks from data1.cab"));
        assert_eq!(bytes.len(), len, "{rel} length");
        assert_eq!(hash::sha256_hex(&bytes), sha, "{rel} sha256");
        if rel == "resource.cfg" {
            let text = String::from_utf8_lossy(&bytes);
            assert!(
                text.contains(".\\res\\art"),
                "resource.cfg should point at .\\res\\art: {text}"
            );
        }
    }
    assert!(tree.wall().is_none(), "clean cabinet reads must not wall");
}

#[test]
fn all_retail_disc_avi_movies_decode_iv50_video_and_pcm_audio() {
    if !scratch() {
        return;
    }
    let mut iso = disc::open_pressing(
        LEGO_STUNT_RALLY.image.disc_dir,
        LEGO_STUNT_RALLY.image.pressing,
    )
    .expect("the pressing opens");
    assert!(iso.read_joliet().expect("read joliet"));

    let mut entries: Vec<_> = iso
        .list("_avi_")
        .expect("list _avi_")
        .into_iter()
        .filter(|e| !e.is_dir && e.name.to_ascii_lowercase().ends_with(".avi"))
        .collect();
    entries.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
    });
    assert_eq!(
        entries.len(),
        41,
        "expected all 41 retail _avi_/*.avi movies on stunt-rally.iso"
    );

    let mut total_frames = 0usize;
    let mut landscape_count = 0usize;
    let mut portrait_count = 0usize;
    let mut audio_movies = 0usize;
    let mut silent_movies = 0usize;
    let mut saw_trailing_space = false;

    for entry in &entries {
        let path = format!("_avi_/{}", entry.name);
        let bytes = iso
            .read(&path)
            .unwrap_or_else(|e| panic!("read {path}: {e}"));
        let parsed = avi::parse(&bytes).unwrap_or_else(|e| panic!("parse {path}: {e}"));

        let video = parsed
            .streams
            .iter()
            .find(|s| s.is_video())
            .unwrap_or_else(|| panic!("{path} missing video stream"));
        assert_eq!(&video.compression(), b"IV50", "{path} must be IV50 video");
        let (w, h) = video.picture_size();
        match (w, h) {
            (320, 240) => landscape_count += 1,
            (240, 320) => portrait_count += 1,
            other => panic!("unexpected resolution {other:?} in {path}"),
        }
        if entry.name.eq_ignore_ascii_case("out city .avi") {
            saw_trailing_space = true;
        }

        let mut decoder = Iv50Decoder::new();
        let mut pic = Picture::default();
        let mut decoded_frames = 0usize;
        let mut saw_non_uniform = false;
        for (idx, &(at, len)) in video.chunks.iter().enumerate() {
            if len == 0 {
                continue;
            }
            let fresh = decoder
                .decode(&bytes[at..at + len], &mut pic)
                .unwrap_or_else(|e| panic!("IV50 decode failed on {path} frame {idx}: {e}"));
            if fresh {
                assert_eq!(
                    (pic.width, pic.height),
                    (w as usize, h as usize),
                    "{path} frame {idx} decoded size mismatch"
                );
                if !saw_non_uniform && pic.y.iter().any(|&v| v != pic.y[0]) {
                    saw_non_uniform = true;
                }
                decoded_frames += 1;
            }
        }
        assert!(decoded_frames > 0, "{path} decoded zero IV50 frames");
        assert!(saw_non_uniform, "{path} produced only uniform/blank frames");
        total_frames += decoded_frames;

        match parsed
            .decode_audio(&bytes)
            .unwrap_or_else(|e| panic!("PCM audio decode failed on {path}: {e}"))
        {
            Some(pcm) => {
                assert!(!pcm.is_empty(), "{path} decoded empty PCM audio");
                audio_movies += 1;
            }
            None => {
                silent_movies += 1;
            }
        }
    }

    assert!(
        saw_trailing_space,
        "must test trailing-space Joliet movie out city .avi"
    );
    assert_eq!(landscape_count, 27, "expected 27 landscape 320x240 AVIs");
    assert_eq!(
        portrait_count, 14,
        "expected 14 portrait 240x320 sz_idx=15 AVIs"
    );
    assert_eq!(audio_movies, 39, "expected 39 PCM-audio AVIs");
    assert_eq!(
        silent_movies, 2,
        "expected 2 video-only AVIs (nocd.avi, nocdchar.avi)"
    );
    assert_eq!(
        total_frames, 5_020,
        "expected 5,020 total IV50 frames across all 41 AVIs"
    );
}

#[test]
fn first_light_reaches_main_menu_exits_cleanly_and_matches_replay_and_cold_snapshot() {
    if !scratch() {
        return;
    }

    // 1. Unflagged cold run of committed `first-light.route` (`_msr.exe /FROMLAUNCHER`,
    //    zero `--guest-args`) through `legospin.avi` -> LEGO Media splash -> `intro.avi`
    //    -> animated Main Menu -> Exit -> Yes -> ExitProcess(0).
    let data_first = TempDir::new("fl-first");
    let first = testkit::run_on(
        Headless::new().keeping(&[80, 340, 540, 555, 573, 595]),
        &LEGO_STUNT_RALLY,
        &first_light_cli(data_first.path()),
        FIRST_LIGHT_BUDGET,
    );
    first
        .assert_exited(0)
        .assert_flips(605)
        .assert_logged("image _msr.exe")
        .assert_logged("base 0x00400000")
        .assert_logged("entry 0x004ffce8")
        .assert_logged("imports 211")
        .assert_logged("installed 184 files")
        .assert_logged("module QMDX.dll base 0x40000000")
        .assert_logged("bound 333 names")
        .assert_logged("guest-args /FROMLAUNCHER")
        .assert_logged("load library dsetup.dll")
        .assert_logged("proc address DirectXSetupGetVersion")
        .assert_logged("gdi AddFontResourceA:")
        .assert_logged("dsound created at")
        .assert_logged("dmusic: loaded DLS collection")
        .assert_logged("legospin.avi opened: 320x240 IV50, 280 frames")
        .assert_logged("intro.avi opened: 320x240 IV50, 1110 frames")
        .assert_logged("dmusic: PlaySegment");
    assert!(
        !first.log.contains("/NOINTROVIDEO"),
        "first-light must run completely unflagged without /NOINTROVIDEO"
    );

    assert_eq!(first.finish.cursor, 1_165_267_724);
    assert_eq!(first.finish.declared_millis, 32_649);
    assert_eq!(
        first.digest,
        "9d802c6539686c2c00cd5c6acce7c3f0506f5265c7152eb41af26c364f3e86f1"
    );

    // Non-black distinct frames across both intro FMVs, splash, Main Menu animation, and Exit dialog.
    let frame_legospin = first.host.frame(80).expect("flip 80 legospin.avi kept");
    let frame_splash = first.host.frame(340).expect("flip 340 splash kept");
    let frame_intro = first.host.frame(540).expect("flip 540 intro.avi kept");
    let frame_menu_early = first.host.frame(555).expect("flip 555 main menu kept");
    let frame_menu_settled = first.host.frame(573).expect("flip 573 main menu kept");
    let frame_exit_dialog = first.host.frame(595).expect("flip 595 exit dialog kept");
    for (label, frame) in [
        ("legospin.avi", frame_legospin),
        ("LEGO Media splash", frame_splash),
        ("intro.avi", frame_intro),
        ("main menu early", frame_menu_early),
        ("main menu settled", frame_menu_settled),
        ("exit dialog", frame_exit_dialog),
    ] {
        assert_eq!((frame.width, frame.height), (640, 480), "{label} size");
        assert!(!frame.is_uniform(), "{label} frame must be non-black");
    }
    assert_ne!(
        frame_legospin.pixels, frame_splash.pixels,
        "legospin -> splash"
    );
    assert_ne!(
        frame_splash.pixels, frame_intro.pixels,
        "splash -> intro.avi"
    );
    assert_ne!(
        frame_intro.pixels, frame_menu_settled.pixels,
        "intro.avi -> Main Menu"
    );
    assert_ne!(
        frame_menu_early.pixels, frame_menu_settled.pixels,
        "Main Menu animates across flips (Mr. X help.mvd)"
    );
    assert_ne!(
        frame_menu_settled.pixels, frame_exit_dialog.pixels,
        "clicking top-left Exit opens the EXIT LEGO STUNT RALLY dialog"
    );

    // Non-silent PCM audio during both intro FMVs (legospin.avi + intro.avi).
    let legospin_pcm = pcm_in_window(&first.host, 20, 300);
    let (legospin_rms, legospin_peak) = pcm_rms_and_peak(&legospin_pcm);
    let intro_pcm = pcm_in_window(&first.host, 508, 550);
    let (intro_rms, intro_peak) = pcm_rms_and_peak(&intro_pcm);
    assert!(
        legospin_pcm.len() >= 10_000 && legospin_rms > 100.0 && legospin_peak > 1_000,
        "expected audible legospin.avi PCM audio, got len={} rms={legospin_rms:.1} peak={legospin_peak}",
        legospin_pcm.len()
    );
    assert!(
        intro_pcm.len() >= 10_000 && intro_rms > 100.0 && intro_peak > 1_000,
        "expected audible intro.avi PCM audio, got len={} rms={intro_rms:.1} peak={intro_peak}",
        intro_pcm.len()
    );

    // 2. Replay determinism against a clean second unflagged run (machine + mixed PCM audio).
    let data_second = TempDir::new("fl-second");
    let second = testkit::run_headless(
        &LEGO_STUNT_RALLY,
        &first_light_cli(data_second.path()),
        FIRST_LIGHT_BUDGET,
    );
    first.assert_same_machine(&second);
    assert_eq!(
        first.host.audio_blocks, second.host.audio_blocks,
        "mixed PCM audio must be bit-exact across independent unflagged runs"
    );

    // 3. Bit-exact LLSNAP v2 cold snapshot/restore parity BOTH mid-FMV (legospin.avi flip 57,
    //    intro.avi flip 513) AND on Main Menu (flip 570).
    let route = Route::load(&route_path("first-light.route")).expect("load first-light.route");
    let snap_capture_root = TempDir::new("fl-snap-capture");
    let mut host_a = Headless::new();
    let mut machine_a = Machine::new(&LEGO_STUNT_RALLY, &mut host_a).expect("machine");
    machine_a.load_title(&LEGO_STUNT_RALLY).expect("load title");
    machine_a.route = Some(route.clone());
    machine_a.snapshot_every = Some(SNAP_INTERVAL);
    machine_a
        .tree
        .set_profile(snap_capture_root.path().join("profile"));
    let mut log_a = RunLog::create("lsr-fl-snap-a", Trace::Off).expect("log");
    let dir_a = TempDir(log_a.dir().to_path_buf());
    let finish_a = machine_a.run(&mut host_a, &mut log_a, FIRST_LIGHT_BUDGET);
    drop(log_a);
    assert_eq!(finish_a, first.finish, "snapshot capture baseline finish");
    assert_eq!(
        machine_a.state_digest(),
        first.digest,
        "snapshot capture baseline digest"
    );
    assert_eq!(
        host_a.audio_blocks.len(),
        host_a.audio_flips.len(),
        "baseline audio blocks/flips match"
    );

    for (label, snap_flip) in [
        ("mid-legospin.avi", SNAP_FLIP_LEGOSPIN),
        ("mid-intro.avi", SNAP_FLIP_INTRO),
        ("Main Menu", SNAP_FLIP_MAIN_MENU),
    ] {
        let snap = std::fs::read(dir_a.path().join(format!("flip-{snap_flip}.snapshot")))
            .unwrap_or_else(|e| panic!("read flip-{snap_flip}.snapshot ({label}): {e}"));
        let snap_restore_root = TempDir::new(&format!("fl-snap-restore-{snap_flip}"));
        let mut host_b = Headless::new();
        let mut machine_b = Machine::new(&LEGO_STUNT_RALLY, &mut host_b).expect("machine");
        machine_b.load_title(&LEGO_STUNT_RALLY).expect("load title");
        machine_b.route = Some(route.clone());
        machine_b
            .tree
            .set_profile(snap_restore_root.path().join("profile"));
        machine_b.restore_v2(&snap).unwrap_or_else(|e| {
            panic!("cold restore LLSNAP v2 at {label} (flip {snap_flip}): {e}")
        });
        let mut log_b =
            RunLog::create(&format!("lsr-fl-snap-b-{snap_flip}"), Trace::Off).expect("log");
        let _dir_b = TempDir(log_b.dir().to_path_buf());
        let finish_b = machine_b.run(&mut host_b, &mut log_b, FIRST_LIGHT_BUDGET);
        drop(log_b);

        assert_eq!(
            finish_b, first.finish,
            "cold LLSNAP v2 restore finish ({label}, flip {snap_flip})"
        );
        assert_eq!(
            machine_b.state_digest(),
            first.digest,
            "cold LLSNAP v2 restore digest ({label}, flip {snap_flip})"
        );
        if !host_b.audio_blocks.is_empty() {
            let split = host_a.audio_blocks.len() - host_b.audio_blocks.len();
            let shifted_flips: Vec<u64> =
                host_b.audio_flips.iter().map(|&f| f + snap_flip).collect();
            assert_eq!(
                shifted_flips.as_slice(),
                &host_a.audio_flips[split..],
                "post-restore audio block flips align with baseline ({label}, flip {snap_flip})"
            );
            assert_eq!(
                host_b.audio_blocks.as_slice(),
                &host_a.audio_blocks[split..],
                "mixed PCM audio after LLSNAP v2 restore is bit-exact ({label}, flip {snap_flip})"
            );
        }
    }
}

#[test]
fn championship_race_1_wins_persists_progress_reloads_and_matches_replay_and_midrace_snapshot() {
    if !scratch() {
        return;
    }

    // 1. Unflagged Championship Race 1 (`championship-race-1.route`, zero
    //    `--guest-args`) driving all 3 laps to `#1 CHIP` finish + Victory
    //    Parade, persisting `Campaign_Progress = "1"` into `profile/registry.llreg`,
    //    and capturing a mid-race `LLSNAP v2` snapshot at flip 2600 in the same pass.
    let route =
        Route::load(&route_path("championship-race-1.route")).expect("load championship route");
    let data_first = TempDir::new("race1-first");
    let profile_first = data_first.path().join("profile");

    let mut host_a = Headless::new().keeping(&[1_600, 2_900, 4_600, 5_020, 5_110]);
    let mut machine_a = Machine::new(&LEGO_STUNT_RALLY, &mut host_a).expect("machine");
    machine_a.load_title(&LEGO_STUNT_RALLY).expect("load title");
    machine_a.route = Some(route.clone());
    machine_a.snapshot_every = Some(SNAP_FLIP_MID_RACE);
    assert_eq!(
        machine_a
            .set_profile(profile_first.clone())
            .expect("fresh profile registry load"),
        0
    );
    let mut log_a = RunLog::create("lsr-race1-a", Trace::Off).expect("log");
    let dir_a = TempDir(log_a.dir().to_path_buf());
    let finish_a = machine_a.run(&mut host_a, &mut log_a, RACE_BUDGET);
    drop(log_a);
    let digest_a = machine_a.state_digest();
    let log_text_a = std::fs::read_to_string(dir_a.path().join("log")).expect("read race1 log");

    assert_eq!(
        finish_a.outcome,
        lego_legacy_core::machine::Outcome::Exited { code: 0 },
        "championship-race-1 must exit 0 natively, got {:?}",
        finish_a.outcome
    );
    assert_eq!(finish_a.flips, 5_248);
    assert!(
        !log_text_a.contains("/NOINTROVIDEO"),
        "championship-race-1 must run completely unflagged"
    );
    assert!(
        log_text_a.contains("dmusic: PlaySegment"),
        "expected DirectMusic segment playback during race"
    );
    assert!(
        log_text_a.contains("dsound created at"),
        "expected QMDX.dll DirectSound audio during race"
    );

    // Distinct non-black 3D racing, RACE OVER, Victory Parade, and unlocked-map frames.
    let kept: Vec<_> = [
        ("lap 1 racing", 1_600u64),
        ("lap 2 racing", 2_900),
        ("race over #1 Chip", 4_600),
        ("victory parade", 5_020),
        ("championship map unlocked", 5_110),
    ]
    .into_iter()
    .map(|(label, flip)| {
        let f = host_a
            .frame(flip)
            .unwrap_or_else(|| panic!("flip {flip} ({label}) must be kept"));
        assert_eq!((f.width, f.height), (640, 480), "{label} size");
        assert!(!f.is_uniform(), "{label} frame must be non-black");
        (label, f)
    })
    .collect();
    for pair in kept.windows(2) {
        assert_ne!(
            pair[0].1.pixels, pair[1].1.pixels,
            "{} and {} must be visually distinct",
            pair[0].0, pair[1].0
        );
    }

    // Non-silent mixed racing PCM audio (DirectSound SFX + DirectMusic score).
    let racing_pcm = pcm_in_window(&host_a, 1_500, 4_500);
    let (racing_rms, racing_peak) = pcm_rms_and_peak(&racing_pcm);
    assert!(
        racing_pcm.len() >= 100_000 && racing_rms > 100.0 && racing_peak > 1_000,
        "expected audible 3D racing PCM audio, got len={} rms={racing_rms:.1} peak={racing_peak}",
        racing_pcm.len()
    );

    // Persisted guest registry overrides under `--data-root/profile/registry.llreg`.
    let reg_path_a = profile_first.join(REGISTRY_FILE);
    let reg_bytes_a = std::fs::read(&reg_path_a).expect("read persisted registry.llreg");
    let overrides = load_registry_overrides(&profile_first)
        .expect("decode registry.llreg")
        .expect("registry.llreg present");
    let lsr_vals = overrides
        .get(r"HKLM\SOFTWARE\LEGO MEDIA\LEGO STUNT RALLY")
        .expect("LEGO Stunt Rally registry key persisted");
    let progress = lsr_vals
        .get("CAMPAIGN_PROGRESS")
        .and_then(|v| v.as_ref())
        .expect("CAMPAIGN_PROGRESS persisted");
    assert_eq!(progress.0, 1, "CAMPAIGN_PROGRESS is REG_SZ");
    assert_eq!(
        progress.1.as_slice(),
        b"1",
        "winning City Race 1 must advance CAMPAIGN_PROGRESS to \"1\""
    );
    assert!(
        lsr_vals.contains_key("CAMPAIGN_PLAYER_AVATAR")
            && lsr_vals.contains_key("CAMPAIGN_PLAYER_CAR"),
        "saved campaign driver & car metadata must persist"
    );

    // 2. Cold second boot (`reload-save.route`) on the SAME `--data-root` proves
    //    persisted campaign progress reloads and visually unlocks City Race 2 on
    //    the Championship Map compared against a fresh profile.
    let reloaded = testkit::run_on(
        Headless::new().keeping(&[645]),
        &LEGO_STUNT_RALLY,
        &route_cli("reload-save.route", data_first.path()),
        RELOAD_BUDGET,
    );
    reloaded
        .assert_exited(0)
        .assert_flips(763)
        .assert_logged("registry loaded");
    let map_unlocked = reloaded
        .host
        .frame(645)
        .expect("reloaded championship map flip 645");
    assert_eq!((map_unlocked.width, map_unlocked.height), (640, 480));
    assert!(!map_unlocked.is_uniform());

    let data_fresh = TempDir::new("race1-fresh-map");
    let fresh_map_run = testkit::run_on(
        Headless::new().keeping(&[645]),
        &LEGO_STUNT_RALLY,
        &route_cli("reload-save.route", data_fresh.path()),
        RELOAD_BUDGET,
    );
    fresh_map_run.assert_exited(0).assert_flips(763);
    let map_locked = fresh_map_run
        .host
        .frame(645)
        .expect("fresh championship map flip 645");
    assert_ne!(
        map_unlocked.pixels, map_locked.pixels,
        "persisted Campaign_Progress=1 must unlock City Race 2 on cold reload"
    );

    // 3. Side-by-side determinism: clean second unflagged run produces identical
    //    machine finish, state digest, mixed PCM audio, and persisted registry bytes.
    let data_second = TempDir::new("race1-second");
    let second = testkit::run_headless(
        &LEGO_STUNT_RALLY,
        &route_cli("championship-race-1.route", data_second.path()),
        RACE_BUDGET,
    );
    second.assert_exited(0);
    assert_eq!(second.finish, finish_a, "replay finish matches");
    assert_eq!(second.digest, digest_a, "replay state_digest matches");
    assert_eq!(
        second.host.audio_blocks, host_a.audio_blocks,
        "replay racing PCM audio must be bit-exact"
    );
    let reg_bytes_b =
        std::fs::read(data_second.path().join("profile").join(REGISTRY_FILE)).expect("read reg b");
    assert_eq!(
        reg_bytes_b, reg_bytes_a,
        "persisted registry.llreg must be bit-exact across replays"
    );

    // 4. Mid-race LLSNAP v2 cold snapshot/restore parity (flip 2600 during Lap 2).
    let snap = std::fs::read(
        dir_a
            .path()
            .join(format!("flip-{SNAP_FLIP_MID_RACE}.snapshot")),
    )
    .expect("read mid-race flip-2600.snapshot");
    let data_restore = TempDir::new("race1-restore");
    let profile_restore = data_restore.path().join("profile");
    let mut host_r = Headless::new();
    let mut machine_r = Machine::new(&LEGO_STUNT_RALLY, &mut host_r).expect("machine");
    machine_r.load_title(&LEGO_STUNT_RALLY).expect("load title");
    machine_r.route = Some(route);
    machine_r
        .set_profile(profile_restore.clone())
        .expect("restore profile");
    machine_r
        .restore_v2(&snap)
        .expect("cold restore mid-race LLSNAP v2");
    let mut log_r = RunLog::create("lsr-race1-restore", Trace::Off).expect("log");
    let _dir_r = TempDir(log_r.dir().to_path_buf());
    let finish_r = machine_r.run(&mut host_r, &mut log_r, RACE_BUDGET);
    drop(log_r);

    assert_eq!(finish_r, finish_a, "mid-race LLSNAP v2 finish parity");
    assert_eq!(
        machine_r.state_digest(),
        digest_a,
        "mid-race LLSNAP v2 state_digest parity"
    );
    let split = host_a.audio_blocks.len() - host_r.audio_blocks.len();
    let shifted_flips: Vec<u64> = host_r
        .audio_flips
        .iter()
        .map(|&f| f + SNAP_FLIP_MID_RACE)
        .collect();
    assert_eq!(
        shifted_flips.as_slice(),
        &host_a.audio_flips[split..],
        "post-restore racing audio flips align"
    );
    assert_eq!(
        host_r.audio_blocks.as_slice(),
        &host_a.audio_blocks[split..],
        "post-restore racing PCM audio is bit-exact"
    );
    let reg_bytes_r = std::fs::read(profile_restore.join(REGISTRY_FILE))
        .expect("read post-restore registry.llreg");
    assert_eq!(
        reg_bytes_r, reg_bytes_a,
        "post-restore persisted registry.llreg is bit-exact"
    );
}

#[test]
fn construction_mode_places_rotates_and_saves_track_deterministically() {
    if !scratch() {
        return;
    }

    let data_first = TempDir::new("constr-first");
    let first = testkit::run_on(
        Headless::new().keeping(&[625, 675, 740]),
        &LEGO_STUNT_RALLY,
        &route_cli("construction-mode.route", data_first.path()),
        CONSTRUCTION_BUDGET,
    );
    first.assert_exited(0).assert_flips(918);
    assert!(
        !first.log.contains("/NOINTROVIDEO"),
        "construction-mode must run completely unflagged"
    );

    let frame_initial = first.host.frame(625).expect("flip 625 construction grid");
    let frame_placed = first.host.frame(675).expect("flip 675 placed piece");
    let frame_save_ui = first.host.frame(740).expect("flip 740 save track UI");
    for (label, frame) in [
        ("construction initial", frame_initial),
        ("construction piece placed", frame_placed),
        ("construction save track UI", frame_save_ui),
    ] {
        assert_eq!((frame.width, frame.height), (640, 480), "{label} size");
        assert!(!frame.is_uniform(), "{label} frame must be non-black");
    }
    assert_ne!(
        frame_initial.pixels, frame_placed.pixels,
        "rotating and placing track piece must change the 3D Construction Mode view"
    );
    assert_ne!(
        frame_placed.pixels, frame_save_ui.pixels,
        "Save Track opens the top-down thumbnail & track-list save screen"
    );

    let base_a = data_first
        .path()
        .join("profile/C/PROGRAM FILES/LEGO MEDIA/LEGO STUNT RALLY/SAVEDTRACKS");
    let trk_a = std::fs::read(base_a.join("L-CITY1.TRK")).expect("read saved L-CITY1.TRK");
    let tga_a = std::fs::read(base_a.join("IMAGES/L-CITY1.TGA")).expect("read saved L-CITY1.TGA");
    let autosave_a = std::fs::read(base_a.join("AUTOSAVED.TRK")).expect("read saved AUTOSAVED.TRK");
    assert_eq!(trk_a.len(), 65_576, "saved .trk must be 65,576 bytes");
    assert!(
        trk_a.starts_with(b"LEGO MOTO"),
        "saved .trk must start with LEGO MOTO header"
    );
    assert_eq!(
        tga_a.len(),
        307_218,
        "saved .tga thumbnail must be 307,218 B"
    );
    assert_eq!(autosave_a.len(), 65_576, "autosaved .trk must be 65,576 B");
    assert!(autosave_a.starts_with(b"LEGO MOTO"));

    // Side-by-side determinism: second clean run produces identical machine, audio,
    // saved track, TGA thumbnail, and registry bytes.
    let data_second = TempDir::new("constr-second");
    let second = testkit::run_headless(
        &LEGO_STUNT_RALLY,
        &route_cli("construction-mode.route", data_second.path()),
        CONSTRUCTION_BUDGET,
    );
    first.assert_same_machine(&second);
    assert_eq!(
        first.host.audio_blocks, second.host.audio_blocks,
        "construction mode PCM audio must be bit-exact"
    );
    let base_b = data_second
        .path()
        .join("profile/C/PROGRAM FILES/LEGO MEDIA/LEGO STUNT RALLY/SAVEDTRACKS");
    assert_eq!(
        std::fs::read(base_b.join("L-CITY1.TRK")).expect("read trk b"),
        trk_a
    );
    assert_eq!(
        std::fs::read(base_b.join("IMAGES/L-CITY1.TGA")).expect("read tga b"),
        tga_a
    );
    assert_eq!(
        std::fs::read(data_second.path().join("profile").join(REGISTRY_FILE)).expect("read reg b"),
        std::fs::read(data_first.path().join("profile").join(REGISTRY_FILE)).expect("read reg a")
    );
}

const FIRST_LIGHT_PARITY_FLIPS: &[u64] = &[80, 340, 540, 555, 573, 595];
const CONSTRUCTION_PARITY_FLIPS: &[u64] = &[625, 675, 740];
const RACE_PARITY_FLIPS: &[u64] = &[1_600, 2_900, 4_600, 5_020, 5_110];

fn hash_audio_blocks(blocks: &[Vec<i16>]) -> String {
    let mut hasher = hash::Sha256::new();
    for block in blocks {
        hasher.update(&(block.len() as u64).to_le_bytes());
        for &sample in block {
            hasher.update(&sample.to_le_bytes());
        }
    }
    hash::hex(&hasher.finish())
}

fn read_file_sha256(path: &std::path::Path, label: &str) -> String {
    match std::fs::read(path) {
        Ok(bytes) => hash::sha256_hex(&bytes),
        Err(err) => panic!("read {label} ({}): {err}", path.display()),
    }
}

fn format_arch_summary(
    route_name: &str,
    ran: &testkit::Ran,
    kept_flips: &[u64],
    save_hash: &str,
) -> String {
    let mut frame_hashes = Vec::with_capacity(kept_flips.len());
    for &flip in kept_flips {
        let Some(frame) = ran.host.frame(flip) else {
            panic!("{route_name}: flip {flip} kept");
        };
        frame_hashes.push(format!("{flip}:{}", hash::sha256_hex(&frame.pixels)));
    }
    let audio_hash = hash_audio_blocks(&ran.host.audio_blocks);
    format!(
        "ARCH_SUMMARY|{route_name}|{:?}|{}|{}|{}|{}|{}|{}|{}",
        ran.finish.outcome,
        ran.finish.cursor,
        ran.finish.flips,
        ran.finish.declared_millis,
        ran.digest,
        frame_hashes.join(","),
        audio_hash,
        save_hash,
    )
}

fn run_route_arch_summary(route_name: &str, budget: u64, kept_flips: &[u64]) -> String {
    let data_root = TempDir::new(&format!("arch-{route_name}"));
    let ran = testkit::run_on(
        Headless::new().keeping(kept_flips),
        &LEGO_STUNT_RALLY,
        &route_cli(route_name, data_root.path()),
        budget,
    );
    ran.assert_exited(0);
    let save_hash = match route_name {
        "championship-race-1.route" => read_file_sha256(
            &data_root.path().join("profile").join(REGISTRY_FILE),
            "registry.llreg",
        ),
        "construction-mode.route" => {
            let reg = read_file_sha256(
                &data_root.path().join("profile").join(REGISTRY_FILE),
                "registry.llreg",
            );
            let tracks_dir = data_root
                .path()
                .join("profile/C/PROGRAM FILES/LEGO MEDIA/LEGO STUNT RALLY/SAVEDTRACKS");
            let trk = read_file_sha256(&tracks_dir.join("L-CITY1.TRK"), "L-CITY1.TRK");
            let tga = read_file_sha256(&tracks_dir.join("IMAGES/L-CITY1.TGA"), "L-CITY1.TGA");
            let auto = read_file_sha256(&tracks_dir.join("AUTOSAVED.TRK"), "AUTOSAVED.TRK");
            format!("{reg}:{trk}:{tga}:{auto}")
        }
        _ => "none".to_owned(),
    };
    format_arch_summary(route_name, &ran, kept_flips, &save_hash)
}

/// ADR-0009 Layer 2 parity: replaying `first-light.route`,
/// `construction-mode.route`, and full `championship-race-1.route` under
/// `LEGO_LEGACY_ARCH=rust` produces the exact same outcome, cursor, flips,
/// declared milliseconds, `Machine::state_digest()`, mid-run 3D frame SHA-256
/// checkpoints, mixed PCM audio SHA-256, and persisted `registry.llreg` +
/// `SavedTracks\` bytes as the native SIMD/assembly tier (#452).
#[test]
fn first_light_and_championship_race_match_pure_rust_tier_bit_exact() {
    if let Ok(route_name) = std::env::var("LSR_ARCH_PARITY_CHILD") {
        assert!(
            lego_legacy_core::arch::use_rust(),
            "parity child must execute on LEGO_LEGACY_ARCH=rust"
        );
        if !scratch() {
            return;
        }
        let (budget, kept_flips) = match route_name.as_str() {
            "first-light.route" => (FIRST_LIGHT_BUDGET, FIRST_LIGHT_PARITY_FLIPS),
            "construction-mode.route" => (CONSTRUCTION_BUDGET, CONSTRUCTION_PARITY_FLIPS),
            "championship-race-1.route" => (RACE_BUDGET, RACE_PARITY_FLIPS),
            other => panic!("unexpected parity route {other}"),
        };
        println!(
            "\n{}",
            run_route_arch_summary(&route_name, budget, kept_flips)
        );
        return;
    }

    if !scratch() {
        return;
    }
    if lego_legacy_core::arch::use_rust() {
        return;
    }

    let Ok(exe) = std::env::current_exe() else {
        panic!("resolve current test executable path");
    };
    let spawn_rust_child = |route_name: &str| {
        let mut cmd = std::process::Command::new(&exe);
        cmd.args([
            "--exact",
            "first_light_and_championship_race_match_pure_rust_tier_bit_exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("LEGO_LEGACY_ARCH", "rust")
        .env("LSR_ARCH_PARITY_CHILD", route_name)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
        match cmd.spawn() {
            Ok(child) => child,
            Err(err) => panic!("spawn pure-Rust parity child for {route_name}: {err}"),
        }
    };

    let fl_child = spawn_rust_child("first-light.route");
    let cm_child = spawn_rust_child("construction-mode.route");
    let race_child = spawn_rust_child("championship-race-1.route");

    let fl_native = run_route_arch_summary(
        "first-light.route",
        FIRST_LIGHT_BUDGET,
        FIRST_LIGHT_PARITY_FLIPS,
    );
    let cm_native = run_route_arch_summary(
        "construction-mode.route",
        CONSTRUCTION_BUDGET,
        CONSTRUCTION_PARITY_FLIPS,
    );
    let race_native =
        run_route_arch_summary("championship-race-1.route", RACE_BUDGET, RACE_PARITY_FLIPS);

    for (route_name, native_summary, child) in [
        ("first-light.route", fl_native, fl_child),
        ("construction-mode.route", cm_native, cm_child),
        ("championship-race-1.route", race_native, race_child),
    ] {
        let output = match child.wait_with_output() {
            Ok(out) => out,
            Err(err) => panic!("wait for parity child ({route_name}): {err}"),
        };
        assert!(
            output.status.success(),
            "pure-Rust parity child failed for {route_name}:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let rust_summary = stdout
            .lines()
            .find_map(|line| line.find("ARCH_SUMMARY|").map(|idx| &line[idx..]))
            .unwrap_or_else(|| {
                panic!("missing ARCH_SUMMARY line for {route_name} in stdout:\n{stdout}")
            });
        assert_eq!(
            native_summary, rust_summary,
            "native SIMD/asm vs LEGO_LEGACY_ARCH=rust parity mismatch on {route_name}"
        );
    }
}
