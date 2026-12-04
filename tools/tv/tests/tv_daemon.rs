//! End-to-end loopback integration tests for `lego-tv` (#461, #474).
//!
//! Injects the test-only deterministic child simulator (`common::stub_child_launcher`)
//! into a real `TvServer` bound to `127.0.0.1:0` and verifies cycling, persistent
//! `/api/stream` + `/api/audio` WebSocket relays across channel switches, agent
//! auto-claim, human takeover/release, session registry lifecycle, SSE events,
//! live playlist refresh, and that the shipped `lego-tv` binary contains zero
//! stub flags or code (`PROG-045`).

mod common;

use common::{
    connect_ws, drain_sim_http_headers, raw_http_call, read_sim_ws_frame_raw, read_ws_binary_frame,
    stub_child_launcher, ScratchDir, SimWsStream,
};
use lego_legacy_core::control::json::{parse_json, JsonValue};
use lego_legacy_core::control::ws::{
    decode_audio_frame, decode_binary_frame, encode_binary_frame, websocket_accept_key,
    write_handshake_response, write_ws_frame, FRAME_FLAG_PNG_KEYFRAME, OPCODE_BINARY, OPCODE_CLOSE,
};
use lego_legacy_core::png::decode_to_bgra;
use lego_legacy_core::testkit::spectator::HttpClient;
use lego_tv::playlist::{
    build_playlist_with, ChannelMode, PlaylistConfig, RouteSource, RunnableTitle,
};
use lego_tv::proxy::{
    ChildHttpTransport, WsRelaySession, WsStepOutcome, WsUpstreamTransport, UPSTREAM_WS_KEY,
};
use lego_tv::runner::{
    ChildHandle, ChildLauncher, ChildSpawnSpec, NativeChildHandle, NativeChildLauncher,
    NativeSpawnSpec, RunnerConfig, SupervisorBackend, SupervisorEngine,
};
use lego_tv::server::{
    dispatch_tv_api_with, handle_proxy_http_with, handoff_existing_instance, read_http_request,
    ServerConfig, StartError, TvServer,
};
use lego_tv::state::{SharedState, TvState};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Cursor, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const STUB_ENTRYPOINT: &str = "stub_child_process_entrypoint";
const STUB_NATIVE_ENTRYPOINT: &str = "stub_native_process_entrypoint";

/// Internal test-binary entrypoint spawned by [`common::stub_child_launcher`].
#[test]
#[ignore = "internal child simulator entrypoint spawned by tv_daemon tests"]
fn stub_child_process_entrypoint() -> Result<(), String> {
    common::run_stub_child_from_env()
}

/// Internal test-binary entrypoint simulating a native host-window game process (#500).
#[test]
#[ignore = "internal native child simulator entrypoint spawned by tv_daemon tests"]
fn stub_native_process_entrypoint() -> Result<(), String> {
    let marker = std::env::var("LEGO_TV_STUB_NATIVE_EXIT_FILE")
        .map_err(|_| "missing LEGO_TV_STUB_NATIVE_EXIT_FILE".to_owned())?;
    let started = std::env::var("LEGO_TV_STUB_NATIVE_STARTED_FILE").ok();
    let title = std::env::var("LEGO_TV_STUB_NATIVE_TITLE").unwrap_or_default();
    let audio = std::env::var("LEGO_TV_STUB_NATIVE_AUDIO").unwrap_or_default();
    if let Some(started_path) = started {
        let _ = std::fs::write(&started_path, format!("{title}:{audio}"));
    }
    let marker_path = PathBuf::from(marker);
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if marker_path.exists() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(25));
    }
    Ok(())
}

fn shipped_lego_tv_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_lego-tv"))
}

fn two_stub_titles() -> Vec<RunnableTitle> {
    vec![
        RunnableTitle {
            key: "lego-racers".to_owned(),
            name: "LEGO Racers".to_owned(),
        },
        RunnableTitle {
            key: "lego-island".to_owned(),
            name: "LEGO Island".to_owned(),
        },
    ]
}

fn write_route(routes_root: &Path, title: &str, name: &str, max_flip: u64) -> Result<(), String> {
    let dir = routes_root.join(title);
    std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    let path = dir.join(format!("{name}.route"));
    let text = format!("#lego-legacy-route 1\nflip 1 move 10 10\nflip {max_flip} move 20 20\n");
    std::fs::write(&path, text).map_err(|e| format!("write {}: {e}", path.display()))
}

fn start_stub_tv(
    scratch: &Path,
    routes_root: &Path,
    linger: Duration,
    flip_delay_ms: u64,
    no_session_registry: bool,
) -> Result<TvServer, String> {
    let playlist_config = PlaylistConfig {
        routes_dirs: vec![routes_root.to_path_buf()],
        include_default_disk_roots: false,
        channel: ChannelMode::All,
        include_short: false,
        runnable_override: Some(two_stub_titles()),
        bundled_routes: &[],
        ..PlaylistConfig::default()
    };
    let runner = RunnerConfig {
        playlist_config,
        linger,
        max_duration: None,
        local_audio: false,
        child_launcher: stub_child_launcher(STUB_ENTRYPOINT, flip_delay_ms),
        ephemeral_root: Some(scratch.join("ephemeral")),
        ..RunnerConfig::default()
    };
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        runner,
        agent_idle_secs: 300,
        no_session_registry,
        session_dir_override: Some(scratch.join("sessions")),
    };
    TvServer::start(cfg)
}

fn wait_for_generation(
    http: &HttpClient,
    min_gen: u64,
    timeout: Duration,
) -> Result<JsonValue, String> {
    let deadline = Instant::now() + timeout;
    loop {
        let st = http.get_json("/api/tv/status")?;
        let gen = st
            .as_object()
            .and_then(|o| o.get("generation"))
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        if gen >= min_gen {
            return Ok(st);
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for generation >= {min_gen}; last status: {}",
                st.to_json()
            ));
        }
        thread::sleep(Duration::from_millis(30));
    }
}

fn first_i16_le(pcm: &[u8]) -> Result<i16, String> {
    let pair = pcm.get(0..2).ok_or("PCM payload shorter than 2 bytes")?;
    let bytes: [u8; 2] = pair
        .try_into()
        .map_err(|_| "PCM header slice length mismatch".to_owned())?;
    Ok(i16::from_le_bytes(bytes))
}

#[test]
fn shipped_lego_tv_binary_has_no_stub_flags_or_code() -> Result<(), String> {
    let bin = shipped_lego_tv_bin();

    for flag in ["--stub", "--stub-child"] {
        let out = Command::new(&bin)
            .arg(flag)
            .output()
            .map_err(|e| format!("run {} {flag}: {e}", bin.display()))?;
        assert!(
            !out.status.success(),
            "expected `{flag}` to fail on shipped lego-tv binary, got status {}",
            out.status
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("unknown argument"),
            "expected stderr for `{flag}` to contain `unknown argument`, got:\n{stderr}"
        );
    }

    let help = Command::new(&bin)
        .arg("--help")
        .output()
        .map_err(|e| format!("run {} --help: {e}", bin.display()))?;
    assert!(
        help.status.success(),
        "expected `--help` to succeed, got {}",
        help.status
    );
    let help_stdout = String::from_utf8_lossy(&help.stdout);
    assert!(
        !help_stdout.contains("--stub"),
        "`--help` must not advertise removed `--stub` flag:\n{help_stdout}"
    );

    let raw = std::fs::read(&bin).map_err(|e| format!("read {}: {e}", bin.display()))?;
    for forbidden in [
        b"--stub-child".as_slice(),
        b"stub-child bind".as_slice(),
        b"StubAudioHost".as_slice(),
        b"run_stub_child".as_slice(),
    ] {
        let present = raw.windows(forbidden.len()).any(|w| w == forbidden);
        assert!(
            !present,
            "shipped binary {} unexpectedly contains forbidden stub marker {:?}",
            bin.display(),
            String::from_utf8_lossy(forbidden)
        );
    }
    Ok(())
}

#[test]
fn auto_cycles_across_two_stub_segments_and_cleans_up_ephemeral_dirs() -> Result<(), String> {
    let scratch = ScratchDir::new("auto-cycle")?;
    let routes_root = scratch.path().join("routes");
    // Longest first: `seg-a` (max_flip 40, ~600ms + 400ms linger) plays first, then `seg-b` (max_flip 35).
    write_route(&routes_root, "lego-racers", "seg-a", 40)?;
    write_route(&routes_root, "lego-island", "seg-b", 35)?;

    let mut server = start_stub_tv(
        scratch.path(),
        &routes_root,
        Duration::from_millis(400),
        15,
        true,
    )?;
    let http = HttpClient::new(server.addr()).with_timeout(Duration::from_secs(10));

    let st1 = wait_for_generation(&http, 1, Duration::from_secs(10))?;
    let title1 = st1
        .as_object()
        .and_then(|o| o.get("now_playing"))
        .and_then(JsonValue::as_object)
        .and_then(|n| n.get("title"))
        .and_then(JsonValue::as_str)
        .ok_or("missing seg 1 title")?
        .to_owned();
    assert_eq!(title1, "lego-racers");

    // Wait for automatic cycling to segment 2 (`generation >= 2`).
    let st2 = wait_for_generation(&http, 2, Duration::from_secs(12))?;
    let title2 = st2
        .as_object()
        .and_then(|o| o.get("now_playing"))
        .and_then(JsonValue::as_object)
        .and_then(|n| n.get("title"))
        .and_then(JsonValue::as_str)
        .ok_or("missing seg 2 title")?
        .to_owned();
    assert_eq!(title2, "lego-island");

    // Stop server and verify ALL ephemeral data-roots were deleted.
    server.stop();
    let eph_dir = scratch.path().join("ephemeral");
    if eph_dir.exists() {
        let remaining: Vec<PathBuf> = std::fs::read_dir(&eph_dir)
            .map_err(|e| e.to_string())?
            .flatten()
            .map(|e| e.path())
            .collect();
        assert!(
            remaining.is_empty(),
            "expected all ephemeral segment dirs cleaned up, found: {remaining:?}"
        );
    }
    Ok(())
}

