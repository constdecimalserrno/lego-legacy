//! Tier 3 seeded deterministic fault-injection simulation suite for
//! `core::control` (`PROG-007`, `PROG-012`, `PROG-019`, `PROG-075`, issue #475).
//!
//! Pure-`std` + `lego-legacy-core` only; zero external crates and zero
//! `.unwrap()`, `.expect()`, or panicking indexing (`RULE-025`).
//!
//! Environment controls:
//! - `LEGO_CORE_SIM_SEED`: decimal or `0x`-prefixed hex `u64` to replay 1 exact
//!   seed.
//! - `LEGO_CORE_SIM_SEEDS`: number of deterministic seeds to run when
//!   `LEGO_CORE_SIM_SEED` is unset (default: `25`).

use lego_legacy_core::cli::Trace;
use lego_legacy_core::clock::FlipCost;
use lego_legacy_core::control::bus::{
    AgentStatePatch, AudioBlock, Command, ControlBus, ControlConfig, ExecMode, InputOwner,
    ResponseData, AUDIO_RING_CAPACITY, MAX_PACE, MIN_PACE,
};
use lego_legacy_core::control::cursor::CursorModel;
use lego_legacy_core::control::host::ControlHost;
use lego_legacy_core::control::inspect::{InspectQuery, InspectReply, MemFmt};
use lego_legacy_core::control::snapshot::{SnapshotOp, SnapshotReply};
use lego_legacy_core::control::timeline::Action;
use lego_legacy_core::control::ws;
use lego_legacy_core::guest::GuestMem;
use lego_legacy_core::host::headless::Headless;
use lego_legacy_core::host::{Button, Cursor, FlipMeta, Frame, Host, HostError, Input, Mapping};
use lego_legacy_core::machine::{Machine, Outcome};
use lego_legacy_core::route::Route;
use lego_legacy_core::runlog::RunLog;
use lego_legacy_core::sound::BLOCK_FRAMES;
use lego_legacy_core::stub;
use lego_legacy_core::title::{MouseMode, TitleGuide};
use lego_legacy_core::Title;
use std::collections::VecDeque;
use std::env;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Once};
use std::thread;
use std::time::{Duration, Instant};

/// Default PR seed count (`< 2s` under `--release`).
const DEFAULT_SIM_SEEDS: usize = 25;
/// Deterministic base seed used to derive multi-seed schedules.
const SCHEDULE_BASE_SEED: u64 = 0x4C45_474F_4354_524C;
/// Primary seed for deterministic bit-exact replay verification.
const REPLAY_CHECK_SEED: u64 = 0xC0DE_5EED_4750_0001;
/// Secondary distinct seed for non-degeneracy verification.
const REPLAY_ALT_SEED: u64 = 0x1000_0574_DEE5_ED0C;

/// SplitMix64 Weyl increment constant.
const SPLITMIX_GAMMA: u64 = 0x9E37_79B9_7F4A_7C15;
/// SplitMix64 first avalanche multiplier.
const SPLITMIX_MUL_1: u64 = 0xBF58_476D_1CE4_E5B9;
/// SplitMix64 second avalanche multiplier.
const SPLITMIX_MUL_2: u64 = 0x94D0_49BB_1331_11EB;

/// 64-bit FNV-1a offset basis.
const FNV1A_OFFSET_BASIS: u64 = 0xCBF2_9CE4_8422_2325;
/// 64-bit FNV-1a prime.
const FNV1A_PRIME: u64 = 0x0100_0000_01B3;

/// Generous instruction budget for multi-flip stub runs.
const STUB_BUDGET: u64 = 2_000_000;
/// Bounded timeout for control-plane waits so regressions fail fast instead of hanging.
const WAIT_TIMEOUT: Duration = Duration::from_secs(5);
/// DirectInput scancode held during pre-abort routes in Scenario B (`A`).
const ROUTE_HELD_KEY_A: u32 = 0x1e;
/// DirectInput scancode used exclusively as post-abort sentinel (`Z`) — must never fire.
const ABORTED_SENTINEL_KEY_Z: u32 = 0x2c;
/// DirectInput scancode used for `ClearQueue` mid-hold verification (`W`).
const CLEAR_HOLD_KEY_W: u32 = 0x11;
/// DirectInput scancode injected as stray human input while `owner == Agent` (`X`).
const STRAY_HUMAN_KEY_X: u32 = 0x2d;
/// DirectInput scancode injected as balanced human input under `Human`/`Shared` (`S`).
const BALANCED_HUMAN_KEY_S: u32 = 0x1f;

/// Resolution shared by all 4 `MouseMode` simulation title fixtures.
const SIM_RESOLUTION: (u32, u32) = (640, 480);
/// Declared refresh rate (`20 Hz` = `50 ms` per flip > `46.44 ms` per audio block).
const SIM_REFRESH_HZ: u64 = 20;
/// Declared flip duration in milliseconds matching [`SIM_REFRESH_HZ`].
const SIM_FLIP_MILLIS: u64 = 1_000 / SIM_REFRESH_HZ;
/// Number of flips in Scenario C's cursor kinematics & overlay parity loop.
const CURSOR_SIM_FLIPS: u64 = 12;
/// Scenario B stub flip count with ample headroom for fault bursts, rewinds, and calm phase.
const SCENARIO_B_TOTAL_FLIPS: u32 = 160;

static INIT_RUNS_ROOT: Once = Once::new();

/// Redirect `RunLog::create` into `CARGO_TARGET_TMPDIR` so simulation runs never
/// create a stray `runs/` directory in the workspace (`RULE-044`, `PROG-015`).
fn ensure_runs_root() {
    INIT_RUNS_ROOT.call_once(|| {
        let runs = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("control-sim-runs");
        env::set_var("LEGO_LEGACY_RUNS", runs);
    });
}

/// RAII cleanup guard owning a temporary [`RunLog`] so its file handle closes
/// before removing its directory on drop (Windows-safe, `RULE-044`).
struct RunLogGuard {
    log: Option<RunLog>,
    dir: PathBuf,
}

impl RunLogGuard {
    fn create(name: &str) -> Result<Self, String> {
        let log =
            RunLog::create(name, Trace::Off).map_err(|e| format!("create runlog `{name}`: {e}"))?;
        let dir = log.dir().to_path_buf();
        Ok(Self {
            log: Some(log),
            dir,
        })
    }

    fn log_mut(&mut self) -> Result<&mut RunLog, String> {
        self.log
            .as_mut()
            .ok_or_else(|| "runlog already dropped".to_owned())
    }
}

impl Drop for RunLogGuard {
    fn drop(&mut self) {
        drop(self.log.take());
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Guard that force-closes a `ControlBus` if a driver thread returns early or
/// unwinds so `Machine::run` never stays paused waiting for a dead client.
struct CloseOnDrop {
    bus: ControlBus,
    armed: bool,
}

impl CloseOnDrop {
    const fn new(bus: ControlBus) -> Self {
        Self { bus, armed: true }
    }

    const fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        if self.armed || thread::panicking() {
            let _ = self.bus.dispatch(Command::Close { force: true });
        }
    }
}

// ---------------------------------------------------------------------------
// 4 MouseMode Title Fixtures
// ---------------------------------------------------------------------------

const TITLE_ABSOLUTE_KEPT: Title = Title {
    key: "sim-abs-kept",
    name: "Sim AbsoluteKept",
    flip_cost: FlipCost::Refresh(SIM_REFRESH_HZ),
    pointer_speed: (1.0, 1.0),
    guide: TitleGuide {
        resolution: SIM_RESOLUTION,
        mouse_mode: MouseMode::AbsoluteKept,
        ..TitleGuide::EMPTY
    },
    ..Title::STUB
};

const TITLE_SOFTWARE_ABSOLUTE: Title = Title {
    key: "sim-soft-abs",
    name: "Sim SoftwareAbsolute",
    flip_cost: FlipCost::Refresh(SIM_REFRESH_HZ),
    pointer_speed: (1.0, 1.0),
    guide: TitleGuide {
        resolution: SIM_RESOLUTION,
        mouse_mode: MouseMode::SoftwareAbsolute {
            requires_poll_release: true,
        },
        ..TitleGuide::EMPTY
    },
    ..Title::STUB
};

const TITLE_SOFTWARE_RELATIVE: Title = Title {
    key: "sim-soft-rel",
    name: "Sim SoftwareRelative",
    flip_cost: FlipCost::Refresh(SIM_REFRESH_HZ),
    pointer_speed: (1.0, 1.0),
    guide: TitleGuide {
        resolution: SIM_RESOLUTION,
        mouse_mode: MouseMode::SoftwareRelative {
            virtual_span: (640, 480),
            start_pos: (0, 0),
        },
        ..TitleGuide::EMPTY
    },
    ..Title::STUB
};

const TITLE_RELATIVE_STEERED: Title = Title {
    key: "sim-rel-steered",
    name: "Sim RelativeSteered",
    flip_cost: FlipCost::Refresh(SIM_REFRESH_HZ),
    pointer_speed: (2.0, 2.0),
    guide: TitleGuide {
        resolution: SIM_RESOLUTION,
        mouse_mode: MouseMode::RelativeSteered {
            virtual_span: (1280, 960),
            recenter: (320, 240),
            start_corner: (0, 480),
        },
        ..TitleGuide::EMPTY
    },
    ..Title::STUB
};

#[derive(Clone, Copy)]
struct TitleFixture {
    title: &'static Title,
    mode_label: &'static str,
}

const TITLE_FIXTURES: [TitleFixture; 4] = [
    TitleFixture {
        title: &TITLE_ABSOLUTE_KEPT,
        mode_label: "absolute_kept",
    },
    TitleFixture {
        title: &TITLE_SOFTWARE_ABSOLUTE,
        mode_label: "software_absolute",
    },
    TitleFixture {
        title: &TITLE_SOFTWARE_RELATIVE,
        mode_label: "software_relative",
    },
    TitleFixture {
        title: &TITLE_RELATIVE_STEERED,
        mode_label: "relative_steered",
    },
];

// ---------------------------------------------------------------------------
// Hand-rolled SplitMix64 PRNG & FNV-1a trace digester
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct SimRng(u64);

impl SimRng {
    const fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        // Intentional wrapping arithmetic for SplitMix64 mixing.
        self.0 = self.0.wrapping_add(SPLITMIX_GAMMA);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(SPLITMIX_MUL_1);
        z = (z ^ (z >> 27)).wrapping_mul(SPLITMIX_MUL_2);
        z ^ (z >> 31)
    }

    fn next_u32(&mut self) -> u32 {
        (self.next_u64() >> 32) as u32
    }

    fn next_bool(&mut self) -> bool {
        (self.next_u64() & 1) != 0
    }

    fn gen_range_usize(&mut self, low: usize, high_exclusive: usize) -> usize {
        if high_exclusive <= low {
            return low;
        }
        let span = (high_exclusive - low) as u64;
        low + (self.next_u64() % span) as usize
    }

    fn gen_range_u64(&mut self, low: u64, high_exclusive: u64) -> u64 {
        if high_exclusive <= low {
            return low;
        }
        low + (self.next_u64() % (high_exclusive - low))
    }

    fn gen_range_i32(&mut self, low: i32, high_inclusive: i32) -> i32 {
        if high_inclusive <= low {
            return low;
        }
        let span = (i64::from(high_inclusive) - i64::from(low) + 1) as u64;
        (i64::from(low) + (self.next_u64() % span) as i64) as i32
    }

    fn next_f64_unit(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Fnv1a64(u64);

impl Fnv1a64 {
    const fn new() -> Self {
        Self(FNV1A_OFFSET_BASIS)
    }

    fn write_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            // Intentional wrapping multiplication for FNV-1a hashing.
            self.0 = self.0.wrapping_mul(FNV1A_PRIME);
        }
    }

    fn write_bool(&mut self, v: bool) {
        self.write_bytes(&[u8::from(v)]);
    }

    fn write_i32(&mut self, v: i32) {
        self.write_bytes(&v.to_le_bytes());
    }

    fn write_u64(&mut self, v: u64) {
        self.write_bytes(&v.to_le_bytes());
    }

    fn write_str(&mut self, s: &str) {
        self.write_u64(s.len() as u64);
        self.write_bytes(s.as_bytes());
    }

    const fn finish(self) -> u64 {
        self.0
    }
}

// ---------------------------------------------------------------------------
// Machine-readable JSON summary (`PROG-012`) & env config (`PROG-075`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
struct SimSummary {
    seed: u64,
    mouse_mode: &'static str,
    flips: u64,
    commands: u64,
    aborts: u64,
    snapshots: u64,
    restores: u64,
    rewinds: u64,
    audio_blocks: u64,
    audio_dropped: u64,
    calm_flips: u64,
    baseline_digest: String,
    controlled_digest: String,
    trace_digest: u64,
    ok: bool,
}

impl SimSummary {
    fn to_json(&self) -> String {
        format!(
            concat!(
                "{{\"seed\":{},\"mouse_mode\":\"{}\",\"flips\":{},\"commands\":{},",
                "\"aborts\":{},\"snapshots\":{},\"restores\":{},\"rewinds\":{},",
                "\"audio_blocks\":{},\"audio_dropped\":{},\"calm_flips\":{},",
                "\"baseline_digest\":\"{}\",\"controlled_digest\":\"{}\",",
                "\"trace_digest\":\"0x{:016x}\",\"ok\":{}}}"
            ),
            self.seed,
            self.mouse_mode,
            self.flips,
            self.commands,
            self.aborts,
            self.snapshots,
            self.restores,
            self.rewinds,
            self.audio_blocks,
            self.audio_dropped,
            self.calm_flips,
            escape_json_str(&self.baseline_digest),
            escape_json_str(&self.controlled_digest),
            self.trace_digest,
            self.ok,
        )
    }
}

