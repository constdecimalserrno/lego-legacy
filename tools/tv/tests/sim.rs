//! Tier 3 seeded deterministic fault-injection simulation suite for `tools/tv`
//! (`PROG-007`, `PROG-012`, `PROG-043`, `PROG-045`, `PROG-075`, issues #476, #477).
//!
//! Pure-`std` + workspace-only (`lego-legacy-core` JSON/WS codecs); zero external
//! crates, zero `.unwrap()` / `.expect()` (`RULE-025`), and zero `Sim*` adapters
//! or runtime fault flags in `tools/tv/src/` (`PROG-045`).
//!
//! Environment controls:
//! - `LEGO_TV_SIM_SEED`: decimal or `0x`-prefixed hex `u64` to replay 1 exact seed.
//! - `LEGO_TV_SIM_SEEDS`: number of deterministic seeds to run when
//!   `LEGO_TV_SIM_SEED` is unset (default: `32`).

mod common;

use common::{drain_sim_http_headers, read_sim_ws_frame_raw, SimWsFrame, SimWsStream};
use lego_legacy_core::control::json::{parse_json, JsonValue};
use lego_legacy_core::control::ws::{
    websocket_accept_key, write_handshake_response, write_ws_frame, OPCODE_BINARY, OPCODE_CLOSE,
    OPCODE_PING, OPCODE_PONG, OPCODE_TEXT,
};
use lego_tv::playlist::{
    build_playlist_with, parse_route_stats, BuiltPlaylist, ChannelMode, PlaylistConfig,
    RouteSource, RunnableTitle,
};
use lego_tv::proxy::{
    write_masked_ws_frame, ChildHttpTransport, WsRelaySession, WsStepOutcome, WsUpstreamTransport,
    KEEPALIVE_INTERVAL_MS, MAX_MID_FRAME_RETRIES, MAX_WS_PAYLOAD_BYTES, UPSTREAM_WS_KEY,
};
use lego_tv::runner::{ChildHandle, NativeChildHandle, SupervisorBackend, SupervisorEngine};
use lego_tv::server::{dispatch_tv_api_with, handle_proxy_http_with, read_http_request};
use lego_tv::state::{SharedState, TvMode, TvState};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fmt::Write as _;
use std::io::{self, Cursor, Write as _};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

/// Default PR seed count (`< 1s` under `--release`).
const DEFAULT_SIM_SEEDS: usize = 32;
/// Deterministic base seed used to derive multi-seed schedules.
const SCHEDULE_BASE_SEED: u64 = 0x4C45_474F_5456_0476;
/// Fixed seed for deterministic replay verification.
const REPLAY_CHECK_SEED: u64 = 0x5456_7369_6D5F_0476;
/// Distinct secondary seed for non-degeneracy verification.
const REPLAY_ALT_SEED: u64 = 0x7604_5F6D_6973_5654;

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

/// Virtual route root mounted inside [`SimRouteFs`].
const SIM_ROUTES_ROOT: &str = "/sim/routes";
/// Starting simulated child port.
const SIM_PORT_BASE: u16 = 20_000;
/// Span of simulated child ports (`20_000..=59_999`).
const SIM_PORT_SPAN: u16 = 40_000;
/// Simulated `HEAD /api/frame.png` body size.
const SIM_FRAME_PNG_LEN: usize = 4096;
/// Supervisor spawn failure backoff window (matches `runner.rs`).
const SIM_SPAWN_BACKOFF_MS: u64 = 500;
/// Randomized chaos steps per seed before the calm phase.
const CHAOS_STEPS_PER_SEED: usize = 72;
/// Maximum calm-phase ticks allowed for convergence.
const MAX_CALM_TICKS: usize = 400;
/// Calm-phase virtual tick increment (ms).
const CALM_TICK_STEP_MS: u64 = 250;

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
        self.0 = self.0.wrapping_add(SPLITMIX_GAMMA);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(SPLITMIX_MUL_1);
        z = (z ^ (z >> 27)).wrapping_mul(SPLITMIX_MUL_2);
        z ^ (z >> 31)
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

    fn gen_range_u64(&mut self, low: u64, high_inclusive: u64) -> u64 {
        if high_inclusive <= low {
            return low;
        }
        let span = high_inclusive.saturating_sub(low).saturating_add(1);
        if span == 0 {
            return self.next_u64();
        }
        low.saturating_add(self.next_u64() % span)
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
            self.0 = self.0.wrapping_mul(FNV1A_PRIME);
        }
    }

    fn write_u8(&mut self, v: u8) {
        self.write_bytes(&[v]);
    }

    fn write_u16(&mut self, v: u16) {
        self.write_bytes(&v.to_le_bytes());
    }

    fn write_u64(&mut self, v: u64) {
        self.write_bytes(&v.to_le_bytes());
    }

    const fn finish(self) -> u64 {
        self.0
    }
}

// ---------------------------------------------------------------------------
// Machine-readable JSON summary (`PROG-012`) & env parsing (`PROG-075`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
struct SimSummary {
    seed: u64,
    steps: u64,
    calm_steps: u64,
    generations: u64,
    faults_injected: u64,
    ws_frames_relayed: u64,
    ws_faults_injected: u64,
    calm_converged: bool,
    trace_digest: u64,
    ok: bool,
}

impl SimSummary {
    fn to_json(&self) -> String {
        format!(
            concat!(
                "{{\"seed\":\"0x{:016x}\",\"steps\":{},\"calm_steps\":{},\"generations\":{},",
                "\"faults_injected\":{},\"ws_frames_relayed\":{},\"ws_faults_injected\":{},",
                "\"calm_converged\":{},\"trace_digest\":\"0x{:016x}\",\"ok\":{}}}"
            ),
            self.seed,
            self.steps,
            self.calm_steps,
            self.generations,
            self.faults_injected,
            self.ws_frames_relayed,
            self.ws_faults_injected,
            self.calm_converged,
            self.trace_digest,
            self.ok
        )
    }

    fn to_error_json(&self, err: &str) -> String {
        let escaped = escape_json_str(err);
        format!(
            concat!(
                "{{\"seed\":\"0x{:016x}\",\"steps\":{},\"calm_steps\":{},\"generations\":{},",
                "\"faults_injected\":{},\"ws_frames_relayed\":{},\"ws_faults_injected\":{},",
                "\"calm_converged\":{},\"trace_digest\":\"0x{:016x}\",\"ok\":false,\"error\":\"{}\"}}"
            ),
            self.seed,
            self.steps,
            self.calm_steps,
            self.generations,
            self.faults_injected,
            self.ws_frames_relayed,
            self.ws_faults_injected,
            self.calm_converged,
            self.trace_digest,
            escaped
        )
    }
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
            .map_err(|e| format!("invalid hex seed `{raw}` in LEGO_TV_SIM_SEED: {e}"))
    } else {
        trimmed
            .parse::<u64>()
            .map_err(|e| format!("invalid decimal seed `{raw}` in LEGO_TV_SIM_SEED: {e}"))
    }
}

fn load_seed_schedule() -> Result<Vec<u64>, String> {
    match env::var("LEGO_TV_SIM_SEED") {
        Ok(raw_seed) => {
            let seed = parse_seed_str(&raw_seed)?;
            return Ok(vec![seed]);
        }
        Err(env::VarError::NotPresent) => {}
        Err(env::VarError::NotUnicode(_)) => {
            return Err("LEGO_TV_SIM_SEED is not valid UTF-8".to_owned());
        }
    }

    let count = match env::var("LEGO_TV_SIM_SEEDS") {
        Ok(raw_count) => {
            let parsed = raw_count
                .trim()
                .parse::<usize>()
                .map_err(|e| format!("invalid integer `{raw_count}` in LEGO_TV_SIM_SEEDS: {e}"))?;
            if parsed == 0 {
                return Err("LEGO_TV_SIM_SEEDS must be >= 1".to_owned());
            }
            parsed
        }
        Err(env::VarError::NotPresent) => DEFAULT_SIM_SEEDS,
        Err(env::VarError::NotUnicode(_)) => {
            return Err("LEGO_TV_SIM_SEEDS is not valid UTF-8".to_owned());
        }
    };

    let mut seeds = Vec::with_capacity(count);
    let fixed = [0u64, 1, u64::MAX, REPLAY_CHECK_SEED];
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
// In-memory simulation adapters (test-only per `PROG-045`)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct SimClock {
    now_ms: u64,
}

impl SimClock {
    const fn new(start_ms: u64) -> Self {
        Self { now_ms: start_ms }
    }

    const fn now_ms(&self) -> u64 {
        self.now_ms
    }

    fn advance(&mut self, delta_ms: u64) {
        self.now_ms = self.now_ms.saturating_add(delta_ms);
    }
}

#[derive(Clone, Debug, Default)]
struct SimRouteFs {
    files: BTreeMap<PathBuf, String>,
    unreadable_paths: BTreeSet<PathBuf>,
    fail_next_list: bool,
}

impl SimRouteFs {
    fn route_path(title_key: &str, route_name: &str) -> PathBuf {
        Path::new(SIM_ROUTES_ROOT)
            .join(title_key)
            .join(format!("{route_name}.route"))
    }

    fn write_route(&mut self, title_key: &str, route_name: &str, text: String) -> PathBuf {
        let p = Self::route_path(title_key, route_name);
        self.unreadable_paths.remove(&p);
        self.files.insert(p.clone(), text);
        p
    }

    fn remove_route(&mut self, path: &Path) {
        self.files.remove(path);
        self.unreadable_paths.remove(path);
    }

    fn clear(&mut self) {
        self.files.clear();
        self.unreadable_paths.clear();
    }

    fn list_dir(&mut self, dir: &Path) -> io::Result<Vec<PathBuf>> {
        if self.fail_next_list {
            self.fail_next_list = false;
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "simulated route directory read failure",
            ));
        }
        let mut found = Vec::new();
        for path in self.files.keys() {
            if path.parent() == Some(dir) {
                found.push(path.clone());
            }
        }
        if found.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no simulated dir {}", dir.display()),
            ));
        }
        Ok(found)
    }

    fn read_file(&self, path: &Path) -> io::Result<String> {
        if self.unreadable_paths.contains(path) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("simulated unreadable route {}", path.display()),
            ));
        }
        self.files.get(path).cloned().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("missing simulated route {}", path.display()),
            )
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SimHttpFault {
    None,
    Http500,
    Http503,
    Timeout,
    TruncatedChunked,
    MalformedJson,
    ChunkedOk,
}

#[derive(Clone, Debug)]
struct SimChildState {
    title_key: String,
    setup_done_ms: u64,
    has_route: bool,
    route_events: usize,
    route_max_flip: u64,
    route_aborted: bool,
    owner: String,
    exited: bool,
    walled: bool,
    finished: bool,
    flip_interval_ms: u64,
}

impl SimChildState {
    fn in_setup(&self, now_ms: u64) -> bool {
        now_ms < self.setup_done_ms
    }

    fn status_at(&self, now_ms: u64) -> (Option<u64>, bool, u64, bool, bool) {
        if self.in_setup(now_ms) {
            return (None, false, 0, false, false);
        }
        let elapsed = now_ms.saturating_sub(self.setup_done_ms);
        let flip = elapsed / self.flip_interval_ms.max(1);
        let route_active = self.has_route
            && !self.route_aborted
            && self.route_events > 0
            && flip <= self.route_max_flip;
        (
            Some(flip),
            route_active,
            elapsed,
            self.finished,
            self.walled,
        )
    }
}

#[derive(Clone, Debug, Default)]
struct SimChildRegistry {
    live_children: BTreeMap<SocketAddr, SimChildState>,
    ephemeral_dirs: BTreeSet<String>,
    next_port_offset: u16,
    next_ephemeral_seq: u64,
    total_spawns: u64,
}

impl SimChildRegistry {
    fn alloc_addr(&mut self) -> Result<SocketAddr, String> {
        for _ in 0..SIM_PORT_SPAN {
            let port = SIM_PORT_BASE + (self.next_port_offset % SIM_PORT_SPAN);
            self.next_port_offset = self.next_port_offset.wrapping_add(1) % SIM_PORT_SPAN;
            let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
            if !self.live_children.contains_key(&addr) {
                return Ok(addr);
            }
        }
        Err("simulated port pool exhausted".to_owned())
    }

    fn alloc_ephemeral_dir(&mut self) -> String {
        self.next_ephemeral_seq = self.next_ephemeral_seq.saturating_add(1);
        let dir = format!("/sim/ephemeral/seg-{}", self.next_ephemeral_seq);
        self.ephemeral_dirs.insert(dir.clone());
        dir
    }
}

#[derive(Clone, Debug)]
struct SimSessionRegistry {
    active_file: Option<String>,
    current_title: Option<String>,
    update_count: u64,
    fail_next_update: bool,
}

impl SimSessionRegistry {
    fn new(initial_title: &str) -> Self {
        Self {
            active_file: Some("/sim/sessions/tv-sim.json".to_owned()),
            current_title: Some(initial_title.to_owned()),
            update_count: 1,
            fail_next_update: false,
        }
    }
}

struct SimWorld {
    rng: SimRng,
    clock: SimClock,
    fs: SimRouteFs,
    playlist_config: PlaylistConfig,
    registry: SimChildRegistry,
    session: SimSessionRegistry,
    faults_enabled: bool,
    fail_next_spawns: usize,
    next_http_fault: SimHttpFault,
    next_setup_duration_override_ms: Option<u64>,
    faults_injected: u64,
}

impl SimWorld {
    fn new(seed: u64) -> Self {
        let mut rng = SimRng::new(seed);
        let runnable = sample_runnable_titles();
        let channel = match rng.gen_range_usize(0, 3) {
            0 => ChannelMode::All,
            1 => ChannelMode::Longest,
            _ => ChannelMode::Shuffle,
        };
        let include_short = rng.next_bool();

        let mut fs = SimRouteFs::default();
        fs.write_route(
            "lego-racers",
            "circuit-a",
            valid_route_text(rng.gen_range_u64(40, 120)),
        );
        fs.write_route(
            "lego-island",
            "pizza-run",
            valid_route_text(rng.gen_range_u64(30, 90)),
        );
        fs.write_route(
            "lego-chess",
            "opening",
            valid_route_text(rng.gen_range_u64(25, 75)),
        );
        fs.write_route(
            "lego-racers",
            "zero-stub",
            "#lego-legacy-route 1\n# stub\n".to_owned(),
        );

        let playlist_config = PlaylistConfig {
            routes_dirs: vec![PathBuf::from(SIM_ROUTES_ROOT)],
            include_default_disk_roots: false,
            data_dir: None,
            title_filter: None,
            explicit_route: None,
            channel,
            include_short,
            runnable_override: Some(runnable),
            bundled_routes: &[],
            shuffle_seed: None,
        };

        Self {
            rng,
            clock: SimClock::new(1_000),
            fs,
            playlist_config,
            registry: SimChildRegistry::default(),
            session: SimSessionRegistry::new("lego-racers"),
            faults_enabled: true,
            fail_next_spawns: 0,
            next_http_fault: SimHttpFault::None,
            next_setup_duration_override_ms: None,
            faults_injected: 0,
        }
    }

    fn build_playlist_now(&mut self) -> Result<BuiltPlaylist, String> {
        let fallback_seed = self.rng.next_u64();
        let cfg = self.playlist_config.clone();
        let fs = &mut self.fs;
        let unreadable = fs.unreadable_paths.clone();
        let files_snapshot = fs.files.clone();
        build_playlist_with(
            &cfg,
            |dir| fs.list_dir(dir),
            |path| {
                if unreadable.contains(path) {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("simulated unreadable route {}", path.display()),
                    ));
                }
                files_snapshot.get(path).cloned().ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("missing simulated route {}", path.display()),
                    )
                })
            },
            || fallback_seed,
        )
    }
}

