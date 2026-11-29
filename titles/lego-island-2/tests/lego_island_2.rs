//! LEGO Island 2, run headless from the player's rip: the launcher finding the
//! original pressing, its Joliet subdirectory InstallShield 6.22 cabinet tree
//! (`LEGO Island 2/data1.hdr`, `data1.cab`, `data2.cab`), Joliet disc sentinel
//! and movie paths, and deterministic cold boot up to the first unimplemented
//! Win32/DirectX wall (#427).
//!
//! Disc tests need the player's own rip under `game-data/`. Without it the
//! disc tests print a skip line and pass, which is a gate that did not run
//! rather than one that held: `LEGO_LEGACY_REQUIRE_DISC=1` turns the skip into
//! a failure.

use lego_island_2::LEGO_ISLAND_2;
use lego_legacy_core::cli::{Cli, Trace};
use lego_legacy_core::machine::Outcome;
use lego_legacy_core::roster::{self, Found};
use lego_legacy_core::title::EntryImage;
use lego_legacy_core::{disc, hash, pe, testkit, Title};

const ROOT: &str = LEGO_ISLAND_2.install_dir;
const BOOT_BUDGET: u64 = 50_000_000;

/// Keep run directories out of the checkout.
fn runs() {
    std::env::set_var("LEGO_LEGACY_RUNS", env!("CARGO_TARGET_TMPDIR"));
}

/// Point the run at the checkout's rips and keep run directories out of it.
fn scratch() -> bool {
    runs();
    testkit::rips(&LEGO_ISLAND_2.image)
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
fn cold_boot_stops_deterministically_at_the_first_wall() {
    if !scratch() {
        return;
    }
    let cli = Cli {
        trace: Trace::Off,
        ..Cli::default()
    };
    let first = testkit::run_headless(&LEGO_ISLAND_2, &cli, BOOT_BUDGET);
    let second = testkit::run_headless(&LEGO_ISLAND_2, &cli, BOOT_BUDGET);
    first.assert_same_machine(&second);

    assert_eq!(
        first.finish.outcome,
        Outcome::Wall {
            what: "KERNEL32.dll!GetWindowsDirectoryA is imported and not written yet, called from 0x40001d12".to_owned(),
        }
    );
    assert_eq!(first.finish.cursor, 14_352);
    assert_eq!(first.finish.flips, 0);
    assert_eq!(
        first.digest,
        "5876729df0b29ead4e2223a3fd3422fbc59d1d8696242958e9ec0cf68801a938"
    );
    first
        .assert_logged("image LEGO Island 2.exe")
        .assert_logged("base 0x00400000")
        .assert_logged("entry 0x00840370")
        .assert_logged("imports 202")
        .assert_logged("installed 3150 files")
        .assert_logged("module mss32.dll base 0x40000000");
}
