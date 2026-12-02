//! LEGO Island 2, run headless from the player's rip: the launcher finding the
//! original pressing, its Joliet subdirectory InstallShield 6.22 cabinet tree
//! (`LEGO Island 2/data1.hdr`, `data1.cab`, `data2.cab`), Joliet disc sentinel
//! and movie paths, deterministic first-light replay to the animated 3D Main
//! Menu, playable LEGO Island 3D hub + Infomaniac dialogue + `Save00.lgo` save
//! / cold-restart reload + Skate Park (`z01BPK`) half-pipe minigame, custom-DLS
//! DirectMusic zone transitions, Miles SFX / MP3 speech, and `LLSNAP v2` cold
//! snapshot round-trip parity (#427–#432).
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
use lego_legacy_core::machine::{Finish, Machine, Outcome};
use lego_legacy_core::roster::{self, Found};
use lego_legacy_core::route::Route;
use lego_legacy_core::runlog::RunLog;
use lego_legacy_core::title::EntryImage;
use lego_legacy_core::{disc, hash, mpeg1, pe, testkit, Title};

const ROOT: &str = LEGO_ISLAND_2.install_dir;
const FIRST_LIGHT_BUDGET: u64 = 2_000_000_000;
const HUB_BUDGET: u64 = 25_000_000_000;
const RELOAD_BUDGET: u64 = 12_000_000_000;

const PROFILE_DIR_REL: &str = "profile/C/PROGRAM FILES/LEGO MEDIA/LEGO ISLAND 2/_DATA";
const SAVE_LEN: usize = 334_988;
const SAVE_HEADER: &[u8; 4] = b"\x66\x6a\x03\x00";
const HUB_SNAP_FLIP: u64 = 11_150;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("li2-{tag}-{}", std::process::id()));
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

fn pcm_rms_peak(samples: &[i16]) -> (f64, i32) {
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

fn pcm_in_flip_window(host: &Headless, min_flip: u64, max_flip: u64) -> Vec<i16> {
    host.audio_blocks
        .iter()
        .zip(&host.audio_flips)
        .filter(|(_, &flip)| flip >= min_flip && flip <= max_flip)
        .flat_map(|(block, _)| block.iter().copied())
        .collect()
}

struct SnapshotBaseline<'a> {
    finish: &'a Finish,
    digest: &'a str,
    audio_blocks: &'a [Vec<i16>],
    audio_flips: &'a [u64],
}

fn assert_cold_restore_matches(
    tag: &str,
    route: &Route,
    budget: u64,
    snap_flip: u64,
    snap: &[u8],
    expected: &SnapshotBaseline<'_>,
) {
    let data_root = TempDir::new(&format!("{tag}-restore"));
    let mut host_b = Headless::new();
    let mut machine_b = Machine::new(&LEGO_ISLAND_2, &mut host_b).expect("machine");
    machine_b.load_title(&LEGO_ISLAND_2).expect("load title");
    machine_b.route = Some(route.clone());
    machine_b.tree.set_profile(data_root.path().join("b"));
    machine_b.restore_v2(snap).expect("cold restore LLSNAP v2");
    let mut log_b = RunLog::create(&format!("{tag}-b"), Trace::Off).expect("log");
    let _dir_b = TempDir(log_b.dir().to_path_buf());
    let finish_b = machine_b.run(&mut host_b, &mut log_b, budget);
    drop(log_b);

    assert_eq!(&finish_b, expected.finish, "{tag} snap finish");
    assert_eq!(
        machine_b.state_digest(),
        expected.digest,
        "{tag} snap digest"
    );
    assert!(
        !host_b.audio_blocks.is_empty() && host_b.audio_blocks.len() < expected.audio_blocks.len(),
        "{tag}: restored run must mix a non-empty strict suffix of PCM audio"
    );
    assert_eq!(
        expected.audio_blocks.len(),
        expected.audio_flips.len(),
        "{tag}: baseline audio_blocks/audio_flips length match"
    );
    let split = expected.audio_blocks.len() - host_b.audio_blocks.len();
    assert!(
        expected.audio_flips[split] >= snap_flip,
        "{tag}: first post-restore block flip {} precedes snap_flip {snap_flip}",
        expected.audio_flips[split]
    );
    assert!(
        split == 0 || expected.audio_flips[split - 1] <= snap_flip,
        "{tag}: last pre-restore block flip {} exceeds snap_flip {snap_flip}",
        expected.audio_flips[split - 1]
    );
    let shifted_flips: Vec<u64> = host_b.audio_flips.iter().map(|&f| f + snap_flip).collect();
    assert_eq!(
        shifted_flips.as_slice(),
        &expected.audio_flips[split..],
        "{tag}: post-restore audio block flips align with baseline"
    );
    assert_eq!(
        host_b.audio_blocks.as_slice(),
        &expected.audio_blocks[split..],
        "{tag}: mixed PCM audio after LLSNAP v2 restore is bit-exact"
    );
}