struct SimSessionGuard(Rc<RefCell<SimWorld>>);

impl Drop for SimSessionGuard {
    fn drop(&mut self) {
        self.0.borrow_mut().session.active_file = None;
    }
}

struct SimChild {
    addr: SocketAddr,
    ephemeral_dir: Option<String>,
    world: Rc<RefCell<SimWorld>>,
    stopped: bool,
}

impl ChildHandle for SimChild {
    fn control_addr(&self) -> SocketAddr {
        self.addr
    }

    fn try_exited(&mut self) -> bool {
        if self.stopped {
            return true;
        }
        let world = self.world.borrow();
        world
            .registry
            .live_children
            .get(&self.addr)
            .is_none_or(|c| c.exited)
    }

    fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        let mut world = self.world.borrow_mut();
        world.registry.live_children.remove(&self.addr);
        if let Some(dir) = &self.ephemeral_dir {
            world.registry.ephemeral_dirs.remove(dir);
        }
    }
}

impl Drop for SimChild {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Clone)]
struct SimHttpTransport(Rc<RefCell<SimWorld>>);

impl ChildHttpTransport for SimHttpTransport {
    type Stream = Cursor<Vec<u8>>;

    fn exchange(
        &self,
        addr: SocketAddr,
        request_wire: &[u8],
        _timeout: Duration,
    ) -> Result<Self::Stream, String> {
        let mut world = self.0.borrow_mut();

        // PROG-043: fail immediately on any destination not registered in `live_children`.
        if !world.registry.live_children.contains_key(&addr) {
            return Err(format!("connection refused: unknown child addr {addr}"));
        }

        let fault = if world.faults_enabled {
            let f = world.next_http_fault;
            world.next_http_fault = SimHttpFault::None;
            f
        } else {
            world.next_http_fault = SimHttpFault::None;
            SimHttpFault::None
        };

        match fault {
            SimHttpFault::None | SimHttpFault::ChunkedOk => {}
            SimHttpFault::Timeout => {
                world.faults_injected = world.faults_injected.saturating_add(1);
                return Err(format!("simulated HTTP timeout to child {addr}"));
            }
            SimHttpFault::Http500 => {
                world.faults_injected = world.faults_injected.saturating_add(1);
                let body = r#"{"ok":false,"error":"simulated child 500"}"#;
                let wire = format!(
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                return Ok(Cursor::new(wire.into_bytes()));
            }
            SimHttpFault::Http503 => {
                world.faults_injected = world.faults_injected.saturating_add(1);
                let body = r#"{"ok":false,"error":"simulated child 503"}"#;
                let wire = format!(
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                return Ok(Cursor::new(wire.into_bytes()));
            }
            SimHttpFault::TruncatedChunked => {
                world.faults_injected = world.faults_injected.saturating_add(1);
                let wire = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n20\r\n{\"ok\":true";
                return Ok(Cursor::new(wire.to_vec()));
            }
            SimHttpFault::MalformedJson => {
                world.faults_injected = world.faults_injected.saturating_add(1);
                let body = "{not-valid-json";
                let wire = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                return Ok(Cursor::new(wire.into_bytes()));
            }
        }

        let mut req_cursor = Cursor::new(request_wire);
        let req = match read_http_request(&mut req_cursor) {
            Ok(Some(r)) => r,
            Ok(None) => return Err("empty wire request to simulated child".to_owned()),
            Err((_, msg)) => {
                return Err(format!("malformed wire request to simulated child: {msg}"))
            }
        };

        let now_ms = world.clock.now_ms();
        let Some(child) = world.registry.live_children.get_mut(&addr) else {
            return Err(format!("child disappeared at {addr}"));
        };

        let response_wire = match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/api/status") => {
                let (flip, route_active, declared_ms, finished, walled) = child.status_at(now_ms);
                let flip_json = match flip {
                    Some(f) => f.to_string(),
                    None => "null".to_owned(),
                };
                let outcome_json = if walled {
                    "\"wall\""
                } else if finished {
                    "\"completed\""
                } else {
                    "null"
                };
                let body = format!(
                    concat!(
                        "{{\"ok\":true,\"title\":\"{}\",\"flip\":{},\"route_active\":{},",
                        "\"declared_ms\":{},\"owner\":\"{}\",",
                        "\"status\":{{\"finished\":{},\"outcome\":{}}}}}"
                    ),
                    child.title_key,
                    flip_json,
                    route_active,
                    declared_ms,
                    child.owner,
                    finished,
                    outcome_json
                );
                if fault == SimHttpFault::ChunkedOk {
                    format_chunked_json_response(&body)
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                    .into_bytes()
                }
            }
            ("POST", "/api/mode") => {
                let text = std::str::from_utf8(&req.body).unwrap_or("");
                if let Ok(val) = parse_json(text.trim()) {
                    if let Some(obj) = val.as_object() {
                        if obj
                            .get("abort_route")
                            .and_then(JsonValue::as_bool)
                            .unwrap_or(false)
                        {
                            child.route_aborted = true;
                        }
                        if let Some(owner) = obj.get("owner").and_then(JsonValue::as_str) {
                            child.owner = owner.to_owned();
                        }
                        if obj
                            .get("close")
                            .and_then(JsonValue::as_bool)
                            .unwrap_or(false)
                        {
                            child.exited = true;
                        }
                    }
                }
                let body = format!(
                    "{{\"ok\":true,\"owner\":\"{}\",\"route_active\":{}}}",
                    child.owner,
                    child.has_route && !child.route_aborted && child.route_events > 0
                );
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .into_bytes()
            }
            ("HEAD", "/api/frame.png") => format!(
                "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {SIM_FRAME_PNG_LEN}\r\nX-Sim-Title: {}\r\n\r\n",
                child.title_key
            )
            .into_bytes(),
            ("GET", "/api/frame.png") => {
                let mut out = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 8\r\nX-Sim-Title: {}\r\n\r\n",
                    child.title_key
                )
                .into_bytes();
                out.extend_from_slice(b"\x89PNG\r\n\x1a\n");
                out
            }
            (
                "POST",
                "/api/act" | "/api/pipe" | "/api/step" | "/api/wait" | "/api/clear-queue"
                | "/api/agent-state" | "/api/bookmark" | "/api/rewind" | "/api/snapshot"
                | "/api/restore",
            ) => {
                let body = format!("{{\"ok\":true,\"path\":\"{}\"}}", req.path);
                if fault == SimHttpFault::ChunkedOk {
                    format_chunked_json_response(&body)
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                    .into_bytes()
                }
            }
            _ => {
                let body = format!(
                    "{{\"ok\":false,\"error\":\"unhandled child route {} {}\"}}",
                    req.method, req.path
                );
                format!(
                    "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .into_bytes()
            }
        };

        Ok(Cursor::new(response_wire))
    }
}

fn format_chunked_json_response(body: &str) -> Vec<u8> {
    let bytes = body.as_bytes();
    let split = bytes.len() / 2;
    let first = bytes.get(..split).unwrap_or_default();
    let second = bytes.get(split..).unwrap_or_default();
    let mut out = Vec::with_capacity(bytes.len() + 96);
    out.extend_from_slice(
        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n",
    );
    if !first.is_empty() {
        let _ = write!(out, "{:x}\r\n", first.len());
        out.extend_from_slice(first);
        out.extend_from_slice(b"\r\n");
    }
    if !second.is_empty() {
        let _ = write!(out, "{:x}\r\n", second.len());
        out.extend_from_slice(second);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"0\r\n\r\n");
    out
}

struct SimBackend {
    world: Rc<RefCell<SimWorld>>,
    transport: SimHttpTransport,
}

impl SimBackend {
    fn new(world: Rc<RefCell<SimWorld>>) -> Self {
        let transport = SimHttpTransport(Rc::clone(&world));
        Self { world, transport }
    }
}

impl ChildHttpTransport for SimBackend {
    type Stream = Cursor<Vec<u8>>;

    fn exchange(
        &self,
        addr: SocketAddr,
        request_wire: &[u8],
        timeout: Duration,
    ) -> Result<Self::Stream, String> {
        self.transport.exchange(addr, request_wire, timeout)
    }
}

struct SimNativeChild {
    pid: u32,
    stopped: bool,
}

impl NativeChildHandle for SimNativeChild {
    fn pid(&self) -> u32 {
        self.pid
    }

    fn try_wait(&mut self) -> bool {
        self.stopped
    }

    fn stop(&mut self) {
        self.stopped = true;
    }
}

impl SupervisorBackend for SimBackend {
    type Child = SimChild;
    type NativeChild = SimNativeChild;

    fn spawn_child(
        &mut self,
        title_key: &str,
        route: Option<&RouteSource>,
        ephemeral_data_root: bool,
        stop: &AtomicBool,
    ) -> Result<Self::Child, String> {
        if stop.load(std::sync::atomic::Ordering::Relaxed) {
            return Err("shutdown requested while starting simulated child".to_owned());
        }
        let mut world = self.world.borrow_mut();
        if world.faults_enabled && world.fail_next_spawns > 0 {
            world.fail_next_spawns -= 1;
            world.faults_injected = world.faults_injected.saturating_add(1);
            return Err(format!("simulated spawn failure for `{title_key}`"));
        }

        let (has_route, route_events, route_max_flip) = match route {
            None => (false, 0, 0),
            Some(RouteSource::Disk(path)) => {
                let text = world
                    .fs
                    .read_file(path)
                    .map_err(|e| format!("simulated child read route {}: {e}", path.display()))?;
                let stats = parse_route_stats(&text)?;
                (true, stats.events, stats.max_flip)
            }
            Some(RouteSource::Bundled(text)) => {
                let stats = parse_route_stats(text)?;
                (true, stats.events, stats.max_flip)
            }
            Some(RouteSource::Inline(text)) => {
                let stats = parse_route_stats(text)?;
                (true, stats.events, stats.max_flip)
            }
        };

        let setup_duration_ms =
            if let Some(override_ms) = world.next_setup_duration_override_ms.take() {
                override_ms
            } else if !world.faults_enabled {
                world.rng.gen_range_u64(0, 400)
            } else {
                match world.rng.gen_range_usize(0, 5) {
                    0 => 0,
                    1 | 2 => world.rng.gen_range_u64(250, 2_500),
                    3 => world.rng.gen_range_u64(5_000, 15_000),
                    _ => world.rng.gen_range_u64(15_000, 25_000),
                }
            };
        let flip_interval_ms = world.rng.gen_range_u64(20, 60);
        let now_ms = world.clock.now_ms();
        let addr = world.registry.alloc_addr()?;
        let ephemeral_dir = if ephemeral_data_root {
            Some(world.registry.alloc_ephemeral_dir())
        } else {
            None
        };
        world.registry.total_spawns = world.registry.total_spawns.saturating_add(1);
        world.registry.live_children.insert(
            addr,
            SimChildState {
                title_key: title_key.to_owned(),
                setup_done_ms: now_ms.saturating_add(setup_duration_ms),
                has_route,
                route_events,
                route_max_flip,
                route_aborted: false,
                owner: "agent".to_owned(),
                exited: false,
                walled: false,
                finished: false,
                flip_interval_ms,
            },
        );
        drop(world);

        Ok(SimChild {
            addr,
            ephemeral_dir,
            world: Rc::clone(&self.world),
            stopped: false,
        })
    }

    fn spawn_native_child(
        &mut self,
        _title_key: &str,
        _audio: bool,
    ) -> Result<Self::NativeChild, String> {
        Ok(SimNativeChild {
            pid: 10_000,
            stopped: false,
        })
    }

    fn refresh_playlist(&mut self) -> Result<BuiltPlaylist, String> {
        self.world.borrow_mut().build_playlist_now()
    }

