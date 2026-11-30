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
use lego_legacy_core::host::headless::Headless;
use lego_legacy_core::machine::Machine;
use lego_legacy_core::roster::{self, Found};
use lego_legacy_core::route::Route;
use lego_legacy_core::runlog::RunLog;
use lego_legacy_core::title::EntryImage;
use lego_legacy_core::{disc, hash, pe, testkit, Title};

const ROOT: &str = LEGO_ISLAND_2.install_dir;
const FIRST_LIGHT_BUDGET: u64 = 2_000_000_000;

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

    assert_eq!(ran.finish.cursor, 1_426_406_923);
    assert_eq!(ran.finish.declared_millis, 29_497);
    assert_eq!(
        ran.digest,
        "2fc7ead9596b60feb395f51ab040d499354809e609da01598309430927add952"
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
