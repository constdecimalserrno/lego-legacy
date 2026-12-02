//! End-to-end loopback `--stub` integration tests for `lego-tv` (#461).
//!
//! Spawns `CARGO_BIN_EXE_lego-tv --stub-child` (zero discs required) behind a
//! real `TvServer` bound to `127.0.0.1:0` and verifies cycling, persistent
//! `/api/stream` + `/api/audio` WebSocket relays across channel switches, agent
//! auto-claim, human takeover/release, session registry lifecycle, SSE events,
//! and live playlist refresh.

use lego_legacy_core::control::json::{parse_json, JsonValue};
use lego_legacy_core::control::ws::{
    decode_audio_frame, decode_binary_frame, websocket_accept_key, FRAME_FLAG_PNG_KEYFRAME,
    OPCODE_BINARY, OPCODE_CLOSE, OPCODE_PING, OPCODE_PONG,
};
use lego_legacy_core::png::decode_to_bgra;
use lego_legacy_core::testkit::spectator::HttpClient;
use lego_tv::playlist::{ChannelMode, PlaylistConfig, RunnableTitle};
use lego_tv::runner::RunnerConfig;
use lego_tv::server::{ServerConfig, TvServer};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);
const WS_TEST_KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";

/// RAII scratch directory guard ensuring cleanup even on early `?` error returns.
struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(label: &str) -> Result<Self, String> {
        let base = std::env::var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("lego-tv-it-{label}-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("create scratch {}: {e}", dir.display()))?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn stub_bin_path() -> PathBuf {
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
        stub_mode: true,
        runnable_override: Some(two_stub_titles()),
        bundled_routes: &[],
        ..PlaylistConfig::default()
    };
    let runner = RunnerConfig {
        playlist_config,
        linger,
        max_duration: None,
        local_audio: false,
        stub_mode: true,
        stub_exe: Some(stub_bin_path()),
        stub_flip_delay_ms: flip_delay_ms,
        ephemeral_root: Some(scratch.join("ephemeral")),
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

fn connect_ws(addr: SocketAddr, path: &str) -> Result<BufReader<TcpStream>, String> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))
        .map_err(|e| format!("WS connect {addr}{path}: {e}"))?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

    write!(
        stream,
        "GET {path} HTTP/1.1\r\n\
         Host: {addr}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: {WS_TEST_KEY}\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n"
    )
    .map_err(|e| format!("write WS handshake {path}: {e}"))?;
    stream
        .flush()
        .map_err(|e| format!("flush WS handshake {path}: {e}"))?;

    let mut reader = BufReader::new(stream);
    let mut status = String::new();
    reader
        .read_line(&mut status)
        .map_err(|e| format!("read WS status {path}: {e}"))?;
    if !status.contains(" 101 ") {
        return Err(format!("WS {path} expected 101, got: {}", status.trim()));
    }
    let expected = websocket_accept_key(WS_TEST_KEY);
    let mut ok_accept = false;
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .map_err(|e| format!("read WS header {path}: {e}"))?;
        if n == 0 {
            return Err(format!("EOF during WS handshake {path}"));
        }
        let h = line.trim_end_matches(['\r', '\n']);
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            if k.trim().eq_ignore_ascii_case("sec-websocket-accept") && v.trim() == expected {
                ok_accept = true;
            }
        }
    }
    if !ok_accept {
        return Err(format!("WS {path} missing valid Sec-WebSocket-Accept"));
    }
    Ok(reader)
}

fn write_masked_pong(stream: &mut TcpStream, payload: &[u8]) -> io::Result<()> {
    let len = payload.len().min(125);
    let mask = [0x11u8, 0x22, 0x33, 0x44];
    let mut out = Vec::with_capacity(6 + len);
    out.push(0x80 | OPCODE_PONG);
    out.push(0x80 | (len as u8));
    out.extend_from_slice(&mask);
    for (i, &b) in payload.iter().take(len).enumerate() {
        out.push(b ^ mask[i & 3]);
    }
    stream.write_all(&out)?;
    stream.flush()
}

fn read_ws_binary_frame(
    reader: &mut BufReader<TcpStream>,
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    let deadline = Instant::now() + timeout;
    let _ = reader
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(250)));
    loop {
        if Instant::now() >= deadline {
            return Err("timed out waiting for WS binary frame".to_owned());
        }
        let mut hdr = [0u8; 2];
        match reader.read_exact(&mut hdr) {
            Ok(()) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(e) => return Err(format!("WS read header failed: {e}")),
        }
        let opcode = hdr[0] & 0x0f;
        let len7 = hdr[1] & 0x7f;
        let len: usize = match len7 {
            0..=125 => usize::from(len7),
            126 => {
                let mut b = [0u8; 2];
                reader
                    .read_exact(&mut b)
                    .map_err(|e| format!("WS len16: {e}"))?;
                usize::from(u16::from_be_bytes(b))
            }
            _ => {
                let mut b = [0u8; 8];
                reader
                    .read_exact(&mut b)
                    .map_err(|e| format!("WS len64: {e}"))?;
                usize::try_from(u64::from_be_bytes(b)).map_err(|_| "WS len overflow".to_owned())?
            }
        };
        let mut payload = vec![0u8; len];
        if len > 0 {
            reader
                .read_exact(&mut payload)
                .map_err(|e| format!("WS payload ({len}B): {e}"))?;
        }
        match opcode {
            OPCODE_BINARY => return Ok(payload),
            OPCODE_PING => {
                let _ = write_masked_pong(reader.get_mut(), &payload);
            }
            OPCODE_PONG => {}
            OPCODE_CLOSE => return Err("WS closed unexpectedly by server".to_owned()),
            other => return Err(format!("unexpected WS opcode {other:#x}")),
        }
    }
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
    let first_sample_a1 = pcm1
        .get(0..2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .unwrap_or(0);
    while Instant::now() < audio_deadline {
        let frame = read_ws_binary_frame(&mut audio_ws, Duration::from_secs(4))?;
        let (_, rate2, pcm2) = decode_audio_frame(&frame).ok_or("invalid relayed audio frame")?;
        assert_eq!(rate2, lego_legacy_core::sound::RATE);
        let sample = pcm2
            .get(0..2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .unwrap_or(0);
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

fn raw_http_call(
    addr: SocketAddr,
    method: &str,
    path: &str,
) -> Result<(u16, String, Vec<u8>), String> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))
        .map_err(|e| format!("connect {addr}{path}: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    )
    .map_err(|e| format!("write {method} {path}: {e}"))?;
    stream.flush().map_err(|e| e.to_string())?;
    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|e| format!("read {method} {path}: {e}"))?;
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| format!("missing header separator on {method} {path}"))?;
    let hdr_bytes = raw.get(..sep).ok_or("header slice out of range")?;
    let body = raw.get(sep + 4..).unwrap_or_default().to_vec();
    let hdr_str = String::from_utf8_lossy(hdr_bytes).into_owned();
    let status = hdr_str
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| format!("invalid HTTP status line: {hdr_str}"))?;
    Ok((status, hdr_str, body))
}
