//! LEGO Stunt Rally audio, unmodified guest `QMDX.dll` DirectSound, and
//! DirectMusic (`.sgp`/`.dlp`) real-disc corpus and live playback tests (#448).
//!
//! Disc tests need the player's own rip under `game-data/`. Without it they
//! skip cleanly; `LEGO_LEGACY_REQUIRE_DISC=1` turns a skip into a failure.

use std::collections::BTreeMap;
use std::path::PathBuf;

use lego_legacy_core::cli::{Cli, Trace};
use lego_legacy_core::dls::Bank;
use lego_legacy_core::dmusic::{parse_segment, render_measure, Segment};
use lego_legacy_core::host::headless::Headless;
use lego_legacy_core::inflate::inflate;
use lego_legacy_core::machine::Machine;
use lego_legacy_core::route::Route;
use lego_legacy_core::runlog::RunLog;
use lego_legacy_core::snap::{Reader, Snap, Visitor, Writer};
use lego_legacy_core::testkit;
use lego_stunt_rally::LEGO_STUNT_RALLY;

const ROOT: &str = LEGO_STUNT_RALLY.install_dir;
const FIRST_LIGHT_BUDGET: u64 = 1_500_000_000;
const FIRST_LIGHT_SNAP_FLIP: u64 = 570;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("lsr-audio-{tag}-{}", std::process::id()));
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

fn runs() {
    std::env::set_var("LEGO_LEGACY_RUNS", env!("CARGO_TARGET_TMPDIR"));
}

fn scratch() -> bool {
    runs();
    testkit::rips(&LEGO_STUNT_RALLY.image)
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
        trace: Trace::Off,
        ..Cli::default()
    }
}

struct RfdEntry {
    name: String,
    flags: u32,
    stored_size: usize,
    rfd_offset: usize,
}

fn parse_rfh(rfh: &[u8]) -> Vec<RfdEntry> {
    let mut out = Vec::new();
    let mut at = 0usize;
    while at + 20 <= rfh.len() {
        let name_len = u32::from_le_bytes(
            rfh[at..at + 4]
                .try_into()
                .expect("4-byte RFH name_len slice"),
        ) as usize;
        let flags = u32::from_le_bytes(
            rfh[at + 8..at + 12]
                .try_into()
                .expect("4-byte RFH flags slice"),
        );
        let stored_size = u32::from_le_bytes(
            rfh[at + 12..at + 16]
                .try_into()
                .expect("4-byte RFH stored_size slice"),
        ) as usize;
        let rfd_offset = u32::from_le_bytes(
            rfh[at + 16..at + 20]
                .try_into()
                .expect("4-byte RFH rfd_offset slice"),
        ) as usize;
        at += 20;
        if at + name_len > rfh.len() {
            break;
        }
        let name = String::from_utf8_lossy(&rfh[at..at + name_len])
            .trim_end_matches('\0')
            .to_owned();
        at += name_len;
        out.push(RfdEntry {
            name,
            flags,
            stored_size,
            rfd_offset,
        });
    }
    out
}

