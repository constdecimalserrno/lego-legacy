//! Tier 2 (`PROG-006`) real-disc `lego-tv` + `lego-ctrl` end-to-end tests and
//! sim-vs-real contract drift checks (#474).
//!
//! Automatically discovers a runnable disc image (preferring `lego-racers` for
//! fast boot with immediate video & audio) and sibling binaries beside
//! `CARGO_BIN_EXE_lego-tv` (falling back to `play-kit/`). Skips cleanly when
//! discs or sibling binaries are absent unless `LEGO_LEGACY_REQUIRE_DISC=1`.

mod common;

use common::{connect_ws, raw_http_call, read_ws_binary_frame, stub_child_launcher, ScratchDir};
use lego_legacy_catalog::TITLES;
use lego_legacy_core::control::json::{parse_json, JsonValue};
use lego_legacy_core::control::ws::{
    decode_audio_frame, decode_binary_frame, FRAME_FLAG_PNG_KEYFRAME,
};
use lego_legacy_core::png::decode_to_bgra;
use lego_legacy_core::roster::Found;
use lego_legacy_core::testkit::spectator::HttpClient;
use lego_legacy_core::Title;
use lego_tv::playlist::{look_for_in, PlaylistConfig};
use lego_tv::runner::{
    real_title_command, resolve_title_binary, ChildLauncher, ChildSpawnSpec, ManagedChild,
    RunnerConfig,
};
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const STUB_ENTRYPOINT: &str = "stub_child_process_entrypoint";

/// Internal test-binary entrypoint spawned by [`common::stub_child_launcher`]
/// for the sim-vs-real contract drift check.
#[test]
#[ignore = "internal child simulator entrypoint spawned by tv_real_disc drift test"]
fn stub_child_process_entrypoint() -> Result<(), String> {
    common::run_stub_child_from_env()
}

struct RealTitleCandidate {
    title: &'static Title,
    binary: PathBuf,
    data_dir: PathBuf,
}

