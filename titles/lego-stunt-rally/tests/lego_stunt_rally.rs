//! LEGO Stunt Rally, run headless from the player's rip: the launcher finding
//! the original US pressing (`stunt-rally`), its single-file InstallShield 5.0
//! cabinet (`data1.cab`, version `0x0100_0004`, embedded header, no
//! `DATA1.HDR`, 186 valid entries), Joliet `_avi_/` movie paths including
//! space-named files (`out city .avi`), and deterministic cold boot up to the
//! first unimplemented Win32/DirectX wall (#446).
//!
//! Disc tests need the player's own rip under `game-data/`. Without it the
//! disc tests print a skip line and pass, which is a gate that did not run
//! rather than one that held: `LEGO_LEGACY_REQUIRE_DISC=1` turns the skip into
//! a failure.

use lego_legacy_core::cabinet::Cabinet;
use lego_legacy_core::cli::{Cli, Trace};
use lego_legacy_core::machine::Outcome;
use lego_legacy_core::roster::{self, Found};
use lego_legacy_core::title::EntryImage;
use lego_legacy_core::{disc, hash, pe, testkit, Title};
use lego_stunt_rally::LEGO_STUNT_RALLY;

const ROOT: &str = LEGO_STUNT_RALLY.install_dir;
const BOOT_BUDGET: u64 = 50_000_000;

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
fn cold_boot_stops_deterministically_at_the_first_wall() {
    if !scratch() {
        return;
    }
    let cli = Cli {
        trace: Trace::Off,
        ..Cli::default()
    };
    let first = testkit::run_headless(&LEGO_STUNT_RALLY, &cli, BOOT_BUDGET);
    let second = testkit::run_headless(&LEGO_STUNT_RALLY, &cli, BOOT_BUDGET);
    first.assert_same_machine(&second);

    assert_eq!(
        first.finish.outcome,
        Outcome::Wall {
            what: "USER32.dll!CreateDialogParamA is imported and not written yet, called from 0x0041209d"
                .to_owned(),
        }
    );
    assert_eq!(first.finish.cursor, 99_947);
    assert_eq!(first.finish.flips, 0);
    assert_eq!(
        first.digest,
        "58c5322ec725d5fbbe035b365c2283feb374124726651877fb36c35e277247ff"
    );
    first
        .assert_logged("image _msr.exe")
        .assert_logged("base 0x00400000")
        .assert_logged("entry 0x004ffce8")
        .assert_logged("imports 211")
        .assert_logged("installed 184 files")
        .assert_logged("module QMDX.dll base 0x40000000")
        .assert_logged("bound 333 names");
}