fn format_error_json(seed: u64, mouse_mode: &str, err: &str) -> String {
    format!(
        "{{\"seed\":{},\"mouse_mode\":\"{}\",\"ok\":false,\"error\":\"{}\"}}",
        seed,
        escape_json_str(mouse_mode),
        escape_json_str(err),
    )
}

fn escape_json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

fn parse_seed_str(raw: &str) -> Result<u64, String> {
    let trimmed = raw.trim();
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        u64::from_str_radix(hex, 16)
            .map_err(|e| format!("invalid hex seed `{raw}` in LEGO_CORE_SIM_SEED: {e}"))
    } else {
        trimmed
            .parse::<u64>()
            .map_err(|e| format!("invalid decimal seed `{raw}` in LEGO_CORE_SIM_SEED: {e}"))
    }
}

fn load_seed_schedule() -> Result<Vec<u64>, String> {
    match env::var("LEGO_CORE_SIM_SEED") {
        Ok(raw_seed) => {
            let seed = parse_seed_str(&raw_seed)?;
            return Ok(vec![seed]);
        }
        Err(env::VarError::NotPresent) => {}
        Err(env::VarError::NotUnicode(_)) => {
            return Err("LEGO_CORE_SIM_SEED is not valid UTF-8".to_owned());
        }
    }

    let count = match env::var("LEGO_CORE_SIM_SEEDS") {
        Ok(raw_count) => {
            let parsed = raw_count.trim().parse::<usize>().map_err(|e| {
                format!("invalid integer `{raw_count}` in LEGO_CORE_SIM_SEEDS: {e}")
            })?;
            if parsed == 0 {
                return Err("LEGO_CORE_SIM_SEEDS must be >= 1".to_owned());
            }
            parsed
        }
        Err(env::VarError::NotPresent) => DEFAULT_SIM_SEEDS,
        Err(env::VarError::NotUnicode(_)) => {
            return Err("LEGO_CORE_SIM_SEEDS is not valid UTF-8".to_owned());
        }
    };

    let mut seeds = Vec::with_capacity(count);
    let fixed = [0u64, 1, 2, 3, u64::MAX, REPLAY_CHECK_SEED, REPLAY_ALT_SEED];
    for &s in &fixed {
        if seeds.len() >= count {
            break;
        }
        seeds.push(s);
    }
    let mut sched_rng = SimRng::new(SCHEDULE_BASE_SEED);
    while seeds.len() < count {
        seeds.push(sched_rng.next_u64());
    }
    Ok(seeds)
}

// ---------------------------------------------------------------------------
// SimHeadless host adapter & scripted human input injector
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct HumanInjector {
    events: Arc<Mutex<VecDeque<(u64, Input)>>>,
}

impl HumanInjector {
    fn push(&self, flip: u64, input: Input) {
        let mut guard = self
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.push_back((flip, input));
    }

    fn drain_due(&self, flip: u64) -> Vec<Input> {
        let mut guard = self
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut out = Vec::new();
        let mut remaining = VecDeque::with_capacity(guard.len());
        while let Some((due_flip, ev)) = guard.pop_front() {
            if due_flip <= flip {
                out.push(ev);
            } else {
                remaining.push_back((due_flip, ev));
            }
        }
        *guard = remaining;
        out
    }
}

struct SimHeadless {
    inner: Headless,
    human: HumanInjector,
    pace_calls: u64,
    last_paced_nanos: u64,
    pauses: Vec<bool>,
}

impl SimHeadless {
    fn new() -> Self {
        Self {
            inner: Headless::new(),
            human: HumanInjector::default(),
            pace_calls: 0,
            last_paced_nanos: 0,
            pauses: Vec::new(),
        }
    }

    fn with_discard_history(mut self) -> Self {
        self.inner.discard_history();
        self
    }

    fn human_injector(&self) -> HumanInjector {
        self.human.clone()
    }
}

impl Host for SimHeadless {
    fn present(&mut self, frame: &Frame<'_>) {
        self.inner.present(frame);
    }

    fn poll_input(&mut self, flip: u64) -> Vec<Input> {
        let mut out = self.human.drain_due(flip);
        out.extend(self.inner.poll_input(flip));
        out
    }

    fn audio(&mut self, samples: &[i16]) {
        self.inner.audio(samples);
    }

    fn map(&mut self, len: usize) -> Result<Mapping, HostError> {
        self.inner.map(len)
    }

    fn show_pointer(&mut self, show: bool) {
        self.inner.show_pointer(show);
    }

    fn free_mouse(&mut self) {
        self.inner.free_mouse();
    }

    fn put_pointer(&mut self, x: i32, y: i32) {
        self.inner.put_pointer(x, y);
    }

    fn pointer_shape(&mut self, shape: Option<&Cursor>) {
        self.inner.pointer_shape(shape);
    }

    fn closes(&self) -> u32 {
        self.inner.closes()
    }

    fn audio_underruns(&self) -> Option<u64> {
        self.inner.audio_underruns()
    }

    fn pace(&mut self, declared_nanos: u64) -> f64 {
        self.pace_calls = self.pace_calls.saturating_add(1);
        self.last_paced_nanos = declared_nanos;
        1.0
    }

    fn is_paced(&self) -> bool {
        // Report paced so ControlHost::pace runs its full scaling math without
        // sleeping on wall-clock time during deterministic simulations.
        true
    }

    fn pace_sleep_nanos(&self) -> u64 {
        0
    }

    fn set_paused(&mut self, paused: bool) {
        self.pauses.push(paused);
    }

    fn observe_flip(&mut self, meta: &FlipMeta) {
        self.inner.observe_flip(meta);
    }

    fn observe_route_inputs(&mut self, inputs: &[Input], route_remaining: usize) {
        self.inner.observe_route_inputs(inputs, route_remaining);
    }

    fn take_route_abort(&mut self) -> bool {
        self.inner.take_route_abort()
    }
}

// ---------------------------------------------------------------------------
// Stub guest builders & deterministic helpers
// ---------------------------------------------------------------------------

/// Multi-flip stub program: writes a varying 32-bit pixel word into the stub
/// surface (`0x0010_0000`) each flip, presents `count` times, and exits with
/// `eax == count`.
fn multi_flip_stub(count: u32, start_val: u32) -> Vec<u8> {
    let mut code = Vec::with_capacity(32);
    // mov ecx, count
    code.push(0xb9);
    code.extend_from_slice(&count.to_le_bytes());
    // mov eax, start_val
    code.push(0xb8);
    code.extend_from_slice(&start_val.to_le_bytes());
    // loop:
    //   mov [0x00100000], eax   (5B)
    code.extend_from_slice(&[0xa3, 0x00, 0x00, 0x10, 0x00]);
    //   int 0x20                (2B)
    code.extend_from_slice(&[0xcd, stub::INT_PRESENT]);
    //   inc eax                 (1B)
    code.push(0x40);
    //   dec ecx                 (1B)
    code.push(0x49);
    //   jnz loop (-11 bytes)    (2B)
    code.extend_from_slice(&[0x75, (-11i8) as u8]);
    // mov eax, count
    code.push(0xb8);
    code.extend_from_slice(&count.to_le_bytes());
    // int 0x21
    code.extend_from_slice(&[0xcd, stub::INT_EXIT]);
    code
}

/// Deterministic non-zero stereo PCM waveform so real `Machine::state.mixer`
/// voices produce distinct verifiable samples across every flip's audio block.
fn synthesize_stereo_pcm(rng: &mut SimRng, blocks: usize) -> Vec<i16> {
    let total_frames = blocks.saturating_mul(BLOCK_FRAMES);
    let mut out = Vec::with_capacity(total_frames.saturating_mul(2));
    let step_l = rng.gen_range_i32(17, 193);
    let step_r = rng.gen_range_i32(23, 211);
    let mut acc_l = rng.gen_range_i32(-4000, 4000);
    let mut acc_r = rng.gen_range_i32(-4000, 4000);
    for _ in 0..total_frames {
        acc_l = acc_l.wrapping_add(step_l);
        acc_r = acc_r.wrapping_sub(step_r);
        let l = ((acc_l & 0x3fff) - 0x2000) as i16;
        let r = ((acc_r & 0x3fff) - 0x2000) as i16;
        out.push(l);
        out.push(r);
    }
    out
}

/// Build a balanced deterministic route spanning flips `1..=last_route_flip`.
fn build_seeded_route(rng: &mut SimRng, last_route_flip: u64) -> Route {
    let mut route = Route::new();
    let keys = [0x1e_u32, 0x1f, 0x20, 0x39];
    let mut flip = 1u64;
    while flip + 2 <= last_route_flip {
        let choice = rng.gen_range_usize(0, 3);
        match choice {
            0 => {
                let x = rng.gen_range_i32(40, 600);
                let y = rng.gen_range_i32(40, 440);
                route.push((flip, 0), Input::Move { x, y });
            }
            1 => {
                let key_idx = rng.gen_range_usize(0, keys.len());
                let code = keys.get(key_idx).copied().unwrap_or(0x39);
                route.push((flip, 0), Input::Key { code, down: true });
                route.push((flip + 1, 0), Input::Key { code, down: false });
            }
            _ => {
                let btn = if rng.next_bool() {
                    Button::Left
                } else {
                    Button::Right
                };
                let x = rng.gen_range_i32(80, 560);
                let y = rng.gen_range_i32(60, 420);
                route.push((flip, 0), Input::Move { x, y });
                route.push((flip, 0), Input::Down(btn));
                route.push((flip + 1, 0), Input::Up(btn));
            }
        }
        flip += rng.gen_range_u64(2, 5);
    }
    // Pin an explicit final move at `last_route_flip` so the exact boundary
    // where `route_active` drops to `false` is deterministic (`last_route_flip + 1`).
    route.push(
        (last_route_flip, 0),
        Input::Move {
            x: rng.gen_range_i32(100, 500),
            y: rng.gen_range_i32(100, 380),
        },
    );
    route
}

/// Wait until the control bus is paused at or beyond `min_flip` (or finished).
fn wait_until_paused_at_least(
    bus: &ControlBus,
    min_flip: u64,
    timeout: Duration,
) -> Result<lego_legacy_core::control::ControlStatus, String> {
    let deadline = Instant::now() + timeout;
    loop {
        let now = Instant::now();
        let Some(rem) = deadline.checked_duration_since(now) else {
            return Err(format!(
                "timed out waiting for pause at flip >= {min_flip}; last status={:?}",
                bus.status()
            ));
        };
        let st = bus.wait_until_paused(Some(rem.min(Duration::from_millis(25))));
        if st.finished {
            return Ok(st);
        }
        if st.paused && st.flip.is_some_and(|f| f >= min_flip) {
            return Ok(st);
        }
        thread::yield_now();
    }
}

fn select_fixture(seed: u64) -> TitleFixture {
    match seed % 4 {
        0 => TitleFixture {
            title: &TITLE_ABSOLUTE_KEPT,
            mode_label: "absolute_kept",
        },
        1 => TitleFixture {
            title: &TITLE_SOFTWARE_ABSOLUTE,
            mode_label: "software_absolute",
        },
        2 => TitleFixture {
            title: &TITLE_SOFTWARE_RELATIVE,
            mode_label: "software_relative",
        },
        _ => TitleFixture {
            title: &TITLE_RELATIVE_STEERED,
            mode_label: "relative_steered",
        },
    }
}

// ---------------------------------------------------------------------------
// Scenario A: Golden Rule 1 parity under observer, pacing & AudioRing faults
// ---------------------------------------------------------------------------

struct ScenarioAResult {
    flips: u64,
    commands: u64,
    snapshots: u64,
    audio_blocks: u64,
    audio_dropped: u64,
    baseline_digest: String,
    controlled_digest: String,
}

struct DriverAResult {
    commands: u64,
    snapshots: u64,
    trace_events: Vec<(u64, String)>,
}