fn require_disc() -> bool {
    std::env::var("LEGO_LEGACY_REQUIRE_DISC").is_ok_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

fn resolve_game_data_dir() -> Option<PathBuf> {
    if let Some(env_dir) = std::env::var_os("LEGO_LEGACY_GAME_DATA") {
        if !env_dir.is_empty() {
            let path = PathBuf::from(env_dir);
            return path.is_dir().then_some(path);
        }
    }
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    for ancestor in manifest_dir.ancestors() {
        let cand = ancestor.join("game-data");
        if cand.is_dir() {
            return Some(cand);
        }
    }
    None
}

fn find_sibling_binary(name: &str) -> Option<PathBuf> {
    let bin_name = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    if let Some(bin_dir) = Path::new(env!("CARGO_BIN_EXE_lego-tv")).parent() {
        let beside = bin_dir.join(&bin_name);
        if beside.is_file() {
            return Some(beside);
        }
    }
    if let Some(target_dir) = std::env::var_os("CARGO_TARGET_DIR") {
        let base = PathBuf::from(target_dir);
        for profile in ["release", "debug"] {
            let cand = base.join(profile).join(&bin_name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    for ancestor in manifest_dir.ancestors() {
        let kit = ancestor.join("play-kit").join(&bin_name);
        if kit.is_file() {
            return Some(kit);
        }
    }
    None
}

fn find_real_title_and_binary() -> Option<RealTitleCandidate> {
    let data_dir = resolve_game_data_dir()?;
    let mut ordered: Vec<&'static Title> = Vec::with_capacity(TITLES.len());
    for &t in TITLES {
        if t.key == "lego-racers" {
            ordered.push(t);
        }
    }
    for &t in TITLES {
        if t.key != "lego-racers" {
            ordered.push(t);
        }
    }

    for title in ordered {
        if matches!(look_for_in(title, Some(&data_dir)), Found::Runnable { .. }) {
            if let Some(binary) = find_sibling_binary(title.key) {
                return Some(RealTitleCandidate {
                    title,
                    binary,
                    data_dir,
                });
            }
        }
    }
    None
}

/// RAII wrapper around a spawned `lego-tv` binary process that always reaps the
/// child and joins its pipe drainer threads on drop.
struct SpawnedTv {
    child: Child,
    addr: SocketAddr,
    stdout_drainer: Option<JoinHandle<()>>,
    stderr_drainer: Option<JoinHandle<()>>,
    stderr_tail: Arc<Mutex<String>>,
    exited: bool,
}

impl SpawnedTv {
    fn spawn(
        data_dir: &Path,
        title_key: &str,
        title_bin_dir: Option<&Path>,
        home_dir: &Path,
        tmp_dir: &Path,
        runs_dir: &Path,
    ) -> Result<Self, String> {
        let tv_bin = Path::new(env!("CARGO_BIN_EXE_lego-tv"));
        let mut cmd = Command::new(tv_bin);
        cmd.args([
            "--bind",
            "127.0.0.1:0",
            "--title",
            title_key,
            "--include-short",
            "--linger-secs",
            "60",
        ])
        .arg("--data-dir")
        .arg(data_dir)
        .env("HOME", home_dir)
        .env("USERPROFILE", home_dir)
        .env("LEGO_TV_TMPDIR", tmp_dir)
        .env("LEGO_LEGACY_RUNS", runs_dir)
        .env("LEGO_LEGACY_GAME_DATA", data_dir)
        .env_remove("LEGO_LEGACY_SESSION_DIR")
        .env_remove("LEGO_CTRL_URL")
        .env_remove("LEGO_LEGACY_TOKEN")
        .env_remove("XDG_DATA_HOME")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

        if let Some(dir) = title_bin_dir {
            let mut paths = vec![dir.to_path_buf()];
            if let Some(existing) = std::env::var_os("PATH") {
                paths.extend(std::env::split_paths(&existing));
            }
            if let Ok(joined) = std::env::join_paths(paths) {
                cmd.env("PATH", joined);
            }
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("spawn {}: {e}", tv_bin.display()))?;

        let (addr_tx, addr_rx) = mpsc::channel::<SocketAddr>();
        let stderr_tail = Arc::new(Mutex::new(String::new()));

        let stdout_drainer = child.stdout.take().map(|out| {
            let tx = addr_tx;
            thread::spawn(move || {
                let mut reader = BufReader::new(out);
                let mut line = String::new();
                let mut sent = false;
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            if !sent {
                                if let Some(addr) = parse_tv_listen_addr(&line) {
                                    let _ = tx.send(addr);
                                    sent = true;
                                }
                            }
                        }
                    }
                }
            })
        });

        let stderr_drainer = child.stderr.take().map(|err| {
            let tail = Arc::clone(&stderr_tail);
            thread::spawn(move || {
                let mut reader = BufReader::new(err);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            if let Ok(mut guard) = tail.lock() {
                                if guard.len() < 4096 {
                                    guard.push_str(&line);
                                }
                            }
                        }
                    }
                }
            })
        });

        let mut guard = Self {
            child,
            addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            stdout_drainer,
            stderr_drainer,
            stderr_tail,
            exited: false,
        };

        let deadline = Instant::now() + Duration::from_secs(15);
        guard.addr = loop {
            if let Ok(addr) = addr_rx.recv_timeout(Duration::from_millis(25)) {
                break addr;
            }
            if let Ok(Some(status)) = guard.child.try_wait() {
                guard.exited = true;
                let tail = guard
                    .stderr_tail
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_default();
                return Err(format!(
                    "lego-tv exited early ({status}) before printing listen address; stderr:\n{tail}"
                ));
            }
            if Instant::now() >= deadline {
                let tail = guard
                    .stderr_tail
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_default();
                return Err(format!(
                    "timed out waiting for lego-tv listen address; stderr:\n{tail}"
                ));
            }
        };

        Ok(guard)
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn addr(&self) -> SocketAddr {
        self.addr
    }

    fn shutdown_with_sigint(&mut self, timeout: Duration) -> Result<(), String> {
        let pid = self.child.id();
        let kill_status = Command::new("kill")
            .args(["-INT", &pid.to_string()])
            .status()
            .map_err(|e| format!("send SIGINT to lego-tv pid {pid}: {e}"))?;
        if !kill_status.success() {
            return Err(format!("kill -INT {pid} exited with status {kill_status}"));
        }

        let deadline = Instant::now() + timeout;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    self.exited = true;
                    if let Some(h) = self.stdout_drainer.take() {
                        let _ = h.join();
                    }
                    if let Some(h) = self.stderr_drainer.take() {
                        let _ = h.join();
                    }
                    if !status.success() {
                        let tail = self
                            .stderr_tail
                            .lock()
                            .map(|g| g.clone())
                            .unwrap_or_default();
                        return Err(format!(
                            "lego-tv exited with non-zero status {status} on SIGINT; stderr:\n{tail}"
                        ));
                    }
                    return Ok(());
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        return Err(format!(
                            "timed out waiting for lego-tv pid {pid} to exit after SIGINT"
                        ));
                    }
                    thread::sleep(Duration::from_millis(25));
                }
                Err(e) => return Err(format!("wait on lego-tv pid {pid}: {e}")),
            }
        }
    }
}

