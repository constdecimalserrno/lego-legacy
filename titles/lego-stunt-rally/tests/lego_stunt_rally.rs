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

use lego_legacy_core::cabinet::Cabinet;
use lego_legacy_core::cli::{Cli, Trace};
use lego_legacy_core::host::headless::Headless;
use lego_legacy_core::machine::Machine;
use lego_legacy_core::roster::{self, Found};
use lego_legacy_core::route::Route;
use lego_legacy_core::runlog::RunLog;
use lego_legacy_core::title::EntryImage;
use lego_legacy_core::{disc, hash, pe, testkit, Title};
use lego_stunt_rally::LEGO_STUNT_RALLY;

const ROOT: &str = LEGO_STUNT_RALLY.install_dir;
const FIRST_LIGHT_BUDGET: u64 = 1_500_000_000;
const FIRST_LIGHT_SNAP_FLIP: u64 = 20;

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

fn first_light_cli(data_root: &std::path::Path) -> Cli {
    Cli {
        route: Some(route_path("first-light.route")),
        data_root: Some(data_root.to_path_buf()),
        guest_args: Some("/NOINTROVIDEO".to_owned()),
        trace: Trace::Off,
        ..Cli::default()
    }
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
fn first_light_reaches_main_menu_exits_cleanly_and_matches_replay_and_cold_snapshot() {
    if !scratch() {
        return;
    }

    // 1. Cold run of committed `first-light.route` to Main Menu -> Exit -> Yes -> ExitProcess(0).
    let data_first = TempDir::new("fl-first");
    let first = testkit::run_on(
        Headless::new().keeping(&[0, 5, 20, 44]),
        &LEGO_STUNT_RALLY,
        &first_light_cli(data_first.path()),
        FIRST_LIGHT_BUDGET,
    );
    first
        .assert_exited(0)
        .assert_flips(52)
        .assert_logged("image _msr.exe")
        .assert_logged("base 0x00400000")
        .assert_logged("entry 0x004ffce8")
        .assert_logged("imports 211")
        .assert_logged("installed 184 files")
        .assert_logged("module QMDX.dll base 0x40000000")
        .assert_logged("bound 333 names")
        .assert_logged("guest-args /FROMLAUNCHER /NOINTROVIDEO")
        .assert_logged("load library dsetup.dll")
        .assert_logged("proc address DirectXSetupGetVersion")
        .assert_logged("gdi AddFontResourceA:")
        .assert_logged("dsound created at")
        .assert_logged("dmusic: loaded DLS collection")
        .assert_logged("dmusic: PlaySegment");

    assert_eq!(first.finish.cursor, 1_007_210_736);
    assert_eq!(first.finish.declared_millis, 7_150);
    assert_eq!(
        first.digest,
        "659ed153c0cc54df5ffd6aa9db466e9c7d4a850f58de1c60e846bdfd83c180f9"
    );

    // Non-black distinct rendered Main Menu frames across boot, animation, and Exit dialog.
    let frame_border = first.host.frame(0).expect("flip 0 border kept");
    let frame_menu_early = first.host.frame(5).expect("flip 5 main menu kept");
    let frame_menu_mid = first.host.frame(20).expect("flip 20 main menu kept");
    let frame_exit_dialog = first.host.frame(44).expect("flip 44 exit dialog kept");
    for (label, frame) in [
        ("border", frame_border),
        ("main menu early", frame_menu_early),
        ("main menu mid", frame_menu_mid),
        ("exit dialog", frame_exit_dialog),
    ] {
        assert_eq!((frame.width, frame.height), (640, 480), "{label} size");
        assert!(!frame.is_uniform(), "{label} frame must be non-black");
    }
    assert_ne!(
        frame_border.pixels, frame_menu_mid.pixels,
        "initial border transitions into rendered Main Menu"
    );
    assert_ne!(
        frame_menu_early.pixels, frame_menu_mid.pixels,
        "Main Menu animates across flips (Mr. X help.mvd)"
    );
    assert_ne!(
        frame_menu_mid.pixels, frame_exit_dialog.pixels,
        "clicking top-left Exit opens the EXIT LEGO STUNT RALLY dialog"
    );

    // 2. Replay determinism against a clean second run.
    let data_second = TempDir::new("fl-second");
    let second = testkit::run_headless(
        &LEGO_STUNT_RALLY,
        &first_light_cli(data_second.path()),
        FIRST_LIGHT_BUDGET,
    );
    first.assert_same_machine(&second);

    // 3. Bit-exact LLSNAP v2 cold snapshot/restore parity on Main Menu (flip 20).
    let route = Route::load(&route_path("first-light.route")).expect("load first-light.route");
    let snap_capture_root = TempDir::new("fl-snap-capture");
    let mut host_a = Headless::new();
    let mut machine_a = Machine::new(&LEGO_STUNT_RALLY, &mut host_a).expect("machine");
    machine_a.load_title(&LEGO_STUNT_RALLY).expect("load title");
    machine_a.state.guest_args = "/FROMLAUNCHER /NOINTROVIDEO".to_owned();
    machine_a.route = Some(route.clone());
    machine_a.snapshot_every = Some(FIRST_LIGHT_SNAP_FLIP);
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
    let snap = std::fs::read(
        dir_a
            .path()
            .join(format!("flip-{FIRST_LIGHT_SNAP_FLIP}.snapshot")),
    )
    .expect("read flip-20.snapshot");

    let snap_restore_root = TempDir::new("fl-snap-restore");
    let mut host_b = Headless::new();
    let mut machine_b = Machine::new(&LEGO_STUNT_RALLY, &mut host_b).expect("machine");
    machine_b.load_title(&LEGO_STUNT_RALLY).expect("load title");
    machine_b.route = Some(route);
    machine_b
        .tree
        .set_profile(snap_restore_root.path().join("profile"));
    machine_b
        .restore_v2(&snap)
        .expect("cold restore LLSNAP v2 on Main Menu");
    let mut log_b = RunLog::create("lsr-fl-snap-b", Trace::Off).expect("log");
    let _dir_b = TempDir(log_b.dir().to_path_buf());
    let finish_b = machine_b.run(&mut host_b, &mut log_b, FIRST_LIGHT_BUDGET);
    drop(log_b);

    assert_eq!(finish_b, first.finish, "cold LLSNAP v2 restore finish");
    assert_eq!(
        machine_b.state_digest(),
        first.digest,
        "cold LLSNAP v2 restore digest"
    );
    assert_eq!(
        host_a.audio_blocks.len(),
        host_a.audio_flips.len(),
        "baseline audio blocks/flips match"
    );
    if !host_b.audio_blocks.is_empty() {
        let split = host_a.audio_blocks.len() - host_b.audio_blocks.len();
        let shifted_flips: Vec<u64> = host_b
            .audio_flips
            .iter()
            .map(|&f| f + FIRST_LIGHT_SNAP_FLIP)
            .collect();
        assert_eq!(
            shifted_flips.as_slice(),
            &host_a.audio_flips[split..],
            "post-restore audio block flips align with baseline"
        );
        assert_eq!(
            host_b.audio_blocks.as_slice(),
            &host_a.audio_blocks[split..],
            "mixed PCM audio after LLSNAP v2 restore is bit-exact"
        );
    }
}