fn run_scenario_a(
    seed: u64,
    fixture: TitleFixture,
    rng: &mut SimRng,
    trace: &mut Fnv1a64,
) -> Result<ScenarioAResult, String> {
    let total_flips = rng.gen_range_u64(46, 54) as u32;
    let start_val = rng.next_u32();
    let prog = multi_flip_stub(total_flips, start_val);
    let last_route_flip = u64::from(total_flips) - 10;
    let route_a = build_seeded_route(rng, last_route_flip);
    let audio_tone = synthesize_stereo_pcm(rng, usize::try_from(total_flips).unwrap_or(64) + 12);

    // 1. Bare Headless baseline run.
    let mut base_host = Headless::new();
    let mut base_machine = Machine::new(fixture.title, &mut base_host)
        .map_err(|e| format!("scenario A base machine: {e}"))?;
    base_machine
        .load_stub()
        .map_err(|e| format!("scenario A base load_stub: {e}"))?;
    base_machine
        .arena
        .write(stub::ENTRY, &prog)
        .map_err(|e| format!("scenario A base write prog: {e}"))?;
    base_machine.state.mixer.play(1, audio_tone.clone(), 0);
    base_machine.route = Some(route_a.clone());
    let mut base_log_guard = RunLogGuard::create("sim-a-base")?;
    let base_finish = base_machine.run(&mut base_host, base_log_guard.log_mut()?, STUB_BUDGET);
    let base_digest = base_machine.state_digest();

    if base_finish.outcome != (Outcome::Exited { code: total_flips }) {
        return Err(format!(
            "scenario A baseline unexpected outcome: {:?}",
            base_finish.outcome
        ));
    }
    if base_host.audio_block_count() <= AUDIO_RING_CAPACITY as u64 {
        return Err(format!(
            "scenario A expected > {} audio blocks to test ring overflow, got {}",
            AUDIO_RING_CAPACITY,
            base_host.audio_block_count()
        ));
    }

    // Pre-generate all driver choices purely from `rng` before spawning threads
    // so every choice is 100% deterministic.
    let pace_probes: [f64; 6] = [
        0.25 + rng.next_f64_unit() * 3.75,
        0.0,
        f64::NAN,
        99.0,
        MIN_PACE,
        MAX_PACE,
    ];
    let step_chunks: [u64; 5] = [
        rng.gen_range_u64(2, 5),
        rng.gen_range_u64(3, 6),
        rng.gen_range_u64(2, 6),
        rng.gen_range_u64(3, 6),
        rng.gen_range_u64(2, 5),
    ];
    let live_step_flags: [bool; 5] = [
        rng.next_bool(),
        rng.next_bool(),
        rng.next_bool(),
        rng.next_bool(),
        rng.next_bool(),
    ];
    let disconnect_after = rng.gen_range_u64(1, 5);

    // 2. Controlled run with `Headless::discard_history()` + `attach_control_bus`.
    let sim_host = SimHeadless::new().with_discard_history();
    let mut control = ControlHost::new(
        sim_host,
        ControlConfig {
            title: fixture.title,
            mode: ExecMode::Step,
            owner: InputOwner::Agent,
            start_paused: false,
            step_uncapped: true,
            pace: 1.0,
            pace_route: true,
        },
    )
    .with_deferred_pause(true);
    let bus = control.bus();

    let mut ctrl_machine = Machine::new(fixture.title, &mut control)
        .map_err(|e| format!("scenario A ctrl machine: {e}"))?;
    ctrl_machine
        .load_stub()
        .map_err(|e| format!("scenario A ctrl load_stub: {e}"))?;
    ctrl_machine
        .arena
        .write(stub::ENTRY, &prog)
        .map_err(|e| format!("scenario A ctrl write prog: {e}"))?;
    ctrl_machine.state.mixer.play(1, audio_tone, 0);
    ctrl_machine.route = Some(route_a);
    ctrl_machine.recording = Some(Route::new());
    ctrl_machine.attach_control_bus(bus.clone());

    let mut ctrl_log_guard = RunLogGuard::create("sim-a-ctrl")?;

    // Concurrent AudioRing reader 1: fast reader.
    let fast_bus = bus.clone();
    let fast_reader = thread::spawn(move || -> Result<(u64, u64, u64), String> {
        let mut last_seq = 0u64;
        let mut received = 0u64;
        let mut dropped = 0u64;
        let mut batch: Vec<AudioBlock> = Vec::new();
        let deadline = Instant::now() + WAIT_TIMEOUT;
        loop {
            if Instant::now() >= deadline {
                return Err("scenario A fast audio reader timed out".to_owned());
            }
            let wait = fast_bus.wait_audio_after(last_seq, Duration::from_millis(50), &mut batch);
            dropped = dropped.saturating_add(wait.dropped);
            if let Some(first) = batch.first() {
                let expected_first = last_seq.saturating_add(1).saturating_add(wait.dropped);
                if first.seq != expected_first {
                    return Err(format!(
                        "fast audio seq gap: got {}, expected {} (prev={}, dropped={})",
                        first.seq, expected_first, last_seq, wait.dropped
                    ));
                }
            }
            let mut prev = last_seq.saturating_add(wait.dropped);
            for blk in &batch {
                if blk.seq != prev.saturating_add(1) {
                    return Err(format!(
                        "fast audio non-monotonic seq: got {}, prev {}",
                        blk.seq, prev
                    ));
                }
                if blk.samples.len() != BLOCK_FRAMES * 2 {
                    return Err(format!(
                        "fast audio wrong sample len: {} != {}",
                        blk.samples.len(),
                        BLOCK_FRAMES * 2
                    ));
                }
                prev = blk.seq;
                received = received.saturating_add(1);
            }
            last_seq = wait.last_seq;
            if wait.closed {
                return Ok((received, dropped, last_seq));
            }
        }
    });

    // Concurrent AudioRing reader 2: intentionally lagged reader.
    let lag_bus = bus.clone();
    let lag_reader = thread::spawn(move || -> Result<(u64, u64, u64), String> {
        let mut last_seq = 0u64;
        let mut received = 0u64;
        let mut dropped = 0u64;
        let mut batch: Vec<AudioBlock> = Vec::new();
        let deadline = Instant::now() + WAIT_TIMEOUT;
        // Wait until ring has overflowed (or session closes) before reading.
        while lag_bus.latest_audio_seq() <= AUDIO_RING_CAPACITY as u64 + 2
            && !lag_bus.status().finished
        {
            if Instant::now() >= deadline {
                return Err("scenario A lagged audio reader timed out waiting for fill".to_owned());
            }
            thread::yield_now();
        }
        loop {
            if Instant::now() >= deadline {
                return Err("scenario A lagged audio reader timed out".to_owned());
            }
            let wait = lag_bus.wait_audio_after(last_seq, Duration::from_millis(50), &mut batch);
            dropped = dropped.saturating_add(wait.dropped);
            if let Some(first) = batch.first() {
                let expected_first = last_seq.saturating_add(1).saturating_add(wait.dropped);
                if first.seq != expected_first {
                    return Err(format!(
                        "lagged audio seq gap: got {}, expected {} (prev={}, dropped={})",
                        first.seq, expected_first, last_seq, wait.dropped
                    ));
                }
            }
            let mut prev = last_seq.saturating_add(wait.dropped);
            for blk in &batch {
                if blk.seq != prev.saturating_add(1) {
                    return Err(format!(
                        "lagged audio non-monotonic seq: got {}, prev {}",
                        blk.seq, prev
                    ));
                }
                if blk.samples.len() != BLOCK_FRAMES * 2 {
                    return Err(format!(
                        "lagged audio wrong sample len: {}",
                        blk.samples.len()
                    ));
                }
                prev = blk.seq;
                received = received.saturating_add(1);
            }
            last_seq = wait.last_seq;
            if wait.closed {
                return Ok((received, dropped, last_seq));
            }
        }
    });

    // Concurrent AudioRing reader 3: disconnecting reader that exits early.
    let disc_bus = bus.clone();
    let disc_reader = thread::spawn(move || -> Result<u64, String> {
        let mut last_seq = 0u64;
        let mut seen = 0u64;
        let mut batch: Vec<AudioBlock> = Vec::new();
        let deadline = Instant::now() + WAIT_TIMEOUT;
        while seen < disconnect_after {
            if Instant::now() >= deadline {
                return Err("scenario A disconnecting reader timed out".to_owned());
            }
            let wait = disc_bus.wait_audio_after(last_seq, Duration::from_millis(50), &mut batch);
            for blk in &batch {
                if blk.seq <= last_seq {
                    return Err("disconnecting reader observed non-monotonic seq".to_owned());
                }
                last_seq = blk.seq;
                seen = seen.saturating_add(1);
            }
            if wait.closed {
                break;
            }
        }
        Ok(seen)
    });

    // Concurrent observer thread hammering status / latest_frame / telemetry_report.
    let obs_bus = bus.clone();
    let obs_reader = thread::spawn(move || -> Result<(), String> {
        let mut max_flip = 0u64;
        let deadline = Instant::now() + WAIT_TIMEOUT;
        loop {
            if Instant::now() >= deadline {
                return Err("scenario A observer thread timed out".to_owned());
            }
            let st = obs_bus.status();
            if !st.pace.is_finite() || !(MIN_PACE..=MAX_PACE).contains(&st.pace) {
                return Err(format!("observer saw out-of-range pace: {}", st.pace));
            }
            if let Some(frame) = obs_bus.latest_frame() {
                if frame.flip < max_flip {
                    return Err(format!(
                        "observer saw non-monotonic frame flip: {} < {}",
                        frame.flip, max_flip
                    ));
                }
                max_flip = frame.flip;
            }
            let report = obs_bus.telemetry_report(None);
            if !report.full.guest_fps.is_finite() || report.full.guest_fps < 0.0 {
                return Err(format!(
                    "observer saw invalid guest_fps: {}",
                    report.full.guest_fps
                ));
            }
            if st.finished {
                return Ok(());
            }
            thread::yield_now();
        }
    });

    // Lockstep driver thread applying deterministic pacing, agent-state, inspect & snapshot ops.
    let driver_bus = bus.clone();
    let driver = thread::spawn(move || -> Result<DriverAResult, String> {
        let mut guard = CloseOnDrop::new(driver_bus.clone());
        let mut commands = 0u64;
        let mut snapshots = 0u64;
        let mut trace_events: Vec<(u64, String)> = Vec::new();

        let st0 = driver_bus.wait_until_paused(Some(WAIT_TIMEOUT));
        if !st0.paused || st0.flip != Some(0) {
            return Err(format!("scenario A expected pause at flip 0, got {st0:?}"));
        }

        let mut cur_flip = 0u64;
        for (idx, (&chunk, &use_live)) in step_chunks.iter().zip(live_step_flags.iter()).enumerate()
        {
            if cur_flip + chunk + 2 >= last_route_flip {
                break;
            }

            // Exercise SetPace with valid, 0.0, NaN, and 99.0 probes.
            let pace_val = pace_probes
                .get(idx % pace_probes.len())
                .copied()
                .unwrap_or(1.0);
            let pace_resp = driver_bus.dispatch(Command::SetPace(pace_val));
            commands += 1;
            if !pace_resp.ok {
                return Err(format!("SetPace({pace_val}) failed: {:?}", pace_resp.error));
            }
            let expected_pace = if pace_val.is_finite() {
                pace_val.clamp(MIN_PACE, MAX_PACE)
            } else {
                1.0
            };
            if (pace_resp.status.pace - expected_pace).abs() > 1e-12 {
                return Err(format!(
                    "SetPace({pace_val}) clamped to {}, expected {expected_pace}",
                    pace_resp.status.pace
                ));
            }

            // Exercise SetAgentState and verify readback.
            let goal = format!("seed-{seed}-step-{idx}");
            let thought = format!("flip-{cur_flip}");
            let patch_resp = driver_bus.dispatch(Command::SetAgentState(AgentStatePatch {
                goal: Some(goal.clone()),
                thought: Some(thought.clone()),
                ..AgentStatePatch::default()
            }));
            commands += 1;
            if !patch_resp.ok {
                return Err("SetAgentState failed".to_owned());
            }
            let agent_st = driver_bus.agent_state();
            if agent_st.goal != goal || agent_st.thought != thought {
                return Err("agent_state readback mismatch".to_owned());
            }

            // Exercise read-only InspectQuery across variants.
            let query = match idx % 5 {
                0 => InspectQuery::Cpu,
                1 => InspectQuery::MemRead {
                    addr: stub::SURFACE,
                    len: 16,
                    fmt: MemFmt::U32,
                },
                2 => InspectQuery::MemMap,
                3 => InspectQuery::Win32,
                _ => InspectQuery::Route,
            };
            let reply = driver_bus.request_inspect(query, Some(WAIT_TIMEOUT));
            commands += 1;
            match reply {
                InspectReply::Json(s) => {
                    if !s.contains("\"ok\":true") {
                        return Err(format!("scenario A inspect JSON missing ok:true: {s}"));
                    }
                    trace_events.push((cur_flip, format!("inspect:{}:{}", idx % 5, s.len())));
                }
                InspectReply::Text(t) => {
                    if !t.starts_with("#lego-legacy-route 1") {
                        return Err(format!("scenario A inspect Route malformed: {t}"));
                    }
                    trace_events.push((cur_flip, format!("route:{}", t.len())));
                }
                other => {
                    return Err(format!("scenario A unexpected inspect reply: {other:?}"));
                }
            }

            // Exercise live SnapshotOp::Save while paused.
            if idx == 0 {
                let slot_name = format!("a-snap-{idx}");
                let snap_reply = driver_bus.request_snapshot_op(
                    SnapshotOp::Save {
                        name: Some(slot_name),
                        path: None,
                    },
                    Some(WAIT_TIMEOUT),
                );
                commands += 1;
                match snap_reply {
                    SnapshotReply::Saved { flip, digest, .. } => {
                        if flip != cur_flip {
                            return Err(format!(
                                "scenario A snapshot flip mismatch: {flip} != {cur_flip}"
                            ));
                        }
                        snapshots += 1;
                        trace_events.push((flip, format!("snap:{digest}")));
                    }
                    other => {
                        return Err(format!("scenario A snapshot save failed: {other:?}"));
                    }
                }
            }

            // Step `chunk` flips either via paused Live mode (exercising ControlHost::pace
            // scaling math) or Step mode with `step_uncapped` toggled.
            if use_live {
                let b = driver_bus.dispatch_batch(vec![
                    Command::SetMode {
                        mode: ExecMode::Live,
                        step_uncapped: None,
                        pace_route: Some(true),
                    },
                    Command::Pause,
                ]);
                commands += 2;
                if !b.ok {
                    return Err("scenario A SetMode(Live)+Pause failed".to_owned());
                }
            } else {
                let m = driver_bus.dispatch(Command::SetMode {
                    mode: ExecMode::Step,
                    step_uncapped: Some(idx % 2 == 0),
                    pace_route: Some(true),
                });
                commands += 1;
                if !m.ok {
                    return Err("scenario A SetMode(Step) failed".to_owned());
                }
            }
            let step_resp =
                driver_bus.dispatch_sync(Command::Step { flips: chunk }, Some(WAIT_TIMEOUT));
            commands += 1;
            if !step_resp.ok {
                return Err(format!("scenario A Step({chunk}) failed"));
            }
            cur_flip += chunk;
            if step_resp.status.flip != Some(cur_flip) {
                return Err(format!(
                    "scenario A expected flip {cur_flip}, got {:?}",
                    step_resp.status.flip
                ));
            }
        }

        // Switch back to Step mode and toggle `--pace-route` off mid-route so
        // the remaining route events pre-roll uncapped to `last_route_flip + 1`.
        let pre_resp = driver_bus.dispatch_batch(vec![
            Command::SetMode {
                mode: ExecMode::Step,
                step_uncapped: Some(true),
                pace_route: Some(false),
            },
            Command::SetPaceRoute(false),
        ]);
        commands += 2;
        if !pre_resp.ok {
            return Err("scenario A SetPaceRoute(false) failed".to_owned());
        }

        let post_route_flip = last_route_flip + 1;
        let post_st = wait_until_paused_at_least(&driver_bus, post_route_flip, WAIT_TIMEOUT)?;
        if post_st.flip != Some(post_route_flip) || post_st.route_active {
            return Err(format!(
                "scenario A expected post-route pause at flip {post_route_flip} with !route_active, got {post_st:?}"
            ));
        }

        // Toggle pace_route back on, run a MemSearch inspect + post-route snapshot, then Resume.
        let toggle_back = driver_bus.dispatch(Command::SetPaceRoute(true));
        commands += 1;
        if !toggle_back.ok || !toggle_back.status.pace_route {
            return Err("scenario A SetPaceRoute(true) failed".to_owned());
        }
        match driver_bus.request_inspect(
            InspectQuery::MemSearch {
                needle: vec![0xcd, stub::INT_PRESENT],
                start: Some(stub::ENTRY),
                end: Some(stub::ENTRY + 64),
                limit: 8,
            },
            Some(WAIT_TIMEOUT),
        ) {
            InspectReply::Json(s) if s.contains("\"ok\":true") && s.contains("\"count\":1") => {
                trace_events.push((post_route_flip, "mem_search:1".to_owned()));
            }
            other => {
                return Err(format!("scenario A MemSearch inspect failed: {other:?}"));
            }
        }
        commands += 1;
        match driver_bus.request_snapshot_op(
            SnapshotOp::Save {
                name: Some("a-post-route".to_owned()),
                path: None,
            },
            Some(WAIT_TIMEOUT),
        ) {
            SnapshotReply::Saved { flip, digest, .. } => {
                snapshots += 1;
                trace_events.push((flip, format!("post-snap:{digest}")));
            }
            other => {
                return Err(format!("scenario A post-route snapshot failed: {other:?}"));
            }
        }
        commands += 1;

        let resume_resp = driver_bus.dispatch(Command::Resume);
        commands += 1;
        if !resume_resp.ok {
            return Err("scenario A final Resume failed".to_owned());
        }
        guard.disarm();
        Ok(DriverAResult {
            commands,
            snapshots,
            trace_events,
        })
    });

    let ctrl_finish = ctrl_machine.run(&mut control, ctrl_log_guard.log_mut()?, STUB_BUDGET);
    let ctrl_digest = ctrl_machine.state_digest();
    control.mark_finished(&ctrl_finish, &ctrl_digest);

    // Join all 5 background threads before propagating any early error.
    let driver_join = driver
        .join()
        .map_err(|_| "scenario A driver panicked".to_owned());
    let fast_join = fast_reader
        .join()
        .map_err(|_| "scenario A fast audio reader panicked".to_owned());
    let lag_join = lag_reader
        .join()
        .map_err(|_| "scenario A lagged audio reader panicked".to_owned());
    let disc_join = disc_reader
        .join()
        .map_err(|_| "scenario A disconnecting reader panicked".to_owned());
    let obs_join = obs_reader
        .join()
        .map_err(|_| "scenario A observer thread panicked".to_owned());

    let DriverAResult {
        commands,
        snapshots,
        trace_events,
    } = driver_join??;
    let (fast_rx, fast_drop, fast_last) = fast_join??;
    let (lag_rx, lag_drop, lag_last) = lag_join??;
    let _disc_seen = disc_join??;
    obs_join??;

    // Golden Rule 1 parity assertions.
    if ctrl_finish != base_finish {
        return Err(format!(
            "scenario A Finish mismatch: ctrl={ctrl_finish:?} vs base={base_finish:?}"
        ));
    }
    if ctrl_digest != base_digest {
        return Err(format!(
            "scenario A state_digest mismatch: ctrl={ctrl_digest} vs base={base_digest}"
        ));
    }

    // Verify `SimHeadless` pacing & pause hooks were actively exercised.
    if control.inner().pace_calls == 0
        || control.inner().last_paced_nanos == 0
        || control.inner().pauses.is_empty()
    {
        return Err(format!(
            "scenario A SimHeadless telemetry unexpectedly empty: pace_calls={} last_paced_nanos={} pauses={:?}",
            control.inner().pace_calls,
            control.inner().last_paced_nanos,
            control.inner().pauses
        ));
    }

    // `Headless::discard_history()` bounded-memory invariants.
    let inner_headless = &control.inner().inner;
    if !inner_headless.frames.is_empty()
        || !inner_headless.audio_blocks.is_empty()
        || !inner_headless.audio_flips.is_empty()
        || !inner_headless.shapes.is_empty()
    {
        return Err("scenario A discard_history failed to keep headless buffers empty".to_owned());
    }
    if inner_headless.flips() != base_host.flips() {
        return Err(format!(
            "scenario A flips count mismatch: {} != {}",
            inner_headless.flips(),
            base_host.flips()
        ));
    }
    if inner_headless.audio_block_count() != base_host.audio_block_count() {
        return Err(format!(
            "scenario A audio_block_count mismatch: {} != {}",
            inner_headless.audio_block_count(),
            base_host.audio_block_count()
        ));
    }

    // Concurrent AudioRing drop accounting & close invariants.
    let total_audio = bus.latest_audio_seq();
    if total_audio != base_host.audio_block_count() {
        return Err(format!(
            "scenario A AudioRing latest_seq {total_audio} != baseline audio_block_count {}",
            base_host.audio_block_count()
        ));
    }
    if fast_last != total_audio || fast_rx.saturating_add(fast_drop) != total_audio {
        return Err(format!(
            "scenario A fast audio reader accounting mismatch: rx={fast_rx} drop={fast_drop} last={fast_last} total={total_audio}"
        ));
    }
    if lag_last != total_audio || lag_rx.saturating_add(lag_drop) != total_audio || lag_drop == 0 {
        return Err(format!(
            "scenario A lagged audio reader accounting mismatch: rx={lag_rx} drop={lag_drop} last={lag_last} total={total_audio}"
        ));
    }

    // Deterministic tail verification on AudioRing from seq 0: verifies exact
    // drop accounting AND sample-for-sample PCM equality against baseline.
    let mut tail_blocks = Vec::new();
    let tail_wait = bus.wait_audio_after(0, Duration::from_millis(50), &mut tail_blocks);
    let expected_dropped = total_audio.saturating_sub(AUDIO_RING_CAPACITY as u64);
    if !tail_wait.closed
        || tail_wait.last_seq != total_audio
        || tail_wait.dropped != expected_dropped
    {
        return Err(format!(
            "scenario A deterministic AudioRing tail mismatch: {tail_wait:?}, expected last_seq={total_audio} dropped={expected_dropped}"
        ));
    }
    if tail_blocks.len() != AUDIO_RING_CAPACITY {
        return Err(format!(
            "scenario A expected {AUDIO_RING_CAPACITY} retained audio blocks, got {}",
            tail_blocks.len()
        ));
    }
    for blk in &tail_blocks {
        let base_idx = usize::try_from(blk.seq.saturating_sub(1)).unwrap_or(usize::MAX);
        let Some(expected_samples) = base_host.audio_blocks.get(base_idx) else {
            return Err(format!(
                "scenario A audio seq {} out of baseline bounds",
                blk.seq
            ));
        };
        if &blk.samples != expected_samples {
            return Err(format!("scenario A audio PCM mismatch at seq {}", blk.seq));
        }
        trace.write_u64(blk.seq);
        if let Some(&first_s) = blk.samples.first() {
            trace.write_i32(i32::from(first_s));
        }
        if let Some(&last_s) = blk.samples.last() {
            trace.write_i32(i32::from(last_s));
        }
    }

    // Hash deterministic Scenario A outputs into trace.
    trace.write_u64(ctrl_finish.flips);
    trace.write_u64(ctrl_finish.cursor);
    trace.write_u64(total_audio);
    trace.write_u64(expected_dropped);
    trace.write_str(&ctrl_digest);
    for (flip, label) in &trace_events {
        trace.write_u64(*flip);
        trace.write_str(label);
    }

    Ok(ScenarioAResult {
        flips: ctrl_finish.flips,
        commands,
        snapshots,
        audio_blocks: total_audio,
        audio_dropped: expected_dropped,
        baseline_digest: base_digest,
        controlled_digest: ctrl_digest,
    })
}