    fn update_session_title(&mut self, title_key: &str) -> Result<(), String> {
        let mut world = self.world.borrow_mut();
        if world.faults_enabled && world.session.fail_next_update {
            world.session.fail_next_update = false;
            world.faults_injected = world.faults_injected.saturating_add(1);
            return Err("simulated session registry update failure".to_owned());
        }
        world.session.current_title = Some(title_key.to_owned());
        world.session.update_count = world.session.update_count.saturating_add(1);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// In-memory WebSocket relay transport & fault injection (`PROG-043`, #477)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SimWsConnectFault {
    None,
    Http503,
    BadAcceptKey,
    TruncatedHandshake,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SimWsFrameFault {
    MidFrameEof,
    FragmentedFinZero,
    MaskedServerFrame,
    OversizedPayload,
    WouldBlockExhausted,
    UpstreamClose,
}

struct SimWsConnection {
    addr: SocketAddr,
    raw_target: String,
    peer: SimWsStream,
    headers_drained: bool,
}

impl SimWsConnection {
    fn ensure_upgrade_request_verified(&mut self) -> Result<(), String> {
        if self.headers_drained {
            return Ok(());
        }
        let req = drain_sim_http_headers(&mut self.peer)?;
        let expected_first = format!("GET {} HTTP/1.1\r\n", self.raw_target);
        if !req.starts_with(&expected_first) {
            return Err(format!(
                "upstream WS upgrade request line mismatch: expected `{expected_first}`, got `{req}`"
            ));
        }
        if !req.contains(&format!("Sec-WebSocket-Key: {UPSTREAM_WS_KEY}\r\n")) {
            return Err(format!(
                "upstream WS upgrade request missing expected key: {req}"
            ));
        }
        self.headers_drained = true;
        Ok(())
    }

    fn read_upstream_frame(&mut self) -> Result<Option<SimWsFrame>, String> {
        self.ensure_upgrade_request_verified()?;
        match read_sim_ws_frame_raw(&mut self.peer) {
            Ok(frame) => Ok(frame),
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
            Err(e) => Err(format!("read upstream WS frame from {}: {e}", self.addr)),
        }
    }
}

struct SimWsTransport {
    world: Rc<RefCell<SimWorld>>,
    next_connect_fault: SimWsConnectFault,
    active: Option<SimWsConnection>,
    closed_peers: Vec<SimWsConnection>,
    ws_faults_injected: u64,
}

impl SimWsTransport {
    fn new(world: Rc<RefCell<SimWorld>>) -> Self {
        Self {
            world,
            next_connect_fault: SimWsConnectFault::None,
            active: None,
            closed_peers: Vec::new(),
            ws_faults_injected: 0,
        }
    }

    fn arm_connect_fault(&mut self, fault: SimWsConnectFault) {
        self.next_connect_fault = fault;
    }

    fn active_mut(&mut self) -> Option<&mut SimWsConnection> {
        self.active.as_mut()
    }

    fn take_closed_peers(&mut self) -> Vec<SimWsConnection> {
        std::mem::take(&mut self.closed_peers)
    }

    fn note_ws_fault(&mut self) {
        self.ws_faults_injected = self.ws_faults_injected.saturating_add(1);
        let mut w = self.world.borrow_mut();
        w.faults_injected = w.faults_injected.saturating_add(1);
    }
}

impl WsUpstreamTransport for SimWsTransport {
    type Stream = SimWsStream;

    fn connect(&mut self, addr: SocketAddr, raw_target: &str) -> io::Result<Self::Stream> {
        let mut world = self.world.borrow_mut();

        // PROG-043: fail immediately on any destination not registered in `live_children`.
        if !world.registry.live_children.contains_key(&addr) {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionRefused,
                format!("connection refused: unknown child addr {addr}"),
            ));
        }

        let fault = if world.faults_enabled {
            let f = self.next_connect_fault;
            self.next_connect_fault = SimWsConnectFault::None;
            f
        } else {
            self.next_connect_fault = SimWsConnectFault::None;
            SimWsConnectFault::None
        };

        let (client_end, mut server_end) = SimWsStream::pair();
        match fault {
            SimWsConnectFault::Http503 => {
                world.faults_injected = world.faults_injected.saturating_add(1);
                drop(world);
                self.ws_faults_injected = self.ws_faults_injected.saturating_add(1);
                server_end
                    .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n")?;
                server_end.close_write();
                return Ok(client_end);
            }
            SimWsConnectFault::BadAcceptKey => {
                world.faults_injected = world.faults_injected.saturating_add(1);
                drop(world);
                self.ws_faults_injected = self.ws_faults_injected.saturating_add(1);
                server_end.write_all(
                    b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: invalid-accept-key==\r\n\r\n",
                )?;
                server_end.close_write();
                return Ok(client_end);
            }
            SimWsConnectFault::TruncatedHandshake => {
                world.faults_injected = world.faults_injected.saturating_add(1);
                drop(world);
                self.ws_faults_injected = self.ws_faults_injected.saturating_add(1);
                server_end
                    .write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n")?;
                server_end.close_write();
                return Ok(client_end);
            }
            SimWsConnectFault::None => {}
        }
        drop(world);

        let accept = websocket_accept_key(UPSTREAM_WS_KEY);
        write!(
            server_end,
            "HTTP/1.1 101 Switching Protocols\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Accept: {accept}\r\n\r\n"
        )?;

        if let Some(prev) = self.active.replace(SimWsConnection {
            addr,
            raw_target: raw_target.to_owned(),
            peer: server_end,
            headers_drained: false,
        }) {
            self.closed_peers.push(prev);
        }

        Ok(client_end)
    }
}

fn inject_upstream_ws_frame_fault(
    peer: &mut SimWsStream,
    fault: SimWsFrameFault,
) -> Result<(), String> {
    match fault {
        SimWsFrameFault::MidFrameEof => {
            peer.write_all(&[0x80 | OPCODE_BINARY, 16, 0xaa, 0xbb, 0xcc])
                .map_err(|e| format!("write MidFrameEof: {e}"))?;
            peer.close_write();
        }
        SimWsFrameFault::FragmentedFinZero => {
            peer.write_all(&[OPCODE_BINARY, 4, 1, 2, 3, 4])
                .map_err(|e| format!("write FIN=0 frame: {e}"))?;
        }
        SimWsFrameFault::MaskedServerFrame => {
            peer.write_all(&[
                0x80 | OPCODE_BINARY,
                0x80 | 4,
                0x11,
                0x22,
                0x33,
                0x44,
                0xaa,
                0xbb,
                0xcc,
                0xdd,
            ])
            .map_err(|e| format!("write masked server frame: {e}"))?;
        }
        SimWsFrameFault::OversizedPayload => {
            let over_len = (MAX_WS_PAYLOAD_BYTES as u64).saturating_add(1);
            let mut hdr = Vec::with_capacity(10);
            hdr.push(0x80 | OPCODE_BINARY);
            hdr.push(127);
            hdr.extend_from_slice(&over_len.to_be_bytes());
            peer.write_all(&hdr)
                .map_err(|e| format!("write oversized frame header: {e}"))?;
        }
        SimWsFrameFault::WouldBlockExhausted => {
            peer.write_all(&[0x80 | OPCODE_BINARY, 4])
                .map_err(|e| format!("write WouldBlock header: {e}"))?;
            peer.inject_would_blocks(MAX_MID_FRAME_RETRIES.saturating_add(1));
            peer.write_all(&[0xde, 0xad, 0xbe, 0xef])
                .map_err(|e| format!("write WouldBlock tail: {e}"))?;
        }
        SimWsFrameFault::UpstreamClose => {
            write_ws_frame(peer, OPCODE_CLOSE, &[])
                .map_err(|e| format!("write upstream OPCODE_CLOSE: {e}"))?;
            peer.close_write();
        }
    }
    Ok(())
}

fn drain_downstream_expect_open(
    browser_end: &mut SimWsStream,
    digest: &mut Fnv1a64,
    ws_frames_relayed: &mut u64,
) -> Result<Vec<SimWsFrame>, String> {
    let mut frames = Vec::new();
    loop {
        match read_sim_ws_frame_raw(browser_end) {
            Ok(Some(frame)) => {
                if !frame.fin {
                    return Err(
                        "downstream WS received unexpected fragmented FIN=0 frame".to_owned()
                    );
                }
                if frame.masked {
                    return Err("downstream WS received unexpected masked server frame".to_owned());
                }
                if frame.opcode == OPCODE_CLOSE {
                    return Err(
                        "downstream WS received forbidden OPCODE_CLOSE while relay must stay open"
                            .to_owned(),
                    );
                }
                if matches!(frame.opcode, OPCODE_BINARY | OPCODE_TEXT) {
                    *ws_frames_relayed = ws_frames_relayed.saturating_add(1);
                }
                digest.write_u8(frame.opcode);
                digest.write_u64(frame.payload.len() as u64);
                if let Some(&first) = frame.payload.first() {
                    digest.write_u8(first);
                }
                if let Some(&last) = frame.payload.last() {
                    digest.write_u8(last);
                }
                frames.push(frame);
            }
            Ok(None) => break,
            Err(e) => {
                return Err(format!(
                    "downstream WS stream closed or corrupted unexpectedly: {e}"
                ));
            }
        }
    }
    Ok(frames)
}

fn random_ws_connect_fault(rng: &mut SimRng) -> SimWsConnectFault {
    match rng.gen_range_usize(0, 3) {
        0 => SimWsConnectFault::Http503,
        1 => SimWsConnectFault::BadAcceptKey,
        _ => SimWsConnectFault::TruncatedHandshake,
    }
}

fn random_ws_frame_fault(rng: &mut SimRng) -> SimWsFrameFault {
    match rng.gen_range_usize(0, 6) {
        0 => SimWsFrameFault::MidFrameEof,
        1 => SimWsFrameFault::FragmentedFinZero,
        2 => SimWsFrameFault::MaskedServerFrame,
        3 => SimWsFrameFault::OversizedPayload,
        4 => SimWsFrameFault::WouldBlockExhausted,
        _ => SimWsFrameFault::UpstreamClose,
    }
}

// ---------------------------------------------------------------------------
// Wire HTTP helpers & invariant checker
// ---------------------------------------------------------------------------

fn sample_runnable_titles() -> Vec<RunnableTitle> {
    vec![
        RunnableTitle {
            key: "lego-racers".to_owned(),
            name: "LEGO Racers".to_owned(),
        },
        RunnableTitle {
            key: "lego-island".to_owned(),
            name: "LEGO Island".to_owned(),
        },
        RunnableTitle {
            key: "lego-chess".to_owned(),
            name: "LEGO Chess".to_owned(),
        },
        RunnableTitle {
            key: "lego-stunt-rally".to_owned(),
            name: "LEGO Stunt Rally".to_owned(),
        },
    ]
}

fn valid_route_text(max_flip: u64) -> String {
    let mid = (max_flip / 2).max(1);
    format!(
        "#lego-legacy-route 1\nflip 1 move 10 10\nflip {mid} move 20 20\nflip {max_flip} move 30 30\n"
    )
}

fn build_wire_request(method: &str, target: &str, body: &[u8]) -> Vec<u8> {
    let mut wire = Vec::with_capacity(96 + body.len());
    let _ = write!(
        wire,
        "{method} {target} HTTP/1.1\r\nHost: 127.0.0.1:7777\r\nConnection: close\r\n"
    );
    if !body.is_empty() || method.eq_ignore_ascii_case("POST") {
        let _ = write!(
            wire,
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        );
    }
    wire.extend_from_slice(b"\r\n");
    wire.extend_from_slice(body);
    wire
}

struct WireResponse {
    status: u16,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

fn parse_wire_response(raw: &[u8]) -> Result<WireResponse, String> {
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "missing HTTP header terminator in wire response".to_owned())?;
    let head_bytes = raw
        .get(..sep)
        .ok_or_else(|| "wire header slice out of bounds".to_owned())?;
    let body = raw.get(sep + 4..).unwrap_or_default().to_vec();
    let head_str = std::str::from_utf8(head_bytes)
        .map_err(|e| format!("non-UTF-8 HTTP response headers: {e}"))?;
    let mut lines = head_str.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| "missing status line in wire response".to_owned())?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| format!("malformed HTTP status line `{status_line}`"))?;
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    Ok(WireResponse {
        status,
        headers,
        body,
    })
}