fn assert_snapshot_round_trip(
    tag: &str,
    route: &Route,
    budget: u64,
    snap_flip: u64,
    expected: &SnapshotBaseline<'_>,
) {
    let data_root = TempDir::new(&format!("{tag}-capture"));

    let mut host_a = Headless::new();
    let mut machine_a = Machine::new(&LEGO_ISLAND_2, &mut host_a).expect("machine");
    machine_a.load_title(&LEGO_ISLAND_2).expect("load title");
    machine_a.route = Some(route.clone());
    machine_a.snapshot_every = Some(snap_flip);
    machine_a.tree.set_profile(data_root.path().join("a"));
    let mut log_a = RunLog::create(&format!("{tag}-a"), Trace::Off).expect("log");
    let dir_a = TempDir(log_a.dir().to_path_buf());
    let finish_a = machine_a.run(&mut host_a, &mut log_a, budget);
    drop(log_a);
    assert_eq!(&finish_a, expected.finish, "{tag} baseline finish");
    assert_eq!(
        machine_a.state_digest(),
        expected.digest,
        "{tag} baseline digest"
    );
    assert_eq!(
        host_a.audio_blocks.as_slice(),
        expected.audio_blocks,
        "{tag} baseline audio"
    );
    assert_eq!(
        host_a.audio_flips.as_slice(),
        expected.audio_flips,
        "{tag} baseline audio flips"
    );
    let snap = std::fs::read(dir_a.path().join(format!("flip-{snap_flip}.snapshot")))
        .unwrap_or_else(|e| panic!("{tag}: read flip-{snap_flip}.snapshot: {e}"));

    assert_cold_restore_matches(tag, route, budget, snap_flip, &snap, expected);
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
        FIRST_LIGHT_PARITY_FLIPS,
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

fn assert_pcm_healthy(label: &str, samples: &[i16]) {
    assert!(!samples.is_empty(), "{label} produced no PCM samples");
    let (rms, peak) = pcm_rms_peak(samples);
    let clipped = samples
        .iter()
        .filter(|&&s| s == i16::MAX || s == i16::MIN)
        .count();
    assert!(rms > 200.0, "{label} audio too quiet: RMS={rms:.1}");
    assert!(
        peak > 2_000 && peak <= 32_768,
        "{label} audio peak out of range: {peak}"
    );
    assert!(
        clipped * 1000 < samples.len(),
        "{label} excessive clipping: {clipped}/{}",
        samples.len()
    );
}

#[test]
fn first_light_reaches_main_menu_and_exits_cleanly() {
    let Some(ran) = first_light() else {
        return;
    };
    ran.assert_exited(0)
        .assert_flips(2_218)
        .assert_logged("image LEGO Island 2.exe")
        .assert_logged("base 0x00400000")
        .assert_logged("entry 0x00840370")
        .assert_logged("imports 202")
        .assert_logged("installed 3150 files")
        .assert_logged("module mss32.dll base 0x40000000")
        .assert_logged("display mode 640x480x32 refresh 0")
        .assert_logged("dshow D:\\Lego Island 2\\Movies\\LegoSoftware.mpg rendered: 640x480 MPEG-1, 563 frames")
        .assert_logged("dshow D:\\Lego Island 2\\Movies\\SDLogo.mpg rendered: 640x480 MPEG-1, 531 frames")
        .assert_logged("dshow D:\\Lego Island 2\\Movies\\IntroFMV.mpg rendered: 640x480 MPEG-1, 1935 frames")
        .assert_logged("input flip 600 click as key 0x39")
        .assert_logged("dmusic: loaded DLS collection \"Menu.dls\" (10 instruments, 29 waves)")
        .assert_logged("dmusic: PlaySegment \"Menu\"");

    assert_eq!(ran.finish.cursor, 1_423_625_458);
    assert_eq!(ran.finish.declared_millis, 53_397);
    assert_eq!(
        ran.digest,
        "6d61f9fe6fc2a014e5770b7ecd70e652163a3867ff1f370859e36dbac7be56cd"
    );

    // Live mixed MP2 PCM audio during intro FMV playback must be non-silent and non-clipping.
    let fmv_pcm = pcm_in_flip_window(&ran.host, 1, 600);
    assert_pcm_healthy("live FMV mixed", &fmv_pcm);

    // Unmodified guest mss32.dll mixes real PCM .wav menu SFX (UpDown1..4.wav,
    // Select.wav) during interactive menu navigation on flips 2110..2191.
    let menu_peak_rms = ran
        .loudness(2_110, 2_191)
        .into_iter()
        .fold(0.0f64, f64::max);
    assert!(
        menu_peak_rms > 1_000.0,
        "menu WAV SFX should produce non-silent PCM (peak block rms={menu_peak_rms:.2})"
    );

    let fmv = ran.host.frame(260).expect("live FMV flip 260 kept");
    let loading = ran.host.frame(2_050).expect("loading flip 2050 kept");
    let menu = ran.host.frame(2_100).expect("main menu flip 2100 kept");
    let quit_dialog = ran.host.frame(2_142).expect("quit dialog flip 2142 kept");
    for (label, frame) in [
        ("live FMV", fmv),
        ("loading", loading),
        ("main menu", menu),
        ("quit dialog", quit_dialog),
    ] {
        assert_eq!((frame.width, frame.height), (640, 480), "{label} size");
        assert!(!frame.is_uniform(), "{label} frame must be non-black");
    }
    assert_ne!(
        fmv.pixels, menu.pixels,
        "intro FMV transitions to main menu"
    );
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
    assert_eq!(
        first.host.audio_blocks, second.host.audio_blocks,
        "custom-DLS DirectMusic PCM blocks must be bit-exact across replays"
    );
}

#[test]
fn first_light_synthesizes_audible_custom_dls_menu_music() {
    let Some(ran) = first_light() else {
        return;
    };
    let menu_rms = ran.loudness(2_068, 2_150);
    let peak_rms = menu_rms.iter().copied().fold(0.0f64, f64::max);
    let mean_rms = menu_rms.iter().sum::<f64>() / menu_rms.len().max(1) as f64;
    let menu_samples = pcm_in_flip_window(&ran.host, 2_068, 2_149);
    let peak_sample = menu_samples
        .iter()
        .map(|s| i32::from(*s).abs())
        .max()
        .unwrap_or(0);
    let nonzero_samples = menu_samples.iter().filter(|&&s| s != 0).count();
    let zero_crossings = menu_samples
        .as_chunks::<2>()
        .0
        .iter()
        .map(|f| f[0])
        .collect::<Vec<_>>()
        .windows(2)
        .filter(|w| (w[0] < 0 && w[1] > 0) || (w[0] > 0 && w[1] < 0))
        .count();

    assert!(
        !menu_rms.is_empty(),
        "Main Menu flips 2068..2150 must produce mixed PCM blocks"
    );
    assert!(
        peak_rms > 500.0 && mean_rms > 500.0,
        "DirectMusic MENU.DLS synthesis must be clearly audible on Main Menu (peak RMS {peak_rms:.1}, mean RMS {mean_rms:.1})"
    );
    assert!(
        peak_sample > 2_000,
        "DirectMusic MENU.DLS peak sample must be non-trivial ({peak_sample})"
    );
    assert!(
        nonzero_samples > menu_samples.len() / 2,
        "at least half of Main Menu PCM samples must be non-zero ({nonzero_samples}/{})",
        menu_samples.len()
    );
    assert!(
        zero_crossings > 500,
        "DirectMusic MENU.DLS waveform must be musically oscillating, not flat/DC ({zero_crossings} zero crossings)"
    );
}

fn assert_first_light_snapshot(label: &str, snap_flip: u64) {
    let Some(baseline) = first_light() else {
        return;
    };
    let route = Route::load(&route_path("first-light.route")).expect("load route");
    assert_snapshot_round_trip(
        &format!("li2-snap-{label}"),
        &route,
        FIRST_LIGHT_BUDGET,
        snap_flip,
        &SnapshotBaseline {
            finish: &baseline.finish,
            digest: &baseline.digest,
            audio_blocks: &baseline.host.audio_blocks,
            audio_flips: &baseline.host.audio_flips,
        },
    );
}

#[test]
fn options_sound_speech_slider_decodes_mp3_dialogue_deterministically_and_snaps() {
    if !scratch() {
        return;
    }
    // Skip SDLogo + IntroFMV, then navigate MAIN MENU -> OPTIONS -> SOUND ->
    // SPEECH VOLUME, adjust Left to trigger real in-game RIFF-WAV MP3 (0x0055)
    // speech playback (`_Data/sounds/speech/English/LECSIN09.mp3`) through
    // unmodified guest `mss32.dll` + `redist\win32\Mp3dec.asi`, let it stream
    // cleanly, then back out to MAIN MENU -> QUIT -> OK -> ExitProcess(0).
    let route_text = "\
#lego-legacy-route 1
flip 580 key Space down
flip 582 key Space up
flip 600 down left
flip 602 up left
flip 2105 key Down down
flip 2107 key Down up
flip 2115 key Return down
flip 2117 key Return up
flip 2125 key Down down
flip 2127 key Down up
flip 2133 key Down down
flip 2135 key Down up
flip 2143 key Return down
flip 2145 key Return up
flip 2155 key Down down
flip 2157 key Down up
flip 2163 key Down down
flip 2165 key Down up
flip 2173 key Left down
flip 2175 key Left up
flip 2245 key Escape down
flip 2247 key Escape up
flip 2255 key Escape down
flip 2257 key Escape up
flip 2265 key Down down
flip 2267 key Down up
flip 2273 key Down down
flip 2275 key Down up
flip 2281 key Return down
flip 2283 key Return up
flip 2290 key Down down
flip 2292 key Down up
flip 2298 key Return down
flip 2300 key Return up
";
    let route = Route::parse(route_text).expect("parse speech options route");
    let data_root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("li2-speech-mp3-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data_root);

    let mut host1 = Headless::new();
    let mut m1 = Machine::new(&LEGO_ISLAND_2, &mut host1).expect("machine");
    m1.load_title(&LEGO_ISLAND_2).expect("load title");
    m1.route = Some(route.clone());
    m1.tree.set_profile(data_root.join("run1"));
    let mut log1 = RunLog::create("li2-speech-1", Trace::Off).expect("log");
    let dir1 = log1.dir().to_path_buf();
    let finish1 = m1.run(&mut host1, &mut log1, FIRST_LIGHT_BUDGET);
    let digest1 = m1.state_digest();
    drop(log1);
    let log_text = std::fs::read_to_string(dir1.join("log")).expect("read speech run log");
    let _ = std::fs::remove_dir_all(dir1);
    let _ = std::fs::remove_dir_all(&data_root);

    assert_eq!(finish1.outcome, Outcome::Exited { code: 0 });
    assert!(
        log_text.to_ascii_uppercase().contains("MP3DEC.ASI"),
        "expected Mp3dec.asi plugin load in run log"
    );
    assert!(
        log_text.contains("Settings.set, 92 bytes"),
        "changing OPTIONS -> SOUND should persist _data\\Settings.set (92 bytes)"
    );

    // Window after flip 2190 is strictly past the ~400ms menu click and inside
    // active MP3 speech playback (`LECSIN09.mp3` via `Mp3dec.asi`).
    let speech_pcm = pcm_in_flip_window(&host1, 2_190, 2_245);
    let (speech_rms, speech_peak) = pcm_rms_peak(&speech_pcm);
    assert!(
        speech_rms > 3_000.0 && speech_peak > 15_000,
        "MP3 speech via Mp3dec.asi must produce loud non-silent PCM (rms={speech_rms:.2}, peak={speech_peak})"
    );

    // Cold LLSNAP v2 snapshot round-trip right in the middle of MP3 speech
    // streaming (proves both deterministic replay and bit-exact snapshot parity).
    assert_snapshot_round_trip(
        "li2-speech-snap",
        &route,
        FIRST_LIGHT_BUDGET,
        2_195,
        &SnapshotBaseline {
            finish: &finish1,
            digest: &digest1,
            audio_blocks: &host1.audio_blocks,
            audio_flips: &host1.audio_flips,
        },
    );
}

#[test]
fn miles_ds3d_provider_and_midi_dls_paths_mix_cleanly_without_walls() {
    if !scratch() {
        return;
    }

    #[derive(Clone, Copy)]
    enum Arg {
        Imm(u32),
        Mem(u32),
    }

    let emit_call = |c: &mut Vec<u8>, target: u32, args: &[Arg], store_at: Option<u32>| {
        for &arg in args.iter().rev() {
            match arg {
                Arg::Imm(v) => {
                    c.push(0x68);
                    c.extend_from_slice(&v.to_le_bytes());
                }
                Arg::Mem(addr) => {
                    c.extend_from_slice(&[0xff, 0x35]);
                    c.extend_from_slice(&addr.to_le_bytes());
                }
            }
        }
        c.push(0xb8);
        c.extend_from_slice(&target.to_le_bytes());
        c.extend_from_slice(&[0xff, 0xd0]);
        if let Some(addr) = store_at {
            c.push(0xa3);
            c.extend_from_slice(&addr.to_le_bytes());
        }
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

    // Results slots at r:
    // +0: hdig, +4: hmdi, +8: dls_h, +12: dls_file_h, +16: mid_size, +20: mid_buf,
    // +24: xmi_buf, +28: xmi_size, +32: hseq, +36: open3d_ret, +40: h3d_samp,
    // +44: wav_buf, +48: set3d_ret
    let r = data_addr + 512;
    let sleep_addr = m.boundary.bind_named("KERNEL32", "Sleep");
    let exit_addr = m.boundary.bind_named("KERNEL32", "ExitProcess");

    let mut code = Vec::new();
    let (imm, mem) = (Arg::Imm, Arg::Mem);
    emit_call(
        &mut code,
        export(&m, "_AIL_set_redist_directory@4"),
        &[imm(redist_str)],
        None,
    );
    emit_call(&mut code, export(&m, "_AIL_startup@0"), &[], None);
    emit_call(
        &mut code,
        export(&m, "_AIL_waveOutOpen@16"),
        &[imm(r), imm(0), imm(0xffff_ffff), imm(wfx_addr)],
        None,
    );

    // Zone MIDI + DLS path: _AIL_midiOutOpen, _AIL_DLS_open, _AIL_DLS_load_file, _AIL_MIDI_to_XMI.
    emit_call(
        &mut code,
        export(&m, "_AIL_midiOutOpen@12"),
        &[imm(r + 4), imm(0), imm(0xffff_ffff)],
        None,
    );
    emit_call(
        &mut code,
        export(&m, "_AIL_DLS_open@28"),
        &[
            mem(r + 4),
            mem(r),
            imm(0),
            imm(0),
            imm(22_050),
            imm(16),
            imm(2),
        ],
        Some(r + 8),
    );
    emit_call(
        &mut code,
        export(&m, "_AIL_DLS_load_file@12"),
        &[mem(r + 8), imm(dls_str), imm(0)],
        Some(r + 12),
    );
    emit_call(
        &mut code,
        export(&m, "_AIL_file_size@4"),
        &[imm(mid_str)],
        Some(r + 16),
    );
    emit_call(
        &mut code,
        export(&m, "_AIL_file_read@8"),
        &[imm(mid_str), imm(0)],
        Some(r + 20),
    );
    emit_call(
        &mut code,
        export(&m, "_AIL_MIDI_to_XMI@20"),
        &[mem(r + 20), mem(r + 16), imm(r + 24), imm(r + 28), imm(0)],
        None,
    );
    emit_call(
        &mut code,
        export(&m, "_AIL_allocate_sequence_handle@4"),
        &[mem(r + 4)],
        Some(r + 32),
    );
    emit_call(
        &mut code,
        export(&m, "_AIL_init_sequence@12"),
        &[mem(r + 32), mem(r + 24), imm(0)],
        None,
    );
    emit_call(
        &mut code,
        export(&m, "_AIL_start_sequence@4"),
        &[mem(r + 32)],
        None,
    );

    // 3D positional audio via Mssds3ds.m3d ("DirectSound3D Software Emulation", handle 0xd).
    let ds3ds_prov = 0xdu32;
    emit_call(
        &mut code,
        export(&m, "_AIL_open_3D_provider@4"),
        &[imm(ds3ds_prov)],
        Some(r + 36),
    );
    emit_call(
        &mut code,
        export(&m, "_AIL_open_3D_listener@4"),
        &[imm(ds3ds_prov)],
        None,
    );
    emit_call(
        &mut code,
        export(&m, "_AIL_allocate_3D_sample_handle@4"),
        &[imm(ds3ds_prov)],
        Some(r + 40),
    );
    emit_call(
        &mut code,
        export(&m, "_AIL_file_read@8"),
        &[imm(wav_str), imm(0)],
        Some(r + 44),
    );
    emit_call(
        &mut code,
        export(&m, "_AIL_set_3D_sample_file@8"),
        &[mem(r + 40), mem(r + 44)],
        Some(r + 48),
    );
    emit_call(
        &mut code,
        export(&m, "_AIL_set_3D_position@16"),
        &[
            mem(r + 40),
            imm(2.0f32.to_bits()),
            imm(0.0f32.to_bits()),
            imm(1.0f32.to_bits()),
        ],
        None,
    );
    emit_call(
        &mut code,
        export(&m, "_AIL_set_3D_sample_distances@12"),
        &[mem(r + 40), imm(100.0f32.to_bits()), imm(1.0f32.to_bits())],
        None,
    );
    emit_call(
        &mut code,
        export(&m, "_AIL_start_3D_sample@4"),
        &[mem(r + 40)],
        None,
    );

    for _ in 0..20 {
        emit_call(&mut code, sleep_addr, &[imm(25)], None);
    }
    emit_call(&mut code, exit_addr, &[imm(0)], None);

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
        m.arena.read_u32(r + 48).unwrap(),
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

#[test]
fn directmusic_corpus_parses_all_dls_sty_and_sgt_cleanly() {
    if !scratch() {
        return;
    }
    let mut tree = testkit::tree(&LEGO_ISLAND_2);
    let mut dls_count = 0usize;
    let mut sty_count = 0usize;
    let mut sgt_count = 0usize;
    let mut seq_segments = 0usize;
    let mut waltz_segments = 0usize;

    for (path, _, _) in tree.declared_files() {
        let lower = path.to_ascii_lowercase();
        if lower.ends_with(".dls") {
            let bytes = tree.read(&path).expect("read .dls from cabinet");
            let bank = lego_legacy_core::dls::Bank::parse(&bytes)
                .unwrap_or_else(|e| panic!("failed to parse {path}: {e}"));
            assert!(!bank.instruments.is_empty(), "{path} has instruments");
            assert!(!bank.waves.is_empty(), "{path} has waves");
            dls_count += 1;
        } else if lower.ends_with(".sty") {
            let bytes = tree.read(&path).expect("read .sty from cabinet");
            let style = lego_legacy_core::dmusic::parse_style(&bytes)
                .unwrap_or_else(|e| panic!("failed to parse {path}: {e}"));
            assert!(!style.parts.is_empty(), "{path} has parts");
            assert!(!style.patterns.is_empty(), "{path} has patterns");
            sty_count += 1;
        } else if lower.ends_with(".sgt") {
            let bytes = tree.read(&path).expect("read .sgt from cabinet");
            let seg = lego_legacy_core::dmusic::parse_segment(&bytes)
                .unwrap_or_else(|e| panic!("failed to parse {path}: {e}"));
            if !seg.seq_items.is_empty() {
                seq_segments += 1;
            }
            if seg
                .time_sigs
                .iter()
                .any(|ts| ts.time_sig.beats_per_measure == 3 && ts.time_sig.beat == 4)
            {
                waltz_segments += 1;
            }
            sgt_count += 1;
        }
    }

    assert_eq!(dls_count, 31, "all 31 custom .dls soundbanks parsed");
    assert_eq!(sty_count, 229, "all 229 .sty styles parsed");
    assert_eq!(sgt_count, 50, "all 50 .sgt segments parsed");
    assert_eq!(
        seq_segments, 8,
        "all 8 sequence-track .sgt segments (CLSID_DirectMusicSeqTrack) parsed"
    );
    assert_eq!(
        waltz_segments, 2,
        "both 3/4 time-signature .sgt segments (BDanube/BlueDanube) parsed"
    );
    assert!(tree.wall().is_none(), "corpus reads must not raise a wall");
}

#[test]
fn first_light_mid_fmv_snapshot_round_trips_bit_exact() {
    assert_first_light_snapshot("mid-fmv", 250);
}

#[test]
fn first_light_main_menu_snapshot_round_trips_bit_exact() {
    assert_first_light_snapshot("main-menu", 2_100);
}

#[test]
fn all_four_retail_mpg_movies_decode_video_and_mp2_audio() {
    if !scratch() {
        return;
    }
    let mut tree = testkit::tree(&LEGO_ISLAND_2);
    let specs = [
        ("LegoSoftware.mpg", 563usize, 861usize),
        ("SdLogo.mpg", 531, 812),
        ("IntroFmv.mpg", 1_935, 2_962),
        ("outroFmv.mpg", 2_044, 3_129),
    ];

    for (movie, expected_frames, expected_mp2_frames) in specs {
        let path = format!("D:\\LEGO Island 2\\Movies\\{movie}");
        let bytes = tree
            .read(&path)
            .unwrap_or_else(|| panic!("{path} missing from disc"));
        let demuxed = mpeg1::demux(&bytes).unwrap_or_else(|e| panic!("demux {movie}: {e}"));
        assert_eq!((demuxed.width, demuxed.height), (640, 480), "{movie} size");
        assert_eq!((demuxed.fps_num, demuxed.fps_den), (25, 1), "{movie} fps");
        assert_eq!(demuxed.frames(), expected_frames, "{movie} frame count");

        let mut dec = mpeg1::video::Decoder::new();
        let mut pic = mpeg1::Picture::default();
        let mut decoded = 0usize;
        let mut non_black_frames = 0usize;
        while dec
            .step_frame(&demuxed, &mut pic)
            .unwrap_or_else(|e| panic!("decode {movie} frame {decoded}: {e}"))
        {
            if pic.y.iter().any(|&v| v > 32) {
                non_black_frames += 1;
            }
            decoded += 1;
        }
        assert_eq!(decoded, expected_frames, "{movie} decoded display frames");
        assert!(
            non_black_frames > expected_frames / 4,
            "{movie} expected mostly non-black frames, got {non_black_frames}/{decoded}"
        );

        let audio = mpeg1::mp2::decode(&demuxed.audio_es)
            .unwrap_or_else(|e| panic!("mp2 decode {movie}: {e}"));
        assert_eq!(audio.sample_rate, 44_100, "{movie} audio rate");
        assert_eq!(audio.channels, 2, "{movie} stereo");
        assert_eq!(audio.frames, expected_mp2_frames, "{movie} mp2 frames");
        assert_eq!(audio.samples.len(), expected_mp2_frames * 1_152 * 2);
        assert_pcm_healthy(movie, &audio.samples);
    }
}

struct HubRun {
    ran: testkit::Ran,
    save00: Vec<u8>,
    snap_mid_skate_park: Vec<u8>,
}

fn read_save00(data_root: &std::path::Path) -> Vec<u8> {
    let bytes = std::fs::read(data_root.join(PROFILE_DIR_REL).join("SAVE00.LGO"))
        .expect("SAVE00.LGO written to profile");
    assert_eq!(bytes.len(), SAVE_LEN, "Save00.lgo length");
    assert_eq!(&bytes[..4], SAVE_HEADER, "Save00.lgo header magic");
    bytes
}

fn hub_run() -> Option<&'static HubRun> {
    static HUB: std::sync::OnceLock<Option<HubRun>> = std::sync::OnceLock::new();
    HUB.get_or_init(|| {
        if !scratch() {
            return None;
        }
        let data_root = TempDir::new("hub-run");
        let cli = Cli {
            route: Some(route_path("lego-island-hub.route")),
            data_root: Some(data_root.path().to_path_buf()),
            snapshot_every: Some(HUB_SNAP_FLIP),
            trace: Trace::Off,
            ..Cli::default()
        };
        let ran = testkit::run_on(
            Headless::new().keeping(HUB_PARITY_FLIPS),
            &LEGO_ISLAND_2,
            &cli,
            HUB_BUDGET,
        );
        let save00 = read_save00(data_root.path());
        let snap_path = ran.dir.join(format!("flip-{HUB_SNAP_FLIP}.snapshot"));
        let snap_mid_skate_park = std::fs::read(&snap_path)
            .unwrap_or_else(|e| panic!("read {}: {e}", snap_path.display()));
        let _ = std::fs::remove_file(&snap_path);
        Some(HubRun {
            ran,
            save00,
            snap_mid_skate_park,
        })
    })
    .as_ref()
}

#[test]
fn lego_island_hub_plays_hub_saves_and_plays_skate_park_cleanly() {
    let Some(hub) = hub_run() else {
        return;
    };
    let ran = &hub.ran;
    ran.assert_exited(0)
        .assert_flips(13_264)
        .assert_logged("dmusic: loaded DLS collection \"Menu.dls\" (10 instruments, 29 waves)")
        .assert_logged("dmusic: PlaySegment \"Menu\"")
        .assert_logged(
            "dmusic: loaded DLS collection \"LI2 Town Custom.dls\" (17 instruments, 61 waves)",
        )
        .assert_logged("dmusic: PlaySegment \"Lego Town Theme\"")
        .assert_logged("Save00.lgo, 334988 bytes")
        .assert_logged(
            "dmusic: loaded DLS collection \"Skate Park.dls\" (12 instruments, 56 waves)",
        )
        .assert_logged("dmusic: PlaySegment \"Skate Park Theme\"");

    assert_eq!(ran.finish.cursor, 16_294_910_110);
    assert_eq!(ran.finish.declared_millis, 246_280);

    let frames: Vec<_> = [
        (8_600, "LEGO Island 3D hub"),
        (8_675, "Infomaniac dialogue"),
        (8_920, "SAVE slot overlay"),
        (10_615, "Skate Park intro overlay"),
        (11_240, "Skate Park 3D half-pipe"),
    ]
    .into_iter()
    .map(|(flip, label)| {
        let frame = ran
            .host
            .frame(flip)
            .unwrap_or_else(|| panic!("{label} flip {flip} kept"));
        assert_eq!((frame.width, frame.height), (640, 480), "{label} size");
        assert!(!frame.is_uniform(), "{label} must be non-black");
        frame
    })
    .collect();
    assert_ne!(
        frames[0].pixels, frames[1].pixels,
        "Infomaniac dialogue differs from free-roam 3D hub"
    );
    assert_ne!(
        frames[0].pixels, frames[2].pixels,
        "SAVE slot overlay differs from 3D hub"
    );
    assert_ne!(
        frames[0].pixels, frames[4].pixels,
        "Skate Park 3D half-pipe differs from LEGO Island 3D hub"
    );
    assert_ne!(
        frames[3].pixels, frames[4].pixels,
        "Skate Park half-pipe gameplay differs from intro overlay"
    );

    // Non-silent mixed audio (DirectMusic LI2 Town Custom.dls + Infomaniac MP3 speech + Miles SFX).
    let hub_pcm = pcm_in_flip_window(&ran.host, 8_600, 8_950);
    assert_pcm_healthy("LEGO Island 3D hub + dialogue", &hub_pcm);

    // Non-silent mixed audio across zone transition into Skate Park (Skate Park.dls + Miles SFX).
    let skate_pcm = pcm_in_flip_window(&ran.host, 11_060, 11_380);
    assert_pcm_healthy("Skate Park half-pipe", &skate_pcm);
}

#[test]
fn lego_island_hub_replays_deterministically() {
    let Some(first) = hub_run() else {
        return;
    };
    let data_root_b = TempDir::new("hub-replay-b");
    let second = testkit::run_headless(
        &LEGO_ISLAND_2,
        &Cli {
            route: Some(route_path("lego-island-hub.route")),
            data_root: Some(data_root_b.path().to_path_buf()),
            trace: Trace::Off,
            ..Cli::default()
        },
        HUB_BUDGET,
    );
    first.ran.assert_same_machine(&second);
    assert_eq!(
        first.ran.host.audio_blocks, second.host.audio_blocks,
        "playable route mixed PCM audio must be bit-exact across replays"
    );
    assert_eq!(
        first.save00,
        read_save00(data_root_b.path()),
        "persisted Save00.lgo bytes must be deterministic across replays"
    );
}

#[test]
fn lego_island_hub_persists_save_and_reloads_across_cold_restart() {
    let Some(hub) = hub_run() else {
        return;
    };
    let reload_root = TempDir::new("hub-cold-reload");
    let save_dir = reload_root.path().join(PROFILE_DIR_REL);
    std::fs::create_dir_all(&save_dir).expect("create cold-reload profile dir");
    std::fs::write(save_dir.join("SAVE00.LGO"), &hub.save00).expect("seed persisted SAVE00.LGO");

    let reloaded = testkit::run_on(
        Headless::new().keeping(&[2_130, 6_535]),
        &LEGO_ISLAND_2,
        &Cli {
            route: Some(route_path("reload-save.route")),
            data_root: Some(reload_root.path().to_path_buf()),
            trace: Trace::Off,
            ..Cli::default()
        },
        RELOAD_BUDGET,
    );
    reloaded.assert_exited(0).assert_flips(8_435).assert_logged(
        "dmusic: loaded DLS collection \"LI2 Town Custom.dls\" (17 instruments, 61 waves)",
    );
    assert!(
        !reloaded.log.contains("Save00.lgo, asked from"),
        "cold second boot must find persisted Save00.lgo without a missing-file log"
    );

    let load_menu = reloaded
        .host
        .frame(2_130)
        .expect("LOAD GAME flip 2130 kept");
    let hub_loaded = reloaded
        .host
        .frame(6_535)
        .expect("reloaded z02LGI flip 6535 kept");
    for (label, frame) in [
        ("LOAD GAME slot screen", load_menu),
        ("reloaded LEGO Island 3D hub", hub_loaded),
    ] {
        assert_eq!((frame.width, frame.height), (640, 480), "{label} size");
        assert!(!frame.is_uniform(), "{label} must be non-black");
    }
    assert_ne!(
        load_menu.pixels, hub_loaded.pixels,
        "loading Slot 1 transitions from LOAD GAME into saved LEGO Island 3D hub"
    );

    let reloaded_pcm = pcm_in_flip_window(&reloaded.host, 6_480, 6_595);
    assert_pcm_healthy("cold-reloaded LEGO Island 3D hub", &reloaded_pcm);
}

#[test]
fn lego_island_hub_mid_skate_park_snapshot_round_trips_bit_exact() {
    let Some(hub) = hub_run() else {
        return;
    };
    let route = Route::load(&route_path("lego-island-hub.route")).expect("load playable route");
    assert_cold_restore_matches(
        "li2-hub-skate-park",
        &route,
        HUB_BUDGET,
        HUB_SNAP_FLIP,
        &hub.snap_mid_skate_park,
        &SnapshotBaseline {
            finish: &hub.ran.finish,
            digest: &hub.ran.digest,
            audio_blocks: &hub.ran.host.audio_blocks,
            audio_flips: &hub.ran.host.audio_flips,
        },
    );
}

const FIRST_LIGHT_PARITY_FLIPS: &[u64] = &[260, 2_050, 2_100, 2_142];
const HUB_PARITY_FLIPS: &[u64] = &[8_600, 8_675, 8_920, 10_615, 11_240];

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

fn format_arch_summary(
    route_name: &str,
    ran: &testkit::Ran,
    kept_flips: &[u64],
    save_hash: &str,
) -> String {
    let mut frame_hashes = Vec::with_capacity(kept_flips.len());
    for &flip in kept_flips {
        let frame = ran
            .host
            .frame(flip)
            .unwrap_or_else(|| panic!("{route_name}: flip {flip} kept"));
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
        &LEGO_ISLAND_2,
        &Cli {
            route: Some(route_path(route_name)),
            data_root: Some(data_root.path().to_path_buf()),
            trace: Trace::Off,
            ..Cli::default()
        },
        budget,
    );
    ran.assert_exited(0);
    let save_hash = if route_name == "lego-island-hub.route" {
        hash::sha256_hex(&read_save00(data_root.path()))
    } else {
        "none".to_owned()
    };
    format_arch_summary(route_name, &ran, kept_flips, &save_hash)
}

/// ADR-0009 Layer 2 parity: replaying `first-light.route` and
/// `lego-island-hub.route` under `LEGO_LEGACY_ARCH=rust` produces the exact
/// same outcome, cursor, flips, declared milliseconds, `Machine::state_digest()`,
/// rendered 32-bit frames, mixed PCM audio, and `Save00.lgo` bytes as the
/// native SIMD/assembly tier (#434).
#[test]
fn first_light_and_hub_match_pure_rust_tier_bit_exact() {
    if let Ok(route_name) = std::env::var("LI2_ARCH_PARITY_CHILD") {
        assert!(
            lego_legacy_core::arch::use_rust(),
            "parity child must execute on LEGO_LEGACY_ARCH=rust"
        );
        if !scratch() {
            return;
        }
        let (budget, kept_flips) = match route_name.as_str() {
            "first-light.route" => (FIRST_LIGHT_BUDGET, FIRST_LIGHT_PARITY_FLIPS),
            "lego-island-hub.route" => (HUB_BUDGET, HUB_PARITY_FLIPS),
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
            "first_light_and_hub_match_pure_rust_tier_bit_exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("LEGO_LEGACY_ARCH", "rust")
        .env("LI2_ARCH_PARITY_CHILD", route_name)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
        match cmd.spawn() {
            Ok(child) => child,
            Err(err) => panic!("spawn pure-Rust parity child for {route_name}: {err}"),
        }
    };
    let fl_child = spawn_rust_child("first-light.route");
    let hub_child = spawn_rust_child("lego-island-hub.route");

    let Some(fl_baseline) = first_light() else {
        panic!("disc already verified by scratch()");
    };
    let fl_native = format_arch_summary(
        "first-light.route",
        fl_baseline,
        FIRST_LIGHT_PARITY_FLIPS,
        "none",
    );
    let Some(hub_baseline) = hub_run() else {
        panic!("disc already verified by scratch()");
    };
    let hub_native = format_arch_summary(
        "lego-island-hub.route",
        &hub_baseline.ran,
        HUB_PARITY_FLIPS,
        &hash::sha256_hex(&hub_baseline.save00),
    );

    for (route_name, native_summary, child) in [
        ("first-light.route", fl_native, fl_child),
        ("lego-island-hub.route", hub_native, hub_child),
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