// ---------------------------------------------------------------------------
// Scenario B: Mid-route AbortRoute, interactive fault bursts, LLSNAP v2
// restore/rewind, calm phase & recording replay parity
// ---------------------------------------------------------------------------

struct ScenarioBResult {
    flips: u64,
    commands: u64,
    aborts: u64,
    snapshots: u64,
    restores: u64,
    rewinds: u64,
    calm_flips: u64,
}

#[derive(Clone)]
enum FaultOp {
    Move {
        x: i32,
        y: i32,
        glide: u64,
    },
    MouseDelta {
        dx: f64,
        dy: f64,
        flips: u64,
    },
    KeyHold {
        key: &'static str,
        hold_flips: u64,
        hold_ms: Option<u64>,
    },
    Click {
        x: i32,
        y: i32,
        btn: Button,
        hold_flips: u64,
        settle_flips: u64,
    },
    ClickPoll {
        x: i32,
        y: i32,
        btn: Button,
        hold_flips: u64,
        hold_ms: u64,
    },
    Drag {
        from_x: i32,
        from_y: i32,
        to_x: i32,
        to_y: i32,
        btn: Button,
    },
    Chord {
        lead_flips: u64,
        hold_flips: u64,
    },
    TypeText {
        text: &'static str,
        flip_gap: u64,
    },
    PairedMouseDownUp {
        x: i32,
        y: i32,
        btn: Button,
    },
    Batch {
        x: i32,
        y: i32,
    },
    PipeRoute {
        relative: bool,
    },
    OwnerSwitch {
        human_x: i32,
        human_y: i32,
    },
    ClearQueueMidHold,
    LivePauseStep {
        pace: f64,
    },
    InvalidFaults,
}

fn build_fault_burst_plan(rng: &mut SimRng) -> Vec<FaultOp> {
    let key_pool = ["A", "D", "Space", "Return", "Up", "Down"];
    let text_pool = ["Hi1", "Ab!", "Ok"];

    let mut ops = vec![
        FaultOp::Move {
            x: rng.gen_range_i32(0, 3),
            y: rng.gen_range_i32(0, 3),
            glide: rng.gen_range_u64(1, 3),
        },
        FaultOp::MouseDelta {
            dx: f64::from(rng.gen_range_i32(-3, 3)),
            dy: f64::from(rng.gen_range_i32(-3, 3)),
            flips: rng.gen_range_u64(1, 3),
        },
        FaultOp::KeyHold {
            key: key_pool
                .get(rng.gen_range_usize(0, key_pool.len()))
                .copied()
                .unwrap_or("Space"),
            hold_flips: rng.gen_range_u64(1, 3),
            hold_ms: if rng.next_bool() { Some(80) } else { None },
        },
        FaultOp::Click {
            x: rng.gen_range_i32(0, 3),
            y: rng.gen_range_i32(0, 3),
            btn: if rng.next_bool() {
                Button::Left
            } else {
                Button::Right
            },
            hold_flips: rng.gen_range_u64(1, 3),
            settle_flips: rng.gen_range_u64(0, 2),
        },
        FaultOp::ClickPoll {
            x: rng.gen_range_i32(0, 3),
            y: rng.gen_range_i32(0, 3),
            btn: Button::Left,
            hold_flips: rng.gen_range_u64(1, 3),
            hold_ms: 80,
        },
        {
            let fx = rng.gen_range_i32(0, 2);
            let fy = rng.gen_range_i32(0, 2);
            let tx = (fx + rng.gen_range_i32(1, 2)).min(3);
            let ty = (fy + rng.gen_range_i32(1, 2)).min(3);
            FaultOp::Drag {
                from_x: fx,
                from_y: fy,
                to_x: tx,
                to_y: ty,
                btn: Button::Left,
            }
        },
        FaultOp::Chord {
            lead_flips: rng.gen_range_u64(0, 2),
            hold_flips: rng.gen_range_u64(1, 3),
        },
        FaultOp::TypeText {
            text: text_pool
                .get(rng.gen_range_usize(0, text_pool.len()))
                .copied()
                .unwrap_or("Ok"),
            flip_gap: 1,
        },
        FaultOp::PairedMouseDownUp {
            x: rng.gen_range_i32(0, 3),
            y: rng.gen_range_i32(0, 3),
            btn: if rng.next_bool() {
                Button::Left
            } else {
                Button::Right
            },
        },
        FaultOp::Batch {
            x: rng.gen_range_i32(0, 3),
            y: rng.gen_range_i32(0, 3),
        },
        FaultOp::PipeRoute {
            relative: rng.next_bool(),
        },
        FaultOp::OwnerSwitch {
            human_x: rng.gen_range_i32(0, 3),
            human_y: rng.gen_range_i32(0, 3),
        },
        FaultOp::ClearQueueMidHold,
        FaultOp::LivePauseStep {
            pace: 0.25 + rng.next_f64_unit() * 3.75,
        },
        FaultOp::InvalidFaults,
    ];

    // Fisher-Yates shuffle driven purely by `rng`.
    let mut i = ops.len();
    while i > 1 {
        i -= 1;
        let j = rng.gen_range_usize(0, i + 1);
        ops.swap(i, j);
    }
    ops
}