#[test]
fn persistent_stream_and_audio_ws_relays_survive_channel_switch() -> Result<(), String> {
    let scratch = ScratchDir::new("ws-relay")?;
    let routes_root = scratch.path().join("routes");
    // Long routes so segments stay running while we switch manually with /api/tv/next.
    write_route(&routes_root, "lego-racers", "long-a", 5000)?;
    write_route(&routes_root, "lego-island", "long-b", 4000)?;

    let mut server = start_stub_tv(
        scratch.path(),
        &routes_root,
        Duration::from_secs(5),
        15,
        true,
    )?;
    let http = HttpClient::new(server.addr()).with_timeout(Duration::from_secs(10));
    let _ = wait_for_generation(&http, 1, Duration::from_secs(10))?;

    // Open ONE persistent video WS and ONE persistent audio WS before switching.
    let mut video_ws = connect_ws(server.addr(), "/api/stream?fps=30")?;
    let mut audio_ws = connect_ws(server.addr(), "/api/audio?from=oldest")?;

    // Verify keyframe + pixel color from segment 1.
    let v1_bytes = read_ws_binary_frame(&mut video_ws, Duration::from_secs(6))?;
    let v1_hdr = decode_binary_frame(&v1_bytes).ok_or("invalid v1 binary header")?;
    assert_eq!(v1_hdr.kind, FRAME_FLAG_PNG_KEYFRAME);
    let (_, _, v1_bgra) = decode_to_bgra(v1_hdr.payload)?;
    let seg1_pixel = v1_bgra.get(0..4).ok_or("v1 frame too short")?.to_vec();

    // Verify audio frame from segment 1.
    let a1_bytes = read_ws_binary_frame(&mut audio_ws, Duration::from_secs(6))?;
    let (_, rate1, pcm1) = decode_audio_frame(&a1_bytes).ok_or("invalid a1 audio frame")?;
    assert_eq!(rate1, lego_legacy_core::sound::RATE);
    assert!(!pcm1.is_empty());

    // Switch channel while BOTH WebSockets remain connected!
    let next_resp = http.post_json("/api/tv/next", "{}")?;
    let next_gen = next_resp
        .as_object()
        .and_then(|o| o.get("generation"))
        .and_then(JsonValue::as_u64)
        .unwrap_or(0);
    assert_eq!(next_gen, 2);

    // Wait for a fresh PNG keyframe from segment 2 over the SAME video WebSocket!
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut saw_seg2_keyframe = false;
    while Instant::now() < deadline {
        let frame = read_ws_binary_frame(&mut video_ws, Duration::from_secs(4))?;
        let hdr = decode_binary_frame(&frame).ok_or("invalid relayed binary header")?;
        if hdr.kind == FRAME_FLAG_PNG_KEYFRAME {
            let (_, _, bgra) = decode_to_bgra(hdr.payload)?;
            if bgra.get(0..4) != Some(seg1_pixel.as_slice()) {
                saw_seg2_keyframe = true;
                break;
            }
        }
    }
    assert!(
        saw_seg2_keyframe,
        "video WS relay did not deliver segment 2 keyframe across channel switch"
    );

    // Verify audio frames from segment 2 arrive over the SAME audio WebSocket!
    // After switching to segment 2, the new child's audio stream resets seq near 1
    // (or produces PCM bytes distinct from segment 1's audio tag).
    let audio_deadline = Instant::now() + Duration::from_secs(8);
    let mut saw_seg2_audio = false;
    let first_sample_a1 = first_i16_le(pcm1)?;
    while Instant::now() < audio_deadline {
        let frame = read_ws_binary_frame(&mut audio_ws, Duration::from_secs(4))?;
        let (_, rate2, pcm2) = decode_audio_frame(&frame).ok_or("invalid relayed audio frame")?;
        assert_eq!(rate2, lego_legacy_core::sound::RATE);
        let sample = first_i16_le(pcm2)?;
        // Segment 1 and segment 2 emit distinct constant per-segment title audio tags in channel 0.
        if sample != first_sample_a1 {
            saw_seg2_audio = true;
            break;
        }
    }
    assert!(
        saw_seg2_audio,
        "audio WS relay did not deliver segment 2 PCM frames across channel switch"
    );

    server.stop();
    Ok(())
}

#[test]
fn agent_auto_claim_aborts_active_route_and_releases_back_to_script() -> Result<(), String> {
    let scratch = ScratchDir::new("agent-claim")?;
    let routes_root = scratch.path().join("routes");
    write_route(&routes_root, "lego-racers", "long-route", 5000)?;

    let mut server = start_stub_tv(
        scratch.path(),
        &routes_root,
        Duration::from_secs(5),
        15,
        true,
    )?;
    let http = HttpClient::new(server.addr()).with_timeout(Duration::from_secs(10));
    let _ = wait_for_generation(&http, 1, Duration::from_secs(10))?;

    // Confirm initially in `script` mode with active route on child.
    let tv_before = http.get_json("/api/tv/status")?;
    assert_eq!(
        tv_before
            .as_object()
            .and_then(|o| o.get("mode"))
            .and_then(JsonValue::as_str),
        Some("script")
    );
    let child_before = http.get_json("/api/status")?;
    assert_eq!(
        child_before
            .as_object()
            .and_then(|o| o.get("route_active"))
            .and_then(JsonValue::as_bool),
        Some(true)
    );

    // Send non-human `POST /api/act` -> auto-claims Agent and aborts active route.
    let act_resp = http.post_json(
        "/api/act",
        r#"{"action":"move","x":120,"y":90,"wait":true}"#,
    )?;
    assert_eq!(
        act_resp
            .as_object()
            .and_then(|o| o.get("ok"))
            .and_then(JsonValue::as_bool),
        Some(true)
    );

    let tv_agent = http.get_json("/api/tv/status")?;
    let tv_obj = tv_agent.as_object().ok_or("tv status not object")?;
    assert_eq!(
        tv_obj.get("mode").and_then(JsonValue::as_str),
        Some("agent")
    );
    assert_eq!(
        tv_obj.get("agent_claimed").and_then(JsonValue::as_bool),
        Some(true)
    );

    let child_after = http.get_json("/api/status")?;
    assert_eq!(
        child_after
            .as_object()
            .and_then(|o| o.get("route_active"))
            .and_then(JsonValue::as_bool),
        Some(false)
    );

    // Explicit agent release returns to `script`.
    let rel = http.post_json("/api/tv/agent/release", "{}")?;
    let rel_obj = rel.as_object().ok_or("release status not object")?;
    assert_eq!(
        rel_obj.get("mode").and_then(JsonValue::as_str),
        Some("script")
    );
    assert_eq!(
        rel_obj.get("agent_claimed").and_then(JsonValue::as_bool),
        Some(false)
    );

    server.stop();
    Ok(())
}