fn send_http(
    method: &str,
    target: &str,
    body: &[u8],
    state: &SharedState,
    transport: &SimHttpTransport,
    engine: &mut SupervisorEngine<SimBackend>,
    now_ms: u64,
) -> Result<WireResponse, String> {
    let wire = build_wire_request(method, target, body);
    let mut cursor = Cursor::new(wire.as_slice());
    let req = read_http_request(&mut cursor)
        .map_err(|(code, msg)| format!("read_http_request failed ({code}): {msg}"))?
        .ok_or_else(|| "read_http_request returned None".to_owned())?;

    let mut out_wire = Vec::new();
    if req.path.starts_with("/api/tv/") {
        let resp = dispatch_tv_api_with(&req, state, transport, now_ms, |cmd| {
            let _ = engine.handle_cmd(cmd, now_ms);
            Ok(())
        });
        resp.write_to(&mut out_wire)
            .map_err(|e| format!("HttpResponse::write_to failed: {e}"))?;
        let parsed = parse_wire_response(&out_wire)?;
        let body_text = std::str::from_utf8(&parsed.body)
            .map_err(|e| format!("/api/tv response not UTF-8: {e}"))?;
        let _ = parse_json(body_text)
            .map_err(|e| format!("/api/tv {} invalid JSON `{body_text}`: {e}", req.path))?;
        Ok(parsed)
    } else if req.path.starts_with("/api/") {
        handle_proxy_http_with(&req, state, transport, now_ms, &mut out_wire);
        parse_wire_response(&out_wire)
    } else {
        Err(format!("unexpected test path `{}`", req.path))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct StateSnapshot {
    mode: TvMode,
    agent_claimed: bool,
    last_agent_activity_ms: Option<u64>,
    generation: u64,
    channel_index: usize,
    route_active: Option<bool>,
    child_addr: Option<SocketAddr>,
    state_version: u64,
    urgent_version: u64,
}

impl StateSnapshot {
    fn capture(state: &SharedState) -> Self {
        state.read(|s| Self {
            mode: s.mode,
            agent_claimed: s.agent_claimed,
            last_agent_activity_ms: s.last_agent_activity_ms,
            generation: s.generation,
            channel_index: s.channel_index,
            route_active: s.now_playing.as_ref().map(|np| np.route_active),
            child_addr: s.now_playing.as_ref().and_then(|np| np.child_addr),
            state_version: s.state_version,
            urgent_version: s.urgent_version,
        })
    }
}

struct MonotonicTracker {
    generation: u64,
    state_version: u64,
    urgent_version: u64,
}

impl MonotonicTracker {
    fn new(state: &SharedState) -> Self {
        state.read(|s| Self {
            generation: s.generation,
            state_version: s.state_version,
            urgent_version: s.urgent_version,
        })
    }
}

fn check_invariants(
    label: &str,
    state: &SharedState,
    engine: &SupervisorEngine<SimBackend>,
    world: &Rc<RefCell<SimWorld>>,
    mono: &mut MonotonicTracker,
    digest: &mut Fnv1a64,
) -> Result<(), String> {
    let now_ms = world.borrow().clock.now_ms();
    let (
        mode,
        agent_claimed,
        generation,
        state_version,
        urgent_version,
        channel_index,
        playlist_len,
        active_addr,
    ) = state.read(|s| {
        (
            s.mode,
            s.agent_claimed,
            s.generation,
            s.state_version,
            s.urgent_version,
            s.channel_index,
            s.playlist.len(),
            s.now_playing.as_ref().and_then(|np| np.child_addr),
        )
    });

    // 1. `mode == Agent => agent_claimed`.
    if mode == TvMode::Agent && !agent_claimed {
        return Err(format!("{label}: mode==Agent but agent_claimed==false"));
    }

    // 2. Monotonic `generation`, `state_version`, `urgent_version`.
    if generation < mono.generation {
        return Err(format!(
            "{label}: generation regressed {} -> {generation}",
            mono.generation
        ));
    }
    if state_version < mono.state_version {
        return Err(format!(
            "{label}: state_version regressed {} -> {state_version}",
            mono.state_version
        ));
    }
    if urgent_version < mono.urgent_version {
        return Err(format!(
            "{label}: urgent_version regressed {} -> {urgent_version}",
            mono.urgent_version
        ));
    }
    mono.generation = generation;
    mono.state_version = state_version;
    mono.urgent_version = urgent_version;

    // 3. Bounded `channel_index`.
    if playlist_len == 0 {
        if channel_index != 0 {
            return Err(format!(
                "{label}: playlist empty but channel_index={channel_index}"
            ));
        }
    } else if channel_index >= playlist_len {
        return Err(format!(
            "{label}: channel_index={channel_index} >= playlist_len={playlist_len}"
        ));
    }

    // 4. `live_children.len() <= 1` and `ephemeral_dirs.len() <= live_children.len()`.
    let (live_len, eph_len, in_setup_child) = {
        let w = world.borrow();
        let in_setup = active_addr
            .and_then(|a| w.registry.live_children.get(&a))
            .is_some_and(|c| c.in_setup(now_ms));
        (
            w.registry.live_children.len(),
            w.registry.ephemeral_dirs.len(),
            in_setup,
        )
    };
    if live_len > 1 {
        return Err(format!("{label}: live_children.len()={live_len} > 1"));
    }
    if eph_len > live_len {
        return Err(format!(
            "{label}: leaked ephemeral_dirs ({eph_len} > live_children {live_len})"
        ));
    }

    // 5. `setup()` null-flip never arms `route_done_at_ms`.
    if in_setup_child {
        if let Some((_, Some(armed_ms))) = engine.active_segment_diag() {
            return Err(format!(
                "{label}: route_done_at_ms={armed_ms} armed while child still in setup() at now_ms={now_ms}"
            ));
        }
    }

    // 6. Status & playlist JSON always parse cleanly via `core::control::json::parse_json`.
    let status_json = state.status_json_at(now_ms);
    let status_val =
        parse_json(&status_json).map_err(|e| format!("{label}: status_json invalid JSON: {e}"))?;
    if status_val
        .as_object()
        .and_then(|o| o.get("ok"))
        .and_then(JsonValue::as_bool)
        != Some(true)
    {
        return Err(format!("{label}: status_json missing ok=true"));
    }
    let playlist_json = state.playlist_json();
    let _ = parse_json(&playlist_json)
        .map_err(|e| format!("{label}: playlist_json invalid JSON: {e}"))?;

    // Mix observable state into deterministic FNV-1a trace digest.
    digest.write_u8(match mode {
        TvMode::Script => 1,
        TvMode::Agent => 2,
        TvMode::Human => 3,
    });
    digest.write_u8(u8::from(agent_claimed));
    digest.write_u64(generation);
    digest.write_u64(state_version);
    digest.write_u64(urgent_version);
    digest.write_u64(channel_index as u64);
    digest.write_u64(playlist_len as u64);
    digest.write_u8(u8::from(active_addr.is_some()));
    Ok(())
}

// ---------------------------------------------------------------------------
// Single-seed deterministic simulation (`PROG-007`: 100% pure function of seed)
// ---------------------------------------------------------------------------

fn run_seed(seed: u64) -> Result<SimSummary, String> {
    let world = Rc::new(RefCell::new(SimWorld::new(seed)));
    let session_guard = SimSessionGuard(Rc::clone(&world));
    let transport = SimHttpTransport(Rc::clone(&world));

    let initial_playlist = world.borrow_mut().build_playlist_now()?;
    let shuffle = world.borrow().playlist_config.channel == ChannelMode::Shuffle;

    // Seed-driven timer configuration so every seed exercises distinct boundaries.
    // `max_duration_ms` exceeds the 25_000ms slow-setup window so Phase 1a exercises
    // slow ISO/CAB setup cleanly before max-duration triggers.
    let (linger_ms, max_duration_ms, agent_idle_secs) = {
        let mut w = world.borrow_mut();
        let linger = w.rng.gen_range_u64(1_000, 3_000);
        let max_dur = w.rng.gen_range_u64(28_000, 42_000);
        let idle_secs = w.rng.gen_range_u64(5, 15);
        (linger, max_dur, idle_secs)
    };

    let state = SharedState::new(TvState::new(
        initial_playlist.entries,
        initial_playlist.runnable_titles,
        shuffle,
        agent_idle_secs,
    ));
    let stop = Arc::new(AtomicBool::new(false));
    let backend = SimBackend::new(Rc::clone(&world));
    let mut engine = SupervisorEngine::new(
        backend,
        state.clone(),
        Arc::clone(&stop),
        Duration::from_millis(linger_ms),
        Some(Duration::from_millis(max_duration_ms)),
    );

    let mut digest = Fnv1a64::new();
    digest.write_u64(seed);
    let mut mono = MonotonicTracker::new(&state);
    let mut steps = 0u64;
    let mut calm_steps = 0u64;
    let mut ws_frames_relayed = 0u64;
    let mut ws_faults_injected = 0u64;

    let run_result = (|| -> Result<(), String> {
        // -------------------------------------------------------------------
        // Phase 0: PROG-043 unknown-destination guard + initial segment-0
        //          & consecutive spawn failure backoff recovery
        // -------------------------------------------------------------------
        let bogus_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 65_432);
        let bogus_res = transport.exchange(
            bogus_addr,
            b"GET /api/status HTTP/1.1\r\nHost: 127.0.0.1:65432\r\n\r\n",
            Duration::from_secs(1),
        );
        match bogus_res {
            Ok(_) => {
                return Err(
                    "PROG-043 violation: SimHttpTransport allowed unknown SocketAddr".to_owned(),
                );
            }
            Err(err) if !err.contains("connection refused: unknown child addr") => {
                return Err(format!(
                    "PROG-019 violation: unexpected unknown-addr error `{err}`"
                ));
            }
            Err(_) => {}
        }

        let initial_fail_count = {
            let mut w = world.borrow_mut();
            let plen = state.read(|s| s.playlist.len()).max(1);
            let fails = w.rng.gen_range_usize(1, plen + 2);
            w.fail_next_spawns = fails;
            fails
        };
        let t_start = world.borrow().clock.now_ms();
        engine.start_initial(t_start);
        steps += 1;
        check_invariants(
            "phase0_start_initial",
            &state,
            &engine,
            &world,
            &mut mono,
            &mut digest,
        )?;

        let mut saw_backoff = false;
        let plen_init = state.read(|s| s.playlist.len()).max(1);
        for retry_tick in 0..(plen_init + 8) {
            world.borrow_mut().clock.advance(100);
            let now_ms = world.borrow().clock.now_ms();
            let spawns_before = world.borrow().registry.total_spawns;
            let was_backed_off = engine
                .backoff_until_ms()
                .is_some_and(|until| now_ms < until);
            engine.tick(now_ms);
            steps += 1;
            if engine.backoff_until_ms().is_some() {
                saw_backoff = true;
            }
            if was_backed_off && world.borrow().registry.total_spawns != spawns_before {
                return Err("supervisor spawned child before virtual backoff expired".to_owned());
            }
            check_invariants(
                &format!("phase0_retry_{retry_tick}"),
                &state,
                &engine,
                &world,
                &mut mono,
                &mut digest,
            )?;
            if state.active_child().1.is_some() {
                break;
            }
        }
        if initial_fail_count >= plen_init && !saw_backoff {
            return Err(format!(
                "expected spawn backoff when initial_fail_count={initial_fail_count} >= playlist_len={plen_init}"
            ));
        }
        if state.active_child().1.is_none() {
            world.borrow_mut().clock.advance(SIM_SPAWN_BACKOFF_MS + 100);
            let now_ms = world.borrow().clock.now_ms();
            engine.tick(now_ms);
            steps += 1;
            check_invariants(
                "phase0_recovered",
                &state,
                &engine,
                &world,
                &mut mono,
                &mut digest,
            )?;
        }
        if state.active_child().1.is_none() {
            return Err("failed to recover active child after Phase 0 spawn failures".to_owned());
        }

        // -------------------------------------------------------------------
        // Phase 1: Targeted protocol, slow setup() (normal + 0-event), HEAD,
        //          %61ct, human isolation, failed takeover/claim/tune
        //          immutability, and timer boundaries
        // -------------------------------------------------------------------
        // 1a. Slow ISO/CAB setup() (> linger_ms) on BOTH a normal route and a
        //     0-event segment: verify `flip: null, route_active: false` NEVER
        //     arms `route_done_at_ms`.
        {
            let slow_setup_ms = world
                .borrow_mut()
                .rng
                .gen_range_u64(linger_ms.saturating_add(4_000), 25_000);
            world.borrow_mut().next_setup_duration_override_ms = Some(slow_setup_ms);
            let now_ms = world.borrow().clock.now_ms();
            let resp = send_http(
                "POST",
                "/api/tv/next",
                b"{}",
                &state,
                &transport,
                &mut engine,
                now_ms,
            )?;
            if resp.status != 200 {
                return Err(format!("phase1a next failed: status {}", resp.status));
            }
            let poll_step = (slow_setup_ms / 3).max(1);
            for k in 0..2 {
                world.borrow_mut().clock.advance(poll_step);
                let t = world.borrow().clock.now_ms();
                engine.tick(t);
                steps += 1;
                check_invariants(
                    &format!("phase1a_slow_setup_{k}"),
                    &state,
                    &engine,
                    &world,
                    &mut mono,
                    &mut digest,
                )?;
            }
            // Now test a 0-route FreePlay segment (`lego-stunt-rally` has no routes ->
            // FreePlay with `source == "none"` in Script mode) under slow setup():
            // `route_done_at_ms` must stay `None` BOTH during setup (`flip: null`) AND
            // after flip 0, and must NOT be kicked after `linger_ms`.
            let zero_setup_ms = world
                .borrow_mut()
                .rng
                .gen_range_u64(linger_ms.saturating_add(2_000), 20_000);
            world.borrow_mut().next_setup_duration_override_ms = Some(zero_setup_ms);
            let t0 = world.borrow().clock.now_ms();
            let zero_resp = send_http(
                "POST",
                "/api/tv/tune",
                br#"{"title":"lego-stunt-rally"}"#,
                &state,
                &transport,
                &mut engine,
                t0,
            )?;
            if zero_resp.status != 200 {
                return Err(format!(
                    "phase1a zero-route free-play tune failed: status {}",
                    zero_resp.status
                ));
            }
            let free_play_gen = state.generation();
            world
                .borrow_mut()
                .clock
                .advance(zero_setup_ms.saturating_sub(1));
            let t_mid = world.borrow().clock.now_ms();
            engine.tick(t_mid);
            steps += 1;
            if engine.active_segment_diag().and_then(|(_, d)| d).is_some() {
                return Err(
                    "0-route FreePlay armed route_done_at_ms during setup() with flip: null"
                        .to_owned(),
                );
            }
            check_invariants(
                "phase1a_zero_route_setup",
                &state,
                &engine,
                &world,
                &mut mono,
                &mut digest,
            )?;
            // 1ms later setup completes (`flip: Some(0)`) -> 0-route FreePlay MUST NOT arm
            // `route_done_at_ms`, and advancing past `linger_ms` MUST NOT kick it.
            world.borrow_mut().clock.advance(1);
            let t_done = world.borrow().clock.now_ms();
            engine.tick(t_done);
            steps += 1;
            if engine.active_segment_diag().and_then(|(_, d)| d).is_some() {
                return Err(format!(
                    "0-route FreePlay erroneously armed route_done_at_ms at flip 0: {:?}",
                    engine.active_segment_diag()
                ));
            }
            world
                .borrow_mut()
                .clock
                .advance(linger_ms.saturating_add(100));
            let t_after_linger = world.borrow().clock.now_ms();
            engine.tick(t_after_linger);
            steps += 1;
            if state.generation() != free_play_gen {
                return Err(format!(
                    "0-route FreePlay in Script mode was kicked after linger_ms ({free_play_gen} -> {})",
                    state.generation()
                ));
            }
            check_invariants(
                "phase1a_zero_route_persists",
                &state,
                &engine,
                &world,
                &mut mono,
                &mut digest,
            )?;
        }

        // 1b. `HEAD /api/frame.png` proxy preserves upstream `Content-Length` with empty body.
        {
            let now_ms = world.borrow().clock.now_ms();
            let head_resp = send_http(
                "HEAD",
                "/api/frame.png",
                b"",
                &state,
                &transport,
                &mut engine,
                now_ms,
            )?;
            if head_resp.status != 200 {
                return Err(format!("HEAD /api/frame.png status {}", head_resp.status));
            }
            if !head_resp.body.is_empty() {
                return Err("HEAD /api/frame.png returned non-empty body".to_owned());
            }
            if head_resp.headers.get("content-length").map(String::as_str)
                != Some(&SIM_FRAME_PNG_LEN.to_string())
            {
                return Err(format!(
                    "HEAD /api/frame.png lost Content-Length: {:?}",
                    head_resp.headers
                ));
            }
            digest.write_u16(head_resp.status);
        }

        // 1c. Human-sourced proxied calls NEVER flip `agent_claimed` from `false` to `true`.
        {
            let now_ms = world.borrow().clock.now_ms();
            for (path, body) in [
                (
                    "/api/act",
                    br#"{"action":"click","x":12,"y":34,"source":"human"}"#.as_slice(),
                ),
                ("/api/mode", br#"{"owner":"human","pace":1.0}"#.as_slice()),
                (
                    "/api/mode",
                    br#"{"owner":"shared","resume":true}"#.as_slice(),
                ),
                ("/api/mode", br#"{"pace":2.0,"source":"human"}"#.as_slice()),
            ] {
                let before_claimed = state.read(|s| s.agent_claimed);
                let resp = send_http("POST", path, body, &state, &transport, &mut engine, now_ms)?;
                if resp.status != 200 {
                    return Err(format!("human {path} failed with {}", resp.status));
                }
                let after_claimed = state.read(|s| s.agent_claimed);
                if !before_claimed && after_claimed {
                    return Err(format!(
                        "human call {path} flipped agent_claimed false -> true"
                    ));
                }
            }
            check_invariants(
                "phase1c_human_isolation",
                &state,
                &engine,
                &world,
                &mut mono,
                &mut digest,
            )?;
        }

        // 1d. Failed `takeover` and failed `agent/claim` leave state unchanged.
        {
            let now_ms = world.borrow().clock.now_ms();
            let before_take = StateSnapshot::capture(&state);
            world.borrow_mut().next_http_fault = SimHttpFault::Http503;
            let resp_take = send_http(
                "POST",
                "/api/tv/takeover",
                b"{}",
                &state,
                &transport,
                &mut engine,
                now_ms,
            )?;
            if resp_take.status != 503 {
                return Err(format!(
                    "failed takeover expected 503, got {}",
                    resp_take.status
                ));
            }
            let after_take = StateSnapshot::capture(&state);
            if before_take != after_take {
                return Err(format!(
                    "failed takeover mutated state: before={before_take:?} after={after_take:?}"
                ));
            }

            let before_claim = StateSnapshot::capture(&state);
            world.borrow_mut().next_http_fault = SimHttpFault::Timeout;
            let resp_claim = send_http(
                "POST",
                "/api/tv/agent/claim",
                b"{}",
                &state,
                &transport,
                &mut engine,
                now_ms,
            )?;
            if resp_claim.status != 503 {
                return Err(format!(
                    "failed agent/claim expected 503, got {}",
                    resp_claim.status
                ));
            }
            let after_claim = StateSnapshot::capture(&state);
            if before_claim != after_claim {
                return Err(format!(
                    "failed agent/claim mutated state: before={before_claim:?} after={after_claim:?}"
                ));
            }
        }

        // 1e. Percent-encoded `POST /api/%61ct` auto-claims Agent via real `read_http_request`.
        {
            let now_ms = world.borrow().clock.now_ms();
            let resp = send_http(
                "POST",
                "/api/%61ct?wait=1",
                br#"{"action":"step"}"#,
                &state,
                &transport,
                &mut engine,
                now_ms,
            )?;
            if resp.status != 200 {
                return Err(format!("POST /api/%61ct failed: {}", resp.status));
            }
            let (mode, claimed) = state.read(|s| (s.mode, s.agent_claimed));
            if mode != TvMode::Agent || !claimed {
                return Err(format!(
                    "POST /api/%61ct failed to claim Agent: mode={mode:?} claimed={claimed}"
                ));
            }
            check_invariants(
                "phase1e_percent_act",
                &state,
                &engine,
                &world,
                &mut mono,
                &mut digest,
            )?;
        }

        // 1f. `agent_idle_secs` boundary on both sides (`PROG-020`).
        {
            let idle_ms = agent_idle_secs.saturating_mul(1000);
            world.borrow_mut().clock.advance(idle_ms.saturating_sub(1));
            let t_before = world.borrow().clock.now_ms();
            engine.tick(t_before);
            steps += 1;
            if state.read(|s| s.mode) != TvMode::Agent {
                return Err("agent_idle timed out 1ms too early".to_owned());
            }
            world.borrow_mut().clock.advance(1);
            let t_at = world.borrow().clock.now_ms();
            engine.tick(t_at);
            steps += 1;
            let (mode_after, claimed_after) = state.read(|s| (s.mode, s.agent_claimed));
            if mode_after != TvMode::Script || claimed_after {
                return Err(format!(
                    "agent_idle failed to release at boundary: mode={mode_after:?} claimed={claimed_after}"
                ));
            }
            check_invariants(
                "phase1f_idle_boundary",
                &state,
                &engine,
                &world,
                &mut mono,
                &mut digest,
            )?;
        }

        // 1g. `tune` with `human:true, agent:false` clears `agent_claimed`, and failed `tune`
        //     (400, 404, 503 mode-effect failure) leaves mode/claim/generation/channel unchanged.
        {
            let now_ms = world.borrow().clock.now_ms();
            let claim_r = send_http(
                "POST",
                "/api/mode",
                br#"{"owner":"shared","source":"agent"}"#,
                &state,
                &transport,
                &mut engine,
                now_ms,
            )?;
            if claim_r.status != 200 || !state.read(|s| s.agent_claimed) {
                return Err("POST /api/mode with source=agent failed to claim Agent".to_owned());
            }

            let snap_404 = StateSnapshot::capture(&state);
            let r404 = send_http(
                "POST",
                "/api/tv/tune",
                br#"{"title":"nonexistent-title"}"#,
                &state,
                &transport,
                &mut engine,
                now_ms,
            )?;
            if r404.status != 404 || StateSnapshot::capture(&state) != snap_404 {
                return Err("404 tune mutated state or returned wrong status".to_owned());
            }

            let snap_503 = StateSnapshot::capture(&state);
            world.borrow_mut().next_http_fault = SimHttpFault::Http500;
            let r503 = send_http(
                "POST",
                "/api/tv/tune",
                br#"{"title":"lego-racers","human":true,"agent":false}"#,
                &state,
                &transport,
                &mut engine,
                now_ms,
            )?;
            if r503.status != 503 {
                return Err(format!(
                    "expected 503 on mode-effect failure during tune, got {}",
                    r503.status
                ));
            }
            let after_503 = StateSnapshot::capture(&state);
            if after_503.mode != snap_503.mode
                || after_503.agent_claimed != snap_503.agent_claimed
                || after_503.last_agent_activity_ms != snap_503.last_agent_activity_ms
                || after_503.generation != snap_503.generation
                || after_503.channel_index != snap_503.channel_index
            {
                return Err(format!(
                    "503 failed tune poisoned state: before={snap_503:?} after={after_503:?}"
                ));
            }
            check_invariants(
                "phase1g_failed_tune_503",
                &state,
                &engine,
                &world,
                &mut mono,
                &mut digest,
            )?;

            let r_ok = send_http(
                "POST",
                "/api/tv/tune",
                br#"{"title":"lego-racers","human":true,"agent":false}"#,
                &state,
                &transport,
                &mut engine,
                now_ms,
            )?;
            if r_ok.status != 200 {
                return Err(format!("human+agent=false tune failed: {}", r_ok.status));
            }
            let (m, ac, la) = state.read(|s| (s.mode, s.agent_claimed, s.last_agent_activity_ms));
            if m != TvMode::Human || ac || la.is_some() {
                return Err(format!(
                    "tune(human=true,agent=false) did not clear agent claim: mode={m:?} claimed={ac} last={la:?}"
                ));
            }
            let r_rel = send_http(
                "POST",
                "/api/tv/release",
                b"{}",
                &state,
                &transport,
                &mut engine,
                now_ms,
            )?;
            if r_rel.status != 200 || state.read(|s| s.mode) != TvMode::Script {
                return Err(
                    "release after tune(human=true,agent=false) did not return to Script"
                        .to_owned(),
                );
            }
            check_invariants(
                "phase1g_human_clear_agent",
                &state,
                &engine,
                &world,
                &mut mono,
                &mut digest,
            )?;
        }

        // 1h. `linger` and `max_duration` boundaries (`PROG-020`).
        {
            // Place `boundary-short` on `lego-stunt-rally` (no competing routes), so it
            // is guaranteed to be included in all 3 ChannelModes (`All`, `Longest`, `Shuffle`).
            world.borrow_mut().fs.write_route(
                "lego-stunt-rally",
                "boundary-short",
                valid_route_text(10),
            );
            let now_ms = world.borrow().clock.now_ms();
            let _ = send_http(
                "POST",
                "/api/tv/refresh-playlist",
                b"{}",
                &state,
                &transport,
                &mut engine,
                now_ms,
            )?;
            world.borrow_mut().next_setup_duration_override_ms = Some(0);
            let tune_r = send_http(
                "POST",
                "/api/tv/tune",
                br#"{"title":"lego-stunt-rally","route":"boundary-short"}"#,
                &state,
                &transport,
                &mut engine,
                now_ms,
            )?;
            if tune_r.status != 200 {
                return Err(format!("boundary-short tune failed: {}", tune_r.status));
            }
            let gen_short = state.generation();
            // Tick at flip 0 (`route_active = true`) so `saw_route_active = true`.
            engine.tick(now_ms);
            steps += 1;
            // Advance past `max_flip = 10` (10 * 60ms = 600ms -> 800ms) so route finishes
            // and arms `route_done_at_ms`.
            world.borrow_mut().clock.advance(800);
            let t_done = world.borrow().clock.now_ms();
            engine.tick(t_done);
            steps += 1;
            if state.generation() != gen_short {
                return Err("segment advanced immediately before linger elapsed".to_owned());
            }
            world
                .borrow_mut()
                .clock
                .advance(linger_ms.saturating_sub(1));
            let t_before_linger = world.borrow().clock.now_ms();
            engine.tick(t_before_linger);
            steps += 1;
            if state.generation() != gen_short {
                return Err("segment advanced 1ms before linger boundary".to_owned());
            }
            world.borrow_mut().clock.advance(1);
            let t_at_linger = world.borrow().clock.now_ms();
            engine.tick(t_at_linger);
            steps += 1;
            if state.generation() <= gen_short {
                return Err("segment failed to advance at linger boundary".to_owned());
            }
            check_invariants(
                "phase1h_linger_boundary",
                &state,
                &engine,
                &world,
                &mut mono,
                &mut digest,
            )?;

            // Test `max_duration` boundary on a long route (`max_flip = 50_000`).
            world.borrow_mut().fs.write_route(
                "lego-island",
                "boundary-long",
                valid_route_text(50_000),
            );
            let t_ref = world.borrow().clock.now_ms();
            let _ = send_http(
                "POST",
                "/api/tv/refresh-playlist",
                b"{}",
                &state,
                &transport,
                &mut engine,
                t_ref,
            )?;
            world.borrow_mut().next_setup_duration_override_ms = Some(0);
            let long_r = send_http(
                "POST",
                "/api/tv/tune",
                br#"{"title":"lego-island","route":"boundary-long"}"#,
                &state,
                &transport,
                &mut engine,
                t_ref,
            )?;
            if long_r.status != 200 {
                return Err(format!("boundary-long tune failed: {}", long_r.status));
            }
            let gen_long = state.generation();
            world
                .borrow_mut()
                .clock
                .advance(max_duration_ms.saturating_sub(1));
            let t_before_cap = world.borrow().clock.now_ms();
            engine.tick(t_before_cap);
            steps += 1;
            if state.generation() != gen_long {
                return Err("segment advanced 1ms before max_duration boundary".to_owned());
            }
            world.borrow_mut().clock.advance(1);
            let t_at_cap = world.borrow().clock.now_ms();
            engine.tick(t_at_cap);
            steps += 1;
            if state.generation() <= gen_long {
                return Err("segment failed to advance at max_duration boundary".to_owned());
            }
            check_invariants(
                "phase1h_max_duration_boundary",
                &state,
                &engine,
                &world,
                &mut mono,
                &mut digest,
            )?;
        }

        // -------------------------------------------------------------------
        // Phase 1w: Targeted RFC 6455 WS relay protocol, fault-injection,
        //           WouldBlock retry boundary (80 vs 81), keepalive boundary
        //           (9_999ms vs 10_000ms), and idle generation switch (#477)
        // -------------------------------------------------------------------
        let mut ws_transport = SimWsTransport::new(Rc::clone(&world));
        let ws_bogus_res = ws_transport.connect(bogus_addr, "/api/stream?fps=30");
        match ws_bogus_res {
            Ok(_) => {
                return Err(
                    "PROG-043 violation: SimWsTransport allowed unknown SocketAddr".to_owned(),
                );
            }
            Err(err)
                if !err
                    .to_string()
                    .contains("connection refused: unknown child addr") =>
            {
                return Err(format!(
                    "PROG-019 violation: unexpected WS unknown-addr error `{err}`"
                ));
            }
            Err(_) => {}
        }

        let (mut ws_relay_client, mut ws_browser_client) = SimWsStream::pair();
        let ws_test_key = "dGhlIHNhbXBsZSBub25jZQ==";
        write_handshake_response(&mut ws_relay_client, ws_test_key)
            .map_err(|e| format!("write downstream WS 101 handshake: {e}"))?;
        let ds_handshake = drain_sim_http_headers(&mut ws_browser_client)?;
        if !ds_handshake.contains(" 101 ")
            || !ds_handshake.contains(&format!(
                "Sec-WebSocket-Accept: {}",
                websocket_accept_key(ws_test_key)
            ))
        {
            return Err(format!("downstream WS handshake invalid: {ds_handshake}"));
        }

        let ws_init_ms = world.borrow().clock.now_ms();
        let mut ws_session =
            WsRelaySession::new(ws_transport, "/api/stream?fps=30".to_owned(), ws_init_ms);

        // Ensure an active child is running before WS protocol checks.
        if state.active_child().1.is_none() {
            world.borrow_mut().clock.advance(SIM_SPAWN_BACKOFF_MS + 100);
            let t = world.borrow().clock.now_ms();
            engine.tick(t);
            steps += 1;
        }
        if state.active_child().1.is_none() {
            return Err("phase1w: expected active child before WS relay checks".to_owned());
        }

        // 1w-a. Handshake faults: HTTP 503, bad Sec-WebSocket-Accept, truncated headers.
        for connect_fault in [
            SimWsConnectFault::Http503,
            SimWsConnectFault::BadAcceptKey,
            SimWsConnectFault::TruncatedHandshake,
        ] {
            ws_session.transport_mut().arm_connect_fault(connect_fault);
            let now_ms = world.borrow().clock.now_ms();
            let outcome = ws_session
                .step(&mut ws_relay_client, &state, &stop, now_ms)
                .map_err(|e| format!("phase1w connect fault {connect_fault:?} errored: {e}"))?;
            if outcome != WsStepOutcome::Wait || ws_session.is_connected() {
                return Err(format!(
                    "phase1w connect fault {connect_fault:?} expected Wait+disconnected, got {outcome:?} connected={}",
                    ws_session.is_connected()
                ));
            }
            let _ = drain_downstream_expect_open(
                &mut ws_browser_client,
                &mut digest,
                &mut ws_frames_relayed,
            )?;
            steps += 1;
        }

        // Connect cleanly and verify binary + text relay.
        {
            let now_ms = world.borrow().clock.now_ms();
            let outcome = ws_session
                .step(&mut ws_relay_client, &state, &stop, now_ms)
                .map_err(|e| format!("phase1w initial WS connect failed: {e}"))?;
            if outcome != WsStepOutcome::Continue || !ws_session.is_connected() {
                return Err(format!(
                    "phase1w expected initial WS connect Continue, got {outcome:?}"
                ));
            }
            let seed_tag = world.borrow_mut().rng.next_u64();
            let bin_payload = seed_tag.to_le_bytes().to_vec();
            let txt_payload = format!("tv-seed-{seed_tag:016x}").into_bytes();
            {
                let conn = ws_session
                    .transport_mut()
                    .active_mut()
                    .ok_or_else(|| "phase1w missing active WS connection".to_owned())?;
                write_ws_frame(&mut conn.peer, OPCODE_BINARY, &bin_payload)
                    .map_err(|e| format!("write upstream binary: {e}"))?;
                write_ws_frame(&mut conn.peer, OPCODE_TEXT, &txt_payload)
                    .map_err(|e| format!("write upstream text: {e}"))?;
            }
            let o1 = ws_session
                .step(&mut ws_relay_client, &state, &stop, now_ms)
                .map_err(|e| format!("phase1w binary relay step: {e}"))?;
            let o2 = ws_session
                .step(&mut ws_relay_client, &state, &stop, now_ms)
                .map_err(|e| format!("phase1w text relay step: {e}"))?;
            if o1 != WsStepOutcome::Continue || o2 != WsStepOutcome::Continue {
                return Err(format!(
                    "phase1w expected Continue for data frames, got {o1:?}/{o2:?}"
                ));
            }
            let got = drain_downstream_expect_open(
                &mut ws_browser_client,
                &mut digest,
                &mut ws_frames_relayed,
            )?;
            if got.len() != 2
                || got.first().map(|f| (f.opcode, f.payload.as_slice()))
                    != Some((OPCODE_BINARY, bin_payload.as_slice()))
                || got.get(1).map(|f| (f.opcode, f.payload.as_slice()))
                    != Some((OPCODE_TEXT, txt_payload.as_slice()))
            {
                return Err(format!("phase1w binary/text relay mismatch: {got:?}"));
            }
            steps += 3;
        }

        // 1w-b. Upstream PING -> masked PONG with identical payload; downstream PING -> unmasked PONG.
        {
            let now_ms = world.borrow().clock.now_ms();
            let up_ping =
                format!("up-{:08x}", world.borrow_mut().rng.next_u64() as u32).into_bytes();
            let ds_ping =
                format!("ds-{:08x}", world.borrow_mut().rng.next_u64() as u32).into_bytes();
            {
                let conn = ws_session
                    .transport_mut()
                    .active_mut()
                    .ok_or_else(|| "phase1w-b missing active WS connection".to_owned())?;
                write_ws_frame(&mut conn.peer, OPCODE_PING, &up_ping)
                    .map_err(|e| format!("write upstream PING: {e}"))?;
            }
            let _ = ws_session
                .step(&mut ws_relay_client, &state, &stop, now_ms)
                .map_err(|e| format!("phase1w-b upstream PING step: {e}"))?;
            let up_pong = ws_session
                .transport_mut()
                .active_mut()
                .ok_or_else(|| "phase1w-b missing active conn for PONG".to_owned())?
                .read_upstream_frame()?;
            match up_pong {
                Some(SimWsFrame {
                    fin: true,
                    opcode: OPCODE_PONG,
                    masked: true,
                    payload,
                }) if payload == up_ping => {}
                other => {
                    return Err(format!(
                        "phase1w-b expected masked upstream PONG {up_ping:?}, got {other:?}"
                    ));
                }
            }

            // Downstream masked PING -> unmasked PONG with identical payload.
            write_masked_ws_frame(&mut ws_browser_client, OPCODE_PING, &ds_ping)
                .map_err(|e| format!("write downstream masked PING: {e}"))?;
            let _ = ws_session
                .step(&mut ws_relay_client, &state, &stop, now_ms)
                .map_err(|e| format!("phase1w-b downstream PING step: {e}"))?;
            let ds_frames = drain_downstream_expect_open(
                &mut ws_browser_client,
                &mut digest,
                &mut ws_frames_relayed,
            )?;
            let matched_pong = ds_frames
                .iter()
                .any(|f| f.fin && !f.masked && f.opcode == OPCODE_PONG && f.payload == ds_ping);
            if !matched_pong {
                return Err(format!(
                    "phase1w-b expected unmasked downstream PONG {ds_ping:?}, got {ds_frames:?}"
                ));
            }
            steps += 2;
        }

        // 1w-c. WouldBlock mid-frame retry boundary (`<= 80` succeeds vs `> 80` fails cleanly, PROG-020).
        {
            let now_ms = world.borrow().clock.now_ms();
            let ok_payload = vec![0x42, 0x43, 0x44, 0x45];
            {
                let conn = ws_session
                    .transport_mut()
                    .active_mut()
                    .ok_or_else(|| "phase1w-c missing active WS conn".to_owned())?;
                conn.peer
                    .write_all(&[0x80 | OPCODE_BINARY, ok_payload.len() as u8])
                    .map_err(|e| format!("write 80-retry hdr: {e}"))?;
                conn.peer.inject_would_blocks(MAX_MID_FRAME_RETRIES);
                conn.peer
                    .write_all(&ok_payload)
                    .map_err(|e| format!("write 80-retry body: {e}"))?;
            }
            let o_ok = ws_session
                .step(&mut ws_relay_client, &state, &stop, now_ms)
                .map_err(|e| format!("phase1w-c 80-retry step failed: {e}"))?;
            if o_ok != WsStepOutcome::Continue || !ws_session.is_connected() {
                return Err(format!(
                    "phase1w-c expected <= {MAX_MID_FRAME_RETRIES} WouldBlock retries to succeed, got {o_ok:?} connected={}",
                    ws_session.is_connected()
                ));
            }
            let got_ok = drain_downstream_expect_open(
                &mut ws_browser_client,
                &mut digest,
                &mut ws_frames_relayed,
            )?;
            if got_ok.len() != 1
                || got_ok.first().map(|f| f.payload.as_slice()) != Some(ok_payload.as_slice())
            {
                return Err(format!("phase1w-c 80-retry payload mismatch: {got_ok:?}"));
            }

            // Now 81 retries (`> 80`) -> drops stalled upstream cleanly without closing downstream.
            {
                let conn = ws_session
                    .transport_mut()
                    .active_mut()
                    .ok_or_else(|| "phase1w-c missing active WS conn for 81-retry".to_owned())?;
                inject_upstream_ws_frame_fault(
                    &mut conn.peer,
                    SimWsFrameFault::WouldBlockExhausted,
                )?;
            }
            ws_session.transport_mut().note_ws_fault();
            let o_fail = ws_session
                .step(&mut ws_relay_client, &state, &stop, now_ms)
                .map_err(|e| format!("phase1w-c 81-retry step failed: {e}"))?;
            if o_fail != WsStepOutcome::Continue || ws_session.is_connected() {
                return Err(format!(
                    "phase1w-c expected > {MAX_MID_FRAME_RETRIES} WouldBlock retries to drop upstream, got {o_fail:?} connected={}",
                    ws_session.is_connected()
                ));
            }
            let got_after_fail = drain_downstream_expect_open(
                &mut ws_browser_client,
                &mut digest,
                &mut ws_frames_relayed,
            )?;
            if !got_after_fail.is_empty() {
                return Err(format!(
                    "phase1w-c stalled mid-frame leaked bytes downstream: {got_after_fail:?}"
                ));
            }
            // Re-dial cleanly on next step.
            let o_redial = ws_session
                .step(&mut ws_relay_client, &state, &stop, now_ms)
                .map_err(|e| format!("phase1w-c redial failed: {e}"))?;
            if o_redial != WsStepOutcome::Continue || !ws_session.is_connected() {
                return Err("phase1w-c failed to redial after WouldBlock timeout".to_owned());
            }
            steps += 3;
        }

        // 1w-d. Malformed upstream frames & upstream OPCODE_CLOSE: downstream stays open & recovers.
        for frame_fault in [
            SimWsFrameFault::MidFrameEof,
            SimWsFrameFault::FragmentedFinZero,
            SimWsFrameFault::MaskedServerFrame,
            SimWsFrameFault::OversizedPayload,
            SimWsFrameFault::UpstreamClose,
        ] {
            let now_ms = world.borrow().clock.now_ms();
            {
                let conn = ws_session
                    .transport_mut()
                    .active_mut()
                    .ok_or_else(|| format!("phase1w-d missing active conn for {frame_fault:?}"))?;
                inject_upstream_ws_frame_fault(&mut conn.peer, frame_fault)?;
            }
            ws_session.transport_mut().note_ws_fault();
            let o_drop = ws_session
                .step(&mut ws_relay_client, &state, &stop, now_ms)
                .map_err(|e| format!("phase1w-d fault {frame_fault:?} errored downstream: {e}"))?;
            if o_drop != WsStepOutcome::Continue || ws_session.is_connected() {
                return Err(format!(
                    "phase1w-d fault {frame_fault:?} did not drop upstream cleanly: {o_drop:?}"
                ));
            }
            let leaked = drain_downstream_expect_open(
                &mut ws_browser_client,
                &mut digest,
                &mut ws_frames_relayed,
            )?;
            if !leaked.is_empty() {
                return Err(format!(
                    "phase1w-d fault {frame_fault:?} leaked downstream frames: {leaked:?}"
                ));
            }
            let o_reconn = ws_session
                .step(&mut ws_relay_client, &state, &stop, now_ms)
                .map_err(|e| format!("phase1w-d redial after {frame_fault:?}: {e}"))?;
            if o_reconn != WsStepOutcome::Continue || !ws_session.is_connected() {
                return Err(format!("phase1w-d failed to redial after {frame_fault:?}"));
            }
            let recovery_payload = format!("recovered-{frame_fault:?}").into_bytes();
            {
                let conn = ws_session
                    .transport_mut()
                    .active_mut()
                    .ok_or_else(|| "phase1w-d missing reconnected conn".to_owned())?;
                write_ws_frame(&mut conn.peer, OPCODE_BINARY, &recovery_payload)
                    .map_err(|e| format!("phase1w-d write recovery frame: {e}"))?;
            }
            let _ = ws_session
                .step(&mut ws_relay_client, &state, &stop, now_ms)
                .map_err(|e| format!("phase1w-d relay recovery frame: {e}"))?;
            let got = drain_downstream_expect_open(
                &mut ws_browser_client,
                &mut digest,
                &mut ws_frames_relayed,
            )?;
            if got.len() != 1
                || got.first().map(|f| f.payload.as_slice()) != Some(recovery_payload.as_slice())
            {
                return Err(format!(
                    "phase1w-d recovery payload mismatch after {frame_fault:?}: {got:?}"
                ));
            }
            steps += 3;
        }

        // 1w-e. Idle generation switch: old upstream immediately receives masked OPCODE_CLOSE
        //       and new child is re-dialed without waiting for upstream data.
        {
            let _ = ws_session.transport_mut().take_closed_peers();
            let (old_gen, old_addr_opt) = state.active_child();
            let old_addr =
                old_addr_opt.ok_or_else(|| "phase1w-e missing active child addr".to_owned())?;
            let now_ms = world.borrow().clock.now_ms();
            let next_r = send_http(
                "POST",
                "/api/tv/next",
                b"{}",
                &state,
                &transport,
                &mut engine,
                now_ms,
            )?;
            if next_r.status != 200 {
                return Err(format!(
                    "phase1w-e POST /api/tv/next failed: {}",
                    next_r.status
                ));
            }
            let (new_gen, new_addr_opt) = state.active_child();
            if new_gen <= old_gen || new_addr_opt.is_none() {
                return Err(format!(
                    "phase1w-e generation did not advance: old={old_gen} new={new_gen} addr={new_addr_opt:?}"
                ));
            }
            // Old upstream is completely idle (zero bytes queued). Single step must close old & dial new!
            let o_switch = ws_session
                .step(&mut ws_relay_client, &state, &stop, now_ms)
                .map_err(|e| format!("phase1w-e idle gen switch step failed: {e}"))?;
            if o_switch != WsStepOutcome::Continue
                || ws_session.active_generation() != Some(new_gen)
            {
                return Err(format!(
                    "phase1w-e idle switch failed to reconnect to gen {new_gen}: outcome={o_switch:?} active_gen={:?}",
                    ws_session.active_generation()
                ));
            }
            let mut closed_peers = ws_session.transport_mut().take_closed_peers();
            let old_peer = closed_peers
                .iter_mut()
                .rev()
                .find(|c| c.addr == old_addr)
                .ok_or_else(|| format!("phase1w-e missing closed peer for old addr {old_addr}"))?;
            match old_peer.read_upstream_frame()? {
                Some(SimWsFrame {
                    fin: true,
                    opcode: OPCODE_CLOSE,
                    masked: true,
                    ..
                }) => {}
                other => {
                    return Err(format!(
                        "phase1w-e expected masked OPCODE_CLOSE on old idle upstream, got {other:?}"
                    ));
                }
            }
            let gen_payload = format!("gen-{new_gen}-frame").into_bytes();
            {
                let conn = ws_session
                    .transport_mut()
                    .active_mut()
                    .ok_or_else(|| "phase1w-e missing new gen WS conn".to_owned())?;
                write_ws_frame(&mut conn.peer, OPCODE_BINARY, &gen_payload)
                    .map_err(|e| format!("phase1w-e write new gen frame: {e}"))?;
            }
            let _ = ws_session
                .step(&mut ws_relay_client, &state, &stop, now_ms)
                .map_err(|e| format!("phase1w-e relay new gen frame: {e}"))?;
            let got = drain_downstream_expect_open(
                &mut ws_browser_client,
                &mut digest,
                &mut ws_frames_relayed,
            )?;
            if got.len() != 1
                || got.first().map(|f| f.payload.as_slice()) != Some(gen_payload.as_slice())
            {
                return Err(format!("phase1w-e new gen frame mismatch: {got:?}"));
            }
            steps += 2;
        }

        // 1w-f. Idle downstream keepalive OPCODE_PING("tv") at exact 10_000ms boundaries
        //       (NOT at 9_999ms, PROG-020).
        {
            for cycle in 0..2 {
                world
                    .borrow_mut()
                    .clock
                    .advance(KEEPALIVE_INTERVAL_MS.saturating_sub(1));
                let t_before = world.borrow().clock.now_ms();
                let o_before = ws_session
                    .step(&mut ws_relay_client, &state, &stop, t_before)
                    .map_err(|e| format!("phase1w-f keepalive before step: {e}"))?;
                if o_before != WsStepOutcome::Wait {
                    return Err(format!(
                        "phase1w-f cycle {cycle}: expected Wait at 9_999ms, got {o_before:?}"
                    ));
                }
                let before_frames = drain_downstream_expect_open(
                    &mut ws_browser_client,
                    &mut digest,
                    &mut ws_frames_relayed,
                )?;
                if !before_frames.is_empty() {
                    return Err(format!(
                        "phase1w-f cycle {cycle}: keepalive fired 1ms early at 9_999ms: {before_frames:?}"
                    ));
                }

                world.borrow_mut().clock.advance(1);
                let t_at = world.borrow().clock.now_ms();
                let o_at = ws_session
                    .step(&mut ws_relay_client, &state, &stop, t_at)
                    .map_err(|e| format!("phase1w-f keepalive at step: {e}"))?;
                if o_at != WsStepOutcome::Wait {
                    return Err(format!(
                        "phase1w-f cycle {cycle}: expected Wait at 10_000ms, got {o_at:?}"
                    ));
                }
                let at_frames = drain_downstream_expect_open(
                    &mut ws_browser_client,
                    &mut digest,
                    &mut ws_frames_relayed,
                )?;
                let got_tv_ping = at_frames.len() == 1
                    && at_frames.first().is_some_and(|f| {
                        f.fin && !f.masked && f.opcode == OPCODE_PING && f.payload == b"tv"
                    });
                if !got_tv_ping {
                    return Err(format!(
                        "phase1w-f cycle {cycle}: expected exact OPCODE_PING(\"tv\") at 10_000ms, got {at_frames:?}"
                    ));
                }
                steps += 2;
            }
        }
        let _ = ws_session.transport_mut().take_closed_peers();
        check_invariants(
            "phase1w_ws_protocol_checks",
            &state,
            &engine,
            &world,
            &mut mono,
            &mut digest,
        )?;

        // -------------------------------------------------------------------
        // Phase 2: Randomized fault-injection chaos loop (HTTP + WS + supervisor)
        // -------------------------------------------------------------------
        for chaos_step in 0..CHAOS_STEPS_PER_SEED {
            let (delta_ms, action) = {
                let mut w = world.borrow_mut();
                let d = w.rng.gen_range_u64(5, 2_500);
                let a = w.rng.gen_range_usize(0, 26);
                (d, a)
            };
            world.borrow_mut().clock.advance(delta_ms);
            let now_ms = world.borrow().clock.now_ms();

            match action {
                // Supervisor tick (sometimes with an armed HTTP fault on `/api/status`).
                0..=3 => {
                    let arm_fault = world.borrow_mut().rng.gen_range_usize(0, 5) == 0;
                    if arm_fault {
                        let f = random_http_fault(&mut world.borrow_mut().rng);
                        world.borrow_mut().next_http_fault = f;
                    }
                    engine.tick(now_ms);
                }
                // `POST /api/tv/next` or `POST /api/tv/prev`.
                4 => {
                    let path = if world.borrow_mut().rng.next_bool() {
                        "/api/tv/next"
                    } else {
                        "/api/tv/prev"
                    };
                    if world.borrow_mut().rng.gen_range_usize(0, 4) == 0 {
                        world.borrow_mut().fail_next_spawns = 1;
                    }
                    let _ =
                        send_http("POST", path, b"{}", &state, &transport, &mut engine, now_ms)?;
                }
                // `POST /api/tv/tune` (valid playlist, free-play, human+agent combos, or bad payload).
                5 | 6 => {
                    let before = StateSnapshot::capture(&state);
                    let kind = world.borrow_mut().rng.gen_range_usize(0, 7);
                    let body = match kind {
                        0 => {
                            let plen = state.read(|s| s.playlist.len());
                            let idx = if plen == 0 {
                                0
                            } else {
                                world.borrow_mut().rng.gen_range_usize(0, plen + 2)
                            };
                            format!("{{\"index\":{idx}}}")
                        }
                        1 => r#"{"title":"lego-stunt-rally","agent":true}"#.to_owned(),
                        2 => r#"{"title":"racers","human":true}"#.to_owned(),
                        3 => r#"{"title":"island","human":true,"agent":false}"#.to_owned(),
                        4 => r#"{"title":"chess","human":false,"agent":false}"#.to_owned(),
                        5 => r#"{"index":"bad-type"}"#.to_owned(),
                        _ => r#"{"title":"unknown-game"}"#.to_owned(),
                    };
                    let resp = send_http(
                        "POST",
                        "/api/tv/tune",
                        body.as_bytes(),
                        &state,
                        &transport,
                        &mut engine,
                        now_ms,
                    )?;
                    if resp.status != 200 {
                        let after = StateSnapshot::capture(&state);
                        if after.mode != before.mode
                            || after.agent_claimed != before.agent_claimed
                            || after.last_agent_activity_ms != before.last_agent_activity_ms
                            || after.generation != before.generation
                            || after.channel_index != before.channel_index
                        {
                            return Err(format!(
                                "chaos_{chaos_step}: failed tune ({}) mutated state: before={before:?} after={after:?}",
                                resp.status
                            ));
                        }
                    }
                }
                // `POST /api/tv/takeover` (sometimes with HTTP fault).
                7 => {
                    let before = StateSnapshot::capture(&state);
                    if world.borrow_mut().rng.gen_range_usize(0, 3) == 0 {
                        let f = random_http_fault(&mut world.borrow_mut().rng);
                        world.borrow_mut().next_http_fault = f;
                    }
                    let resp = send_http(
                        "POST",
                        "/api/tv/takeover",
                        b"{}",
                        &state,
                        &transport,
                        &mut engine,
                        now_ms,
                    )?;
                    let after = StateSnapshot::capture(&state);
                    if resp.status != 200 && after != before {
                        return Err(format!(
                            "chaos_{chaos_step}: failed takeover ({}) mutated state",
                            resp.status
                        ));
                    }
                    if !before.agent_claimed && after.agent_claimed {
                        return Err(format!(
                            "chaos_{chaos_step}: takeover flipped agent_claimed false -> true"
                        ));
                    }
                }
                // `POST /api/tv/release`: restores Agent iff `agent_claimed` (when mode was Human).
                8 => {
                    let before = StateSnapshot::capture(&state);
                    let resp = send_http(
                        "POST",
                        "/api/tv/release",
                        b"{}",
                        &state,
                        &transport,
                        &mut engine,
                        now_ms,
                    )?;
                    if resp.status != 200 {
                        return Err(format!(
                            "chaos_{chaos_step}: release returned {}",
                            resp.status
                        ));
                    }
                    let after = StateSnapshot::capture(&state);
                    if before.mode == TvMode::Human {
                        let expected = if before.agent_claimed {
                            TvMode::Agent
                        } else {
                            TvMode::Script
                        };
                        if after.mode != expected {
                            return Err(format!(
                                "chaos_{chaos_step}: release from Human (claimed={}) gave {:?}, expected {expected:?}",
                                before.agent_claimed, after.mode
                            ));
                        }
                    }
                    if !before.agent_claimed && after.agent_claimed {
                        return Err(format!(
                            "chaos_{chaos_step}: release flipped agent_claimed false -> true"
                        ));
                    }
                }
                // `POST /api/tv/agent/claim` (sometimes with HTTP fault).
                9 => {
                    let before = StateSnapshot::capture(&state);
                    if world.borrow_mut().rng.gen_range_usize(0, 3) == 0 {
                        let f = random_http_fault(&mut world.borrow_mut().rng);
                        world.borrow_mut().next_http_fault = f;
                    }
                    let resp = send_http(
                        "POST",
                        "/api/tv/agent/claim",
                        b"{}",
                        &state,
                        &transport,
                        &mut engine,
                        now_ms,
                    )?;
                    let after = StateSnapshot::capture(&state);
                    if resp.status != 200 && after != before {
                        return Err(format!(
                            "chaos_{chaos_step}: failed agent/claim ({}) mutated state",
                            resp.status
                        ));
                    }
                }
                // `POST /api/tv/agent/release`.
                10 => {
                    let resp = send_http(
                        "POST",
                        "/api/tv/agent/release",
                        b"{}",
                        &state,
                        &transport,
                        &mut engine,
                        now_ms,
                    )?;
                    if resp.status != 200 {
                        return Err(format!("agent/release failed: {}", resp.status));
                    }
                }
                // `POST /api/tv/shuffle` & `POST /api/tv/pause-cycle`.
                11 => {
                    let (path, body) = match world.borrow_mut().rng.gen_range_usize(0, 4) {
                        0 => ("/api/tv/shuffle", b"{}".as_slice()),
                        1 => ("/api/tv/shuffle", br#"{"enabled":true}"#.as_slice()),
                        2 => ("/api/tv/pause-cycle", b"{}".as_slice()),
                        _ => ("/api/tv/pause-cycle", br#"{"paused":false}"#.as_slice()),
                    };
                    let _ = send_http("POST", path, body, &state, &transport, &mut engine, now_ms)?;
                }
                // Proxied agent mutating call (`POST /api/act`, `/api/%61ct`, `/api/pipe`, `/api/mode`).
                12 | 13 => {
                    if world.borrow_mut().rng.gen_range_usize(0, 3) == 0 {
                        let f = random_http_fault(&mut world.borrow_mut().rng);
                        world.borrow_mut().next_http_fault = f;
                    }
                    let (target, body) = match world.borrow_mut().rng.gen_range_usize(0, 4) {
                        0 => (
                            "/api/act",
                            br#"{"action":"click","x":50,"y":60}"#.as_slice(),
                        ),
                        1 => (
                            "/api/%61ct",
                            br#"{"action":"key","key":"Space"}"#.as_slice(),
                        ),
                        2 => (
                            "/api/mode",
                            br#"{"owner":"shared","source":"agent"}"#.as_slice(),
                        ),
                        _ => ("/api/pipe", b"flip 1 down".as_slice()),
                    };
                    let _ = send_http(
                        "POST",
                        target,
                        body,
                        &state,
                        &transport,
                        &mut engine,
                        now_ms,
                    )?;
                }
                // Proxied human-sourced call: MUST NEVER flip `agent_claimed` false -> true.
                14 => {
                    let before_claimed = state.read(|s| s.agent_claimed);
                    let (target, body) = match world.borrow_mut().rng.gen_range_usize(0, 3) {
                        0 => (
                            "/api/act",
                            br#"{"action":"move","x":1,"y":2,"source":"human"}"#.as_slice(),
                        ),
                        1 => ("/api/mode", br#"{"owner":"human","pace":1.5}"#.as_slice()),
                        _ => (
                            "/api/mode",
                            br#"{"owner":"shared","resume":true}"#.as_slice(),
                        ),
                    };
                    let _ = send_http(
                        "POST",
                        target,
                        body,
                        &state,
                        &transport,
                        &mut engine,
                        now_ms,
                    )?;
                    let after_claimed = state.read(|s| s.agent_claimed);
                    if !before_claimed && after_claimed {
                        return Err(format!(
                            "chaos_{chaos_step}: human proxy call {target} flipped agent_claimed false -> true"
                        ));
                    }
                }
                // Read-only proxied `GET /api/status` or `HEAD /api/frame.png`.
                15 => {
                    let before_claimed = state.read(|s| s.agent_claimed);
                    if world.borrow_mut().rng.next_bool() {
                        world.borrow_mut().next_http_fault = SimHttpFault::ChunkedOk;
                        let _ = send_http(
                            "GET",
                            "/api/status",
                            b"",
                            &state,
                            &transport,
                            &mut engine,
                            now_ms,
                        )?;
                    } else {
                        let _ = send_http(
                            "HEAD",
                            "/api/frame.png",
                            b"",
                            &state,
                            &transport,
                            &mut engine,
                            now_ms,
                        )?;
                    }
                    if !before_claimed && state.read(|s| s.agent_claimed) {
                        return Err("read-only proxy call claimed agent".to_owned());
                    }
                }
                // Sudden child crash or wall!
                16 => {
                    let mut w = world.borrow_mut();
                    let crash = w.rng.next_bool();
                    if let Some((_, child)) = w.registry.live_children.iter_mut().next() {
                        if crash {
                            child.exited = true;
                        } else {
                            child.walled = true;
                        }
                        w.faults_injected = w.faults_injected.saturating_add(1);
                    }
                    drop(w);
                    engine.tick(now_ms);
                }
                // Hot route filesystem mutations (add, corrupt, delete, empty, unreadable) + refresh!
                17 | 18 => {
                    mutate_sim_route_fs(&mut world.borrow_mut());
                    let _ = send_http(
                        "POST",
                        "/api/tv/refresh-playlist",
                        b"{}",
                        &state,
                        &transport,
                        &mut engine,
                        now_ms,
                    )?;
                }
                // Arm spawn failure burst or session registry update fault.
                19 => {
                    let mut w = world.borrow_mut();
                    if w.rng.next_bool() {
                        w.fail_next_spawns = w.rng.gen_range_usize(1, 4);
                    } else {
                        w.session.fail_next_update = true;
                    }
                }
                // WS relay traffic & seeded WS fault injection (connect faults, frame faults,
                // pings, and mid-stream generation switches while downstream stays open).
                20..=23 => {
                    let sub_kind = world.borrow_mut().rng.gen_range_usize(0, 5);
                    if !ws_session.is_connected() && sub_kind == 0 {
                        let cf = random_ws_connect_fault(&mut world.borrow_mut().rng);
                        ws_session.transport_mut().arm_connect_fault(cf);
                    }
                    let step_out = ws_session
                        .step(&mut ws_relay_client, &state, &stop, now_ms)
                        .map_err(|e| format!("chaos_{chaos_step}: WS step failed: {e}"))?;
                    if step_out == WsStepOutcome::Closed {
                        return Err(format!(
                            "chaos_{chaos_step}: persistent WS relay closed unexpectedly"
                        ));
                    }
                    if ws_session.is_connected() {
                        match sub_kind {
                            // Relay valid binary/text frame tagged with generation.
                            0 | 1 => {
                                let gen = ws_session.active_generation().unwrap_or(0);
                                let payload = format!("chaos-{chaos_step}-g{gen}").into_bytes();
                                let opcode = if sub_kind == 0 {
                                    OPCODE_BINARY
                                } else {
                                    OPCODE_TEXT
                                };
                                if let Some(conn) = ws_session.transport_mut().active_mut() {
                                    write_ws_frame(&mut conn.peer, opcode, &payload).map_err(
                                        |e| format!("chaos_{chaos_step}: write WS frame: {e}"),
                                    )?;
                                }
                                let _ = ws_session
                                    .step(&mut ws_relay_client, &state, &stop, now_ms)
                                    .map_err(|e| {
                                        format!("chaos_{chaos_step}: WS relay data step: {e}")
                                    })?;
                            }
                            // Inject seeded upstream WS frame fault -> must drop upstream cleanly.
                            2 => {
                                let ff = random_ws_frame_fault(&mut world.borrow_mut().rng);
                                if let Some(conn) = ws_session.transport_mut().active_mut() {
                                    inject_upstream_ws_frame_fault(&mut conn.peer, ff)?;
                                }
                                ws_session.transport_mut().note_ws_fault();
                                let o = ws_session
                                    .step(&mut ws_relay_client, &state, &stop, now_ms)
                                    .map_err(|e| {
                                        format!("chaos_{chaos_step}: WS fault {ff:?} step: {e}")
                                    })?;
                                if o == WsStepOutcome::Closed || ws_session.is_connected() {
                                    return Err(format!(
                                        "chaos_{chaos_step}: WS fault {ff:?} left bad state: o={o:?} connected={}",
                                        ws_session.is_connected()
                                    ));
                                }
                            }
                            // Upstream PING -> verify masked PONG.
                            3 => {
                                let ping_body = format!("cp-{chaos_step}").into_bytes();
                                if let Some(conn) = ws_session.transport_mut().active_mut() {
                                    write_ws_frame(&mut conn.peer, OPCODE_PING, &ping_body)
                                        .map_err(|e| {
                                            format!("chaos_{chaos_step}: write up PING: {e}")
                                        })?;
                                }
                                let _ = ws_session
                                    .step(&mut ws_relay_client, &state, &stop, now_ms)
                                    .map_err(|e| {
                                        format!("chaos_{chaos_step}: WS up PING step: {e}")
                                    })?;
                                if let Some(conn) = ws_session.transport_mut().active_mut() {
                                    let _ = conn.read_upstream_frame()?;
                                }
                            }
                            // Downstream masked PING -> verify unmasked PONG on drain.
                            _ => {
                                let ping_body = format!("dp-{chaos_step}").into_bytes();
                                write_masked_ws_frame(
                                    &mut ws_browser_client,
                                    OPCODE_PING,
                                    &ping_body,
                                )
                                .map_err(|e| format!("chaos_{chaos_step}: write ds PING: {e}"))?;
                                let _ = ws_session
                                    .step(&mut ws_relay_client, &state, &stop, now_ms)
                                    .map_err(|e| {
                                        format!("chaos_{chaos_step}: WS ds PING step: {e}")
                                    })?;
                            }
                        }
                    }
                    let _ = drain_downstream_expect_open(
                        &mut ws_browser_client,
                        &mut digest,
                        &mut ws_frames_relayed,
                    )?;
                    let _ = ws_session.transport_mut().take_closed_peers();
                }
                // `GET /api/tv/status` and `GET /api/tv/playlist`.
                _ => {
                    let r1 = send_http(
                        "GET",
                        "/api/tv/status",
                        b"",
                        &state,
                        &transport,
                        &mut engine,
                        now_ms,
                    )?;
                    let r2 = send_http(
                        "GET",
                        "/api/tv/playlist",
                        b"",
                        &state,
                        &transport,
                        &mut engine,
                        now_ms,
                    )?;
                    if r1.status != 200 || r2.status != 200 {
                        return Err(format!(
                            "TV status/playlist GET failed: {}, {}",
                            r1.status, r2.status
                        ));
                    }
                }
            }

            steps += 1;
            check_invariants(
                &format!("chaos_{chaos_step}"),
                &state,
                &engine,
                &world,
                &mut mono,
                &mut digest,
            )?;
        }

        // -------------------------------------------------------------------
        // Phase 3: Calm phase (`PROG-007`) — faults off, assert convergence
        //          and continuous downstream WS relay across calm gen switch
        // -------------------------------------------------------------------
        ws_session
            .transport_mut()
            .arm_connect_fault(SimWsConnectFault::None);
        {
            let mut w = world.borrow_mut();
            w.faults_enabled = false;
            w.fail_next_spawns = 0;
            w.next_http_fault = SimHttpFault::None;
            w.next_setup_duration_override_ms = None;
            w.session.fail_next_update = false;
            w.fs.fail_next_list = false;
            w.fs.clear();
            // Guarantee clean, short routes so calm rotation advances smoothly under any ChannelMode.
            w.fs.write_route("lego-racers", "calm-a", valid_route_text(20));
            w.fs.write_route("lego-island", "calm-b", valid_route_text(18));
        }

        let calm_start_ms = world.borrow().clock.now_ms();
        let ref_r = send_http(
            "POST",
            "/api/tv/refresh-playlist",
            b"{}",
            &state,
            &transport,
            &mut engine,
            calm_start_ms,
        )?;
        if ref_r.status != 200 || state.read(|s| s.playlist.len()) < 2 {
            return Err(format!(
                "calm refresh failed: status={} len={}",
                ref_r.status,
                state.read(|s| s.playlist.len())
            ));
        }
        let unpause_r = send_http(
            "POST",
            "/api/tv/pause-cycle",
            br#"{"paused":false}"#,
            &state,
            &transport,
            &mut engine,
            calm_start_ms,
        )?;
        if unpause_r.status != 200 {
            return Err(format!("calm unpause failed: {}", unpause_r.status));
        }
        if state.read(|s| s.mode) == TvMode::Human {
            let rel_r = send_http(
                "POST",
                "/api/tv/release",
                b"{}",
                &state,
                &transport,
                &mut engine,
                calm_start_ms,
            )?;
            if rel_r.status != 200 {
                return Err(format!("calm release failed: {}", rel_r.status));
            }
        }
        check_invariants(
            "calm_setup",
            &state,
            &engine,
            &world,
            &mut mono,
            &mut digest,
        )?;

        let mut calm_script_base_gen: Option<u64> = None;
        let mut calm_ws_before_delivered = false;
        let mut converged = false;

        for tick_idx in 0..MAX_CALM_TICKS {
            world.borrow_mut().clock.advance(CALM_TICK_STEP_MS);
            let now_ms = world.borrow().clock.now_ms();
            engine.tick(now_ms);
            calm_steps += 1;
            check_invariants(
                &format!("calm_tick_{tick_idx}"),
                &state,
                &engine,
                &world,
                &mut mono,
                &mut digest,
            )?;

            let (mode, claimed, gen, active_addr) = state.read(|s| {
                (
                    s.mode,
                    s.agent_claimed,
                    s.generation,
                    s.now_playing.as_ref().and_then(|np| np.child_addr),
                )
            });
            let healthy_child = active_addr.is_some()
                && world.borrow().registry.live_children.len() == 1
                && active_addr.is_some_and(|a| {
                    world
                        .borrow()
                        .registry
                        .live_children
                        .get(&a)
                        .is_some_and(|c| !c.exited && !c.walled)
                });

            if mode == TvMode::Script && !claimed && healthy_child {
                match calm_script_base_gen {
                    None => {
                        calm_script_base_gen = Some(gen);
                        // Relay a frame on the persistent WS before the calm generation switch.
                        let _ = ws_session
                            .step(&mut ws_relay_client, &state, &stop, now_ms)
                            .map_err(|e| format!("calm WS pre-switch connect: {e}"))?;
                        if ws_session.active_generation() == Some(gen) {
                            let tag = format!("calm-pre-{gen}").into_bytes();
                            if let Some(conn) = ws_session.transport_mut().active_mut() {
                                write_ws_frame(&mut conn.peer, OPCODE_BINARY, &tag)
                                    .map_err(|e| format!("calm write pre-switch frame: {e}"))?;
                            }
                            let _ = ws_session
                                .step(&mut ws_relay_client, &state, &stop, now_ms)
                                .map_err(|e| format!("calm WS pre-switch relay: {e}"))?;
                            let got = drain_downstream_expect_open(
                                &mut ws_browser_client,
                                &mut digest,
                                &mut ws_frames_relayed,
                            )?;
                            if got
                                .iter()
                                .any(|f| f.opcode == OPCODE_BINARY && f.payload == tag)
                            {
                                calm_ws_before_delivered = true;
                            }
                        }
                    }
                    Some(base) if gen > base => {
                        // Re-dial persistent WS to new calm generation and verify seamless frame delivery.
                        for _ in 0..3 {
                            if ws_session.active_generation() == Some(gen) {
                                break;
                            }
                            let _ = ws_session
                                .step(&mut ws_relay_client, &state, &stop, now_ms)
                                .map_err(|e| format!("calm WS post-switch connect: {e}"))?;
                        }
                        if ws_session.active_generation() != Some(gen) {
                            return Err(format!(
                                "calm WS failed to switch to generation {gen}: active={:?}",
                                ws_session.active_generation()
                            ));
                        }
                        let tag = format!("calm-post-{gen}").into_bytes();
                        if let Some(conn) = ws_session.transport_mut().active_mut() {
                            write_ws_frame(&mut conn.peer, OPCODE_BINARY, &tag)
                                .map_err(|e| format!("calm write post-switch frame: {e}"))?;
                        }
                        let _ = ws_session
                            .step(&mut ws_relay_client, &state, &stop, now_ms)
                            .map_err(|e| format!("calm WS post-switch relay: {e}"))?;
                        let got = drain_downstream_expect_open(
                            &mut ws_browser_client,
                            &mut digest,
                            &mut ws_frames_relayed,
                        )?;
                        if !got
                            .iter()
                            .any(|f| f.opcode == OPCODE_BINARY && f.payload == tag)
                        {
                            return Err(format!(
                                "calm WS did not deliver post-switch frame for gen {gen}: {got:?}"
                            ));
                        }
                        if !calm_ws_before_delivered {
                            return Err(
                                "calm WS did not deliver pre-switch frame before convergence"
                                    .to_owned(),
                            );
                        }
                        converged = true;
                        break;
                    }
                    Some(_) => {}
                }
            }
        }

        if !converged {
            let snap = StateSnapshot::capture(&state);
            return Err(format!(
                "calm phase failed to converge within {MAX_CALM_TICKS} ticks: state={snap:?} base_gen={calm_script_base_gen:?}"
            ));
        }

        // -------------------------------------------------------------------
        // Phase 4: Downstream OPCODE_CLOSE, stop-flag WS shutdown & zero-leak check
        // -------------------------------------------------------------------
        {
            let close_ms = world.borrow().clock.now_ms();
            let _ = ws_session.transport_mut().take_closed_peers();
            write_masked_ws_frame(&mut ws_browser_client, OPCODE_CLOSE, &[])
                .map_err(|e| format!("phase4 write downstream OPCODE_CLOSE: {e}"))?;
            let close_out = ws_session
                .step(&mut ws_relay_client, &state, &stop, close_ms)
                .map_err(|e| format!("phase4 downstream CLOSE step: {e}"))?;
            if close_out != WsStepOutcome::Closed || ws_session.is_connected() {
                return Err(format!(
                    "phase4 downstream OPCODE_CLOSE expected Closed+disconnected, got {close_out:?} connected={}",
                    ws_session.is_connected()
                ));
            }
            let ds_close = read_sim_ws_frame_raw(&mut ws_browser_client)
                .map_err(|e| format!("phase4 read downstream CLOSE echo: {e}"))?;
            match ds_close {
                Some(SimWsFrame {
                    fin: true,
                    opcode: OPCODE_CLOSE,
                    masked: false,
                    ..
                }) => {}
                other => {
                    return Err(format!(
                        "phase4 expected unmasked downstream OPCODE_CLOSE echo, got {other:?}"
                    ));
                }
            }
            let up_close = ws_session
                .transport_mut()
                .active_mut()
                .ok_or_else(|| "phase4 missing upstream conn to verify CLOSE".to_owned())?
                .read_upstream_frame()?;
            match up_close {
                Some(SimWsFrame {
                    fin: true,
                    opcode: OPCODE_CLOSE,
                    masked: true,
                    ..
                }) => {}
                other => {
                    return Err(format!(
                        "phase4 expected masked upstream OPCODE_CLOSE on downstream close, got {other:?}"
                    ));
                }
            }

            // Also verify `stop=true` cleanly closes both upstream and downstream.
            let (mut s2_relay, mut s2_browser) = SimWsStream::pair();
            let mut s2_session = WsRelaySession::new(
                SimWsTransport::new(Rc::clone(&world)),
                "/api/audio?from=oldest".to_owned(),
                close_ms,
            );
            let local_stop = AtomicBool::new(false);
            let o_dial = s2_session
                .step(&mut s2_relay, &state, &local_stop, close_ms)
                .map_err(|e| format!("phase4 s2 dial: {e}"))?;
            if o_dial != WsStepOutcome::Continue || !s2_session.is_connected() {
                return Err("phase4 s2 failed to connect before stop check".to_owned());
            }
            local_stop.store(true, std::sync::atomic::Ordering::Relaxed);
            let o_stop = s2_session
                .step(&mut s2_relay, &state, &local_stop, close_ms)
                .map_err(|e| format!("phase4 s2 stop step: {e}"))?;
            if o_stop != WsStepOutcome::Closed || s2_session.is_connected() {
                return Err(format!("phase4 s2 stop expected Closed, got {o_stop:?}"));
            }
            let s2_ds = read_sim_ws_frame_raw(&mut s2_browser)
                .map_err(|e| format!("phase4 s2 downstream CLOSE: {e}"))?;
            if !matches!(
                s2_ds,
                Some(SimWsFrame {
                    fin: true,
                    opcode: OPCODE_CLOSE,
                    masked: false,
                    ..
                })
            ) {
                return Err(format!(
                    "phase4 s2 expected downstream CLOSE, got {s2_ds:?}"
                ));
            }
            let s2_up = s2_session
                .transport_mut()
                .active_mut()
                .ok_or_else(|| "phase4 s2 missing upstream conn".to_owned())?
                .read_upstream_frame()?;
            if !matches!(
                s2_up,
                Some(SimWsFrame {
                    fin: true,
                    opcode: OPCODE_CLOSE,
                    masked: true,
                    ..
                })
            ) {
                return Err(format!(
                    "phase4 s2 expected masked upstream CLOSE, got {s2_up:?}"
                ));
            }
        }
        ws_faults_injected = ws_session.transport().ws_faults_injected;

        engine.shutdown();
        drop(session_guard);

        let w = world.borrow();
        if !w.registry.live_children.is_empty() {
            return Err(format!(
                "leaked {} live children after shutdown",
                w.registry.live_children.len()
            ));
        }
        if !w.registry.ephemeral_dirs.is_empty() {
            return Err(format!(
                "leaked {} ephemeral dirs after shutdown: {:?}",
                w.registry.ephemeral_dirs.len(),
                w.registry.ephemeral_dirs
            ));
        }
        if w.session.active_file.is_some() {
            return Err("leaked session registry file after drop".to_owned());
        }
        if state.active_child().1.is_some() {
            return Err("shared state still holds active child_addr after shutdown".to_owned());
        }
        Ok(())
    })();

    let generations = state.generation();
    let faults_injected = world.borrow().faults_injected;
    let trace_digest = digest.finish();

    match run_result {
        Ok(()) => Ok(SimSummary {
            seed,
            steps,
            calm_steps,
            generations,
            faults_injected,
            ws_frames_relayed,
            ws_faults_injected,
            calm_converged: true,
            trace_digest,
            ok: true,
        }),
        Err(err) => {
            let failed = SimSummary {
                seed,
                steps,
                calm_steps,
                generations,
                faults_injected,
                ws_frames_relayed,
                ws_faults_injected,
                calm_converged: false,
                trace_digest,
                ok: false,
            };
            eprintln!("{}", failed.to_error_json(&err));
            Err(format!("seed={seed} (0x{seed:016x}) failed: {err}"))
        }
    }
}

fn random_http_fault(rng: &mut SimRng) -> SimHttpFault {
    match rng.gen_range_usize(0, 6) {
        0 => SimHttpFault::Http500,
        1 => SimHttpFault::Http503,
        2 => SimHttpFault::Timeout,
        3 => SimHttpFault::TruncatedChunked,
        4 => SimHttpFault::MalformedJson,
        _ => SimHttpFault::ChunkedOk,
    }
}

fn mutate_sim_route_fs(world: &mut SimWorld) {
    let title = match world.rng.gen_range_usize(0, 3) {
        0 => "lego-racers",
        1 => "lego-island",
        _ => "lego-chess",
    };
    match world.rng.gen_range_usize(0, 6) {
        // Hot-add a fresh longer route.
        0 => {
            let suffix = world.rng.gen_range_u64(1, 50);
            let max_flip = world.rng.gen_range_u64(60, 400);
            world
                .fs
                .write_route(title, &format!("hot-{suffix}"), valid_route_text(max_flip));
        }
        // Drop a corrupt `.route` file (must be skipped cleanly without crashing refresh).
        1 => {
            let suffix = world.rng.gen_range_u64(1, 20);
            world.fs.write_route(
                title,
                &format!("corrupt-{suffix}"),
                "not a valid route header\nflip abc\n".to_owned(),
            );
            world.faults_injected = world.faults_injected.saturating_add(1);
        }
        // Delete one existing route.
        2 => {
            let keys: Vec<PathBuf> = world.fs.files.keys().cloned().collect();
            if !keys.is_empty() {
                let idx = world.rng.gen_range_usize(0, keys.len());
                if let Some(p) = keys.get(idx) {
                    world.fs.remove_route(p);
                }
            }
        }
        // Mark an existing file unreadable (I/O fault on read).
        3 => {
            let keys: Vec<PathBuf> = world.fs.files.keys().cloned().collect();
            if !keys.is_empty() {
                let idx = world.rng.gen_range_usize(0, keys.len());
                if let Some(p) = keys.get(idx) {
                    world.fs.unreadable_paths.insert(p.clone());
                    world.faults_injected = world.faults_injected.saturating_add(1);
                }
            }
        }
        // Temporarily empty the entire route store (exercises empty playlist handling!).
        4 => {
            world.fs.clear();
            world.faults_injected = world.faults_injected.saturating_add(1);
        }
        // Inject a directory scan error or drop a 0-event stub.
        _ => {
            if world.rng.next_bool() {
                world.fs.fail_next_list = true;
                world.faults_injected = world.faults_injected.saturating_add(1);
            } else {
                world.fs.write_route(
                    title,
                    "empty-stub",
                    "#lego-legacy-route 1\n# zero events\n".to_owned(),
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn seeded_tv_http_supervisor_playlist_sim_suite() -> Result<(), String> {
    let seeds = load_seed_schedule()?;
    let mut suite_digest = Fnv1a64::new();
    let mut total_steps = 0u64;
    let mut total_calm_steps = 0u64;
    let mut total_generations = 0u64;
    let mut total_faults = 0u64;
    let mut total_ws_frames = 0u64;
    let mut total_ws_faults = 0u64;

    for &seed in &seeds {
        let summary = run_seed(seed)?;
        let json = summary.to_json();
        let parsed = parse_json(&json)
            .map_err(|e| format!("sim summary JSON failed parse_json: {e}: {json}"))?;
        if parsed
            .as_object()
            .and_then(|o| o.get("ok"))
            .and_then(JsonValue::as_bool)
            != Some(true)
        {
            return Err(format!("sim summary missing ok=true: {json}"));
        }
        eprintln!("{json}");

        suite_digest.write_u64(summary.trace_digest);
        total_steps = total_steps.saturating_add(summary.steps);
        total_calm_steps = total_calm_steps.saturating_add(summary.calm_steps);
        total_generations = total_generations.saturating_add(summary.generations);
        total_faults = total_faults.saturating_add(summary.faults_injected);
        total_ws_frames = total_ws_frames.saturating_add(summary.ws_frames_relayed);
        total_ws_faults = total_ws_faults.saturating_add(summary.ws_faults_injected);
    }

    eprintln!(
        "{{\"suite\":\"tv_sim\",\"seeds\":{},\"steps\":{},\"calm_steps\":{},\"generations\":{},\"faults_injected\":{},\"ws_frames_relayed\":{},\"ws_faults_injected\":{},\"suite_digest\":\"0x{:016x}\",\"ok\":true}}",
        seeds.len(),
        total_steps,
        total_calm_steps,
        total_generations,
        total_faults,
        total_ws_frames,
        total_ws_faults,
        suite_digest.finish(),
    );

    if total_faults == 0 || total_ws_faults == 0 || total_ws_frames == 0 {
        return Err(format!(
            "expected seeded simulation to exercise faults and WS frames (faults={total_faults}, ws_faults={total_ws_faults}, ws_frames={total_ws_frames})"
        ));
    }
    Ok(())
}

#[test]
fn same_seed_replays_bit_exact() -> Result<(), String> {
    let run_a = run_seed(REPLAY_CHECK_SEED)?;
    let run_b = run_seed(REPLAY_CHECK_SEED)?;
    if run_a != run_b {
        return Err(format!(
            "same seed replay diverged:\n  run_a={run_a:?}\n  run_b={run_b:?}"
        ));
    }
    if run_a.to_json() != run_b.to_json() {
        return Err(format!(
            "same seed JSON diverged:\n  a={}\n  b={}",
            run_a.to_json(),
            run_b.to_json()
        ));
    }

    let run_alt = run_seed(REPLAY_ALT_SEED)?;
    if run_alt.trace_digest == run_a.trace_digest {
        return Err("distinct seeds unexpectedly produced identical trace digests".to_owned());
    }
    Ok(())
}

#[test]
fn prod_src_contains_zero_sim_adapters_or_runtime_fault_flags() -> Result<(), String> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let src_dir = manifest_dir.join("src");
    let entries =
        std::fs::read_dir(&src_dir).map_err(|e| format!("read_dir {}: {e}", src_dir.display()))?;

    let forbidden_markers = [
        "struct Sim",
        "enum Sim",
        "SimClock",
        "SimRouteFs",
        "SimChild",
        "SimHttpTransport",
        "SimWsStream",
        "SimWsTransport",
        "SimBackend",
        "SimSession",
        "SimWorld",
        "SimRng",
        "SimAdapter",
        "LEGO_TV_SIM",
        "LEGO_TV_FAULT",
        "--fault",
        "--sim",
        "fault_inject",
    ];

    let mut checked_files = 0usize;
    for entry_res in entries {
        let entry = entry_res.map_err(|e| format!("dir entry error: {e}"))?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        checked_files += 1;
        let text =
            std::fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
        for marker in forbidden_markers {
            if text.contains(marker) {
                return Err(format!(
                    "PROG-045 violation: shipped source {} contains forbidden sim/fault marker `{marker}`",
                    path.display()
                ));
            }
        }
    }

    if checked_files < 5 {
        return Err(format!(
            "expected to audit >= 5 source files under {}, checked {checked_files}",
            src_dir.display()
        ));
    }
    Ok(())
}