fn execute_fault_op(
    bus: &ControlBus,
    human: &HumanInjector,
    op: &FaultOp,
    commands: &mut u64,
    trace_events: &mut Vec<(u64, String)>,
) -> Result<(), String> {
    let cur_flip = bus.status().flip.unwrap_or(0);
    match op {
        FaultOp::Move { x, y, glide } => {
            let r = bus.dispatch_sync(
                Command::Act {
                    action: Action::Move {
                        x: *x,
                        y: *y,
                        glide_flips: *glide,
                    },
                    auto_step: true,
                },
                Some(WAIT_TIMEOUT),
            );
            *commands += 1;
            if !r.ok {
                return Err(format!("Act(Move) failed: {:?}", r.error));
            }
            trace_events.push((cur_flip, format!("move:{x},{y}")));
        }
        FaultOp::MouseDelta { dx, dy, flips } => {
            let r = bus.dispatch_sync(
                Command::Act {
                    action: Action::MouseDelta {
                        dx: *dx,
                        dy: *dy,
                        flips: *flips,
                        scale_x: None,
                        scale_y: None,
                    },
                    auto_step: true,
                },
                Some(WAIT_TIMEOUT),
            );
            *commands += 1;
            if !r.ok {
                return Err(format!("Act(MouseDelta) failed: {:?}", r.error));
            }
            trace_events.push((cur_flip, format!("delta:{flips}")));
        }
        FaultOp::KeyHold {
            key,
            hold_flips,
            hold_ms,
        } => {
            let r = bus.dispatch_sync(
                Command::Act {
                    action: Action::KeyHold {
                        key: (*key).to_owned(),
                        hold_flips: *hold_flips,
                        hold_ms: *hold_ms,
                    },
                    auto_step: true,
                },
                Some(WAIT_TIMEOUT),
            );
            *commands += 1;
            if !r.ok {
                return Err(format!("Act(KeyHold {key}) failed: {:?}", r.error));
            }
            trace_events.push((cur_flip, format!("key:{key}")));
        }
        FaultOp::Click {
            x,
            y,
            btn,
            hold_flips,
            settle_flips,
        } => {
            let r = bus.dispatch_sync(
                Command::Act {
                    action: Action::Click {
                        x: Some(*x),
                        y: Some(*y),
                        button: *btn,
                        hold_flips: *hold_flips,
                        hold_ms: None,
                        settle_flips: *settle_flips,
                    },
                    auto_step: true,
                },
                Some(WAIT_TIMEOUT),
            );
            *commands += 1;
            if !r.ok {
                return Err(format!("Act(Click) failed: {:?}", r.error));
            }
            trace_events.push((cur_flip, format!("click:{x},{y}")));
        }
        FaultOp::ClickPoll {
            x,
            y,
            btn,
            hold_flips,
            hold_ms,
        } => {
            let r = bus.dispatch_sync(
                Command::Act {
                    action: Action::ClickPoll {
                        x: Some(*x),
                        y: Some(*y),
                        button: *btn,
                        hold_flips: *hold_flips,
                        hold_ms: *hold_ms,
                    },
                    auto_step: true,
                },
                Some(WAIT_TIMEOUT),
            );
            *commands += 1;
            if !r.ok {
                return Err(format!("Act(ClickPoll) failed: {:?}", r.error));
            }
            trace_events.push((cur_flip, format!("click_poll:{x},{y}")));
        }
        FaultOp::Drag {
            from_x,
            from_y,
            to_x,
            to_y,
            btn,
        } => {
            let r = bus.dispatch_sync(
                Command::Act {
                    action: Action::Drag {
                        from_x: *from_x,
                        from_y: *from_y,
                        to_x: *to_x,
                        to_y: *to_y,
                        button: *btn,
                        step_px: 1,
                    },
                    auto_step: true,
                },
                Some(WAIT_TIMEOUT),
            );
            *commands += 1;
            if !r.ok {
                return Err(format!("Act(Drag) failed: {:?}", r.error));
            }
            trace_events.push((cur_flip, format!("drag:{from_x},{from_y}->{to_x},{to_y}")));
        }
        FaultOp::Chord {
            lead_flips,
            hold_flips,
        } => {
            let r = bus.dispatch_sync(
                Command::Act {
                    action: Action::Chord {
                        keys: vec!["LeftShift".to_owned(), "A".to_owned()],
                        hold_flips: *hold_flips,
                        hold_ms: None,
                        lead_flips: *lead_flips,
                    },
                    auto_step: true,
                },
                Some(WAIT_TIMEOUT),
            );
            *commands += 1;
            if !r.ok {
                return Err(format!("Act(Chord) failed: {:?}", r.error));
            }
            trace_events.push((cur_flip, format!("chord:{lead_flips}")));
        }
        FaultOp::TypeText { text, flip_gap } => {
            let r = bus.dispatch_sync(
                Command::Act {
                    action: Action::TypeText {
                        text: (*text).to_owned(),
                        flip_gap: *flip_gap,
                    },
                    auto_step: true,
                },
                Some(WAIT_TIMEOUT),
            );
            *commands += 1;
            if !r.ok {
                return Err(format!("Act(TypeText) failed: {:?}", r.error));
            }
            trace_events.push((cur_flip, format!("type:{text}")));
        }
        FaultOp::PairedMouseDownUp { x, y, btn } => {
            let r_down = bus.dispatch_sync(
                Command::Act {
                    action: Action::MouseDown {
                        x: Some(*x),
                        y: Some(*y),
                        button: *btn,
                    },
                    auto_step: true,
                },
                Some(WAIT_TIMEOUT),
            );
            *commands += 1;
            if !r_down.ok {
                return Err(format!("Act(MouseDown) failed: {:?}", r_down.error));
            }
            if !bus.held_buttons().contains(btn) {
                return Err(format!(
                    "expected {btn:?} held after MouseDown, held={:?}",
                    bus.held_buttons()
                ));
            }
            let r_up = bus.dispatch_sync(
                Command::Act {
                    action: Action::MouseUp {
                        x: Some(*x),
                        y: Some(*y),
                        button: *btn,
                    },
                    auto_step: true,
                },
                Some(WAIT_TIMEOUT),
            );
            *commands += 1;
            if !r_up.ok {
                return Err(format!("Act(MouseUp) failed: {:?}", r_up.error));
            }
            if bus.held_buttons().contains(btn) {
                return Err(format!("expected {btn:?} released after MouseUp"));
            }
            trace_events.push((cur_flip, format!("down_up:{x},{y}")));
        }
        FaultOp::Batch { x, y } => {
            let r = bus.dispatch_sync(
                Command::Batch {
                    actions: vec![
                        Action::Move {
                            x: *x,
                            y: *y,
                            glide_flips: 1,
                        },
                        Action::KeyHold {
                            key: "Space".to_owned(),
                            hold_flips: 1,
                            hold_ms: None,
                        },
                    ],
                    auto_step: true,
                },
                Some(WAIT_TIMEOUT),
            );
            *commands += 1;
            if !r.ok {
                return Err(format!("Batch failed: {:?}", r.error));
            }
            trace_events.push((cur_flip, format!("batch:{x},{y}")));
        }
        FaultOp::PipeRoute { relative } => {
            let route_text = if *relative {
                "#lego-legacy-route 1\nflip 0 key Space down\nflip 1 key Space up\n".to_owned()
            } else {
                format!(
                    "#lego-legacy-route 1\nflip {} key Space down\nflip {} key Space up\n",
                    cur_flip,
                    cur_flip + 1
                )
            };
            let r = bus.dispatch_sync(
                Command::PipeRoute {
                    route_text,
                    relative: *relative,
                    auto_step: true,
                },
                Some(WAIT_TIMEOUT),
            );
            *commands += 1;
            if !r.ok {
                return Err(format!("PipeRoute failed: {:?}", r.error));
            }
            trace_events.push((cur_flip, format!("pipe:{relative}")));
        }
        FaultOp::OwnerSwitch { human_x, human_y } => {
            // 1. Agent mode ignores stray human key presses.
            let r_agent = bus.dispatch(Command::SetOwner(InputOwner::Agent));
            *commands += 1;
            if !r_agent.ok {
                return Err("SetOwner(Agent) failed".to_owned());
            }
            human.push(
                cur_flip,
                Input::Key {
                    code: STRAY_HUMAN_KEY_X,
                    down: true,
                },
            );
            let r_step0 = bus.dispatch_sync(Command::Step { flips: 1 }, Some(WAIT_TIMEOUT));
            *commands += 1;
            if !r_step0.ok || r_step0.status.held_keys.contains(&STRAY_HUMAN_KEY_X) {
                return Err("Agent mode leaked stray human key press".to_owned());
            }

            // 2. Human mode delivers balanced human move + key press/release.
            let f1 = bus.status().flip.unwrap_or(0);
            let r_hum = bus.dispatch(Command::SetOwner(InputOwner::Human));
            *commands += 1;
            if !r_hum.ok {
                return Err("SetOwner(Human) failed".to_owned());
            }
            human.push(
                f1,
                Input::Move {
                    x: *human_x,
                    y: *human_y,
                },
            );
            human.push(
                f1,
                Input::Key {
                    code: BALANCED_HUMAN_KEY_S,
                    down: true,
                },
            );
            human.push(
                f1 + 1,
                Input::Key {
                    code: BALANCED_HUMAN_KEY_S,
                    down: false,
                },
            );
            let r_step1 = bus.dispatch_sync(Command::Step { flips: 2 }, Some(WAIT_TIMEOUT));
            *commands += 1;
            if !r_step1.ok || r_step1.status.held_keys.contains(&BALANCED_HUMAN_KEY_S) {
                return Err("Human balanced press/release left key held".to_owned());
            }

            // 3. Shared mode merges human move and agent KeyHold cleanly.
            let f2 = bus.status().flip.unwrap_or(0);
            let r_sh = bus.dispatch(Command::SetOwner(InputOwner::Shared));
            *commands += 1;
            if !r_sh.ok {
                return Err("SetOwner(Shared) failed".to_owned());
            }
            human.push(
                f2,
                Input::Move {
                    x: (*human_x + 1).min(3),
                    y: (*human_y + 1).min(3),
                },
            );
            let r_sh_act = bus.dispatch_sync(
                Command::Act {
                    action: Action::KeyHold {
                        key: "Space".to_owned(),
                        hold_flips: 1,
                        hold_ms: None,
                    },
                    auto_step: true,
                },
                Some(WAIT_TIMEOUT),
            );
            *commands += 1;
            if !r_sh_act.ok {
                return Err("Shared Act(KeyHold) failed".to_owned());
            }

            // Return to Agent owner.
            let r_back = bus.dispatch(Command::SetOwner(InputOwner::Agent));
            *commands += 1;
            if !r_back.ok {
                return Err("SetOwner(Agent) restore failed".to_owned());
            }
            trace_events.push((cur_flip, format!("owner_switch:{human_x},{human_y}")));
        }
        FaultOp::ClearQueueMidHold => {
            // Clear any carry-over owed relative delta first so both `KeyHold` and
            // in-place `Click` start on the immediate next flip across all 4 MouseModes.
            let _ = bus.dispatch(Command::ClearQueue);
            *commands += 1;
            // Schedule a 5-flip KeyHold + Click, advance 1 flip so both Down events
            // have fired, then ClearQueue mid-hold and step 1 flip to confirm
            // unpaired synthetic releases clear both held key and held button.
            let r_sched = bus.dispatch(Command::Batch {
                actions: vec![
                    Action::KeyHold {
                        key: "W".to_owned(),
                        hold_flips: 5,
                        hold_ms: None,
                    },
                    Action::Click {
                        x: None,
                        y: None,
                        button: Button::Left,
                        hold_flips: 5,
                        hold_ms: None,
                        settle_flips: 0,
                    },
                ],
                auto_step: false,
            });
            *commands += 1;
            if !r_sched.ok {
                return Err(format!(
                    "ClearQueueMidHold schedule failed: {:?}",
                    r_sched.error
                ));
            }
            let r_hold = bus.dispatch_sync(Command::Step { flips: 1 }, Some(WAIT_TIMEOUT));
            *commands += 1;
            if !r_hold.ok
                || !r_hold.status.held_keys.contains(&CLEAR_HOLD_KEY_W)
                || !bus.held_buttons().contains(&Button::Left)
            {
                return Err(format!(
                    "expected W and Left held mid-hold, got keys={:?} btns={:?}",
                    r_hold.status.held_keys,
                    bus.held_buttons()
                ));
            }
            let r_clear = bus.dispatch(Command::ClearQueue);
            *commands += 1;
            match r_clear.data {
                ResponseData::Cleared { cleared } if r_clear.ok && cleared > 0 => {}
                other => {
                    return Err(format!("ClearQueue mid-hold unexpected reply: {other:?}"));
                }
            }
            let r_rel = bus.dispatch_sync(Command::Step { flips: 1 }, Some(WAIT_TIMEOUT));
            *commands += 1;
            if !r_rel.ok
                || r_rel.status.held_keys.contains(&CLEAR_HOLD_KEY_W)
                || bus.held_buttons().contains(&Button::Left)
            {
                return Err(format!(
                    "ClearQueue mid-hold left stuck inputs: keys={:?} btns={:?}",
                    r_rel.status.held_keys,
                    bus.held_buttons()
                ));
            }
            trace_events.push((cur_flip, "clear_mid_hold:ok".to_owned()));
        }
        FaultOp::LivePauseStep { pace } => {
            let b = bus.dispatch_batch(vec![
                Command::SetMode {
                    mode: ExecMode::Live,
                    step_uncapped: Some(false),
                    pace_route: Some(false),
                },
                Command::Pause,
                Command::SetPace(*pace),
            ]);
            *commands += 3;
            if !b.ok {
                return Err("LivePauseStep batch failed".to_owned());
            }
            let r_step = bus.dispatch_sync(Command::Step { flips: 2 }, Some(WAIT_TIMEOUT));
            *commands += 1;
            if !r_step.ok {
                return Err("LivePauseStep Step(2) failed".to_owned());
            }
            let r_back = bus.dispatch(Command::SetMode {
                mode: ExecMode::Step,
                step_uncapped: Some(true),
                pace_route: Some(false),
            });
            *commands += 1;
            if !r_back.ok {
                return Err("LivePauseStep restore Step mode failed".to_owned());
            }
            trace_events.push((cur_flip, "live_pause_step:2".to_owned()));
        }
        FaultOp::InvalidFaults => {
            let before = bus.status();
            let bad_chord = bus.dispatch(Command::Act {
                action: Action::Chord {
                    keys: Vec::new(),
                    hold_flips: 1,
                    hold_ms: None,
                    lead_flips: 0,
                },
                auto_step: false,
            });
            *commands += 1;
            if bad_chord.ok
                || !bad_chord
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("chord requires at least one key"))
            {
                return Err(format!(
                    "empty chord must be rejected with exact error, got {bad_chord:?}"
                ));
            }
            let bad_key = bus.dispatch(Command::Act {
                action: Action::KeyHold {
                    key: "NoSuchKey999".to_owned(),
                    hold_flips: 1,
                    hold_ms: None,
                },
                auto_step: false,
            });
            *commands += 1;
            if bad_key.ok
                || !bad_key
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("unknown") && e.contains("NoSuchKey999"))
            {
                return Err(format!(
                    "unknown key must be rejected with exact error, got {bad_key:?}"
                ));
            }
            let bad_route = bus.dispatch(Command::PipeRoute {
                route_text: "not a valid route line\n".to_owned(),
                relative: true,
                auto_step: false,
            });
            *commands += 1;
            if bad_route.ok
                || !bad_route
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("invalid route") && e.contains("flip"))
            {
                return Err(format!(
                    "malformed PipeRoute must be rejected with exact error, got {bad_route:?}"
                ));
            }
            let after = bus.status();
            if after.pending_actions != before.pending_actions
                || after.flip != before.flip
                || after.held_keys != before.held_keys
                || after.owner != before.owner
                || after.mode != before.mode
                || after.paused != before.paused
            {
                return Err(format!(
                    "rejected invalid commands mutated bus state: before={before:?} after={after:?}"
                ));
            }
            trace_events.push((cur_flip, "invalid_faults:rejected".to_owned()));
        }
    }
    Ok(())
}