#[test]
fn human_takeover_aborts_route_forwards_human_act_and_restores_prior_mode() -> Result<(), String> {
    let scratch = ScratchDir::new("human-takeover")?;
    let routes_root = scratch.path().join("routes");
    write_route(&routes_root, "lego-racers", "long-route", 5000)?;

    let mut server = start_stub_tv(
        scratch.path(),
        &routes_root,
        Duration::from_secs(5),
        15,
        true,
    )?;
    let http = HttpClient::new(server.addr()).with_timeout(Duration::from_secs(10));
    let _ = wait_for_generation(&http, 1, Duration::from_secs(10))?;

    // 1. Mid-script human takeover -> aborts route, sets shared live mode, does NOT claim agent.
    let take = http.post_json("/api/tv/takeover", "{}")?;
    let take_obj = take.as_object().ok_or("takeover status not object")?;
    assert_eq!(
        take_obj.get("mode").and_then(JsonValue::as_str),
        Some("human")
    );
    assert_eq!(
        take_obj.get("agent_claimed").and_then(JsonValue::as_bool),
        Some(false)
    );

    let child_st = http.get_json("/api/status")?;
    let child_obj = child_st.as_object().ok_or("child status not object")?;
    assert_eq!(
        child_obj.get("route_active").and_then(JsonValue::as_bool),
        Some(false)
    );
    assert_eq!(
        child_obj.get("owner").and_then(JsonValue::as_str),
        Some("shared")
    );

    // Human `/api/act` and `/api/mode` with `"source":"human"` forward cleanly and leave `agent_claimed == false`.
    let human_act = http.post_json(
        "/api/act",
        r#"{"action":"move","x":200,"y":150,"source":"human","wait":true}"#,
    )?;
    assert_eq!(
        human_act
            .as_object()
            .and_then(|o| o.get("ok"))
            .and_then(JsonValue::as_bool),
        Some(true)
    );
    let human_mode = http.post_json("/api/mode", r#"{"pace":2.0,"source":"human"}"#)?;
    assert_eq!(
        human_mode
            .as_object()
            .and_then(|o| o.get("ok"))
            .and_then(JsonValue::as_bool),
        Some(true)
    );
    let after_human_act = http.get_json("/api/tv/status")?;
    assert_eq!(
        after_human_act
            .as_object()
            .and_then(|o| o.get("mode"))
            .and_then(JsonValue::as_str),
        Some("human")
    );
    assert_eq!(
        after_human_act
            .as_object()
            .and_then(|o| o.get("agent_claimed"))
            .and_then(JsonValue::as_bool),
        Some(false)
    );

    // Release returns to `script`.
    let rel1 = http.post_json("/api/tv/release", "{}")?;
    assert_eq!(
        rel1.as_object()
            .and_then(|o| o.get("mode"))
            .and_then(JsonValue::as_str),
        Some("script")
    );

    // 2. Mid-agent human takeover -> release restores `agent`!
    let claim = http.post_json("/api/tv/agent/claim", "{}")?;
    assert_eq!(
        claim
            .as_object()
            .and_then(|o| o.get("mode"))
            .and_then(JsonValue::as_str),
        Some("agent")
    );
    let take2 = http.post_json("/api/tv/takeover", "{}")?;
    assert_eq!(
        take2
            .as_object()
            .and_then(|o| o.get("mode"))
            .and_then(JsonValue::as_str),
        Some("human")
    );
    let rel2 = http.post_json("/api/tv/release", "{}")?;
    assert_eq!(
        rel2.as_object()
            .and_then(|o| o.get("mode"))
            .and_then(JsonValue::as_str),
        Some("agent")
    );
    assert_eq!(
        rel2.as_object()
            .and_then(|o| o.get("agent_claimed"))
            .and_then(JsonValue::as_bool),
        Some(true)
    );

    server.stop();
    Ok(())
}

#[test]
fn session_registry_created_updated_on_switch_and_removed_on_shutdown() -> Result<(), String> {
    let scratch = ScratchDir::new("session-reg")?;
    let routes_root = scratch.path().join("routes");
    write_route(&routes_root, "lego-racers", "seg-a", 5000)?;
    write_route(&routes_root, "lego-island", "seg-b", 4000)?;

    let mut server = start_stub_tv(
        scratch.path(),
        &routes_root,
        Duration::from_secs(5),
        15,
        false,
    )?;
    let session_path = server
        .session_path()
        .ok_or("expected session registry path")?;
    assert!(session_path.is_file());

    let http = HttpClient::new(server.addr()).with_timeout(Duration::from_secs(10));
    let _ = wait_for_generation(&http, 1, Duration::from_secs(10))?;

    let text1 = std::fs::read_to_string(&session_path).map_err(|e| e.to_string())?;
    let json1 = parse_json(&text1)?;
    let obj1 = json1.as_object().ok_or("session1 not object")?;
    assert_eq!(
        obj1.get("title").and_then(JsonValue::as_str),
        Some("lego-racers")
    );
    assert_eq!(
        obj1.get("control_url").and_then(JsonValue::as_str),
        Some(server.url().as_str())
    );
    assert_eq!(
        obj1.get("watch_url").and_then(JsonValue::as_str),
        Some(server.tv_url().as_str())
    );
    assert_eq!(
        obj1.get("windowed").and_then(JsonValue::as_bool),
        Some(false)
    );

    // Switch channel -> session file updates atomically to `lego-island`.
    let _ = http.post_json("/api/tv/next", "{}")?;
    let text2 = std::fs::read_to_string(&session_path).map_err(|e| e.to_string())?;
    let json2 = parse_json(&text2)?;
    let obj2 = json2.as_object().ok_or("session2 not object")?;
    assert_eq!(
        obj2.get("title").and_then(JsonValue::as_str),
        Some("lego-island")
    );

    // Shutdown removes the session file cleanly.
    server.stop();
    assert!(!session_path.exists());
    Ok(())
}

#[test]
fn tv_sse_events_and_live_playlist_refresh_work_end_to_end() -> Result<(), String> {
    let scratch = ScratchDir::new("sse-refresh")?;
    let routes_root = scratch.path().join("routes");
    write_route(&routes_root, "lego-racers", "seg-a", 5000)?;

    let mut server = start_stub_tv(
        scratch.path(),
        &routes_root,
        Duration::from_secs(5),
        15,
        true,
    )?;
    let http = HttpClient::new(server.addr()).with_timeout(Duration::from_secs(10));
    let _ = wait_for_generation(&http, 1, Duration::from_secs(10))?;

    // Connect SSE client to `/api/tv/events`.
    let mut sse = TcpStream::connect_timeout(&server.addr(), Duration::from_secs(3))
        .map_err(|e| format!("SSE connect: {e}"))?;
    let _ = sse.set_read_timeout(Some(Duration::from_secs(5)));
    write!(
        sse,
        "GET /api/tv/events HTTP/1.1\r\nHost: {}\r\nConnection: keep-alive\r\n\r\n",
        server.addr()
    )
    .map_err(|e| e.to_string())?;
    sse.flush().map_err(|e| e.to_string())?;

    let mut reader = BufReader::new(sse);
    let mut line = String::new();
    // Read HTTP headers up to blank line.
    loop {
        line.clear();
        let n = reader.read_line(&mut line).map_err(|e| e.to_string())?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
    }

    // Read initial `event: tv` + `data: ...`.
    let mut got_initial = false;
    for _ in 0..8 {
        line.clear();
        let n = reader.read_line(&mut line).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        if let Some(payload) = line.strip_prefix("data: ") {
            let val = parse_json(payload.trim())?;
            if val
                .as_object()
                .and_then(|o| o.get("mode"))
                .and_then(JsonValue::as_str)
                == Some("script")
            {
                got_initial = true;
                break;
            }
        }
    }
    assert!(got_initial, "expected initial SSE `event: tv` payload");

    // Toggle pause-cycle and confirm SSE pushes `"cycle_paused":true`.
    let _ = http.post_json("/api/tv/pause-cycle", r#"{"paused":true}"#)?;
    let mut got_paused = false;
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        line.clear();
        let n = reader.read_line(&mut line).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        if let Some(payload) = line.strip_prefix("data: ") {
            let val = parse_json(payload.trim())?;
            if val
                .as_object()
                .and_then(|o| o.get("cycle_paused"))
                .and_then(JsonValue::as_bool)
                == Some(true)
            {
                got_paused = true;
                break;
            }
        }
    }
    assert!(got_paused, "SSE did not emit cycle_paused=true update");

    // Drop a longer route on disk and call `POST /api/tv/refresh-playlist`.
    write_route(&routes_root, "lego-island", "epic-new-run", 9999)?;
    let refreshed = http.post_json("/api/tv/refresh-playlist", "{}")?;
    let robj = refreshed.as_object().ok_or("refresh response not object")?;
    assert_eq!(
        robj.get("playlist_len").and_then(JsonValue::as_u64),
        Some(2)
    );
    let entries = robj
        .get("entries")
        .and_then(JsonValue::as_array)
        .ok_or("missing entries")?;
    let first_route = entries
        .first()
        .and_then(JsonValue::as_object)
        .and_then(|e| e.get("route"))
        .and_then(JsonValue::as_str);
    assert_eq!(first_route, Some("epic-new-run"));

    server.stop();
    Ok(())
}

#[test]
fn free_play_agent_and_human_tune_launch_without_route_and_reject_non_ws_streams(
) -> Result<(), String> {
    let scratch = ScratchDir::new("free-play-tune")?;
    let routes_root = scratch.path().join("routes");
    // Only `lego-racers` has a route; `lego-island` is runnable with zero routes in playlist.
    write_route(&routes_root, "lego-racers", "long-route", 5000)?;

    let mut server = start_stub_tv(
        scratch.path(),
        &routes_root,
        Duration::from_secs(5),
        15,
        true,
    )?;
    let http = HttpClient::new(server.addr()).with_timeout(Duration::from_secs(10));
    let _ = wait_for_generation(&http, 1, Duration::from_secs(10))?;

    // 1. Tune to `lego-island` with `agent: true` (no route in playlist!) -> launches cleanly in free-play.
    let agent_tune = http.post_json("/api/tv/tune", r#"{"title":"lego-island","agent":true}"#)?;
    let aobj = agent_tune
        .as_object()
        .ok_or("agent tune status not object")?;
    assert_eq!(aobj.get("mode").and_then(JsonValue::as_str), Some("agent"));
    assert_eq!(
        aobj.get("agent_claimed").and_then(JsonValue::as_bool),
        Some(true)
    );
    let anp = aobj
        .get("now_playing")
        .and_then(JsonValue::as_object)
        .ok_or("missing now_playing after agent tune")?;
    assert_eq!(
        anp.get("title").and_then(JsonValue::as_str),
        Some("lego-island")
    );
    assert_eq!(anp.get("route").and_then(JsonValue::as_str), Some(""));
    assert_eq!(anp.get("source").and_then(JsonValue::as_str), Some("none"));
    assert_eq!(
        anp.get("route_active").and_then(JsonValue::as_bool),
        Some(false)
    );

    let child_agent = http.get_json("/api/status")?;
    assert_eq!(
        child_agent
            .as_object()
            .and_then(|o| o.get("title"))
            .and_then(JsonValue::as_str),
        Some("lego-island")
    );
    assert_eq!(
        child_agent
            .as_object()
            .and_then(|o| o.get("route_active"))
            .and_then(JsonValue::as_bool),
        Some(false)
    );

    // 2. Tune to `lego-racers` with `human: true` (no route) -> launches without --route and sets owner=shared.
    let human_tune = http.post_json("/api/tv/tune", r#"{"title":"racers","human":true}"#)?;
    let hobj = human_tune
        .as_object()
        .ok_or("human tune status not object")?;
    assert_eq!(hobj.get("mode").and_then(JsonValue::as_str), Some("human"));
    let hnp = hobj
        .get("now_playing")
        .and_then(JsonValue::as_object)
        .ok_or("missing now_playing after human tune")?;
    assert_eq!(
        hnp.get("title").and_then(JsonValue::as_str),
        Some("lego-racers")
    );
    assert_eq!(hnp.get("source").and_then(JsonValue::as_str), Some("none"));

    let child_human = http.get_json("/api/status")?;
    assert_eq!(
        child_human
            .as_object()
            .and_then(|o| o.get("owner"))
            .and_then(JsonValue::as_str),
        Some("shared")
    );
    assert_eq!(
        child_human
            .as_object()
            .and_then(|o| o.get("route_active"))
            .and_then(JsonValue::as_bool),
        Some(false)
    );

    // 3. Non-WS streaming endpoints fail fast with 426 / 501 instead of stalling in buffered proxy.
    let (stream_code, _) = http.http_request("GET", "/api/stream", None)?;
    assert_eq!(stream_code, 426);
    let (mjpeg_code, _) = http.http_request("GET", "/api/stream.mjpeg", None)?;
    assert_eq!(mjpeg_code, 501);
    let (events_code, _) = http.http_request("GET", "/api/events", None)?;
    assert_eq!(events_code, 501);

    // 4. GET /tv, GET /tv.wasm, and HEAD /tv.wasm serve the embedded Rust-to-WASM client.
    let (tv_code, tv_body) = http.http_request("GET", "/tv", None)?;
    assert_eq!(tv_code, 200);
    let tv_html = String::from_utf8(tv_body).map_err(|e| format!("/tv utf8: {e}"))?;
    assert!(tv_html.contains("/tv.wasm"), "/tv HTML must load /tv.wasm");
    assert!(
        tv_html.contains("/api/stream?fps=60"),
        "/tv HTML must connect to /api/stream"
    );

    let (wasm_status, wasm_headers, wasm_body) = raw_http_call(server.addr(), "GET", "/tv.wasm")?;
    assert_eq!(wasm_status, 200);
    assert!(
        wasm_headers
            .to_ascii_lowercase()
            .contains("content-type: application/wasm"),
        "expected application/wasm header, got:\n{wasm_headers}"
    );
    assert!(
        wasm_headers
            .to_ascii_lowercase()
            .contains("cache-control: no-cache"),
        "expected Cache-Control: no-cache, got:\n{wasm_headers}"
    );
    assert_eq!(
        wasm_body.get(..8),
        Some([0x00, b'a', b's', b'm', 0x01, 0x00, 0x00, 0x00].as_slice()),
        "GET /tv.wasm must return valid WebAssembly v1 magic bytes"
    );

    let (head_status, head_headers, head_body) = raw_http_call(server.addr(), "HEAD", "/tv.wasm")?;
    assert_eq!(head_status, 200);
    assert!(head_body.is_empty(), "HEAD /tv.wasm must have empty body");
    assert!(
        head_headers
            .to_ascii_lowercase()
            .contains(&format!("content-length: {}", wasm_body.len())),
        "HEAD /tv.wasm Content-Length mismatch:\n{head_headers}"
    );

    server.stop();
    Ok(())
}

// ---------------------------------------------------------------------------
// Tier 2 Sim-vs-Real Drift Check (`PROG-006`, #477)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
struct DriftStepRecord {
    label: &'static str,
    http_status: u16,
    mode: String,
    agent_claimed: bool,
    channel_index: u64,
    generation: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DriftRunTrace {
    playlist_status: u16,
    playlist_len: u64,
    playlist_titles: Vec<String>,
    steps: Vec<DriftStepRecord>,
    ws_gen_before: u64,
    ws_gen_after: u64,
    ws_delivered_post_switch_frame: bool,
}

fn parse_status_fields(body: &[u8]) -> Result<(String, bool, u64, u64), String> {
    let text = std::str::from_utf8(body).map_err(|e| format!("status utf8: {e}"))?;
    let val = parse_json(text)?;
    let obj = val.as_object().ok_or("status JSON not an object")?;
    let mode = obj
        .get("mode")
        .and_then(JsonValue::as_str)
        .ok_or("status missing `mode`")?
        .to_owned();
    let agent_claimed = obj
        .get("agent_claimed")
        .and_then(JsonValue::as_bool)
        .ok_or("status missing `agent_claimed`")?;
    let channel_index = obj
        .get("channel_index")
        .and_then(JsonValue::as_u64)
        .ok_or("status missing `channel_index`")?;
    let generation = obj
        .get("generation")
        .and_then(JsonValue::as_u64)
        .ok_or("status missing `generation`")?;
    Ok((mode, agent_claimed, channel_index, generation))
}

fn parse_playlist_summary(body: &[u8]) -> Result<(u64, Vec<String>), String> {
    let text = std::str::from_utf8(body).map_err(|e| format!("playlist utf8: {e}"))?;
    let val = parse_json(text)?;
    let obj = val.as_object().ok_or("playlist JSON not an object")?;
    let len = obj
        .get("playlist_len")
        .and_then(JsonValue::as_u64)
        .ok_or("playlist missing `playlist_len`")?;
    let entries = obj
        .get("entries")
        .and_then(JsonValue::as_array)
        .ok_or("playlist missing `entries`")?;
    let mut titles = Vec::with_capacity(entries.len());
    for entry in entries {
        let title = entry
            .as_object()
            .and_then(|o| o.get("title"))
            .and_then(JsonValue::as_str)
            .ok_or("playlist entry missing `title`")?;
        titles.push(title.to_owned());
    }
    Ok((len, titles))
}

fn run_drift_sequence_on_real_server() -> Result<DriftRunTrace, String> {
    let scratch = ScratchDir::new("drift-real")?;
    let routes_root = scratch.path().join("routes");
    write_route(&routes_root, "lego-racers", "drift-a", 5000)?;
    write_route(&routes_root, "lego-island", "drift-b", 4000)?;

    let mut server = start_stub_tv(
        scratch.path(),
        &routes_root,
        Duration::from_secs(5),
        15,
        true,
    )?;
    let http = HttpClient::new(server.addr()).with_timeout(Duration::from_secs(10));
    let _ = wait_for_generation(&http, 1, Duration::from_secs(10))?;

    // 1. Initial playlist load & status.
    let (playlist_status, playlist_body) = http.http_request("GET", "/api/tv/playlist", None)?;
    let (playlist_len, playlist_titles) = parse_playlist_summary(&playlist_body)?;
    let (st_code, st_body) = http.http_request("GET", "/api/tv/status", None)?;
    let (m, ac, ci, g) = parse_status_fields(&st_body)?;
    let mut steps = vec![DriftStepRecord {
        label: "initial_status",
        http_status: st_code,
        mode: m,
        agent_claimed: ac,
        channel_index: ci,
        generation: g,
    }];

    // 2. Human `/api/act` -> stays Script, agent_claimed == false.
    let (h_act_code, _) = http.http_request(
        "POST",
        "/api/act",
        Some(r#"{"action":"move","x":120,"y":90,"source":"human","wait":false}"#),
    )?;
    let (_, st2) = http.http_request("GET", "/api/tv/status", None)?;
    let (m, ac, ci, g) = parse_status_fields(&st2)?;
    steps.push(DriftStepRecord {
        label: "human_act",
        http_status: h_act_code,
        mode: m,
        agent_claimed: ac,
        channel_index: ci,
        generation: g,
    });

    // 3. Agent `/api/act` -> auto-claims Agent, agent_claimed == true.
    let (a_act_code, _) = http.http_request(
        "POST",
        "/api/act",
        Some(r#"{"action":"move","x":140,"y":100,"wait":false}"#),
    )?;
    let (_, st3) = http.http_request("GET", "/api/tv/status", None)?;
    let (m, ac, ci, g) = parse_status_fields(&st3)?;
    steps.push(DriftStepRecord {
        label: "agent_act",
        http_status: a_act_code,
        mode: m,
        agent_claimed: ac,
        channel_index: ci,
        generation: g,
    });

    // 4. Human takeover -> Human, agent_claimed preserved true.
    let (take_code, take_body) = http.http_request("POST", "/api/tv/takeover", Some("{}"))?;
    let (m, ac, ci, g) = parse_status_fields(&take_body)?;
    steps.push(DriftStepRecord {
        label: "human_takeover",
        http_status: take_code,
        mode: m,
        agent_claimed: ac,
        channel_index: ci,
        generation: g,
    });

    // 5a. Human `/api/mode` (`source: "human"`) leaves Human + agent_claimed preserved.
    let (h_mode_code, _) = http.http_request(
        "POST",
        "/api/mode",
        Some(r#"{"pace":1.0,"source":"human"}"#),
    )?;
    let (_, st5a) = http.http_request("GET", "/api/tv/status", None)?;
    let (m, ac, ci, g) = parse_status_fields(&st5a)?;
    steps.push(DriftStepRecord {
        label: "human_mode",
        http_status: h_mode_code,
        mode: m,
        agent_claimed: ac,
        channel_index: ci,
        generation: g,
    });

    // 5b. `POST /api/tv/release` -> restores Agent.
    let (rel_code, rel_body) = http.http_request("POST", "/api/tv/release", Some("{}"))?;
    let (m, ac, ci, g) = parse_status_fields(&rel_body)?;
    steps.push(DriftStepRecord {
        label: "human_release",
        http_status: rel_code,
        mode: m,
        agent_claimed: ac,
        channel_index: ci,
        generation: g,
    });

    // 6. `POST /api/tv/agent/release` -> restores Script, agent_claimed == false.
    let (arel_code, arel_body) = http.http_request("POST", "/api/tv/agent/release", Some("{}"))?;
    let (m, ac, ci, g_before) = parse_status_fields(&arel_body)?;
    steps.push(DriftStepRecord {
        label: "agent_release",
        http_status: arel_code,
        mode: m,
        agent_claimed: ac,
        channel_index: ci,
        generation: g_before,
    });

    // 7. Persistent `/api/stream?fps=30` WS across `POST /api/tv/next`.
    let mut video_ws = connect_ws(server.addr(), "/api/stream?fps=30")?;
    let v1_bytes = read_ws_binary_frame(&mut video_ws, Duration::from_secs(6))?;
    let v1_hdr = decode_binary_frame(&v1_bytes).ok_or("real drift: invalid v1 binary header")?;
    assert_eq!(v1_hdr.kind, FRAME_FLAG_PNG_KEYFRAME);
    let (_, _, v1_bgra) = decode_to_bgra(v1_hdr.payload)?;
    let seg1_pixel = v1_bgra
        .get(0..4)
        .ok_or("real drift: v1 frame too short")?
        .to_vec();

    let (next_code, next_body) = http.http_request("POST", "/api/tv/next", Some("{}"))?;
    let (m, ac, ci, g_after) = parse_status_fields(&next_body)?;
    steps.push(DriftStepRecord {
        label: "tv_next",
        http_status: next_code,
        mode: m,
        agent_claimed: ac,
        channel_index: ci,
        generation: g_after,
    });

    let deadline = Instant::now() + Duration::from_secs(8);
    let mut saw_seg2 = false;
    while Instant::now() < deadline {
        let frame = read_ws_binary_frame(&mut video_ws, Duration::from_secs(4))?;
        let hdr = decode_binary_frame(&frame).ok_or("real drift: invalid relayed header")?;
        if hdr.kind == FRAME_FLAG_PNG_KEYFRAME {
            let (_, _, bgra) = decode_to_bgra(hdr.payload)?;
            if bgra.get(0..4) != Some(seg1_pixel.as_slice()) {
                saw_seg2 = true;
                break;
            }
        }
    }

    server.stop();
    Ok(DriftRunTrace {
        playlist_status,
        playlist_len,
        playlist_titles,
        steps,
        ws_gen_before: g_before,
        ws_gen_after: g_after,
        ws_delivered_post_switch_frame: saw_seg2,
    })
}

#[derive(Clone, Debug)]
struct DriftSimChildMeta {
    title_key: String,
    owner: String,
    route_active: bool,
}

#[derive(Default)]
struct DriftSimWorld {
    live_children: BTreeMap<SocketAddr, DriftSimChildMeta>,
    next_port: u16,
    now_ms: u64,
}

struct DriftSimChild {
    addr: SocketAddr,
    world: Rc<RefCell<DriftSimWorld>>,
    stopped: bool,
}

impl ChildHandle for DriftSimChild {
    fn control_addr(&self) -> SocketAddr {
        self.addr
    }

    fn try_exited(&mut self) -> bool {
        self.stopped || !self.world.borrow().live_children.contains_key(&self.addr)
    }

    fn stop(&mut self) {
        if !self.stopped {
            self.stopped = true;
            self.world.borrow_mut().live_children.remove(&self.addr);
        }
    }
}

impl Drop for DriftSimChild {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Clone)]
struct DriftSimHttp(Rc<RefCell<DriftSimWorld>>);

impl ChildHttpTransport for DriftSimHttp {
    type Stream = Cursor<Vec<u8>>;

    fn exchange(
        &self,
        addr: SocketAddr,
        request_wire: &[u8],
        _timeout: Duration,
    ) -> Result<Self::Stream, String> {
        let mut world = self.0.borrow_mut();
        let Some(child) = world.live_children.get_mut(&addr) else {
            return Err(format!("connection refused: unknown child addr {addr}"));
        };
        let mut req_cur = Cursor::new(request_wire);
        let req = read_http_request(&mut req_cur)
            .map_err(|(_, msg)| format!("drift sim parse request: {msg}"))?
            .ok_or_else(|| "empty drift sim child request".to_owned())?;

        let body = match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/api/status") => format!(
                "{{\"ok\":true,\"title\":\"{}\",\"flip\":1,\"route_active\":{},\"declared_ms\":16,\"owner\":\"{}\",\"status\":{{\"finished\":false,\"outcome\":null}}}}",
                child.title_key, child.route_active, child.owner
            ),
            ("POST", "/api/mode") => {
                if let Ok(text) = std::str::from_utf8(&req.body) {
                    if let Ok(val) = parse_json(text.trim()) {
                        if let Some(obj) = val.as_object() {
                            if obj
                                .get("abort_route")
                                .and_then(JsonValue::as_bool)
                                .unwrap_or(false)
                            {
                                child.route_active = false;
                            }
                            if let Some(owner) = obj.get("owner").and_then(JsonValue::as_str) {
                                child.owner = owner.to_owned();
                            }
                        }
                    }
                }
                format!(
                    "{{\"ok\":true,\"owner\":\"{}\",\"route_active\":{}}}",
                    child.owner, child.route_active
                )
            }
            ("POST", "/api/act") => r#"{"ok":true}"#.to_owned(),
            _ => {
                let err_body = format!(
                    "{{\"ok\":false,\"error\":\"unhandled {} {}\"}}",
                    req.method, req.path
                );
                let wire = format!(
                    "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{err_body}",
                    err_body.len()
                );
                return Ok(Cursor::new(wire.into_bytes()));
            }
        };
        let wire = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        Ok(Cursor::new(wire.into_bytes()))
    }
}

struct DriftSimBackend {
    world: Rc<RefCell<DriftSimWorld>>,
    http: DriftSimHttp,
}

impl ChildHttpTransport for DriftSimBackend {
    type Stream = Cursor<Vec<u8>>;

    fn exchange(
        &self,
        addr: SocketAddr,
        request_wire: &[u8],
        timeout: Duration,
    ) -> Result<Self::Stream, String> {
        self.http.exchange(addr, request_wire, timeout)
    }
}

struct DriftSimNative {
    pid: u32,
    stopped: bool,
}

impl NativeChildHandle for DriftSimNative {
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

impl SupervisorBackend for DriftSimBackend {
    type Child = DriftSimChild;
    type NativeChild = DriftSimNative;

    fn spawn_child(
        &mut self,
        title_key: &str,
        route: Option<&RouteSource>,
        _ephemeral_data_root: bool,
        _stop: &AtomicBool,
    ) -> Result<Self::Child, String> {
        let mut world = self.world.borrow_mut();
        let port = 35_000u16.saturating_add(world.next_port);
        world.next_port = world.next_port.saturating_add(1);
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
        world.live_children.insert(
            addr,
            DriftSimChildMeta {
                title_key: title_key.to_owned(),
                owner: "agent".to_owned(),
                route_active: route.is_some(),
            },
        );
        drop(world);
        Ok(DriftSimChild {
            addr,
            world: Rc::clone(&self.world),
            stopped: false,
        })
    }

    fn spawn_native_child(
        &mut self,
        _title_key: &str,
        _audio: bool,
    ) -> Result<Self::NativeChild, String> {
        Ok(DriftSimNative {
            pid: 20_000,
            stopped: false,
        })
    }

    fn refresh_playlist(&mut self) -> Result<lego_tv::playlist::BuiltPlaylist, String> {
        Err("refresh_playlist unused in drift sequence".to_owned())
    }

    fn update_session_title(&mut self, _title_key: &str) -> Result<(), String> {
        Ok(())
    }
}

struct DriftSimWsTransport {
    world: Rc<RefCell<DriftSimWorld>>,
    active_peer: Option<(SocketAddr, SimWsStream)>,
}

impl WsUpstreamTransport for DriftSimWsTransport {
    type Stream = SimWsStream;

    fn connect(&mut self, addr: SocketAddr, _raw_target: &str) -> io::Result<Self::Stream> {
        if !self.world.borrow().live_children.contains_key(&addr) {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionRefused,
                format!("connection refused: unknown child addr {addr}"),
            ));
        }
        let (client_end, mut server_end) = SimWsStream::pair();
        let accept = websocket_accept_key(UPSTREAM_WS_KEY);
        write!(
            server_end,
            "HTTP/1.1 101 Switching Protocols\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Accept: {accept}\r\n\r\n"
        )?;
        self.active_peer = Some((addr, server_end));
        Ok(client_end)
    }
}

fn sim_http_call(
    method: &str,
    target: &str,
    body: &str,
    state: &SharedState,
    http: &DriftSimHttp,
    engine: &mut SupervisorEngine<DriftSimBackend>,
    now_ms: u64,
) -> Result<(u16, Vec<u8>), String> {
    let wire = format!(
        "{method} {target} HTTP/1.1\r\nHost: 127.0.0.1:7777\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut cur = Cursor::new(wire.as_bytes());
    let req = read_http_request(&mut cur)
        .map_err(|(code, msg)| format!("sim read_http_request ({code}): {msg}"))?
        .ok_or_else(|| "sim read_http_request returned None".to_owned())?;

    let mut out = Vec::new();
    if req.path.starts_with("/api/tv/") {
        let resp = dispatch_tv_api_with(&req, state, http, now_ms, |cmd| {
            let _ = engine.handle_cmd(cmd, now_ms);
            Ok(())
        });
        resp.write_to(&mut out)
            .map_err(|e| format!("sim write_to: {e}"))?;
    } else {
        handle_proxy_http_with(&req, state, http, now_ms, &mut out);
    }

    let sep = out
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "sim wire response missing header terminator".to_owned())?;
    let head = std::str::from_utf8(out.get(..sep).ok_or("head slice")?)
        .map_err(|e| format!("sim head utf8: {e}"))?;
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| format!("sim invalid status line: {head}"))?;
    let resp_body = out.get(sep + 4..).unwrap_or_default().to_vec();
    Ok((status, resp_body))
}

fn run_drift_sequence_on_in_memory_sim() -> Result<DriftRunTrace, String> {
    let mut routes: BTreeMap<PathBuf, String> = BTreeMap::new();
    let root = PathBuf::from("/sim-drift/routes");
    routes.insert(
        root.join("lego-racers").join("drift-a.route"),
        "#lego-legacy-route 1\nflip 1 move 10 10\nflip 5000 move 20 20\n".to_owned(),
    );
    routes.insert(
        root.join("lego-island").join("drift-b.route"),
        "#lego-legacy-route 1\nflip 1 move 10 10\nflip 4000 move 20 20\n".to_owned(),
    );
    let playlist_cfg = PlaylistConfig {
        routes_dirs: vec![root],
        include_default_disk_roots: false,
        channel: ChannelMode::All,
        include_short: false,
        runnable_override: Some(two_stub_titles()),
        bundled_routes: &[],
        ..PlaylistConfig::default()
    };
    let built = build_playlist_with(
        &playlist_cfg,
        |dir| {
            let found: Vec<PathBuf> = routes
                .keys()
                .filter(|p| p.parent() == Some(dir))
                .cloned()
                .collect();
            if found.is_empty() {
                Err(io::Error::new(io::ErrorKind::NotFound, "no dir"))
            } else {
                Ok(found)
            }
        },
        |path| {
            routes
                .get(path)
                .cloned()
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no file"))
        },
        || 1,
    )?;

    let world = Rc::new(RefCell::new(DriftSimWorld {
        live_children: BTreeMap::new(),
        next_port: 0,
        now_ms: 1_000,
    }));
    let http = DriftSimHttp(Rc::clone(&world));
    let state = SharedState::new(TvState::new(
        built.entries,
        built.runnable_titles,
        false,
        300,
    ));
    let stop = Arc::new(AtomicBool::new(false));
    let backend = DriftSimBackend {
        world: Rc::clone(&world),
        http: http.clone(),
    };
    let mut engine = SupervisorEngine::new(
        backend,
        state.clone(),
        Arc::clone(&stop),
        Duration::from_secs(5),
        None,
    );
    let now_ms = world.borrow().now_ms;
    engine.start_initial(now_ms);

    // 1. Initial playlist load & status.
    let (playlist_status, playlist_body) = sim_http_call(
        "GET",
        "/api/tv/playlist",
        "",
        &state,
        &http,
        &mut engine,
        now_ms,
    )?;
    let (playlist_len, playlist_titles) = parse_playlist_summary(&playlist_body)?;
    let (st_code, st_body) = sim_http_call(
        "GET",
        "/api/tv/status",
        "",
        &state,
        &http,
        &mut engine,
        now_ms,
    )?;
    let (m, ac, ci, g) = parse_status_fields(&st_body)?;
    let mut steps = vec![DriftStepRecord {
        label: "initial_status",
        http_status: st_code,
        mode: m,
        agent_claimed: ac,
        channel_index: ci,
        generation: g,
    }];

    // 2. Human `/api/act` -> stays Script, agent_claimed == false.
    let (h_act_code, _) = sim_http_call(
        "POST",
        "/api/act",
        r#"{"action":"move","x":120,"y":90,"source":"human","wait":false}"#,
        &state,
        &http,
        &mut engine,
        now_ms,
    )?;
    let (_, st2) = sim_http_call(
        "GET",
        "/api/tv/status",
        "",
        &state,
        &http,
        &mut engine,
        now_ms,
    )?;
    let (m, ac, ci, g) = parse_status_fields(&st2)?;
    steps.push(DriftStepRecord {
        label: "human_act",
        http_status: h_act_code,
        mode: m,
        agent_claimed: ac,
        channel_index: ci,
        generation: g,
    });

    // 3. Agent `/api/act` -> auto-claims Agent, agent_claimed == true.
    let (a_act_code, _) = sim_http_call(
        "POST",
        "/api/act",
        r#"{"action":"move","x":140,"y":100,"wait":false}"#,
        &state,
        &http,
        &mut engine,
        now_ms,
    )?;
    let (_, st3) = sim_http_call(
        "GET",
        "/api/tv/status",
        "",
        &state,
        &http,
        &mut engine,
        now_ms,
    )?;
    let (m, ac, ci, g) = parse_status_fields(&st3)?;
    steps.push(DriftStepRecord {
        label: "agent_act",
        http_status: a_act_code,
        mode: m,
        agent_claimed: ac,
        channel_index: ci,
        generation: g,
    });

    // 4. Human takeover -> Human, agent_claimed preserved true.
    let (take_code, take_body) = sim_http_call(
        "POST",
        "/api/tv/takeover",
        "{}",
        &state,
        &http,
        &mut engine,
        now_ms,
    )?;
    let (m, ac, ci, g) = parse_status_fields(&take_body)?;
    steps.push(DriftStepRecord {
        label: "human_takeover",
        http_status: take_code,
        mode: m,
        agent_claimed: ac,
        channel_index: ci,
        generation: g,
    });

    // 5a. Human `/api/mode` (`source: "human"`).
    let (h_mode_code, _) = sim_http_call(
        "POST",
        "/api/mode",
        r#"{"pace":1.0,"source":"human"}"#,
        &state,
        &http,
        &mut engine,
        now_ms,
    )?;
    let (_, st5a) = sim_http_call(
        "GET",
        "/api/tv/status",
        "",
        &state,
        &http,
        &mut engine,
        now_ms,
    )?;
    let (m, ac, ci, g) = parse_status_fields(&st5a)?;
    steps.push(DriftStepRecord {
        label: "human_mode",
        http_status: h_mode_code,
        mode: m,
        agent_claimed: ac,
        channel_index: ci,
        generation: g,
    });

    // 5b. `POST /api/tv/release` -> restores Agent.
    let (rel_code, rel_body) = sim_http_call(
        "POST",
        "/api/tv/release",
        "{}",
        &state,
        &http,
        &mut engine,
        now_ms,
    )?;
    let (m, ac, ci, g) = parse_status_fields(&rel_body)?;
    steps.push(DriftStepRecord {
        label: "human_release",
        http_status: rel_code,
        mode: m,
        agent_claimed: ac,
        channel_index: ci,
        generation: g,
    });

    // 6. `POST /api/tv/agent/release` -> restores Script, agent_claimed == false.
    let (arel_code, arel_body) = sim_http_call(
        "POST",
        "/api/tv/agent/release",
        "{}",
        &state,
        &http,
        &mut engine,
        now_ms,
    )?;
    let (m, ac, ci, g_before) = parse_status_fields(&arel_body)?;
    steps.push(DriftStepRecord {
        label: "agent_release",
        http_status: arel_code,
        mode: m,
        agent_claimed: ac,
        channel_index: ci,
        generation: g_before,
    });

    // 7. Persistent `/api/stream?fps=30` WS across `POST /api/tv/next`.
    let (mut relay_client, mut browser_client) = SimWsStream::pair();
    write_handshake_response(&mut relay_client, "dGhlIHNhbXBsZSBub25jZQ==")
        .map_err(|e| format!("sim WS handshake write: {e}"))?;
    let ds_hdr = drain_sim_http_headers(&mut browser_client)?;
    assert!(ds_hdr.contains(" 101 "));

    let mut ws_session = WsRelaySession::new(
        DriftSimWsTransport {
            world: Rc::clone(&world),
            active_peer: None,
        },
        "/api/stream?fps=30".to_owned(),
        now_ms,
    );
    let o_conn1 = ws_session
        .step(&mut relay_client, &state, &stop, now_ms)
        .map_err(|e| format!("sim WS gen1 connect: {e}"))?;
    assert_eq!(o_conn1, WsStepOutcome::Continue);

    let frame_gen1 = encode_binary_frame(FRAME_FLAG_PNG_KEYFRAME, 1, 16, 16, b"sim-gen-1-kf");
    if let Some((_, peer)) = &mut ws_session.transport_mut().active_peer {
        write_ws_frame(peer, OPCODE_BINARY, &frame_gen1)
            .map_err(|e| format!("sim WS write gen1: {e}"))?;
    }
    let _ = ws_session
        .step(&mut relay_client, &state, &stop, now_ms)
        .map_err(|e| format!("sim WS relay gen1: {e}"))?;
    let got1 = read_sim_ws_frame_raw(&mut browser_client)
        .map_err(|e| format!("sim WS read gen1: {e}"))?
        .ok_or("sim WS missing gen1 frame")?;
    assert_eq!(got1.opcode, OPCODE_BINARY);
    let hdr1 = decode_binary_frame(&got1.payload).ok_or("sim WS invalid gen1 binary header")?;
    assert_eq!(hdr1.payload, b"sim-gen-1-kf");

    let (next_code, next_body) = sim_http_call(
        "POST",
        "/api/tv/next",
        "{}",
        &state,
        &http,
        &mut engine,
        now_ms,
    )?;
    let (m, ac, ci, g_after) = parse_status_fields(&next_body)?;
    steps.push(DriftStepRecord {
        label: "tv_next",
        http_status: next_code,
        mode: m,
        agent_claimed: ac,
        channel_index: ci,
        generation: g_after,
    });

    // Step same WS session -> immediately closes old upstream & dials new generation child.
    let o_switch = ws_session
        .step(&mut relay_client, &state, &stop, now_ms)
        .map_err(|e| format!("sim WS gen switch: {e}"))?;
    assert_eq!(o_switch, WsStepOutcome::Continue);
    assert_eq!(ws_session.active_generation(), Some(g_after));

    let frame_gen2 = encode_binary_frame(FRAME_FLAG_PNG_KEYFRAME, 1, 16, 16, b"sim-gen-2-kf");
    if let Some((_, peer)) = &mut ws_session.transport_mut().active_peer {
        write_ws_frame(peer, OPCODE_BINARY, &frame_gen2)
            .map_err(|e| format!("sim WS write gen2: {e}"))?;
    }
    let _ = ws_session
        .step(&mut relay_client, &state, &stop, now_ms)
        .map_err(|e| format!("sim WS relay gen2: {e}"))?;
    let got2 = read_sim_ws_frame_raw(&mut browser_client)
        .map_err(|e| format!("sim WS read gen2: {e}"))?
        .ok_or("sim WS missing gen2 frame")?;
    assert_ne!(
        got2.opcode, OPCODE_CLOSE,
        "sim WS must never send OPCODE_CLOSE across channel switch"
    );
    assert_eq!(got2.opcode, OPCODE_BINARY);
    let hdr2 = decode_binary_frame(&got2.payload).ok_or("sim WS invalid gen2 binary header")?;
    let saw_seg2 = hdr2.kind == FRAME_FLAG_PNG_KEYFRAME && hdr2.payload != hdr1.payload;

    engine.shutdown();
    Ok(DriftRunTrace {
        playlist_status,
        playlist_len,
        playlist_titles,
        steps,
        ws_gen_before: g_before,
        ws_gen_after: g_after,
        ws_delivered_post_switch_frame: saw_seg2,
    })
}

#[test]
fn sim_world_matches_real_tv_server_without_drift() -> Result<(), String> {
    let real_trace = run_drift_sequence_on_real_server()?;
    let sim_trace = run_drift_sequence_on_in_memory_sim()?;

    assert_eq!(
        sim_trace, real_trace,
        "PROG-006 drift detected between in-memory sim and real TvServer"
    );
    assert_eq!(real_trace.playlist_status, 200);
    assert_eq!(real_trace.playlist_len, 2);
    assert_eq!(
        real_trace.playlist_titles,
        vec!["lego-racers", "lego-island"]
    );
    assert_eq!(real_trace.ws_gen_after, real_trace.ws_gen_before + 1);
    assert!(
        real_trace.ws_delivered_post_switch_frame,
        "persistent downstream WS must deliver post-switch frame on both sim and real TvServer"
    );
    Ok(())
}

#[test]
fn single_instance_handoff_probes_live_tv_tunes_and_rejects_foreign_port_owner(
) -> Result<(), String> {
    let scratch = ScratchDir::new("single-instance")?;
    let routes_root = scratch.path().join("routes");
    write_route(&routes_root, "lego-racers", "seg-a", 5000)?;
    write_route(&routes_root, "lego-island", "seg-b", 4000)?;

    let mut server = start_stub_tv(
        scratch.path(),
        &routes_root,
        Duration::from_secs(5),
        15,
        true,
    )?;
    let bind = server.addr().to_string();
    let http = HttpClient::new(server.addr()).with_timeout(Duration::from_secs(10));
    let _ = wait_for_generation(&http, 1, Duration::from_secs(10))?;

    // 1. Attempting to start a second TvServer on the same bind hits AddrInUse.
    let dup_cfg = ServerConfig {
        bind: bind.clone(),
        runner: RunnerConfig {
            playlist_config: PlaylistConfig {
                routes_dirs: vec![routes_root.clone()],
                include_default_disk_roots: false,
                runnable_override: Some(two_stub_titles()),
                bundled_routes: &[],
                ..PlaylistConfig::default()
            },
            child_launcher: stub_child_launcher(STUB_ENTRYPOINT, 15),
            ephemeral_root: Some(scratch.path().join("ephemeral-dup")),
            ..RunnerConfig::default()
        },
        agent_idle_secs: 300,
        no_session_registry: true,
        session_dir_override: None,
    };
    let dup_err = match TvServer::start_detailed(dup_cfg) {
        Ok(_) => return Err("expected AddrInUse when binding duplicate TvServer".to_owned()),
        Err(e) => e,
    };
    assert!(
        matches!(dup_err, StartError::AddrInUse { .. }),
        "expected StartError::AddrInUse, got {dup_err:?}"
    );

    // 2. Direct handoff helper probes `/api/tv/status` and tunes to `lego-island`.
    let handoff = handoff_existing_instance(&bind, Some("lego-island"), None)
        .ok_or("expected handoff_existing_instance to detect live lego-tv")?;
    assert_eq!(handoff.tv_url, format!("http://{bind}/tv"));
    assert!(handoff.tuned, "expected handoff tune to succeed");
    assert_eq!(handoff.tune_error, None);

    let after_tune = http.get_json("/api/tv/status")?;
    assert_eq!(
        after_tune
            .as_object()
            .and_then(|o| o.get("now_playing"))
            .and_then(JsonValue::as_object)
            .and_then(|n| n.get("title"))
            .and_then(JsonValue::as_str),
        Some("lego-island")
    );

    // 3. Shipped `lego-tv` binary targeting the same bind hands off cleanly and exits 0.
    let bin = shipped_lego_tv_bin();
    let out = Command::new(&bin)
        .args(["--bind", &bind, "--title", "lego-racers"])
        .output()
        .map_err(|e| format!("run {} handoff: {e}", bin.display()))?;
    assert!(
        out.status.success(),
        "expected shipped lego-tv handoff to exit 0, got {} stderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let expected_line = format!("lego-tv: already running at http://{bind}/tv");
    assert!(
        stdout.contains(&expected_line),
        "expected stdout to contain `{expected_line}`, got:\n{stdout}"
    );
    let after_cli = http.get_json("/api/tv/status")?;
    assert_eq!(
        after_cli
            .as_object()
            .and_then(|o| o.get("now_playing"))
            .and_then(JsonValue::as_object)
            .and_then(|n| n.get("title"))
            .and_then(JsonValue::as_str),
        Some("lego-racers")
    );

    server.stop();

    // 4. When a non-lego-tv listener owns the port, handoff returns None and CLI fails.
    let foreign = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    let foreign_addr = foreign.local_addr().map_err(|e| e.to_string())?;
    let foreign_bind = foreign_addr.to_string();
    let foreign_stop = Arc::new(AtomicBool::new(false));
    let fstop = Arc::clone(&foreign_stop);
    let _ = foreign.set_nonblocking(true);
    let foreign_thread = thread::spawn(move || {
        while !fstop.load(Ordering::Relaxed) {
            match foreign.accept() {
                Ok((mut conn, _)) => {
                    let _ = conn.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot tv ok",
                    );
                    let _ = conn.flush();
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    assert_eq!(
        handoff_existing_instance(&foreign_bind, None, None),
        None,
        "foreign HTTP 404 server must not be mistaken for lego-tv"
    );
    let fail_out = Command::new(&bin)
        .args(["--bind", &foreign_bind, "--no-session-registry"])
        .output()
        .map_err(|e| format!("run {} foreign bind: {e}", bin.display()))?;
    assert!(
        !fail_out.status.success(),
        "expected lego-tv to fail when foreign server owns port"
    );

    foreign_stop.store(true, Ordering::Relaxed);
    let _ = foreign_thread.join();
    Ok(())
}

#[test]
fn zero_disc_startup_runs_idle_http_server_without_spawning_children() -> Result<(), String> {
    let scratch = ScratchDir::new("zero-disc")?;
    let spawn_count = Arc::new(AtomicUsize::new(0));
    let sc = Arc::clone(&spawn_count);

    let launcher = ChildLauncher::custom(move |_spec: &ChildSpawnSpec<'_>| {
        sc.fetch_add(1, Ordering::SeqCst);
        Err("should never spawn a child with zero runnable titles".to_owned())
    });

    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        runner: RunnerConfig {
            playlist_config: PlaylistConfig {
                routes_dirs: Vec::new(),
                include_default_disk_roots: false,
                runnable_override: Some(Vec::new()),
                bundled_routes: &[],
                ..PlaylistConfig::default()
            },
            linger: Duration::from_millis(100),
            max_duration: None,
            local_audio: false,
            child_launcher: launcher,
            ephemeral_root: Some(scratch.path().join("ephemeral")),
            ..RunnerConfig::default()
        },
        agent_idle_secs: 300,
        no_session_registry: true,
        session_dir_override: None,
    };

    let mut server = TvServer::start(cfg)?;
    let http = HttpClient::new(server.addr()).with_timeout(Duration::from_secs(5));

    // `/tv` HTML shell serves cleanly.
    let (tv_status, _, _) = raw_http_call(server.addr(), "GET", "/tv")?;
    assert_eq!(tv_status, 200);

    // `/api/tv/status` and `/api/tv/playlist` report idle 0-disc state.
    let status = http.get_json("/api/tv/status")?;
    let sobj = status.as_object().ok_or("status not object")?;
    assert_eq!(sobj.get("ok").and_then(JsonValue::as_bool), Some(true));
    assert_eq!(sobj.get("generation").and_then(JsonValue::as_u64), Some(0));
    assert_eq!(
        sobj.get("playlist_len").and_then(JsonValue::as_u64),
        Some(0)
    );
    assert!(matches!(sobj.get("now_playing"), Some(JsonValue::Null)));
    assert_eq!(
        sobj.get("runnable_titles")
            .and_then(JsonValue::as_array)
            .map(<[JsonValue]>::len),
        Some(0)
    );

    let playlist = http.get_json("/api/tv/playlist")?;
    let pobj = playlist.as_object().ok_or("playlist not object")?;
    assert_eq!(
        pobj.get("entries")
            .and_then(JsonValue::as_array)
            .map(<[JsonValue]>::len),
        Some(0)
    );

    // Wait across multiple supervisor ticks -> 0 spawns, still generation 0.
    thread::sleep(Duration::from_millis(350));
    assert_eq!(spawn_count.load(Ordering::SeqCst), 0);
    assert_eq!(server.state().generation(), 0);

    server.stop();

    // Explicit `--title <unknown>` still returns a clear startup error.
    let bad_title = TvServer::start(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        runner: RunnerConfig {
            playlist_config: PlaylistConfig {
                include_default_disk_roots: false,
                runnable_override: Some(Vec::new()),
                title_filter: Some("nonexistent".to_owned()),
                bundled_routes: &[],
                ..PlaylistConfig::default()
            },
            ..RunnerConfig::default()
        },
        agent_idle_secs: 300,
        no_session_registry: true,
        session_dir_override: None,
    });
    assert!(
        bad_title.is_err(),
        "explicit --title matching zero titles must still error"
    );
    Ok(())
}

#[test]
fn human_free_play_uses_persistent_data_root_and_zero_route_free_play_stays_active(
) -> Result<(), String> {
    let scratch = ScratchDir::new("persistent-free-play")?;
    let routes_root = scratch.path().join("routes");
    write_route(&routes_root, "lego-racers", "seg-a", 5000)?;

    let recorded: Arc<Mutex<Vec<(String, bool, bool)>>> = Arc::new(Mutex::new(Vec::new()));
    let rec = Arc::clone(&recorded);
    let inner = stub_child_launcher(STUB_ENTRYPOINT, 15);
    let spy_launcher = ChildLauncher::custom(move |spec: &ChildSpawnSpec<'_>| {
        if let Ok(mut guard) = rec.lock() {
            guard.push((
                spec.title_key.to_owned(),
                spec.route_path.is_some(),
                spec.ephemeral_data_root,
            ));
        }
        inner.build(spec)
    });

    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        runner: RunnerConfig {
            playlist_config: PlaylistConfig {
                routes_dirs: vec![routes_root],
                include_default_disk_roots: false,
                runnable_override: Some(vec![
                    RunnableTitle {
                        key: "lego-racers".to_owned(),
                        name: "LEGO Racers".to_owned(),
                    },
                    RunnableTitle {
                        key: "lego-chess".to_owned(),
                        name: "LEGO Chess".to_owned(),
                    },
                ]),
                bundled_routes: &[],
                ..PlaylistConfig::default()
            },
            // Very short linger (150ms) so any bug kicking 0-route FreePlay fires immediately.
            linger: Duration::from_millis(150),
            max_duration: None,
            local_audio: false,
            child_launcher: spy_launcher,
            ephemeral_root: Some(scratch.path().join("ephemeral")),
            ..RunnerConfig::default()
        },
        agent_idle_secs: 300,
        no_session_registry: true,
        session_dir_override: None,
    };

    let mut server = TvServer::start(cfg)?;
    let http = HttpClient::new(server.addr()).with_timeout(Duration::from_secs(10));
    let _ = wait_for_generation(&http, 1, Duration::from_secs(10))?;

    // 1. Initial Script route -> ephemeral_data_root == true.
    // 2. Tune to 0-route title `lego-chess` in Script mode -> ephemeral_data_root == true,
    //    AND stays active past 150ms linger without getting kicked!
    let _ = http.post_json("/api/tv/tune", r#"{"title":"lego-chess"}"#)?;
    let gen_script_fp = server.state().generation();
    thread::sleep(Duration::from_millis(500));
    assert_eq!(
        server.state().generation(),
        gen_script_fp,
        "0-route FreePlay in Script mode must not be kicked after linger"
    );

    // 3. Tune to `lego-racers` in Agent FreePlay -> ephemeral_data_root == true.
    let _ = http.post_json("/api/tv/tune", r#"{"title":"lego-racers","agent":true}"#)?;

    // 4. Tune to `lego-racers` with explicit route in Human mode -> ephemeral_data_root == true.
    let _ = http.post_json(
        "/api/tv/tune",
        r#"{"title":"lego-racers","route":"seg-a","human":true}"#,
    )?;

    // 5. Tune to `lego-racers` in Human FreePlay (no route) -> ephemeral_data_root == false!
    let _ = http.post_json("/api/tv/tune", r#"{"title":"lego-racers","human":true}"#)?;

    let log = recorded
        .lock()
        .map_err(|_| "recorded mutex poisoned".to_owned())?
        .clone();
    assert_eq!(
        log,
        vec![
            ("lego-racers".to_owned(), true, true),
            ("lego-chess".to_owned(), false, true),
            ("lego-racers".to_owned(), false, true),
            ("lego-racers".to_owned(), true, true),
            ("lego-racers".to_owned(), false, false),
        ]
    );

    server.stop();
    Ok(())
}

#[test]
fn launch_native_stops_broadcast_rejects_conflicts_and_resumes_rotation_on_exit(
) -> Result<(), String> {
    let scratch = ScratchDir::new("launch-native")?;
    let routes_root = scratch.path().join("routes");
    write_route(&routes_root, "lego-racers", "seg-a", 5000)?;
    write_route(&routes_root, "lego-island", "seg-b", 4000)?;

    let exit_marker = scratch.path().join("native-exit.flag");
    let started_marker = scratch.path().join("native-started.txt");
    let exit_marker_for_cb = exit_marker.clone();
    let started_marker_for_cb = started_marker.clone();

    let native_launcher = NativeChildLauncher::custom(move |spec: &NativeSpawnSpec<'_>| {
        let exe = std::env::current_exe()
            .map_err(|e| format!("locate test binary for native stub: {e}"))?;
        let mut cmd = Command::new(exe);
        cmd.args([
            "--exact",
            STUB_NATIVE_ENTRYPOINT,
            "--ignored",
            "--nocapture",
        ])
        .env("LEGO_TV_STUB_NATIVE_EXIT_FILE", &exit_marker_for_cb)
        .env("LEGO_TV_STUB_NATIVE_STARTED_FILE", &started_marker_for_cb)
        .env("LEGO_TV_STUB_NATIVE_TITLE", spec.title_key)
        .env(
            "LEGO_TV_STUB_NATIVE_AUDIO",
            if spec.audio { "1" } else { "0" },
        );
        Ok(cmd)
    });

    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        runner: RunnerConfig {
            playlist_config: PlaylistConfig {
                routes_dirs: vec![routes_root],
                include_default_disk_roots: false,
                channel: ChannelMode::All,
                include_short: false,
                runnable_override: Some(two_stub_titles()),
                bundled_routes: &[],
                ..PlaylistConfig::default()
            },
            linger: Duration::from_secs(5),
            max_duration: None,
            local_audio: false,
            child_launcher: stub_child_launcher(STUB_ENTRYPOINT, 15),
            native_launcher,
            ephemeral_root: Some(scratch.path().join("ephemeral")),
        },
        agent_idle_secs: 300,
        no_session_registry: true,
        session_dir_override: None,
    };

    let mut server = TvServer::start(cfg)?;
    let http = HttpClient::new(server.addr()).with_timeout(Duration::from_secs(10));
    let initial = wait_for_generation(&http, 1, Duration::from_secs(10))?;
    assert!(matches!(
        initial.as_object().and_then(|o| o.get("native_playing")),
        Some(JsonValue::Null)
    ));
    let (pre_child_code, _) = http.http_request("GET", "/api/status", None)?;
    assert_eq!(pre_child_code, 200);

    // 1. Launch native window for `racers` -> stops headless broadcast and reports `native_playing`.
    let (launch_code, launch_body) = http.http_request(
        "POST",
        "/api/tv/launch-native",
        Some(r#"{"title":"racers","audio":true}"#),
    )?;
    assert_eq!(launch_code, 200);
    let launch_json = parse_json(
        std::str::from_utf8(&launch_body).map_err(|e| format!("launch body utf8: {e}"))?,
    )?;
    let launch_obj = launch_json.as_object().ok_or("launch json not object")?;
    assert!(matches!(
        launch_obj.get("now_playing"),
        Some(JsonValue::Null)
    ));
    let native_obj = launch_obj
        .get("native_playing")
        .and_then(JsonValue::as_object)
        .ok_or("missing native_playing in launch response")?;
    assert_eq!(
        native_obj.get("title").and_then(JsonValue::as_str),
        Some("lego-racers")
    );
    assert_eq!(
        native_obj.get("title_name").and_then(JsonValue::as_str),
        Some("LEGO Racers")
    );
    let native_pid = native_obj
        .get("pid")
        .and_then(JsonValue::as_u64)
        .unwrap_or(0);
    assert!(native_pid > 0, "expected native PID > 0");
    let gen_during_native = launch_obj
        .get("generation")
        .and_then(JsonValue::as_u64)
        .unwrap_or(0);

    // Headless child was stopped: `/api/status` returns 503.
    let (child_code_during, _) = http.http_request("GET", "/api/status", None)?;
    assert_eq!(child_code_during, 503);

    // Wait for stub native process to confirm it started with expected title & audio flag.
    let start_deadline = Instant::now() + Duration::from_secs(5);
    while !started_marker.exists() && Instant::now() < start_deadline {
        thread::sleep(Duration::from_millis(25));
    }
    let started_txt = std::fs::read_to_string(&started_marker)
        .map_err(|e| format!("read native started marker: {e}"))?;
    assert_eq!(started_txt, "lego-racers:1");

    // 2. Concurrent launch-native, tune, takeover, and agent claim all return 409 Conflict.
    let (dup_code, _) = http.http_request(
        "POST",
        "/api/tv/launch-native",
        Some(r#"{"title":"lego-island"}"#),
    )?;
    assert_eq!(dup_code, 409, "second launch-native must return 409");

    let (tune_code, _) =
        http.http_request("POST", "/api/tv/tune", Some(r#"{"title":"lego-island"}"#))?;
    assert_eq!(tune_code, 409, "tune while native runs must return 409");

    let (takeover_code, _) = http.http_request("POST", "/api/tv/takeover", Some("{}"))?;
    assert_eq!(
        takeover_code, 409,
        "takeover while native runs must return 409"
    );

    let (claim_code, _) = http.http_request("POST", "/api/tv/agent/claim", Some("{}"))?;
    assert_eq!(
        claim_code, 409,
        "agent claim while native runs must return 409"
    );

    // Verify status still reports `native_playing` and did not auto-cycle while running.
    thread::sleep(Duration::from_millis(250));
    let during_status = http.get_json("/api/tv/status")?;
    let during_obj = during_status
        .as_object()
        .ok_or("during status not object")?;
    assert_eq!(
        during_obj.get("generation").and_then(JsonValue::as_u64),
        Some(gen_during_native)
    );
    assert!(during_obj
        .get("native_playing")
        .and_then(JsonValue::as_object)
        .is_some());

    // 3. Signal stub native child to exit -> `native_playing` clears and broadcast resumes!
    std::fs::write(&exit_marker, b"bye").map_err(|e| format!("write exit marker: {e}"))?;

    let resume_deadline = Instant::now() + Duration::from_secs(10);
    let resumed = loop {
        let st = http.get_json("/api/tv/status")?;
        let sobj = st.as_object().ok_or("resumed status not object")?;
        let native_cleared = matches!(sobj.get("native_playing"), Some(JsonValue::Null));
        let has_now_playing = sobj
            .get("now_playing")
            .and_then(JsonValue::as_object)
            .is_some();
        if native_cleared && has_now_playing {
            break st;
        }
        if Instant::now() >= resume_deadline {
            return Err(format!(
                "timed out waiting for broadcast resume after native exit; last status: {}",
                st.to_json()
            ));
        }
        thread::sleep(Duration::from_millis(40));
    };
    let resumed_obj = resumed.as_object().ok_or("resumed not object")?;
    assert!(
        resumed_obj
            .get("generation")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0)
            > gen_during_native
    );
    let (resumed_child_code, _) = http.http_request("GET", "/api/status", None)?;
    assert_eq!(resumed_child_code, 200);

    server.stop();
    Ok(())
}