fn extract_rfd(rfd: &[u8], entry: &RfdEntry) -> Vec<u8> {
    let end = entry
        .rfd_offset
        .checked_add(entry.stored_size)
        .expect("RFD entry bounds overflow");
    let raw = &rfd[entry.rfd_offset..end];
    match entry.flags {
        0 => raw.to_vec(),
        2 => {
            assert!(
                raw.len() >= 6,
                "compressed RFD entry {} too short ({} bytes)",
                entry.name,
                raw.len()
            );
            let expected_len = u32::from_le_bytes(
                raw[0..4]
                    .try_into()
                    .expect("4-byte RFD uncompressed_len slice"),
            ) as usize;
            // RFD flags==2 stores a 4-byte uncompressed length followed by a
            // standard 2-byte zlib header (0x78 0xDA) and raw DEFLATE payload.
            let out = inflate(&raw[6..])
                .unwrap_or_else(|e| panic!("inflate RFD entry {} failed: {e}", entry.name));
            assert_eq!(
                out.len(),
                expected_len,
                "decompressed size mismatch for {}",
                entry.name
            );
            out
        }
        other => panic!("unexpected RFD flags {other} for {}", entry.name),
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

#[test]
fn art0001_corpus_parses_all_eleven_sgp_segments_and_both_dlp_soundbanks() {
    if !scratch() {
        return;
    }

    let mut tree = testkit::tree(&LEGO_STUNT_RALLY);
    let rfh = tree
        .read(&format!("{ROOT}\\res\\ART0001.RFH"))
        .expect("res\\ART0001.RFH unpacks from data1.cab");
    let rfd = tree
        .read(&format!("{ROOT}\\res\\ART0001.RFD"))
        .expect("res\\ART0001.RFD unpacks from data1.cab");
    let entries = parse_rfh(&rfh);
    assert!(!entries.is_empty(), "ART0001.RFH must contain entries");

    let mut sgp_curves = BTreeMap::<String, usize>::new();
    let mut dlp_banks = BTreeMap::<String, (usize, usize)>::new();
    let mut total_curves = 0usize;
    let mut total_seq_items = 0usize;

    for entry in &entries {
        let lower = entry.name.to_ascii_lowercase();
        if lower.ends_with(".dlp") {
            let bytes = extract_rfd(&rfd, entry);
            let bank = Bank::parse(&bytes)
                .unwrap_or_else(|e| panic!("failed to parse DLS bank {}: {e}", entry.name));
            assert!(
                !bank.instruments.is_empty() && !bank.waves.is_empty(),
                "{} must carry instruments and waves",
                entry.name
            );
            let base = lower
                .rsplit(['\\', '/'])
                .next()
                .unwrap_or(&lower)
                .to_owned();
            dlp_banks.insert(base, (bank.instruments.len(), bank.waves.len()));
        } else if lower.ends_with(".sgp") {
            let bytes = extract_rfd(&rfd, entry);
            let mut seg = parse_segment(&bytes).unwrap_or_else(|e| {
                panic!("failed to parse DirectMusic segment {}: {e}", entry.name)
            });
            assert!(seg.length > 0, "{} length > 0", entry.name);
            assert!(!seg.seq_items.is_empty(), "{} has seq_items", entry.name);
            assert!(!seg.seq_curves.is_empty(), "{} has seq_curves", entry.name);
            assert!(!seg.bands.is_empty(), "{} has band events", entry.name);
            assert!(!seg.tempos.is_empty(), "{} has tempo events", entry.name);

            // Deterministic measure rendering emits MIDI events (bands + curves + notes).
            let mut transpose = [0i16; 16];
            let mut events = Vec::new();
            render_measure(&seg, 0, 3072, 0, &mut transpose, |_| None, &mut events);
            assert!(
                !events.is_empty(),
                "{} measure 0 must emit MIDI events",
                entry.name
            );

            let base = lower
                .rsplit(['\\', '/'])
                .next()
                .unwrap_or(&lower)
                .to_owned();
            if base == "iceslow.sgp" || base == "mrx2.sgp" {
                let mut w = Writer::new();
                seg.snap(&mut w);
                let mut restored = Segment::default();
                let mut r = Reader::new(&w.out);
                restored.snap(&mut r);
                assert!(!r.failed(), "{base} LLSNAP v2 restore failed");
                assert_eq!(r.remaining(), 0, "{base} LLSNAP v2 trailing bytes");
                assert_eq!(restored, seg, "{base} LLSNAP v2 round-trip parity");
            }

            total_curves += seg.seq_curves.len();
            total_seq_items += seg.seq_items.len();
            sgp_curves.insert(base, seg.seq_curves.len());
        }
    }

    assert_eq!(sgp_curves.len(), 11, "all 11 .sgp segments parsed");
    assert_eq!(dlp_banks.len(), 2, "both .dlp soundbanks parsed");
    assert_eq!(dlp_banks.get("moto.dlp"), Some(&(62, 62)));
    assert_eq!(dlp_banks.get("yello.dlp"), Some(&(7, 7)));
    assert_eq!(
        sgp_curves.get("iceslow.sgp"),
        Some(&3_637),
        "iceslow.sgp curve count"
    );
    assert_eq!(
        sgp_curves.get("mrx2.sgp"),
        Some(&793),
        "mrx2.sgp curve count"
    );
    assert_eq!(
        sgp_curves.get("frontend.sgp"),
        Some(&35),
        "frontend.sgp curve count"
    );
    assert_eq!(total_curves, 7_006, "total seqt.curl curves across 11 .sgp");
    assert!(total_seq_items > 7_000, "total seq_items={total_seq_items}");
    assert!(tree.wall().is_none(), "clean cabinet reads must not wall");
}

#[test]
fn first_light_mixes_audible_qmdx_directsound_and_directmusic_with_replay_and_snapshot_parity() {
    if !scratch() {
        return;
    }

    // 1. Mid-run inspection at flip 570 (animated Main Menu on unflagged first-light.route,
    //    after legospin.avi -> splash -> intro.avi and before exit teardown):
    //    proves unmodified guest QMDX.dll initialized DirectSound cleanly (no waveOut
    //    fallback, live primary + secondary DirectSound buffers) and DirectMusic
    //    loaded moto.dlp and is actively playing frontend.sgp with seqt.curl curves.
    let route = Route::load(&route_path("first-light.route")).expect("load first-light.route");
    let mid_root = TempDir::new("mid-menu");
    let mut mid_host = Headless::new();
    let mut mid_machine = Machine::new(&LEGO_STUNT_RALLY, &mut mid_host).expect("machine");
    mid_machine
        .load_title(&LEGO_STUNT_RALLY)
        .expect("load title");
    mid_machine.route = Some(route.clone());
    mid_machine
        .tree
        .set_profile(mid_root.path().join("profile"));
    let mut mid_log = RunLog::create("lsr-audio-mid", Trace::Off).expect("log");
    let mid_log_dir = TempDir(mid_log.dir().to_path_buf());
    while mid_machine.flips() < FIRST_LIGHT_SNAP_FLIP {
        if mid_machine.tick(&mut mid_host, &mut mid_log).is_some() {
            break;
        }
    }
    drop(mid_log);
    assert_eq!(
        mid_machine.flips(),
        FIRST_LIGHT_SNAP_FLIP,
        "reached Main Menu flip {FIRST_LIGHT_SNAP_FLIP}"
    );
    assert!(
        mid_machine.state.sound.buffer_count() >= 2,
        "QMDX.dll must hold live DirectSound primary + secondary buffers on Main Menu (got {})",
        mid_machine.state.sound.buffer_count()
    );
    assert!(
        mid_machine.state.dmusic.playing.is_some(),
        "DirectMusic frontend.sgp must be playing on Main Menu"
    );
    assert!(
        mid_machine.state.dmusic.active_collection.is_some(),
        "DirectMusic moto.dlp collection must be active on Main Menu"
    );
    let active_seg_id = mid_machine
        .state
        .dmusic
        .playing
        .as_ref()
        .expect("playing segment")
        .seg_id;
    let active_seg = mid_machine
        .state
        .dmusic
        .segments
        .get(&active_seg_id)
        .expect("active segment entry");
    assert_eq!(
        active_seg.seq_curves.len(),
        35,
        "live frontend.sgp carries all 35 parsed seqt.curl curves"
    );
    let mid_log_text =
        std::fs::read_to_string(mid_log_dir.path().join("log")).expect("read mid run log");
    assert!(
        mid_log_text.contains("dsound created at"),
        "QMDX.dll initialized DirectSound"
    );
    assert!(
        mid_log_text.contains("dsound primary format 22050 Hz, 2 channels, 16 bits"),
        "QMDX.dll configured DirectSound primary buffer format"
    );
    assert!(
        !mid_log_text.contains("/NOINTROVIDEO"),
        "first-light must run completely unflagged without /NOINTROVIDEO"
    );
    assert!(
        !mid_log_text.contains("waveOutOpen"),
        "QMDX.dll must not fall back to waveOut"
    );
    assert!(
        mid_log_text.contains("dmusic: loaded DLS collection \"\" (62 instruments, 62 waves)"),
        "DirectMusic loaded moto.dlp from RAM"
    );
    assert!(
        mid_log_text.contains("dmusic: PlaySegment \"frontend\""),
        "DirectMusic started frontend.sgp"
    );

    // 2. Full unflagged cold run of first-light.route: verify audible DirectMusic menu music
    //    (flips 555..=574) AND audible QMDX.dll DirectSound UI click SFX on Exit & Confirm clicks
    //    (flips 575..=605).
    let data_first = TempDir::new("fl-first");
    let first = testkit::run_headless(
        &LEGO_STUNT_RALLY,
        &first_light_cli(data_first.path()),
        FIRST_LIGHT_BUDGET,
    );
    first.assert_exited(0).assert_flips(605);
    assert!(
        !first.log.contains("/NOINTROVIDEO"),
        "first-light must run completely unflagged without /NOINTROVIDEO"
    );
    assert!(
        !first.log.contains("waveOutOpen"),
        "QMDX.dll must not fall back to waveOut"
    );
    assert!(
        !first.host.audio_blocks.is_empty(),
        "first-light.route must mix stereo PCM blocks"
    );

    let music_pcm = pcm_in_flip_window(&first.host, 555, 574);
    let (music_rms, music_peak) = pcm_rms_peak(&music_pcm);
    assert!(
        music_rms > 40.0 && music_peak > 800,
        "DirectMusic moto.dlp + frontend.sgp must be audible on Main Menu (rms={music_rms:.2}, peak={music_peak})"
    );

    let exit_sfx_pcm = pcm_in_flip_window(&first.host, 575, 596);
    let (exit_rms, exit_peak) = pcm_rms_peak(&exit_sfx_pcm);
    assert!(
        exit_rms > 500.0 && exit_peak > 5_000,
        "QMDX.dll DirectSound Exit-button SFX must be audible (rms={exit_rms:.2}, peak={exit_peak})"
    );

    let confirm_sfx_pcm = pcm_in_flip_window(&first.host, 597, 605);
    let (confirm_rms, confirm_peak) = pcm_rms_peak(&confirm_sfx_pcm);
    assert!(
        confirm_rms > 100.0 && confirm_peak > 8_000,
        "QMDX.dll DirectSound Exit-confirm SFX must be audible (rms={confirm_rms:.2}, peak={confirm_peak})"
    );

    let all_pcm: Vec<i16> = first.host.audio_blocks.iter().flatten().copied().collect();
    let (all_rms, all_peak) = pcm_rms_peak(&all_pcm);
    let clipped = all_pcm
        .iter()
        .filter(|&&s| s == i16::MAX || s == i16::MIN)
        .count();
    assert!(
        all_rms > 150.0 && all_peak > 8_000,
        "full first-light.route PCM must be audible (rms={all_rms:.2}, peak={all_peak})"
    );
    assert!(
        clipped * 1000 < all_pcm.len(),
        "excessive PCM clipping: {clipped}/{}",
        all_pcm.len()
    );

    // 3. Bit-exact PCM audio replay determinism across an independent second run.
    let data_second = TempDir::new("fl-second");
    let second = testkit::run_headless(
        &LEGO_STUNT_RALLY,
        &first_light_cli(data_second.path()),
        FIRST_LIGHT_BUDGET,
    );
    first.assert_same_machine(&second);
    assert_eq!(
        first.host.audio_blocks, second.host.audio_blocks,
        "mixed QMDX DirectSound + DirectMusic PCM blocks must be bit-exact across replays"
    );
    assert_eq!(
        first.host.audio_flips, second.host.audio_flips,
        "audio block flip schedule must be bit-exact across replays"
    );

    // 4. Bit-exact LLSNAP v2 cold snapshot/restore parity at Main Menu flip 570 including PCM audio.
    let snap_capture_root = TempDir::new("snap-capture");
    let mut host_a = Headless::new();
    let mut machine_a = Machine::new(&LEGO_STUNT_RALLY, &mut host_a).expect("machine");
    machine_a.load_title(&LEGO_STUNT_RALLY).expect("load title");
    machine_a.route = Some(route.clone());
    machine_a.snapshot_every = Some(FIRST_LIGHT_SNAP_FLIP);
    machine_a
        .tree
        .set_profile(snap_capture_root.path().join("profile"));
    let mut log_a = RunLog::create("lsr-audio-snap-a", Trace::Off).expect("log");
    let dir_a = TempDir(log_a.dir().to_path_buf());
    let finish_a = machine_a.run(&mut host_a, &mut log_a, FIRST_LIGHT_BUDGET);
    drop(log_a);
    assert_eq!(finish_a, first.finish);
    assert_eq!(machine_a.state_digest(), first.digest);
    assert_eq!(host_a.audio_blocks, first.host.audio_blocks);
    assert_eq!(host_a.audio_flips, first.host.audio_flips);

    let snap = std::fs::read(
        dir_a
            .path()
            .join(format!("flip-{FIRST_LIGHT_SNAP_FLIP}.snapshot")),
    )
    .expect("read flip-570.snapshot");

    let snap_restore_root = TempDir::new("snap-restore");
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
    let mut log_b = RunLog::create("lsr-audio-snap-b", Trace::Off).expect("log");
    let _dir_b = TempDir(log_b.dir().to_path_buf());
    let finish_b = machine_b.run(&mut host_b, &mut log_b, FIRST_LIGHT_BUDGET);
    drop(log_b);

    assert_eq!(finish_b, first.finish, "cold restore finish matches");
    assert_eq!(
        machine_b.state_digest(),
        first.digest,
        "cold restore digest matches"
    );
    assert!(
        !host_b.audio_blocks.is_empty() && host_b.audio_blocks.len() < host_a.audio_blocks.len(),
        "cold restore must mix a non-empty strict suffix of PCM audio ({} / {})",
        host_b.audio_blocks.len(),
        host_a.audio_blocks.len()
    );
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
        "mixed QMDX DirectSound + DirectMusic PCM after LLSNAP v2 restore is bit-exact"
    );
}