struct DriverBResult {
    commands: u64,
    aborts: u64,
    snapshots: u64,
    restores: u64,
    rewinds: u64,
    trace_events: Vec<(u64, String)>,
}

fn run_scenario_b(
    fixture: TitleFixture,
    defer_pause: bool,
    rng: &mut SimRng,
    trace: &mut Fnv1a64,
) -> Result<ScenarioBResult, String> {
    let start_val = rng.next_u32();
    let prog = multi_flip_stub(SCENARIO_B_TOTAL_FLIPS, start_val);
    let abort_flip = rng.gen_range_u64(2, 6);
    let calm_flips = rng.gen_range_u64(8, 13);
    let ops = build_fault_burst_plan(rng);

    // Pre-abort route: holds KEY_A + Left button starting at flip 1, plus a
    // post-abort sentinel key Z that must never fire once aborted.
    let mut route_b = Route::new();
    route_b.push((1, 0), Input::Move { x: 2, y: 2 });
    route_b.push(
        (1, 0),
        Input::Key {
            code: ROUTE_HELD_KEY_A,
            down: true,
        },
    );
    route_b.push((1, 0), Input::Down(Button::Left));
    route_b.push(
        (abort_flip + 4, 0),
        Input::Key {
            code: ABORTED_SENTINEL_KEY_Z,
            down: true,
        },
    );
    route_b.push(
        (abort_flip + 6, 0),
        Input::Key {
            code: ABORTED_SENTINEL_KEY_Z,
            down: false,
        },
    );
    route_b.push(
        (abort_flip + 6, 0),
        Input::Key {
            code: ROUTE_HELD_KEY_A,
            down: false,
        },
    );
    route_b.push((abort_flip + 6, 0), Input::Up(Button::Left));

    let sim_host = SimHeadless::new().with_discard_history();
    let human = sim_host.human_injector();
    let mut control = ControlHost::new(
        sim_host,
        ControlConfig {
            title: fixture.title,
            mode: ExecMode::Step,
            owner: InputOwner::Agent,
            start_paused: false,
            step_uncapped: true,
            pace: 1.0,
            pace_route: true,
        },
    )
    .with_deferred_pause(defer_pause);
    let bus = control.bus();

    let mut ctrl_machine = Machine::new(fixture.title, &mut control)
        .map_err(|e| format!("scenario B ctrl machine: {e}"))?;
    ctrl_machine
        .load_stub()
        .map_err(|e| format!("scenario B load_stub: {e}"))?;
    ctrl_machine
        .arena
        .write(stub::ENTRY, &prog)
        .map_err(|e| format!("scenario B write prog: {e}"))?;
    ctrl_machine.route = Some(route_b);
    ctrl_machine.recording = Some(Route::new());
    if defer_pause {
        ctrl_machine.attach_control_bus(bus.clone());
    }

    let mut ctrl_log_guard = RunLogGuard::create("sim-b-ctrl")?;

    let driver_bus = bus.clone();
    let driver = thread::spawn(move || -> Result<DriverBResult, String> {
        let mut guard = CloseOnDrop::new(driver_bus.clone());
        let mut commands = 0u64;
        let mut aborts = 0u64;
        let mut snapshots = 0u64;
        let mut restores = 0u64;
        let mut rewinds = 0u64;
        let mut trace_events: Vec<(u64, String)> = Vec::new();

        // 1. Wait at flip 0, advance to `abort_flip` mid-hold, assert mirrored route state.
        let st0 = driver_bus.wait_until_paused(Some(WAIT_TIMEOUT));
        if !st0.paused || st0.flip != Some(0) {
            return Err(format!("scenario B expected flip 0 pause, got {st0:?}"));
        }
        let step_to_abort =
            driver_bus.dispatch_sync(Command::Step { flips: abort_flip }, Some(WAIT_TIMEOUT));
        commands += 1;
        if !step_to_abort.ok || step_to_abort.status.flip != Some(abort_flip) {
            return Err(format!(
                "scenario B failed stepping to abort_flip {abort_flip}: {step_to_abort:?}"
            ));
        }
        if !step_to_abort.status.route_active
            || !step_to_abort.status.held_keys.contains(&ROUTE_HELD_KEY_A)
            || !driver_bus.held_buttons().contains(&Button::Left)
        {
            return Err(format!(
                "scenario B route hold not mirrored before abort: status={:?} btns={:?}",
                step_to_abort.status,
                driver_bus.held_buttons()
            ));
        }

        // 2. Atomic dispatch_batch: AbortRoute + SetMode + SetOwner + ClearQueue.
        let abort_resp = driver_bus.dispatch_batch(vec![
            Command::AbortRoute,
            Command::SetMode {
                mode: ExecMode::Step,
                step_uncapped: Some(true),
                pace_route: Some(false),
            },
            Command::SetOwner(InputOwner::Agent),
            Command::ClearQueue,
        ]);
        commands += 4;
        aborts += 1;
        if !abort_resp.ok
            || abort_resp.status.route_active
            || abort_resp.status.route_remaining != 0
        {
            return Err(format!(
                "scenario B immediate post-abort sync failed: {:?}",
                abort_resp.status
            ));
        }
        if defer_pause {
            // Inspect barrier runs after `drain_route_abort(m)` inside `pause_loop`,
            // proving bus held_keys/held_buttons cleared before even stepping.
            match driver_bus.request_inspect(InspectQuery::Route, Some(WAIT_TIMEOUT)) {
                InspectReply::Text(_) => {}
                other => {
                    return Err(format!(
                        "scenario B post-abort inspect barrier failed: {other:?}"
                    ));
                }
            }
            commands += 1;
            let mid_st = driver_bus.status();
            if !mid_st.held_keys.is_empty() || !driver_bus.held_buttons().is_empty() {
                return Err(format!(
                    "scenario B defer_pause drain_route_abort left held inputs: keys={:?} btns={:?}",
                    mid_st.held_keys,
                    driver_bus.held_buttons()
                ));
            }
        }

        // Step 1 flip so synthetic abort releases deliver to guest state in both modes.
        let post_abort = driver_bus.dispatch_sync(Command::Step { flips: 1 }, Some(WAIT_TIMEOUT));
        commands += 1;
        if !post_abort.ok
            || post_abort.status.route_active
            || post_abort.status.route_remaining != 0
            || !post_abort.status.held_keys.is_empty()
            || !driver_bus.held_buttons().is_empty()
        {
            return Err(format!(
                "scenario B post-abort step left route/held state dirty: status={:?} btns={:?}",
                post_abort.status,
                driver_bus.held_buttons()
            ));
        }
        trace_events.push((abort_flip, format!("abort:defer={defer_pause}")));

        // 3. Execute first half of randomized fault burst.
        let split_a = ops.len() / 3;
        let split_b = (ops.len() * 2) / 3;
        for op in ops.get(..split_a).unwrap_or(&[]) {
            execute_fault_op(&driver_bus, &human, op, &mut commands, &mut trace_events)?;
        }

        // 4. Live LLSNAP v2 SnapshotOp::Save -> diverge -> RestoreSlot (when defer_pause)
        //    OR verify clean 503 error without deadlock (when !defer_pause).
        if defer_pause {
            let (snap_flip, snap_cursor, snap_digest) = match driver_bus.request_snapshot_op(
                SnapshotOp::Save {
                    name: Some("b-slot".to_owned()),
                    path: None,
                },
                Some(WAIT_TIMEOUT),
            ) {
                SnapshotReply::Saved {
                    flip,
                    cursor,
                    digest,
                    ..
                } => {
                    snapshots += 1;
                    (flip, cursor, digest)
                }
                other => {
                    return Err(format!(
                        "scenario B SnapshotOp::Save failed: {other:?} status={:?} trace={trace_events:?}",
                        driver_bus.status()
                    ));
                }
            };
            commands += 1;

            for op in ops.get(split_a..split_b).unwrap_or(&[]) {
                execute_fault_op(&driver_bus, &human, op, &mut commands, &mut trace_events)?;
            }

            match driver_bus.request_snapshot_op(
                SnapshotOp::RestoreSlot {
                    name: "b-slot".to_owned(),
                },
                Some(WAIT_TIMEOUT),
            ) {
                SnapshotReply::Restored {
                    flip,
                    cursor,
                    digest,
                    digest_match,
                    mode,
                    ..
                } => {
                    if !digest_match
                        || flip != snap_flip
                        || cursor != snap_cursor
                        || digest != snap_digest
                        || mode != "llsnap_v2"
                    {
                        return Err(format!(
                            "scenario B RestoreSlot mismatch: flip={flip}/{snap_flip} cursor={cursor}/{snap_cursor} digest_match={digest_match} mode={mode}"
                        ));
                    }
                    restores += 1;
                    trace_events.push((flip, format!("restore:{digest}")));
                }
                other => return Err(format!("scenario B RestoreSlot failed: {other:?}")),
            }
            commands += 1;

            // Negative check: unknown slot returns 404.
            match driver_bus.request_snapshot_op(
                SnapshotOp::RestoreSlot {
                    name: "missing-slot".to_owned(),
                },
                Some(WAIT_TIMEOUT),
            ) {
                SnapshotReply::Error { status: 404, .. } => {}
                other => {
                    return Err(format!(
                        "scenario B missing slot expected 404, got {other:?}"
                    ));
                }
            }
            commands += 1;

            // Advance a couple flips, capture bookmark, diverge, then request_rewind!
            let adv = driver_bus.dispatch_sync(Command::Step { flips: 2 }, Some(WAIT_TIMEOUT));
            commands += 1;
            if !adv.ok {
                return Err("scenario B pre-bookmark step failed".to_owned());
            }
            let bm = driver_bus
                .save_bookmark("b-bm".to_owned(), Some(WAIT_TIMEOUT))
                .map_err(|e| format!("scenario B save_bookmark failed: {e}"))?;
            commands += 1;
            snapshots += 1;

            for op in ops.get(split_b..).unwrap_or(&[]) {
                execute_fault_op(&driver_bus, &human, op, &mut commands, &mut trace_events)?;
            }

            let rw = driver_bus
                .request_rewind("b-bm", Some(WAIT_TIMEOUT))
                .map_err(|e| format!("scenario B request_rewind failed: {e}"))?;
            commands += 1;
            if !rw.digest_match
                || rw.flip != bm.flip
                || rw.cursor != bm.cursor
                || rw.digest != bm.digest
                || rw.mode != "llsnap_v2"
            {
                return Err(format!(
                    "scenario B rewind mismatch: got {rw:?}, expected flip={} cursor={} digest={}",
                    bm.flip, bm.cursor, bm.digest
                ));
            }
            rewinds += 1;
            trace_events.push((rw.flip, format!("rewind:{}", rw.digest)));

            // Negative check: unknown bookmark returns exact error (`PROG-019`).
            match driver_bus.request_rewind("no-such-bookmark", Some(WAIT_TIMEOUT)) {
                Err(msg)
                    if msg.contains("unknown bookmark") && msg.contains("no-such-bookmark") => {}
                other => {
                    return Err(format!(
                        "scenario B unknown bookmark rewind expected unknown-bookmark error, got {other:?}"
                    ));
                }
            }
            commands += 1;

            // Run a final short post-rewind action so the timeline continues cleanly past the bookmark.
            let post_rw = driver_bus.dispatch_sync(
                Command::Act {
                    action: Action::KeyHold {
                        key: "Space".to_owned(),
                        hold_flips: 1,
                        hold_ms: None,
                    },
                    auto_step: true,
                },
                Some(WAIT_TIMEOUT),
            );
            commands += 1;
            if !post_rw.ok {
                return Err("scenario B post-rewind KeyHold failed".to_owned());
            }
        } else {
            // Without machine observer attached, inspect/snapshot return 503 cleanly.
            match driver_bus.request_inspect(InspectQuery::Cpu, Some(WAIT_TIMEOUT)) {
                InspectReply::Error { status: 503, .. } => {}
                other => {
                    return Err(format!(
                        "scenario B !defer_pause inspect expected 503, got {other:?}"
                    ));
                }
            }
            match driver_bus.request_snapshot_op(
                SnapshotOp::Save {
                    name: Some("unattached".to_owned()),
                    path: None,
                },
                Some(WAIT_TIMEOUT),
            ) {
                SnapshotReply::Error { status: 503, .. } => {}
                other => {
                    return Err(format!(
                        "scenario B !defer_pause snapshot expected 503, got {other:?}"
                    ));
                }
            }
            commands += 2;
            for op in ops.get(split_a..).unwrap_or(&[]) {
                execute_fault_op(&driver_bus, &human, op, &mut commands, &mut trace_events)?;
            }
        }

        // 5. Calm phase: ClearQueue + clean flips with zero faults.
        let calm_prep = driver_bus.dispatch_batch(vec![
            Command::SetOwner(InputOwner::Agent),
            Command::SetMode {
                mode: ExecMode::Step,
                step_uncapped: Some(true),
                pace_route: Some(false),
            },
            Command::ClearQueue,
        ]);
        commands += 3;
        if !calm_prep.ok {
            return Err("scenario B calm phase prep failed".to_owned());
        }
        let calm_step =
            driver_bus.dispatch_sync(Command::Step { flips: calm_flips }, Some(WAIT_TIMEOUT));
        commands += 1;
        if !calm_step.ok {
            return Err("scenario B calm phase step failed".to_owned());
        }
        let calm_st = calm_step.status;
        if !calm_st.held_keys.is_empty()
            || !driver_bus.held_buttons().is_empty()
            || calm_st.pending_actions != 0
            || calm_st.route_active
        {
            return Err(format!(
                "scenario B calm phase invariants violated: status={calm_st:?} btns={:?}",
                driver_bus.held_buttons()
            ));
        }
        if defer_pause {
            match driver_bus.request_inspect(InspectQuery::Win32, Some(WAIT_TIMEOUT)) {
                InspectReply::Json(js) => {
                    if !js.contains("\"held_keys\":[]")
                        || !js.contains("\"mouse_left_down\":false")
                        || !js.contains("\"mouse_right_down\":false")
                    {
                        return Err(format!(
                            "scenario B calm phase guest Win32 state has stuck input: {js}"
                        ));
                    }
                }
                other => return Err(format!("scenario B calm Win32 inspect failed: {other:?}")),
            }
            commands += 1;
        }
        trace_events.push((calm_st.flip.unwrap_or(0), format!("calm:{calm_flips}")));

        // 6. Resume to finish cleanly via INT_EXIT.
        let done = driver_bus.dispatch(Command::Resume);
        commands += 1;
        if !done.ok {
            return Err("scenario B final Resume failed".to_owned());
        }
        guard.disarm();
        Ok(DriverBResult {
            commands,
            aborts,
            snapshots,
            restores,
            rewinds,
            trace_events,
        })
    });

    let ctrl_finish = ctrl_machine.run(&mut control, ctrl_log_guard.log_mut()?, STUB_BUDGET);
    let ctrl_digest = ctrl_machine.state_digest();
    control.mark_finished(&ctrl_finish, &ctrl_digest);

    let DriverBResult {
        commands,
        aborts,
        snapshots,
        restores,
        rewinds,
        trace_events,
    } = driver
        .join()
        .map_err(|_| "scenario B driver panicked".to_owned())??;

    if ctrl_finish.outcome
        != (Outcome::Exited {
            code: SCENARIO_B_TOTAL_FLIPS,
        })
    {
        return Err(format!(
            "scenario B unexpected outcome: {:?}",
            ctrl_finish.outcome
        ));
    }

    // Verify guest state has zero stuck inputs and aborted sentinel never fired.
    if !ctrl_machine.state.keys_down.is_empty()
        || ctrl_machine.state.mouse_down
        || ctrl_machine.state.right_down
    {
        return Err(format!(
            "scenario B guest finished with stuck inputs: keys={:?} left={} right={}",
            ctrl_machine.state.keys_down,
            ctrl_machine.state.mouse_down,
            ctrl_machine.state.right_down
        ));
    }
    let sentinel_fired = ctrl_machine.input.iter().any(|(_, ev)| {
        matches!(
            ev,
            Input::Key {
                code: ABORTED_SENTINEL_KEY_Z,
                ..
            }
        )
    });
    if sentinel_fired {
        return Err("scenario B aborted route sentinel key Z fired after AbortRoute".to_owned());
    }
    let stray_human_fired = ctrl_machine.input.iter().any(|(_, ev)| {
        matches!(
            ev,
            Input::Key {
                code: STRAY_HUMAN_KEY_X,
                ..
            }
        )
    });
    if stray_human_fired {
        return Err("scenario B stray human key X leaked under InputOwner::Agent".to_owned());
    }

    // 7. Replay `machine.recording` on bare `Headless` and assert bit-exact parity.
    let recorded = ctrl_machine
        .recording
        .take()
        .ok_or_else(|| "scenario B missing recording".to_owned())?;
    let recorded_text = recorded.to_text();
    let parsed_route = Route::parse(&recorded_text)
        .map_err(|e| format!("scenario B parse recorded route: {e}"))?;

    let mut replay_host = Headless::new();
    let mut replay_machine = Machine::new(fixture.title, &mut replay_host)
        .map_err(|e| format!("scenario B replay machine: {e}"))?;
    replay_machine
        .load_stub()
        .map_err(|e| format!("scenario B replay load_stub: {e}"))?;
    replay_machine
        .arena
        .write(stub::ENTRY, &prog)
        .map_err(|e| format!("scenario B replay write prog: {e}"))?;
    replay_machine.route = Some(parsed_route);
    let mut replay_log_guard = RunLogGuard::create("sim-b-replay")?;
    let replay_finish =
        replay_machine.run(&mut replay_host, replay_log_guard.log_mut()?, STUB_BUDGET);
    let replay_digest = replay_machine.state_digest();

    if replay_finish != ctrl_finish {
        return Err(format!(
            "scenario B recording replay Finish mismatch: replay={replay_finish:?} vs ctrl={ctrl_finish:?}"
        ));
    }
    if replay_digest != ctrl_digest {
        return Err(format!(
            "scenario B recording replay digest mismatch: replay={replay_digest} vs ctrl={ctrl_digest}"
        ));
    }

    trace.write_bool(defer_pause);
    trace.write_u64(ctrl_finish.flips);
    trace.write_u64(ctrl_finish.cursor);
    trace.write_str(&ctrl_digest);
    trace.write_str(&recorded_text);
    for (flip, label) in &trace_events {
        trace.write_u64(*flip);
        trace.write_str(label);
    }

    Ok(ScenarioBResult {
        flips: ctrl_finish.flips,
        commands,
        aborts,
        snapshots,
        restores,
        rewinds,
        calm_flips,
    })
}