impl Drop for SpawnedTv {
    fn drop(&mut self) {
        if !self.exited {
            let _ = self.shutdown_with_sigint(Duration::from_secs(5));
        }
        if !self.exited {
            let _ = self.child.kill();
            let _ = self.child.wait();
            self.exited = true;
        }
        if let Some(h) = self.stdout_drainer.take() {
            let _ = h.join();
        }
        if let Some(h) = self.stderr_drainer.take() {
            let _ = h.join();
        }
    }
}

fn parse_tv_listen_addr(line: &str) -> Option<SocketAddr> {
    if !line.contains("lego-tv listening on ") {
        return None;
    }
    let (_, rest) = line.split_once("http://")?;
    let host_port = rest.split_whitespace().next()?.trim_end_matches('/');
    host_port.parse::<SocketAddr>().ok()
}

fn wait_for_first_flip(http: &HttpClient, timeout: Duration) -> Result<JsonValue, String> {
    let deadline = Instant::now() + timeout;
    let mut last_err = String::new();
    while Instant::now() < deadline {
        match http.get_json("/api/status") {
            Ok(st) => {
                let has_flip = st
                    .as_object()
                    .and_then(|o| o.get("flip"))
                    .and_then(JsonValue::as_u64)
                    .is_some();
                if has_flip {
                    return Ok(st);
                }
                last_err = st.to_json();
            }
            Err(e) => {
                last_err = e;
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
    Err(format!(
        "timed out waiting for child first flip; last response/err: {last_err}"
    ))
}

fn json_kind_name(v: &JsonValue) -> &'static str {
    match v {
        JsonValue::Null => "null",
        JsonValue::Bool(_) => "bool",
        JsonValue::Int(_) | JsonValue::Float(_) => "number",
        JsonValue::Str(_) => "string",
        JsonValue::Array(_) => "array",
        JsonValue::Object(_) => "object",
    }
}

#[derive(Clone, Copy)]
enum NullableKind {
    Number,
    String,
    Bbox4,
}

fn nullable_field_kind(path: &str) -> Option<NullableKind> {
    if path.ends_with(".diff_bbox") {
        Some(NullableKind::Bbox4)
    } else if path.ends_with(".flip") {
        Some(NullableKind::Number)
    } else if path.ends_with(".frame_hash")
        || path.ends_with(".outcome")
        || path.ends_with(".digest")
    {
        Some(NullableKind::String)
    } else {
        None
    }
}

fn matches_nullable_kind(v: &JsonValue, kind: NullableKind) -> bool {
    match (v, kind) {
        (JsonValue::Null, _) => true,
        (JsonValue::Int(_) | JsonValue::Float(_), NullableKind::Number) => true,
        (JsonValue::Str(_), NullableKind::String) => true,
        (JsonValue::Array(items), NullableKind::Bbox4) => {
            items.len() == 4
                && items
                    .iter()
                    .all(|e| matches!(e, JsonValue::Int(_) | JsonValue::Float(_)))
        }
        _ => false,
    }
}

fn assert_json_schema_matches(path: &str, real: &JsonValue, sim: &JsonValue) -> Result<(), String> {
    if let Some(kind) = nullable_field_kind(path) {
        if !matches_nullable_kind(real, kind) || !matches_nullable_kind(sim, kind) {
            return Err(format!(
                "nullable JSON field type drift at {path}: real={} ({}), sim={} ({})",
                json_kind_name(real),
                real.to_json(),
                json_kind_name(sim),
                sim.to_json()
            ));
        }
        return Ok(());
    }
    match (real, sim) {
        (JsonValue::Object(r_map), JsonValue::Object(s_map)) => {
            let r_keys: BTreeSet<&String> = r_map.keys().collect();
            let s_keys: BTreeSet<&String> = s_map.keys().collect();
            if r_keys != s_keys {
                return Err(format!(
                    "JSON key drift at {path}:\n  real keys: {r_keys:?}\n  sim  keys: {s_keys:?}"
                ));
            }
            for key in r_keys {
                let r_val = r_map
                    .get(key)
                    .ok_or_else(|| format!("missing real key {key}"))?;
                let s_val = s_map
                    .get(key)
                    .ok_or_else(|| format!("missing sim key {key}"))?;
                assert_json_schema_matches(&format!("{path}.{key}"), r_val, s_val)?;
            }
            Ok(())
        }
        (JsonValue::Array(_), JsonValue::Array(_))
        | (JsonValue::Bool(_), JsonValue::Bool(_))
        | (JsonValue::Int(_) | JsonValue::Float(_), JsonValue::Int(_) | JsonValue::Float(_))
        | (JsonValue::Str(_), JsonValue::Str(_))
        | (JsonValue::Null, JsonValue::Null) => Ok(()),
        _ => Err(format!(
            "JSON value type drift at {path}: real={} ({}), sim={} ({})",
            json_kind_name(real),
            real.to_json(),
            json_kind_name(sim),
            sim.to_json()
        )),
    }
}

fn real_title_launcher_with_fallback(fallback_bin: PathBuf) -> ChildLauncher {
    ChildLauncher::custom(move |spec: &ChildSpawnSpec<'_>| {
        if resolve_title_binary(spec.title_key).is_file() {
            return real_title_command(spec);
        }
        let mut cmd = Command::new(&fallback_bin);
        cmd.args([
            "--headless",
            "--control",
            "127.0.0.1:0",
            "--control-mode",
            "live",
            "--no-session-registry",
        ])
        .env("LEGO_LEGACY_RUNS", spec.runs_dir)
        .env_remove("LEGO_LEGACY_TOKEN");
        if spec.ephemeral_data_root {
            cmd.arg("--data-root").arg(spec.ephemeral_dir);
        }
        if let Some(rp) = spec.route_path {
            cmd.arg("--pace-route").arg("--route").arg(rp);
        }
        if spec.local_audio {
            cmd.arg("--audio");
        }
        if let Some(data_dir) = spec.data_dir {
            cmd.env("LEGO_LEGACY_GAME_DATA", data_dir);
        }
        Ok(cmd)
    })
}

#[test]
fn real_disc_lego_tv_end_to_end_with_lego_ctrl_streams_takeover_and_shutdown() -> Result<(), String>
{
    let Some(candidate) = find_real_title_and_binary() else {
        if require_disc() {
            return Err(
                "LEGO_LEGACY_REQUIRE_DISC=1 is set, but no runnable disc + sibling title binary was found"
                    .to_owned(),
            );
        }
        eprintln!(
            "skipping real_disc_lego_tv_end_to_end_with_lego_ctrl_streams_takeover_and_shutdown: no runnable disc + title binary"
        );
        return Ok(());
    };
    let Some(lego_ctrl_bin) = find_sibling_binary("lego-ctrl") else {
        if require_disc() {
            return Err(
                "LEGO_LEGACY_REQUIRE_DISC=1 is set, but sibling `lego-ctrl` binary was not found"
                    .to_owned(),
            );
        }
        eprintln!(
            "skipping real_disc_lego_tv_end_to_end_with_lego_ctrl_streams_takeover_and_shutdown: sibling `lego-ctrl` binary not found"
        );
        return Ok(());
    };

    let scratch = ScratchDir::new("real-disc-tv")?;
    let home_dir = scratch.path().join("home");
    let tmp_dir = scratch.path().join("tmp");
    let runs_dir = scratch.path().join("runs");
    std::fs::create_dir_all(&home_dir).map_err(|e| format!("mkdir home: {e}"))?;
    std::fs::create_dir_all(&tmp_dir).map_err(|e| format!("mkdir tmp: {e}"))?;

    let mut tv = SpawnedTv::spawn(
        &candidate.data_dir,
        candidate.title.key,
        candidate.binary.parent(),
        &home_dir,
        &tmp_dir,
        &runs_dir,
    )?;

    let http = HttpClient::new(tv.addr()).with_timeout(Duration::from_secs(15));
    let _child_boot = wait_for_first_flip(&http, Duration::from_secs(45))?;

    // 1. Auto-discovery via `lego-ctrl sessions` (outputs JSON by default; NO --url).
    let sessions_out = Command::new(&lego_ctrl_bin)
        .arg("sessions")
        .env("HOME", &home_dir)
        .env("USERPROFILE", &home_dir)
        .env_remove("LEGO_CTRL_URL")
        .env_remove("LEGO_LEGACY_TOKEN")
        .output()
        .map_err(|e| format!("run lego-ctrl sessions: {e}"))?;
    if !sessions_out.status.success() {
        return Err(format!(
            "lego-ctrl sessions failed ({}):\nstdout: {}\nstderr: {}",
            sessions_out.status,
            String::from_utf8_lossy(&sessions_out.stdout),
            String::from_utf8_lossy(&sessions_out.stderr)
        ));
    }
    let sessions_json = parse_json(&String::from_utf8_lossy(&sessions_out.stdout))?;
    let sessions = sessions_json
        .as_array()
        .ok_or("lego-ctrl sessions must return a JSON array")?;
    assert_eq!(
        sessions.len(),
        1,
        "expected exactly 1 auto-discovered session, got: {}",
        sessions_json.to_json()
    );
    let sess_obj = sessions
        .first()
        .and_then(JsonValue::as_object)
        .ok_or("session entry not a JSON object")?;
    assert_eq!(
        sess_obj.get("pid").and_then(JsonValue::as_u64),
        Some(u64::from(tv.pid()))
    );
    assert_eq!(
        sess_obj.get("title").and_then(JsonValue::as_str),
        Some(candidate.title.key)
    );
    let expected_url = format!("http://{}", tv.addr());
    let expected_watch = format!("http://{}/tv", tv.addr());
    assert_eq!(
        sess_obj.get("control_url").and_then(JsonValue::as_str),
        Some(expected_url.as_str())
    );
    assert_eq!(
        sess_obj.get("watch_url").and_then(JsonValue::as_str),
        Some(expected_watch.as_str())
    );

    // 2. Auto-discovered `lego-ctrl status` (outputs JSON by default; NO --url).
    let status_out = Command::new(&lego_ctrl_bin)
        .arg("status")
        .env("HOME", &home_dir)
        .env("USERPROFILE", &home_dir)
        .env_remove("LEGO_CTRL_URL")
        .env_remove("LEGO_LEGACY_TOKEN")
        .output()
        .map_err(|e| format!("run lego-ctrl status: {e}"))?;
    if !status_out.status.success() {
        return Err(format!(
            "lego-ctrl status failed ({}):\nstdout: {}\nstderr: {}",
            status_out.status,
            String::from_utf8_lossy(&status_out.stdout),
            String::from_utf8_lossy(&status_out.stderr)
        ));
    }
    let ctrl_status = parse_json(&String::from_utf8_lossy(&status_out.stdout))?;
    let ctrl_obj = ctrl_status
        .as_object()
        .ok_or("lego-ctrl status not an object")?;
    assert_eq!(ctrl_obj.get("ok").and_then(JsonValue::as_bool), Some(true));
    assert_eq!(
        ctrl_obj.get("title").and_then(JsonValue::as_str),
        Some(candidate.title.key)
    );

    // 3. Embedded `/tv` HTML and `/tv.wasm` assets.
    let (tv_status, _, tv_body) = raw_http_call(tv.addr(), "GET", "/tv")?;
    assert_eq!(tv_status, 200);
    let tv_html = String::from_utf8(tv_body).map_err(|e| format!("/tv utf8: {e}"))?;
    assert!(
        tv_html.contains("/tv.wasm"),
        "GET /tv must reference /tv.wasm"
    );

    let (wasm_status, wasm_hdrs, wasm_body) = raw_http_call(tv.addr(), "GET", "/tv.wasm")?;
    assert_eq!(wasm_status, 200);
    assert!(
        wasm_hdrs
            .to_ascii_lowercase()
            .contains("content-type: application/wasm"),
        "expected application/wasm header, got:\n{wasm_hdrs}"
    );
    assert_eq!(
        wasm_body.get(..8),
        Some([0x00, b'a', b's', b'm', 0x01, 0x00, 0x00, 0x00].as_slice())
    );

    // 4. Live WS `/api/stream?fps=30` -> valid PNG keyframe.
    let mut video_ws = connect_ws(tv.addr(), "/api/stream?fps=30")?;
    let v_frame = read_ws_binary_frame(&mut video_ws, Duration::from_secs(15))?;
    let v_hdr = decode_binary_frame(&v_frame).ok_or("invalid real-disc WS video header")?;
    assert_eq!(v_hdr.kind, FRAME_FLAG_PNG_KEYFRAME);
    let (vw, vh, vbgra) = decode_to_bgra(v_hdr.payload)?;
    assert!(vw > 0 && vh > 0 && !vbgra.is_empty());

    // 5. Live WS `/api/audio?from=oldest` -> valid 22,050 Hz stereo PCM.
    let mut audio_ws = connect_ws(tv.addr(), "/api/audio?from=oldest")?;
    let a_frame = read_ws_binary_frame(&mut audio_ws, Duration::from_secs(20))?;
    let (a_seq, a_rate, a_pcm) =
        decode_audio_frame(&a_frame).ok_or("invalid real-disc WS audio frame")?;
    assert!(a_seq >= 1, "expected audio seq >= 1, got {a_seq}");
    assert_eq!(a_rate, lego_legacy_core::sound::RATE);
    assert!(!a_pcm.is_empty() && a_pcm.len().is_multiple_of(4));

    // Drop WS clients before takeover/shutdown to exercise clean disconnects.
    drop(video_ws);
    drop(audio_ws);

    // 6. Takeover -> human POST /api/act -> release.
    let take = http.post_json("/api/tv/takeover", "{}")?;
    let take_obj = take.as_object().ok_or("takeover response not object")?;
    assert_eq!(
        take_obj.get("mode").and_then(JsonValue::as_str),
        Some("human")
    );
    assert_eq!(
        take_obj.get("agent_claimed").and_then(JsonValue::as_bool),
        Some(false)
    );

    let act = http.post_json(
        "/api/act",
        r#"{"action":"move","x":160,"y":120,"source":"human","wait":true}"#,
    )?;
    assert_eq!(
        act.as_object()
            .and_then(|o| o.get("ok"))
            .and_then(JsonValue::as_bool),
        Some(true)
    );

    let post_act_tv = http.get_json("/api/tv/status")?;
    assert_eq!(
        post_act_tv
            .as_object()
            .and_then(|o| o.get("mode"))
            .and_then(JsonValue::as_str),
        Some("human")
    );
    assert_eq!(
        post_act_tv
            .as_object()
            .and_then(|o| o.get("agent_claimed"))
            .and_then(JsonValue::as_bool),
        Some(false)
    );

    let rel = http.post_json("/api/tv/release", "{}")?;
    assert_eq!(
        rel.as_object()
            .and_then(|o| o.get("mode"))
            .and_then(JsonValue::as_str),
        Some("script")
    );

    // 7. Graceful SIGINT shutdown -> 0 leftover session files or ephemeral dirs.
    tv.shutdown_with_sigint(Duration::from_secs(15))?;

    let sessions_dir = home_dir
        .join(".local")
        .join("state")
        .join("lego-legacy")
        .join("sessions");
    if sessions_dir.exists() {
        let leftover_sessions: Vec<PathBuf> = std::fs::read_dir(&sessions_dir)
            .map_err(|e| format!("read sessions dir: {e}"))?
            .flatten()
            .map(|e| e.path())
            .collect();
        assert!(
            leftover_sessions.is_empty(),
            "expected 0 leftover session files after SIGINT, found: {leftover_sessions:?}"
        );
    }

    if tmp_dir.exists() {
        let leftover_tmp: Vec<PathBuf> = std::fs::read_dir(&tmp_dir)
            .map_err(|e| format!("read LEGO_TV_TMPDIR: {e}"))?
            .flatten()
            .map(|e| e.path())
            .collect();
        assert!(
            leftover_tmp.is_empty(),
            "expected 0 leftover ephemeral dirs after SIGINT, found: {leftover_tmp:?}"
        );
    }
    Ok(())
}

#[test]
fn sim_child_matches_real_title_contract_without_drift() -> Result<(), String> {
    let Some(candidate) = find_real_title_and_binary() else {
        if require_disc() {
            return Err(
                "LEGO_LEGACY_REQUIRE_DISC=1 is set, but no runnable disc + sibling title binary was found"
                    .to_owned(),
            );
        }
        eprintln!(
            "skipping sim_child_matches_real_title_contract_without_drift: no runnable disc + title binary"
        );
        return Ok(());
    };

    let scratch = ScratchDir::new("sim-vs-real-drift")?;
    let stop = AtomicBool::new(false);

    let real_cfg = RunnerConfig {
        playlist_config: PlaylistConfig {
            data_dir: Some(candidate.data_dir.clone()),
            ..PlaylistConfig::default()
        },
        child_launcher: real_title_launcher_with_fallback(candidate.binary.clone()),
        ephemeral_root: Some(scratch.path().join("eph-real")),
        ..RunnerConfig::default()
    };
    let sim_cfg = RunnerConfig {
        child_launcher: stub_child_launcher(STUB_ENTRYPOINT, 15),
        ephemeral_root: Some(scratch.path().join("eph-sim")),
        ..RunnerConfig::default()
    };

    let mut real_child = ManagedChild::spawn(candidate.title.key, None, true, &real_cfg, &stop)?;
    let mut sim_child = ManagedChild::spawn(candidate.title.key, None, true, &sim_cfg, &stop)?;

    let real_http =
        HttpClient::new(real_child.control_addr()).with_timeout(Duration::from_secs(15));
    let sim_http = HttpClient::new(sim_child.control_addr()).with_timeout(Duration::from_secs(15));

    // Wait for both children to complete setup and reach flip >= 0.
    let real_status = wait_for_first_flip(&real_http, Duration::from_secs(45))?;
    let sim_status = wait_for_first_flip(&sim_http, Duration::from_secs(15))?;

    // 1. GET /api/status schema & type parity.
    assert_json_schema_matches("GET /api/status", &real_status, &sim_status)?;
    assert_eq!(
        real_status
            .as_object()
            .and_then(|o| o.get("title"))
            .and_then(JsonValue::as_str),
        Some(candidate.title.key)
    );
    assert_eq!(
        sim_status
            .as_object()
            .and_then(|o| o.get("title"))
            .and_then(JsonValue::as_str),
        Some(candidate.title.key)
    );

    // 2. GET /api/meta exact equality.
    let real_meta = real_http.get_json("/api/meta")?;
    let sim_meta = sim_http.get_json("/api/meta")?;
    assert_eq!(
        real_meta, sim_meta,
        "GET /api/meta drifted between real title and sim child"
    );

    // 3. POST /api/mode (valid 200 + invalid 400).
    let valid_mode = r#"{"pace":1.0,"owner":"shared"}"#;
    let (r_mode_ok_code, r_mode_ok_body) =
        real_http.http_request("POST", "/api/mode", Some(valid_mode))?;
    let (s_mode_ok_code, s_mode_ok_body) =
        sim_http.http_request("POST", "/api/mode", Some(valid_mode))?;
    assert_eq!(r_mode_ok_code, 200);
    assert_eq!(s_mode_ok_code, 200);
    let r_mode_ok_json = parse_json(&String::from_utf8_lossy(&r_mode_ok_body))?;
    let s_mode_ok_json = parse_json(&String::from_utf8_lossy(&s_mode_ok_body))?;
    assert_json_schema_matches("POST /api/mode (valid)", &r_mode_ok_json, &s_mode_ok_json)?;

    let bad_mode = r#"{"mode":"bogus_invalid_mode"}"#;
    let (r_mode_err_code, r_mode_err_body) =
        real_http.http_request("POST", "/api/mode", Some(bad_mode))?;
    let (s_mode_err_code, s_mode_err_body) =
        sim_http.http_request("POST", "/api/mode", Some(bad_mode))?;
    assert_eq!(r_mode_err_code, 400);
    assert_eq!(s_mode_err_code, 400);
    let r_mode_err_json = parse_json(&String::from_utf8_lossy(&r_mode_err_body))?;
    let s_mode_err_json = parse_json(&String::from_utf8_lossy(&s_mode_err_body))?;
    assert_json_schema_matches(
        "POST /api/mode (invalid)",
        &r_mode_err_json,
        &s_mode_err_json,
    )?;

    // 4. POST /api/act (valid 200 + invalid 400).
    let valid_act = r#"{"action":"move","x":100,"y":80,"source":"human","wait":true}"#;
    let (r_act_ok_code, r_act_ok_body) =
        real_http.http_request("POST", "/api/act", Some(valid_act))?;
    let (s_act_ok_code, s_act_ok_body) =
        sim_http.http_request("POST", "/api/act", Some(valid_act))?;
    assert_eq!(r_act_ok_code, 200);
    assert_eq!(s_act_ok_code, 200);
    let r_act_ok_json = parse_json(&String::from_utf8_lossy(&r_act_ok_body))?;
    let s_act_ok_json = parse_json(&String::from_utf8_lossy(&s_act_ok_body))?;
    assert_json_schema_matches("POST /api/act (valid)", &r_act_ok_json, &s_act_ok_json)?;

    let bad_act = r#"{"action":"definitely_invalid_action"}"#;
    let (r_act_err_code, r_act_err_body) =
        real_http.http_request("POST", "/api/act", Some(bad_act))?;
    let (s_act_err_code, s_act_err_body) =
        sim_http.http_request("POST", "/api/act", Some(bad_act))?;
    assert_eq!(r_act_err_code, 400);
    assert_eq!(s_act_err_code, 400);
    let r_act_err_json = parse_json(&String::from_utf8_lossy(&r_act_err_body))?;
    let s_act_err_json = parse_json(&String::from_utf8_lossy(&s_act_err_body))?;
    assert_json_schema_matches("POST /api/act (invalid)", &r_act_err_json, &s_act_err_json)?;

    // 5. WS /api/stream?fps=30 binary keyframe header parity.
    let mut r_video_ws = connect_ws(real_child.control_addr(), "/api/stream?fps=30")?;
    let mut s_video_ws = connect_ws(sim_child.control_addr(), "/api/stream?fps=30")?;
    let r_v_bytes = read_ws_binary_frame(&mut r_video_ws, Duration::from_secs(15))?;
    let s_v_bytes = read_ws_binary_frame(&mut s_video_ws, Duration::from_secs(10))?;
    let r_v_hdr = decode_binary_frame(&r_v_bytes).ok_or("invalid real WS video header")?;
    let s_v_hdr = decode_binary_frame(&s_v_bytes).ok_or("invalid sim WS video header")?;
    assert_eq!(r_v_hdr.kind, FRAME_FLAG_PNG_KEYFRAME);
    assert_eq!(s_v_hdr.kind, FRAME_FLAG_PNG_KEYFRAME);
    let (rw, rh, r_bgra) = decode_to_bgra(r_v_hdr.payload)?;
    let (sw, sh, s_bgra) = decode_to_bgra(s_v_hdr.payload)?;
    assert!(rw > 0 && rh > 0 && !r_bgra.is_empty());
    assert!(sw > 0 && sh > 0 && !s_bgra.is_empty());
    drop(r_video_ws);
    drop(s_video_ws);

    // 6. Non-WS /api/audio (426) + WS /api/audio?from=oldest (101) binary frame parity.
    let (r_audio_http_code, _) = real_http.http_request("GET", "/api/audio", None)?;
    let (s_audio_http_code, _) = sim_http.http_request("GET", "/api/audio", None)?;
    assert_eq!(r_audio_http_code, 426);
    assert_eq!(s_audio_http_code, 426);

    let mut r_audio_ws = connect_ws(real_child.control_addr(), "/api/audio?from=oldest")?;
    let mut s_audio_ws = connect_ws(sim_child.control_addr(), "/api/audio?from=oldest")?;
    let r_a_bytes = read_ws_binary_frame(&mut r_audio_ws, Duration::from_secs(20))?;
    let s_a_bytes = read_ws_binary_frame(&mut s_audio_ws, Duration::from_secs(10))?;
    let (r_seq, r_rate, r_pcm) =
        decode_audio_frame(&r_a_bytes).ok_or("invalid real WS audio frame")?;
    let (s_seq, s_rate, s_pcm) =
        decode_audio_frame(&s_a_bytes).ok_or("invalid sim WS audio frame")?;
    assert!(r_seq >= 1 && s_seq >= 1);
    assert_eq!(r_rate, lego_legacy_core::sound::RATE);
    assert_eq!(s_rate, lego_legacy_core::sound::RATE);
    assert!(!r_pcm.is_empty() && r_pcm.len().is_multiple_of(4));
    assert!(!s_pcm.is_empty() && s_pcm.len().is_multiple_of(4));
    drop(r_audio_ws);
    drop(s_audio_ws);

    real_child.stop();
    sim_child.stop();
    Ok(())
}