// ---------------------------------------------------------------------------
// Scenario C: 4-MouseMode cursor kinematics & SetCursor(NULL)/ShowCursor parity
// ---------------------------------------------------------------------------

struct ScenarioCResult {
    flips: u64,
    commands: u64,
}

fn run_scenario_c(
    fixture: TitleFixture,
    rng: &mut SimRng,
    trace: &mut Fnv1a64,
) -> Result<ScenarioCResult, String> {
    let sim_host = SimHeadless::new().with_discard_history();
    let human = sim_host.human_injector();
    let mut control = ControlHost::new(
        sim_host,
        ControlConfig {
            title: fixture.title,
            mode: ExecMode::Live,
            owner: InputOwner::Agent,
            start_paused: false,
            step_uncapped: true,
            pace: 1.0,
            pace_route: false,
        },
    );
    let bus = control.bus();
    let mode = fixture.title.guide.mouse_mode;
    let (w, h) = fixture.title.guide.resolution;
    let mut bgra = vec![0x20u8; (w as usize) * (h as usize) * 4];
    let opaque_cursor = Cursor {
        width: 1,
        height: 1,
        hot: (0, 0),
        pixels: vec![0xff, 0xff, 0xff, 0xff],
    };
    let blank_cursor = Cursor::none();

    let mut guest_shown = matches!(mode, MouseMode::AbsoluteKept);
    let mut guest_pointer = match mode {
        MouseMode::RelativeSteered { recenter, .. } => recenter,
        _ => ((w as i32) / 2, (h as i32) / 2),
    };
    let mut commands = 0u64;

    // Seed explicit coverage of all 4 `(pointer_shown, cursor_blank)` pairs in
    // the first 4 flips, then randomize transitions across the remaining flips.
    let explicit_vis = [(true, false), (true, true), (false, false), (false, true)];

    for flip in 0..CURSOR_SIM_FLIPS {
        let prev_shown = guest_shown;
        let guest_blank = if let Some(&(shown, blank)) = explicit_vis.get(flip as usize) {
            guest_shown = shown;
            control.show_pointer(shown);
            control.pointer_shape(if blank {
                Some(&blank_cursor)
            } else {
                Some(&opaque_cursor)
            });
            blank
        } else {
            if rng.next_bool() {
                guest_shown = !guest_shown;
                control.show_pointer(guest_shown);
            }
            match rng.gen_range_usize(0, 3) {
                0 => {
                    control.pointer_shape(Some(&blank_cursor));
                    true
                }
                1 => {
                    control.pointer_shape(Some(&opaque_cursor));
                    false
                }
                _ => {
                    control.pointer_shape(None);
                    false
                }
            }
        };

        // In RelativeSteered, simulate per-flip `SetCursorPos(recenter)` when steered.
        if let MouseMode::RelativeSteered { recenter, .. } = mode {
            if !guest_shown {
                control.put_pointer(recenter.0, recenter.1);
                guest_pointer = recenter;
            }
        }

        // Exercise Agent / Human / Shared move arbitration.
        let owner = match rng.gen_range_usize(0, 3) {
            0 => InputOwner::Agent,
            1 => InputOwner::Human,
            _ => InputOwner::Shared,
        };
        let r_owner = bus.dispatch(Command::SetOwner(owner));
        commands += 1;
        if !r_owner.ok {
            return Err("scenario C SetOwner failed".to_owned());
        }
        if matches!(owner, InputOwner::Agent | InputOwner::Shared) {
            let act = if rng.next_bool() {
                Action::Move {
                    x: rng.gen_range_i32(20, (w as i32) - 20),
                    y: rng.gen_range_i32(20, (h as i32) - 20),
                    glide_flips: 1,
                }
            } else {
                Action::MouseDelta {
                    dx: f64::from(rng.gen_range_i32(-40, 40)),
                    dy: f64::from(rng.gen_range_i32(-30, 30)),
                    flips: 1,
                    scale_x: None,
                    scale_y: None,
                }
            };
            let r_act = bus.dispatch(Command::Act {
                action: act,
                auto_step: false,
            });
            commands += 1;
            if !r_act.ok {
                return Err(format!("scenario C Act failed: {:?}", r_act.error));
            }
        }
        if matches!(owner, InputOwner::Human | InputOwner::Shared) {
            human.push(
                flip,
                Input::Move {
                    x: rng.gen_range_i32(10, (w as i32) - 10),
                    y: rng.gen_range_i32(10, (h as i32) - 10),
                },
            );
        }

        // Mutate one BGRA pixel deterministically so frame diff is active.
        let px_off = ((flip as usize) % ((w as usize) * (h as usize))) * 4;
        if let Some([b, g, r, a]) = bgra.get_mut(px_off..px_off + 4) {
            *b = b.wrapping_add(13);
            *g = g.wrapping_add(29);
            *r = r.wrapping_add(47);
            *a = 0xff;
        }

        control.present(&Frame {
            width: w,
            height: h,
            pitch: w * 4,
            pixels: &bgra,
        });
        let declared_nanos = (flip + 1).saturating_mul(SIM_FLIP_MILLIS * 1_000_000);
        let _ = control.pace(declared_nanos);
        control.observe_flip(&FlipMeta {
            flip,
            clock_nanos: declared_nanos,
            cursor: (flip + 1) * 1000,
            instructions_passed: 0,
            pointer_shown: guest_shown,
            pointer_pos: guest_pointer,
            route_active: false,
            route_remaining: 0,
        });

        let status = bus.status();
        let snap = bus
            .latest_frame()
            .ok_or_else(|| format!("scenario C flip {flip}: missing latest_frame"))?;
        let model_visible = CursorModel::overlay_visible(status.pointer_shown, status.cursor_blank);
        let wire = ws::encode_binary_frame_with_pointer_state(
            ws::FRAME_FLAG_PNG_KEYFRAME,
            snap.flip,
            snap.width,
            snap.height,
            snap.pointer_pos,
            snap.pointer_shown,
            snap.cursor_blank,
            b"sim",
        );
        let decoded = ws::decode_binary_frame(&wire)
            .ok_or_else(|| format!("scenario C flip {flip}: ws decode failed"))?;

        // Single-source cursor visibility & pointer-state parity every flip.
        if status.pointer_shown != guest_shown || snap.pointer_shown != guest_shown {
            return Err(format!(
                "scenario C flip {flip}: pointer_shown mismatch status={} snap={} expected={guest_shown}",
                status.pointer_shown, snap.pointer_shown
            ));
        }
        if status.cursor_blank != guest_blank || snap.cursor_blank != guest_blank {
            return Err(format!(
                "scenario C flip {flip}: cursor_blank mismatch status={} snap={} expected={guest_blank}",
                status.cursor_blank, snap.cursor_blank
            ));
        }
        if status.cursor_visible != model_visible
            || snap.cursor_visible != model_visible
            || decoded.cursor_visible() != model_visible
        {
            return Err(format!(
                "scenario C flip {flip}: cursor_visible parity mismatch status={} snap={} model={model_visible} ws={}",
                status.cursor_visible,
                snap.cursor_visible,
                decoded.cursor_visible()
            ));
        }
        if decoded.pointer != Some((snap.pointer_pos, snap.pointer_shown)) {
            return Err(format!(
                "scenario C flip {flip}: ws decoded pointer mismatch {:?} vs {:?}",
                decoded.pointer,
                (snap.pointer_pos, snap.pointer_shown)
            ));
        }

        // Mode-specific kinematic invariants.
        if mode.is_relative() {
            let (vx, vy) = status.pointer_pos;
            if !(0..w as i32).contains(&vx) || !(0..h as i32).contains(&vy) {
                return Err(format!(
                    "scenario C flip {flip}: relative visual cursor ({vx}, {vy}) escaped {w}x{h}"
                ));
            }
        }
        if let MouseMode::SoftwareRelative { start_pos, .. } = mode {
            if prev_shown && !guest_shown && status.pointer_pos != start_pos {
                return Err(format!(
                    "scenario C flip {flip}: SoftwareRelative true->false did not re-anchor to {start_pos:?}, got {:?}",
                    status.pointer_pos
                ));
            }
        }
        if let MouseMode::RelativeSteered { recenter, .. } = mode {
            if !guest_shown && status.hw_pointer_pos != recenter {
                return Err(format!(
                    "scenario C flip {flip}: RelativeSteered hw_pointer {:?} != recenter {recenter:?}",
                    status.hw_pointer_pos
                ));
            }
        }

        // Poll emitted inputs and mirror guest pointer anchor for the next flip.
        let emitted = control.poll_input(flip);
        for ev in emitted {
            if let Input::Move { x, y } = ev {
                guest_pointer = (x, y);
            }
        }

        trace.write_u64(flip);
        trace.write_i32(status.pointer_pos.0);
        trace.write_i32(status.pointer_pos.1);
        trace.write_bool(status.pointer_shown);
        trace.write_bool(status.cursor_blank);
        trace.write_bool(status.cursor_visible);
    }

    // Calm cleanup on Scenario C bus.
    let clear_resp = bus.dispatch_batch(vec![
        Command::SetOwner(InputOwner::Agent),
        Command::ClearQueue,
    ]);
    commands += 2;
    if !clear_resp.ok || clear_resp.status.pending_actions != 0 {
        return Err(format!(
            "scenario C calm clear failed: {:?}",
            clear_resp.status
        ));
    }

    Ok(ScenarioCResult {
        flips: CURSOR_SIM_FLIPS,
        commands,
    })
}

// ---------------------------------------------------------------------------
// Top-level pure `run_seed(seed)` orchestrator
// ---------------------------------------------------------------------------

fn run_seed(seed: u64) -> Result<SimSummary, String> {
    ensure_runs_root();
    let fixture = select_fixture(seed);
    let mut rng = SimRng::new(seed);
    let defer_pause = rng.next_bool();
    let mut trace = Fnv1a64::new();
    trace.write_u64(seed);
    trace.write_str(fixture.mode_label);

    let a = run_scenario_a(seed, fixture, &mut rng, &mut trace).inspect_err(|err| {
        eprintln!("{}", format_error_json(seed, fixture.mode_label, err));
    })?;
    let b = run_scenario_b(fixture, defer_pause, &mut rng, &mut trace).inspect_err(|err| {
        eprintln!("{}", format_error_json(seed, fixture.mode_label, err));
    })?;
    let c = run_scenario_c(fixture, &mut rng, &mut trace).inspect_err(|err| {
        eprintln!("{}", format_error_json(seed, fixture.mode_label, err));
    })?;

    Ok(SimSummary {
        seed,
        mouse_mode: fixture.mode_label,
        flips: a.flips.saturating_add(b.flips).saturating_add(c.flips),
        commands: a
            .commands
            .saturating_add(b.commands)
            .saturating_add(c.commands),
        aborts: b.aborts,
        snapshots: a.snapshots.saturating_add(b.snapshots),
        restores: b.restores,
        rewinds: b.rewinds,
        audio_blocks: a.audio_blocks,
        audio_dropped: a.audio_dropped,
        calm_flips: b.calm_flips,
        baseline_digest: a.baseline_digest,
        controlled_digest: a.controlled_digest,
        trace_digest: trace.finish(),
        ok: true,
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn seeded_control_sim_suite() -> Result<(), String> {
    let seeds = load_seed_schedule()?;
    let mut seen_modes = [false; 4];
    let mut seen_defer_false = false;
    let mut seen_defer_true = false;
    for &seed in &seeds {
        let summary = run_seed(seed)?;
        if !summary.ok {
            return Err(format!("seed {seed} reported ok=false"));
        }
        eprintln!("{}", summary.to_json());
        if summary.restores > 0 && summary.rewinds > 0 {
            seen_defer_true = true;
        } else {
            seen_defer_false = true;
        }
        for (i, fixture) in TITLE_FIXTURES.iter().enumerate() {
            if fixture.mode_label == summary.mouse_mode {
                if let Some(slot) = seen_modes.get_mut(i) {
                    *slot = true;
                }
            }
        }
    }
    if seeds.len() >= TITLE_FIXTURES.len() && !seen_modes.iter().all(|&seen| seen) {
        return Err(format!(
            "multi-seed suite did not cover all 4 MouseModes: {seen_modes:?}"
        ));
    }
    if seeds.len() >= 8 && (!seen_defer_false || !seen_defer_true) {
        return Err(format!(
            "multi-seed suite did not cover both defer_pause regimes: false={seen_defer_false} true={seen_defer_true}"
        ));
    }
    Ok(())
}

#[test]
fn same_seed_replays_bit_exact_trace_and_json_summary() -> Result<(), String> {
    let first = run_seed(REPLAY_CHECK_SEED)?;
    let second = run_seed(REPLAY_CHECK_SEED)?;
    if first != second {
        return Err(format!(
            "same seed {REPLAY_CHECK_SEED} produced divergent summaries:\nfirst ={}\nsecond={}",
            first.to_json(),
            second.to_json()
        ));
    }
    if first.to_json() != second.to_json() {
        return Err("same seed produced divergent JSON strings".to_owned());
    }

    let alt = run_seed(REPLAY_ALT_SEED)?;
    if first.trace_digest == alt.trace_digest {
        return Err(format!(
            "distinct seeds produced identical trace_digest 0x{:016x}",
            first.trace_digest
        ));
    }
    Ok(())
}

#[test]
fn audio_ring_drop_and_host_drop_never_deadlock() -> Result<(), String> {
    let total_blocks = (AUDIO_RING_CAPACITY as u64) * 3 + 7;
    let mut control = ControlHost::new(
        SimHeadless::new().with_discard_history(),
        ControlConfig {
            title: &TITLE_ABSOLUTE_KEPT,
            mode: ExecMode::Step,
            owner: InputOwner::Agent,
            ..ControlConfig::default()
        },
    )
    .with_deferred_pause(true);
    let bus = control.bus();
    bus.set_machine_attached(true);

    // 1. Fast AudioRing reader blocked on `wait_audio_after`.
    let fast_bus = bus.clone();
    let fast_reader = thread::spawn(move || -> Result<(u64, u64, u64), String> {
        let mut last_seq = 0u64;
        let mut received = 0u64;
        let mut dropped = 0u64;
        let mut batch = Vec::new();
        let deadline = Instant::now() + WAIT_TIMEOUT;
        loop {
            if Instant::now() >= deadline {
                return Err("fast audio reader deadlocked on host drop".to_owned());
            }
            let wait = fast_bus.wait_audio_after(last_seq, Duration::from_millis(50), &mut batch);
            dropped = dropped.saturating_add(wait.dropped);
            let mut prev = last_seq.saturating_add(wait.dropped);
            for blk in &batch {
                if blk.seq != prev.saturating_add(1) {
                    return Err(format!(
                        "fast drop-test audio seq mismatch: got {}, prev {}",
                        blk.seq, prev
                    ));
                }
                prev = blk.seq;
                received = received.saturating_add(1);
            }
            last_seq = wait.last_seq;
            if wait.closed {
                return Ok((received, dropped, last_seq));
            }
        }
    });

    // 2. Lagged AudioRing reader that waits for wraparound before draining.
    let lag_bus = bus.clone();
    let lag_reader = thread::spawn(move || -> Result<(u64, u64, u64), String> {
        let deadline = Instant::now() + WAIT_TIMEOUT;
        while lag_bus.latest_audio_seq() < total_blocks && !lag_bus.status().finished {
            if Instant::now() >= deadline {
                return Err("lagged audio reader timed out waiting for blocks".to_owned());
            }
            thread::sleep(Duration::from_millis(1));
        }
        let mut last_seq = 0u64;
        let mut received = 0u64;
        let mut dropped = 0u64;
        let mut batch = Vec::new();
        loop {
            if Instant::now() >= deadline {
                return Err("lagged audio reader deadlocked on host drop".to_owned());
            }
            let wait = lag_bus.wait_audio_after(last_seq, Duration::from_millis(50), &mut batch);
            dropped = dropped.saturating_add(wait.dropped);
            let mut prev = last_seq.saturating_add(wait.dropped);
            for blk in &batch {
                if blk.seq != prev.saturating_add(1) {
                    return Err(format!(
                        "lagged drop-test audio seq mismatch: got {}, prev {}",
                        blk.seq, prev
                    ));
                }
                prev = blk.seq;
                received = received.saturating_add(1);
            }
            last_seq = wait.last_seq;
            if wait.closed {
                return Ok((received, dropped, last_seq));
            }
        }
    });

    // 3. Blocked inspect, snapshot, and pause waiters.
    let inspect_bus = bus.clone();
    let inspect_waiter =
        thread::spawn(move || inspect_bus.request_inspect(InspectQuery::Cpu, Some(WAIT_TIMEOUT)));

    let snap_bus = bus.clone();
    let snap_waiter = thread::spawn(move || {
        snap_bus.request_snapshot_op(
            SnapshotOp::Save {
                name: Some("drop-test".to_owned()),
                path: None,
            },
            Some(WAIT_TIMEOUT),
        )
    });

    let pause_bus = bus.clone();
    let pause_waiter = thread::spawn(move || pause_bus.wait_until_paused(Some(WAIT_TIMEOUT)));

    // Push `total_blocks` stereo PCM blocks to force multiple AudioRing wraparounds.
    let mut block = vec![0i16; BLOCK_FRAMES * 2];
    for seq in 1..=total_blocks {
        if let Some(first) = block.first_mut() {
            *first = (seq & 0x7fff) as i16;
        }
        control.audio(&block);
    }

    // Brief yield so blocked waiter threads enter their condvar waits before drop.
    thread::sleep(Duration::from_millis(10));

    // Drop `ControlHost` explicitly WITHOUT calling `mark_finished`.
    drop(control);

    let (fast_rx, fast_drop, fast_last) = fast_reader
        .join()
        .map_err(|_| "fast audio reader panicked".to_owned())??;
    if fast_last != total_blocks || fast_rx.saturating_add(fast_drop) != total_blocks {
        return Err(format!(
            "fast reader accounting mismatch on drop: rx={fast_rx} drop={fast_drop} last={fast_last} total={total_blocks}"
        ));
    }

    let (lag_rx, lag_drop, lag_last) = lag_reader
        .join()
        .map_err(|_| "lagged audio reader panicked".to_owned())??;
    let expected_min_lag_drop = total_blocks.saturating_sub(AUDIO_RING_CAPACITY as u64);
    if lag_last != total_blocks
        || lag_rx.saturating_add(lag_drop) != total_blocks
        || lag_drop < expected_min_lag_drop
    {
        return Err(format!(
            "lagged reader accounting mismatch on drop: rx={lag_rx} drop={lag_drop} last={lag_last} total={total_blocks}"
        ));
    }

    match inspect_waiter
        .join()
        .map_err(|_| "inspect waiter panicked".to_owned())?
    {
        InspectReply::Error { status: 410, .. } => {}
        other => {
            return Err(format!(
                "inspect waiter expected 410 on host drop, got {other:?}"
            ));
        }
    }

    match snap_waiter
        .join()
        .map_err(|_| "snapshot waiter panicked".to_owned())?
    {
        SnapshotReply::Error { status: 410, .. } => {}
        other => {
            return Err(format!(
                "snapshot waiter expected 410 on host drop, got {other:?}"
            ));
        }
    }

    let paused_st = pause_waiter
        .join()
        .map_err(|_| "pause waiter panicked".to_owned())?;
    if !paused_st.finished {
        return Err(format!(
            "wait_until_paused expected finished=true on host drop, got {paused_st:?}"
        ));
    }

    Ok(())
}
