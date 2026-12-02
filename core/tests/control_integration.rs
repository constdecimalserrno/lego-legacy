//! End-to-end loopback TCP, Unix domain socket, WebSocket, SSE, and subprocess
//! integration tests for the control plane and live spectator rig (`#472`).
//!
//! Kept out of `core/src/` unit tests (`PROG-005`) so `cargo test -p lego-legacy-core --lib`
//! stays purely in-memory and runs cleanly inside network-isolated sandboxes.

use lego_legacy_core::cli::{Cli, Trace};
use lego_legacy_core::clock::FlipCost;
use lego_legacy_core::control::bus::{
    AgentStatePatch, Command, ControlBus, ControlConfig, ExecMode, InputOwner,
};
use lego_legacy_core::control::host::{service_flip_boundary, ControlHost};
use lego_legacy_core::control::http::{HttpContext, HttpServer};
use lego_legacy_core::control::json::{parse_json, JsonValue};
use lego_legacy_core::control::observe::{render_frame_png, ObserveOptions};
use lego_legacy_core::control::spectator::WATCH_HTML;
use lego_legacy_core::control::timeline::Action;
use lego_legacy_core::control::ws::{
    decode_audio_frame, decode_binary_frame, decode_binary_frame_header, decode_xor_rle,
    websocket_accept_key, FRAME_FLAG_PNG_KEYFRAME, FRAME_FLAG_XOR_RLE_DELTA, OPCODE_BINARY,
    OPCODE_CLOSE, OPCODE_PING, OPCODE_PONG,
};
use lego_legacy_core::guest::GuestMem;
use lego_legacy_core::host::headless::Headless;
use lego_legacy_core::host::{FlipMeta, Frame, Host, Input};
use lego_legacy_core::machine::Machine;
use lego_legacy_core::png::decode_to_bgra;
use lego_legacy_core::route::Route;
use lego_legacy_core::runlog::RunLog;
use lego_legacy_core::stub;
use lego_legacy_core::testkit::spectator::{count_diff_pixels, crosshair_center, ControlRig};
use lego_legacy_core::title::{MouseMode, TitleGuide};
use lego_legacy_core::Title;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::thread;
use std::time::Duration;

static NEXT_SCRATCH_ID: AtomicU64 = AtomicU64::new(0);
static INIT_RUNS_ROOT: Once = Once::new();

/// Redirect `RunLog::create` and `ControlRig::in_process` scratch paths into
/// `CARGO_TARGET_TMPDIR` so tests never leave a `runs/` directory in the repo.
fn ensure_runs_root() {
    INIT_RUNS_ROOT.call_once(|| {
        let runs = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("control-integration-runs");
        std::env::set_var("LEGO_LEGACY_RUNS", runs);
    });
}

/// RAII scratch directory under `CARGO_TARGET_TMPDIR`, deleted automatically on drop.
struct ScratchDir(Option<PathBuf>);

impl ScratchDir {
    fn new(prefix: &str) -> Result<Self, String> {
        let id = NEXT_SCRATCH_ID.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("{prefix}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("create scratch dir {}: {e}", dir.display()))?;
        Ok(Self(Some(dir)))
    }

    fn path(&self) -> Result<&Path, String> {
        self.0
            .as_deref()
            .ok_or_else(|| "scratch dir ownership already transferred".to_owned())
    }

    fn into_owned_path(mut self) -> Result<PathBuf, String> {
        self.0
            .take()
            .ok_or_else(|| "scratch dir ownership already transferred".to_owned())
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// RAII cleanup guard for an existing `RunLog` directory.
struct RemoveDirOnDrop(PathBuf);

impl Drop for RemoveDirOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
struct RemoveFileOnDrop(PathBuf);

#[cfg(unix)]
impl Drop for RemoveFileOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Guard that force-closes the bus if a driver thread exits early or panics so
/// `Machine::run` never stays paused waiting for a dead client.
struct CloseOnDrop {
    bus: ControlBus,
    armed: bool,
}

impl CloseOnDrop {
    fn new(bus: ControlBus) -> Self {
        Self { bus, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        if self.armed || std::thread::panicking() {
            let _ = self.bus.dispatch(Command::Close { force: true });
        }
    }
}

/// Tiny multi-flip stub guest (presents `count` frames, mutating pixel 0 each flip
/// starting from `start_val`).
fn multi_flip_stub(count: u32, start_val: u32) -> Vec<u8> {
    let mut code = Vec::new();
    code.push(0xb9);
    code.extend_from_slice(&count.to_le_bytes()); // mov ecx, count
    code.push(0xb8);
    code.extend_from_slice(&start_val.to_le_bytes()); // mov eax, start_val
                                                      // loop:
    code.extend_from_slice(&[0xa3, 0x00, 0x00, 0x10, 0x00]); // mov [0x100000], eax
    code.extend_from_slice(&[0xcd, stub::INT_PRESENT]); // int 0x20
    code.push(0x40); // inc eax
    code.push(0x49); // dec ecx
    code.extend_from_slice(&[0x75, (-11i8) as u8]); // jnz loop
    code.extend_from_slice(&[0xcd, stub::INT_EXIT]); // int 0x21
    code
}

type HttpCallResponse = (u16, BTreeMap<String, String>, Vec<u8>);

/// Minimal zero-crate HTTP/1.1 test client over any `Read + Write` stream.
fn http_call<S: Read + Write>(
    mut stream: S,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Result<HttpCallResponse, String> {
    let mut req = format!("{method} {target} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    for (k, v) in headers {
        let _ = write!(req, "{k}: {v}\r\n");
    }
    if !body.is_empty() || method == "POST" {
        let _ = write!(req, "Content-Length: {}\r\n", body.len());
    }
    req.push_str("\r\n");
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("write request head {method} {target}: {e}"))?;
    if !body.is_empty() {
        stream
            .write_all(body)
            .map_err(|e| format!("write request body {method} {target}: {e}"))?;
    }
    stream
        .flush()
        .map_err(|e| format!("flush request {method} {target}: {e}"))?;

    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|e| format!("read response {method} {target}: {e}"))?;
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| format!("missing HTTP header separator for {method} {target}"))?;
    let head_bytes = raw
        .get(..split)
        .ok_or_else(|| format!("header slice out of bounds for {method} {target}"))?;
    let head = std::str::from_utf8(head_bytes)
        .map_err(|e| format!("non-UTF-8 HTTP headers for {method} {target}: {e}"))?;
    let mut lines = head.lines();
    let status_line = lines
        .next()
        .ok_or_else(|| format!("empty HTTP response for {method} {target}"))?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| format!("malformed status line `{status_line}` for {method} {target}"))?
        .parse()
        .map_err(|e| format!("invalid status code in `{status_line}`: {e}"))?;
    let mut resp_headers = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            resp_headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    let resp_body = raw
        .get(split + 4..)
        .ok_or_else(|| format!("body slice out of bounds for {method} {target}"))?
        .to_vec();
    Ok((status, resp_headers, resp_body))
}

fn tcp_call(
    addr: SocketAddr,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Result<HttpCallResponse, String> {
    let stream = TcpStream::connect(addr)
        .map_err(|e| format!("connect tcp {addr} ({method} {target}): {e}"))?;
    http_call(stream, method, target, headers, body)
}

fn parse_json_obj(bytes: &[u8], ctx: &str) -> Result<BTreeMap<String, JsonValue>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("{ctx}: non-UTF-8 JSON: {e}"))?;
    let val = parse_json(text).map_err(|e| format!("{ctx}: invalid JSON: {e}\n{text}"))?;
    val.as_object()
        .cloned()
        .ok_or_else(|| format!("{ctx}: expected JSON object, got {text}"))
}

fn json_field<'a>(
    obj: &'a BTreeMap<String, JsonValue>,
    key: &str,
    ctx: &str,
) -> Result<&'a JsonValue, String> {
    obj.get(key)
        .ok_or_else(|| format!("{ctx}: missing JSON field `{key}`"))
}

/// Read one unmasked server-to-client WebSocket frame from a `BufReader`.
fn read_server_ws_frame<R: Read>(r: &mut BufReader<R>) -> Result<(u8, Vec<u8>), String> {
    let mut h = [0u8; 2];
    r.read_exact(&mut h)
        .map_err(|e| format!("read ws header: {e}"))?;
    let opcode = h[0] & 0x0f;
    if (h[1] & 0x80) != 0 {
        return Err("server WS frames must be unmasked".to_owned());
    }
    let len7 = h[1] & 0x7f;
    let len: usize = match len7 {
        0..=125 => usize::from(len7),
        126 => {
            let mut b = [0u8; 2];
            r.read_exact(&mut b)
                .map_err(|e| format!("read ws 16-bit len: {e}"))?;
            usize::from(u16::from_be_bytes(b))
        }
        _ => {
            let mut b = [0u8; 8];
            r.read_exact(&mut b)
                .map_err(|e| format!("read ws 64-bit len: {e}"))?;
            usize::try_from(u64::from_be_bytes(b))
                .map_err(|e| format!("ws 64-bit len overflow: {e}"))?
        }
    };
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)
        .map_err(|e| format!("read ws payload ({len} bytes): {e}"))?;
    Ok((opcode, payload))
}

fn render_3x3_cursor_bgra(w: u32, h: u32, cx: i32, cy: i32) -> Vec<u8> {
    let mut bgra = vec![0x10u8; (w as usize) * (h as usize) * 4];
    for dy in -1..=1 {
        for dx in -1..=1 {
            let x = cx + dx;
            let y = cy + dy;
            if (0..w as i32).contains(&x) && (0..h as i32).contains(&y) {
                let i = ((y as u32 * w + x as u32) * 4) as usize;
                if let Some(dst) = bgra.get_mut(i..i + 4) {
                    dst.copy_from_slice(&[0, 255, 0, 255]);
                }
            }
        }
    }
    bgra
}

fn find_green_cursor_centroid(bgra: &[u8], w: u32, h: u32) -> Result<(i32, i32), String> {
    let (mut sx, mut sy, mut n) = (0i64, 0i64, 0i64);
    for (idx, px) in bgra.as_chunks::<4>().0.iter().enumerate() {
        let y = (idx as u32) / w;
        if y >= h {
            break;
        }
        let x = (idx as u32) % w;
        if let &[0, 255, 0, _] = px {
            sx += i64::from(x);
            sy += i64::from(y);
            n += 1;
        }
    }
    if n == 0 {
        return Err("green cursor pixels missing".to_owned());
    }
    Ok(((sx / n) as i32, (sy / n) as i32))
}

fn stub_rig(flips: u32, scratch: PathBuf) -> Result<ControlRig, String> {
    ensure_runs_root();
    let prog = multi_flip_stub(flips, 1);
    let config = ControlConfig {
        mode: ExecMode::Step,
        owner: InputOwner::Agent,
        step_uncapped: true,
        ..ControlConfig::default()
    };
    let data_root = Some(scratch.join("data-root"));
    ControlRig::in_process_with_runner(config, data_root, Some(scratch), move |control| {
        let mut control = control.with_deferred_pause(true);
        let obs_bus = control.bus();
        obs_bus.set_machine_attached(true);
        let run_result = (|| -> Result<(), String> {
            let mut machine =
                Machine::new(&Title::STUB, &mut control).map_err(|e| format!("machine: {e}"))?;
            machine.load_stub().map_err(|e| format!("load stub: {e}"))?;
            machine
                .arena
                .write(stub::ENTRY, &prog)
                .map_err(|e| format!("write stub: {e}"))?;
            let mut log = RunLog::create("spectator-stub-test", Trace::Off)
                .map_err(|e| format!("runlog: {e}"))?;
            let _log_cleanup = RemoveDirOnDrop(log.dir().to_path_buf());
            machine.set_flip_observer(Box::new(move |m, h| {
                service_flip_boundary(&obs_bus, m, h);
            }));
            let finish = machine.run(&mut control, &mut log, 200_000);
            let digest = machine.state_digest();
            control.mark_finished(&finish, &digest);
            Ok(())
        })();
        if let Err(e) = run_result {
            eprintln!("stub_rig runner failed: {e}");
        }
    })
}

#[cfg(unix)]
fn short_unix_socket_path() -> Result<PathBuf, String> {
    let id = NEXT_SCRATCH_ID.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let target_candidate =
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("u-{pid}-{id}.sock"));
    if target_candidate.as_os_str().as_encoded_bytes().len() < 100 {
        if let Some(parent) = target_candidate.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create unix socket dir {}: {e}", parent.display()))?;
        }
        return Ok(target_candidate);
    }
    let fallback = std::env::temp_dir().join(format!("ll-{pid}-{id}.sock"));
    let len = fallback.as_os_str().as_encoded_bytes().len();
    if len >= 100 {
        return Err(format!(
            "unix socket path exceeds 100-byte sun_path budget ({len} bytes): {}",
            fallback.display()
        ));
    }
    Ok(fallback)
}

#[test]
fn http_server_exercises_all_endpoints_auth_rewind_and_session_registry() -> Result<(), String> {
    ensure_runs_root();
    let scratch = ScratchDir::new("lego-http-test")?;
    let tmp_dir = scratch.path()?.to_path_buf();
    let profile_dir = tmp_dir.join("profile");
    std::fs::create_dir_all(&profile_dir).map_err(|e| format!("create profile dir: {e}"))?;
    std::fs::write(profile_dir.join("PROFILE.SAV"), b"save-bytes")
        .map_err(|e| format!("write PROFILE.SAV: {e}"))?;

    let mut control = ControlHost::new(
        Headless::new(),
        ControlConfig {
            mode: ExecMode::Step,
            owner: InputOwner::Agent,
            ..ControlConfig::default()
        },
    )
    .with_deferred_pause(true);
    let bus = control.bus();
    bus.set_machine_attached(true);

    let token = "test-secret-309";
    let ctx = Arc::new(HttpContext::new(bus.clone(), Some(token.to_owned())));
    let mut server = HttpServer::start("127.0.0.1:0", Arc::clone(&ctx))
        .map_err(|e| format!("http start: {e}"))?;
    let addr = server.addr();

    let client_bus = bus.clone();
    let tmp_dir_client = tmp_dir.clone();
    let profile_dir_client = profile_dir.clone();
    let client = thread::spawn(move || -> Result<(), String> {
        let mut guard = CloseOnDrop::new(client_bus.clone());
        let st = client_bus.wait_until_paused(Some(Duration::from_secs(5)));
        if !st.paused || st.flip != Some(0) {
            return Err(format!("expected paused at flip 0, got {st:?}"));
        }

        let auth = [("Authorization", "Bearer test-secret-309")];

        // 1. Auth enforcement: mutating POST without token returns 401.
        for ep in ["/api/step", "/api/snapshot", "/api/restore"] {
            let (code, _, _) = tcp_call(addr, "POST", ep, &[], b"{}")?;
            assert_eq!(code, 401, "POST {ep} requires bearer token");
        }

        // 2. GET /api/status, /api/fps, /api/meta, /api/controls, /api/goals
        let (code, _, body) = tcp_call(addr, "GET", "/api/status", &[], &[])?;
        assert_eq!(code, 200);
        let st_obj = parse_json_obj(&body, "GET /api/status")?;
        assert_eq!(
            json_field(&st_obj, "title", "status")?.as_str(),
            Some("stub")
        );
        assert_eq!(json_field(&st_obj, "flip", "status")?.as_u64(), Some(0));

        let (code, _, body) = tcp_call(addr, "GET", "/api/fps", &[], &[])?;
        assert_eq!(code, 200);
        let fps_text = std::str::from_utf8(&body).map_err(|e| format!("GET /api/fps utf8: {e}"))?;
        assert!(fps_text.contains("throughput_mips"));

        for ep in ["/api/meta", "/api/controls", "/api/goals"] {
            let (code, _, body) = tcp_call(addr, "GET", ep, &[], &[])?;
            assert_eq!(code, 200, "GET {ep}");
            let j = parse_json_obj(&body, ep)?;
            assert_eq!(json_field(&j, "ok", ep)?.as_bool(), Some(true));
        }

        // 3. GET /api/frame.png (grid + cursor + crop) & /api/frame.json
        let (code, hdrs, body) = tcp_call(
            addr,
            "GET",
            "/api/frame.png?grid=1&cursor=1&crop=0,0,4,4",
            &[],
            &[],
        )?;
        assert_eq!(code, 200);
        assert_eq!(body.get(..8), Some(&b"\x89PNG\r\n\x1a\n"[..]));
        assert_eq!(hdrs.get("x-flip").map(String::as_str), Some("0"));
        assert!(hdrs.contains_key("x-cursor"));
        assert!(hdrs.contains_key("x-frame-hash"));
        assert!(hdrs.contains_key("x-diff-pct"));

        let (code, _, body) = tcp_call(addr, "GET", "/api/frame.json?grid=4x4", &[], &[])?;
        assert_eq!(code, 200);
        let fj = parse_json_obj(&body, "GET /api/frame.json")?;
        assert_eq!(json_field(&fj, "flip", "frame.json")?.as_u64(), Some(0));

        // 4. Read-only /api/mem, /api/mem/map, /api/mem/search, /api/cpu, /api/win32, /api/files
        let (code, _, body) = tcp_call(
            addr,
            "GET",
            "/api/mem?addr=0x00100000&len=4&fmt=u32",
            &[],
            &[],
        )?;
        assert_eq!(code, 200);
        let mj = parse_json_obj(&body, "GET /api/mem")?;
        let values = json_field(&mj, "values", "mem")?
            .as_array()
            .ok_or_else(|| "mem.values not array".to_owned())?;
        assert_eq!(values.first().and_then(JsonValue::as_u64), Some(0));

        let (code, _, body) = tcp_call(addr, "GET", "/api/mem/map", &[], &[])?;
        assert_eq!(code, 200);
        let map_text =
            std::str::from_utf8(&body).map_err(|e| format!("GET /api/mem/map utf8: {e}"))?;
        assert!(map_text.contains("\"heap\""));

        let (code, _, body) = tcp_call(
            addr,
            "POST",
            "/api/mem/search",
            &[],
            br#"{"ascii":"CAFE","start":"0x00100100","end":"0x00100200"}"#,
        )?;
        assert_eq!(code, 200);
        let sj = parse_json_obj(&body, "POST /api/mem/search")?;
        assert_eq!(json_field(&sj, "count", "mem/search")?.as_u64(), Some(1));

        let (code, _, body) = tcp_call(addr, "GET", "/api/cpu", &[], &[])?;
        assert_eq!(code, 200);
        let cj = parse_json_obj(&body, "GET /api/cpu")?;
        assert!(json_field(&cj, "x87", "cpu")?.as_object().is_some());
        assert!(json_field(&cj, "state_digest", "cpu")?.as_str().is_some());

        let (code, _, body) = tcp_call(addr, "GET", "/api/win32", &[], &[])?;
        assert_eq!(code, 200);
        let win32_text =
            std::str::from_utf8(&body).map_err(|e| format!("GET /api/win32 utf8: {e}"))?;
        assert!(win32_text.contains("\"ddraw\""));

        let (code, _, body) = tcp_call(addr, "GET", "/api/files?root=profile&path=", &[], &[])?;
        assert_eq!(code, 200);
        let files_text =
            std::str::from_utf8(&body).map_err(|e| format!("GET /api/files utf8: {e}"))?;
        assert!(files_text.contains("PROFILE.SAV"));

        let (code, hdrs, body) = tcp_call(
            addr,
            "GET",
            "/api/files/read?root=profile&path=PROFILE.SAV",
            &[],
            &[],
        )?;
        assert_eq!(code, 200);
        assert_eq!(body, b"save-bytes");
        assert!(hdrs.contains_key("x-sha256"));

        // 5. GET/POST /api/agent-state
        let (code, _, _) = tcp_call(
            addr,
            "POST",
            "/api/agent-state",
            &auth,
            br#"{"goal":"verify http","thought":"paused at flip 0"}"#,
        )?;
        assert_eq!(code, 200);
        let (code, _, body) = tcp_call(addr, "GET", "/api/agent-state", &[], &[])?;
        assert_eq!(code, 200);
        let agent_text =
            std::str::from_utf8(&body).map_err(|e| format!("GET /api/agent-state utf8: {e}"))?;
        assert!(agent_text.contains("verify http"));

        // 6. POST /api/act with observe_after (include_png: true) -> advances to flip 3
        //    (move @ 0, default 1-flip settle -> down @ 1, up @ 2).
        let (code, _, body) = tcp_call(
            addr,
            "POST",
            "/api/act",
            &auth,
            br#"{"action":"click","x":12,"y":14,"hold_flips":1,"observe_after":{"grid":true,"cursor":true,"include_png":true}}"#,
        )?;
        assert_eq!(code, 200);
        let aj = parse_json_obj(&body, "POST /api/act")?;
        assert_eq!(json_field(&aj, "ok", "act")?.as_bool(), Some(true));
        let obs = json_field(&aj, "observe_after", "act")?
            .as_object()
            .ok_or_else(|| "act.observe_after not object".to_owned())?;
        assert!(json_field(obs, "png_base64", "observe_after")?
            .as_str()
            .is_some_and(|s| !s.is_empty()));

        // 7. POST /api/bookmark at flip 3
        let (code, _, body) = tcp_call(addr, "POST", "/api/bookmark", &auth, br#"{"name":"at3"}"#)?;
        assert_eq!(code, 200);
        let bmj = parse_json_obj(&body, "POST /api/bookmark")?;
        let bm_flip = json_field(&bmj, "flip", "bookmark")?
            .as_u64()
            .ok_or_else(|| "bookmark.flip not u64".to_owned())?;
        let bm_digest = json_field(&bmj, "digest", "bookmark")?
            .as_str()
            .ok_or_else(|| "bookmark.digest not string".to_owned())?
            .to_owned();
        assert_eq!(bm_flip, 3);

        // 8. POST /api/pipe (raw route with explicit `+N` offsets) + POST /api/wait -> advance to flip 6
        let (code, _, _) = tcp_call(
            addr,
            "POST",
            "/api/pipe",
            &[
                ("Authorization", "Bearer test-secret-309"),
                ("Content-Type", "text/plain"),
            ],
            b"#lego-legacy-route 1\nflip +0 key Space down\nflip +1 key Space up\n",
        )?;
        assert_eq!(code, 200);

        let (code, _, _) = tcp_call(addr, "POST", "/api/wait", &auth, br#"{"flips":1}"#)?;
        assert_eq!(code, 200);

        let (code, _, body) = tcp_call(addr, "GET", "/api/route", &[], &[])?;
        assert_eq!(code, 200);
        let route_text =
            std::str::from_utf8(&body).map_err(|e| format!("GET /api/route utf8: {e}"))?;
        assert!(route_text.starts_with("#lego-legacy-route 1"));

        // 9. POST /api/rewind back to "at3" -> verifies instant LLSNAP v2 + exact digest_match == true!
        let (code, _, body) = tcp_call(addr, "POST", "/api/rewind", &auth, br#"{"name":"at3"}"#)?;
        assert_eq!(code, 200);
        let rwj = parse_json_obj(&body, "POST /api/rewind")?;
        assert_eq!(json_field(&rwj, "flip", "rewind")?.as_u64(), Some(3));
        assert_eq!(
            json_field(&rwj, "digest", "rewind")?.as_str(),
            Some(bm_digest.as_str())
        );
        assert_eq!(
            json_field(&rwj, "digest_match", "rewind")?.as_bool(),
            Some(true)
        );
        assert_eq!(
            json_field(&rwj, "mode", "rewind")?.as_str(),
            Some("llsnap_v2")
        );

        // 9b. POST /api/snapshot (slot + file), GET /api/snapshot, mutate profile + advance,
        // then POST /api/restore (slot AND file) and verify bit-exact rollback.
        let snap_file = tmp_dir_client.join("slot.snapshot");
        let snap_req = format!(
            "{{\"name\":\"slot2\",\"path\":\"{}\"}}",
            snap_file.display().to_string().replace('\\', "\\\\")
        );
        let (code, _, body) = tcp_call(addr, "POST", "/api/snapshot", &auth, snap_req.as_bytes())?;
        assert_eq!(code, 200);
        let spj = parse_json_obj(&body, "POST /api/snapshot")?;
        assert_eq!(json_field(&spj, "flip", "snapshot")?.as_u64(), Some(3));
        assert_eq!(
            json_field(&spj, "digest", "snapshot")?.as_str(),
            Some(bm_digest.as_str())
        );
        assert!(snap_file.is_file());

        let (code, _, body) = tcp_call(addr, "GET", "/api/snapshot", &[], &[])?;
        assert_eq!(code, 200);
        let snap_list =
            std::str::from_utf8(&body).map_err(|e| format!("GET /api/snapshot utf8: {e}"))?;
        assert!(snap_list.contains("\"slot2\""));

        std::fs::write(profile_dir_client.join("PROFILE.SAV"), b"mutated")
            .map_err(|e| format!("mutate PROFILE.SAV: {e}"))?;
        let (code, _, _) = tcp_call(addr, "POST", "/api/step", &auth, br#"{"flips":2}"#)?;
        assert_eq!(code, 200);

        let (code, _, body) =
            tcp_call(addr, "POST", "/api/restore", &auth, br#"{"name":"slot2"}"#)?;
        assert_eq!(code, 200);
        let rsj = parse_json_obj(&body, "POST /api/restore slot")?;
        assert_eq!(json_field(&rsj, "flip", "restore slot")?.as_u64(), Some(3));
        assert_eq!(
            json_field(&rsj, "digest", "restore slot")?.as_str(),
            Some(bm_digest.as_str())
        );
        assert_eq!(
            json_field(&rsj, "digest_match", "restore slot")?.as_bool(),
            Some(true)
        );
        let restored_save = std::fs::read(profile_dir_client.join("PROFILE.SAV"))
            .map_err(|e| format!("read restored PROFILE.SAV: {e}"))?;
        assert_eq!(restored_save, b"save-bytes");

        // Also verify disk file restore via `path`.
        let (code, _, _) = tcp_call(addr, "POST", "/api/step", &auth, br#"{"flips":1}"#)?;
        assert_eq!(code, 200);
        let restore_req = format!(
            "{{\"path\":\"{}\"}}",
            snap_file.display().to_string().replace('\\', "\\\\")
        );
        let (code, _, body) =
            tcp_call(addr, "POST", "/api/restore", &auth, restore_req.as_bytes())?;
        assert_eq!(code, 200);
        let rpj = parse_json_obj(&body, "POST /api/restore path")?;
        assert_eq!(json_field(&rpj, "flip", "restore path")?.as_u64(), Some(3));
        assert_eq!(
            json_field(&rpj, "digest", "restore path")?.as_str(),
            Some(bm_digest.as_str())
        );

        // 10. Switch to Live mode via /api/mode to finish the run cleanly.
        let (code, _, _) = tcp_call(addr, "POST", "/api/mode", &auth, br#"{"mode":"live"}"#)?;
        assert_eq!(code, 200);
        guard.disarm();
        Ok(())
    });

    // Drive machine with outer Tier-1 rewind loop.
    let mut initial_route: Option<Route> = None;
    let prog = multi_flip_stub(8, 0);
    let mut log =
        RunLog::create("http-e2e-stub", Trace::Off).map_err(|e| format!("runlog: {e}"))?;
    let _log_cleanup = RemoveDirOnDrop(log.dir().to_path_buf());
    loop {
        let mut machine =
            Machine::new(&Title::STUB, &mut control).map_err(|e| format!("machine: {e}"))?;
        machine.load_stub().map_err(|e| format!("load stub: {e}"))?;
        machine
            .arena
            .write(stub::ENTRY, &prog)
            .map_err(|e| format!("write stub: {e}"))?;
        machine
            .arena
            .write(0x0010_0120, b"CAFE")
            .map_err(|e| format!("write CAFE: {e}"))?;
        machine.tree.set_profile(profile_dir.clone());
        machine.recording = Some(Route::new());
        if let Some(route) = initial_route.take() {
            machine.route = Some(route);
        }
        let obs_bus = bus.clone();
        machine.set_flip_observer(Box::new(move |m, h| {
            service_flip_boundary(&obs_bus, m, h);
        }));
        let finish = machine.run(&mut control, &mut log, 200_000);
        if let Some((_name, bm)) = bus.take_pending_rewind() {
            control.reset_for_rewind();
            initial_route = Some(
                Route::parse(&bm.route_text).map_err(|e| format!("parse bookmark route: {e}"))?,
            );
            continue;
        }
        let digest = machine.state_digest();
        control.mark_finished(&finish, &digest);
        break;
    }

    let client_res = client
        .join()
        .map_err(|_| "http e2e client thread panicked".to_owned())?;
    server.stop();
    client_res
}

#[test]
fn polling_all_readonly_endpoints_preserves_bit_exact_determinism() -> Result<(), String> {
    ensure_runs_root();
    // 1. Baseline unpolled run on pure Headless.
    let prog = multi_flip_stub(6, 0);
    let mut base_host = Headless::new();
    let mut base_machine =
        Machine::new(&Title::STUB, &mut base_host).map_err(|e| format!("base machine: {e}"))?;
    base_machine
        .load_stub()
        .map_err(|e| format!("base load stub: {e}"))?;
    base_machine
        .arena
        .write(stub::ENTRY, &prog)
        .map_err(|e| format!("base write stub: {e}"))?;
    let mut base_log =
        RunLog::create("http-det-base", Trace::Off).map_err(|e| format!("base log: {e}"))?;
    let _base_log_cleanup = RemoveDirOnDrop(base_log.dir().to_path_buf());
    let base_finish = base_machine.run(&mut base_host, &mut base_log, 200_000);
    let base_digest = base_machine.state_digest();

    // 2. Polled run hammering /api/mem, /api/cpu, /api/win32, /api/files, /api/frame.png at every flip.
    let mut control = ControlHost::new(
        Headless::new(),
        ControlConfig {
            mode: ExecMode::Step,
            owner: InputOwner::Agent,
            ..ControlConfig::default()
        },
    )
    .with_deferred_pause(true);
    let bus = control.bus();
    bus.set_machine_attached(true);
    let ctx = Arc::new(HttpContext::new(bus.clone(), None));
    let mut server =
        HttpServer::start("127.0.0.1:0", ctx).map_err(|e| format!("http start: {e}"))?;
    let addr = server.addr();

    let poller_bus = bus.clone();
    let poller = thread::spawn(move || -> Result<(), String> {
        let mut guard = CloseOnDrop::new(poller_bus.clone());
        for expected_flip in 0..6u64 {
            let st = poller_bus.wait_until_paused(Some(Duration::from_secs(5)));
            assert_eq!(st.flip, Some(expected_flip));
            for ep in [
                "/api/mem?addr=0x00100000&len=16&fmt=hex",
                "/api/mem/map",
                "/api/cpu",
                "/api/win32",
                "/api/files?root=disc&path=",
                "/api/frame.png?grid=1&cursor=1",
                "/api/frame.json?grid=8x6",
                "/api/route",
            ] {
                let (code, _, _) = tcp_call(addr, "GET", ep, &[], &[])?;
                assert_eq!(code, 200, "flip {expected_flip} GET {ep}");
            }
            let (code, _, _) = tcp_call(addr, "POST", "/api/step", &[], br#"{"flips":1}"#)?;
            assert_eq!(code, 200);
        }
        guard.disarm();
        Ok(())
    });

    let mut polled_machine =
        Machine::new(&Title::STUB, &mut control).map_err(|e| format!("polled machine: {e}"))?;
    polled_machine
        .load_stub()
        .map_err(|e| format!("polled load stub: {e}"))?;
    polled_machine
        .arena
        .write(stub::ENTRY, &prog)
        .map_err(|e| format!("polled write stub: {e}"))?;
    polled_machine.recording = Some(Route::new());
    let obs_bus = bus.clone();
    polled_machine.set_flip_observer(Box::new(move |m, h| {
        service_flip_boundary(&obs_bus, m, h);
    }));
    let mut polled_log =
        RunLog::create("http-det-polled", Trace::Off).map_err(|e| format!("polled log: {e}"))?;
    let _polled_log_cleanup = RemoveDirOnDrop(polled_log.dir().to_path_buf());
    let polled_finish = polled_machine.run(&mut control, &mut polled_log, 200_000);
    let polled_digest = polled_machine.state_digest();
    control.mark_finished(&polled_finish, &polled_digest);
    let poller_res = poller
        .join()
        .map_err(|_| "poller thread panicked".to_owned())?;
    server.stop();
    poller_res?;

    assert_eq!(polled_finish, base_finish);
    assert_eq!(polled_digest, base_digest);
    Ok(())
}

#[cfg(unix)]
#[test]
fn unix_socket_serves_same_http_handler_and_cleans_up_socket() -> Result<(), String> {
    use lego_legacy_core::control::unix::UnixServer;
    use std::os::unix::net::UnixStream;

    let sock_path = short_unix_socket_path()?;
    let _sock_guard = RemoveFileOnDrop(sock_path.clone());

    let bus = ControlBus::new(ControlConfig::default());
    let ctx = Arc::new(HttpContext::new(bus, None));
    {
        let _server = UnixServer::start(sock_path.clone(), ctx)
            .map_err(|e| format!("unix server start {}: {e}", sock_path.display()))?;
        let stream = UnixStream::connect(&sock_path)
            .map_err(|e| format!("connect unix {}: {e}", sock_path.display()))?;
        let (code, _, body) = http_call(stream, "GET", "/api/status", &[], &[])?;
        assert_eq!(code, 200);
        let j = parse_json_obj(&body, "unix GET /api/status")?;
        assert_eq!(
            json_field(&j, "title", "unix status")?.as_str(),
            Some("stub")
        );
    }
    assert!(!sock_path.exists(), "unix socket cleaned up on drop");
    Ok(())
}

#[test]
fn run_digested_with_stub_and_control_http_runs_cleanly() -> Result<(), String> {
    ensure_runs_root();
    let cli = Cli::parse([
        "--headless",
        "--stub",
        "--control",
        "127.0.0.1:0",
        "--control-mode",
        "live",
        "--no-session-registry",
    ])
    .map_err(|e| format!("parse cli: {e}"))?;
    let mut host = Headless::new();
    let (finish, log, digest) =
        lego_legacy_core::run::run_digested(&Title::STUB, &cli, &mut host, 100_000)
            .map_err(|e| format!("run_digested: {e}"))?;
    let _log_cleanup = RemoveDirOnDrop(log.dir().to_path_buf());
    assert_eq!(finish.flips, 1);
    assert!(!digest.is_empty());
    Ok(())
}

#[test]
fn live_watch_html_sse_events_ws_stream_and_mjpeg_preserve_guest_determinism() -> Result<(), String>
{
    ensure_runs_root();
    // 1. Baseline unattached run on pure Headless.
    let prog = multi_flip_stub(5, 0);
    let mut base_host = Headless::new();
    let mut base_machine =
        Machine::new(&Title::STUB, &mut base_host).map_err(|e| format!("base machine: {e}"))?;
    base_machine
        .load_stub()
        .map_err(|e| format!("base load stub: {e}"))?;
    base_machine
        .arena
        .write(stub::ENTRY, &prog)
        .map_err(|e| format!("base write stub: {e}"))?;
    let mut base_log =
        RunLog::create("spectator-det-base", Trace::Off).map_err(|e| format!("base log: {e}"))?;
    let _base_log_cleanup = RemoveDirOnDrop(base_log.dir().to_path_buf());
    let base_finish = base_machine.run(&mut base_host, &mut base_log, 200_000);
    let base_digest = base_machine.state_digest();

    // 2. Live control run with default SpectatorRoutes attached by HttpContext::new.
    let mut control = ControlHost::new(
        Headless::new(),
        ControlConfig {
            mode: ExecMode::Step,
            owner: InputOwner::Agent,
            ..ControlConfig::default()
        },
    )
    .with_deferred_pause(true);
    let bus = control.bus();
    bus.set_machine_attached(true);
    let ctx = Arc::new(HttpContext::new(bus.clone(), None));
    let mut server =
        HttpServer::start("127.0.0.1:0", ctx).map_err(|e| format!("http start: {e}"))?;
    let addr = server.addr();

    let client_bus = bus.clone();
    let client = thread::spawn(move || -> Result<(), String> {
        let mut guard = CloseOnDrop::new(client_bus.clone());
        let st = client_bus.wait_until_paused(Some(Duration::from_secs(5)));
        if !st.paused || st.flip != Some(0) {
            return Err(format!("expected pause at flip 0, got {st:?}"));
        }

        // A. GET /watch and GET / return 200 text/html with embedded canvas & controls.
        for path in ["/", "/watch"] {
            let mut s = TcpStream::connect(addr).map_err(|e| format!("connect {path}: {e}"))?;
            write!(
                s,
                "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
            )
            .map_err(|e| format!("write GET {path}: {e}"))?;
            let mut resp = String::new();
            s.read_to_string(&mut resp)
                .map_err(|e| format!("read GET {path}: {e}"))?;
            assert!(resp.starts_with("HTTP/1.1 200 OK\r\n"), "{path}");
            assert!(resp.contains("Content-Type: text/html; charset=utf-8"));
            assert!(resp.contains("<canvas"));
            assert!(resp.contains("/api/stream"));
            assert!(resp.contains("/api/events"));
            assert!(resp.contains("cursorVisible"));
        }

        // B. GET /api/events streams valid SSE JSON and pushes agent_state updates immediately.
        let _ = client_bus.dispatch(Command::SetAgentState(AgentStatePatch {
            goal: Some("Beat the stub".to_owned()),
            thought: Some("Checking spectator SSE".to_owned()),
            ..AgentStatePatch::default()
        }));
        let mut sse_sock = TcpStream::connect(addr).map_err(|e| format!("connect SSE: {e}"))?;
        sse_sock
            .set_read_timeout(Some(Duration::from_secs(5)))
            .map_err(|e| format!("SSE timeout: {e}"))?;
        write!(
            sse_sock,
            "GET /api/events HTTP/1.1\r\nHost: localhost\r\nAccept: text/event-stream\r\n\r\n"
        )
        .map_err(|e| format!("write SSE request: {e}"))?;
        let mut sse_reader = BufReader::new(sse_sock);
        let mut sse_head = String::new();
        loop {
            let mut line = String::new();
            sse_reader
                .read_line(&mut line)
                .map_err(|e| format!("read SSE header: {e}"))?;
            sse_head.push_str(&line);
            if line == "\r\n" || line == "\n" {
                break;
            }
        }
        assert!(sse_head.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(sse_head.contains("text/event-stream"));

        let mut event_line = String::new();
        let data_line;
        loop {
            let mut line = String::new();
            sse_reader
                .read_line(&mut line)
                .map_err(|e| format!("read SSE body: {e}"))?;
            if line.starts_with("event:") {
                event_line = line;
            } else if line.starts_with("data:") {
                data_line = line;
                break;
            }
        }
        assert_eq!(event_line.trim(), "event: state");
        let json_str = data_line
            .trim()
            .strip_prefix("data:")
            .ok_or_else(|| format!("missing data: prefix in `{data_line}`"))?
            .trim();
        let obj = parse_json_obj(json_str.as_bytes(), "SSE data")?;
        let status_obj = json_field(&obj, "status", "SSE")?
            .as_object()
            .ok_or_else(|| "SSE status not object".to_owned())?;
        assert_eq!(
            json_field(status_obj, "flip", "SSE status")?.as_u64(),
            Some(0)
        );
        let agent_obj = json_field(&obj, "agent_state", "SSE")?
            .as_object()
            .ok_or_else(|| "SSE agent_state not object".to_owned())?;
        assert_eq!(
            json_field(agent_obj, "goal", "SSE agent_state")?.as_str(),
            Some("Beat the stub")
        );
        let telemetry_obj = json_field(&obj, "telemetry", "SSE")?
            .as_object()
            .ok_or_else(|| "SSE telemetry not object".to_owned())?;
        assert!(telemetry_obj.contains_key("throughput_mips"));
        drop(sse_reader);

        // C. GET /api/stream WebSocket upgrade delivers keyframe PNG (flip 0)
        //    followed by XOR+RLE delta frame (flip 1) that reconstructs bit-identically!
        let mut ws_sock = TcpStream::connect(addr).map_err(|e| format!("connect WS: {e}"))?;
        ws_sock
            .set_read_timeout(Some(Duration::from_secs(5)))
            .map_err(|e| format!("WS timeout: {e}"))?;
        let key = "dGhlIHNhbXBsZSBub25jZQ==";
        write!(
            ws_sock,
            "GET /api/stream?fps=60 HTTP/1.1\r\n\
             Host: localhost\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {key}\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        )
        .map_err(|e| format!("write WS upgrade: {e}"))?;
        let mut ws_reader = BufReader::new(ws_sock);
        let mut ws_head = String::new();
        loop {
            let mut line = String::new();
            ws_reader
                .read_line(&mut line)
                .map_err(|e| format!("read WS header: {e}"))?;
            ws_head.push_str(&line);
            if line == "\r\n" || line == "\n" {
                break;
            }
        }
        assert!(ws_head.starts_with("HTTP/1.1 101 Switching Protocols\r\n"));
        let expected_accept = websocket_accept_key(key);
        assert!(ws_head.contains(&format!("Sec-WebSocket-Accept: {expected_accept}\r\n")));

        let snap0 = client_bus
            .latest_frame()
            .ok_or_else(|| "missing flip 0 frame".to_owned())?;
        let (op0, frame0) = read_server_ws_frame(&mut ws_reader)?;
        assert_eq!(op0, OPCODE_BINARY);
        let (flags0, flip0, w0, h0, payload0) = decode_binary_frame_header(&frame0)
            .ok_or_else(|| "invalid WS binary header 0".to_owned())?;
        assert_eq!(flags0, FRAME_FLAG_PNG_KEYFRAME);
        assert_eq!(flip0, 0);
        assert_eq!((u32::from(w0), u32::from(h0)), (snap0.width, snap0.height));
        assert_eq!(payload0.get(..8), Some(&b"\x89PNG\r\n\x1a\n"[..]));

        // Step 1 flip -> pixel 0 mutates -> expect XOR+RLE delta frame for flip 1.
        let step_resp =
            client_bus.dispatch_sync(Command::Step { flips: 1 }, Some(Duration::from_secs(5)));
        assert!(step_resp.ok);
        assert_eq!(step_resp.status.flip, Some(1));
        let snap1 = client_bus
            .latest_frame()
            .ok_or_else(|| "missing flip 1 frame".to_owned())?;

        let (op1, frame1) = read_server_ws_frame(&mut ws_reader)?;
        assert_eq!(op1, OPCODE_BINARY);
        let (flags1, flip1, w1, h1, payload1) = decode_binary_frame_header(&frame1)
            .ok_or_else(|| "invalid WS binary header 1".to_owned())?;
        assert_eq!(flags1, FRAME_FLAG_XOR_RLE_DELTA);
        assert_eq!(flip1, 1);
        assert_eq!((u32::from(w1), u32::from(h1)), (snap1.width, snap1.height));
        let reconstructed =
            decode_xor_rle(&snap0.bgra, payload1).map_err(|e| format!("decode delta: {e}"))?;
        assert_eq!(reconstructed, *snap1.bgra);

        // Verify WebSocket Ping -> Pong round-trip while connected.
        let ws_inner = ws_reader.get_mut();
        let ping_mask = [0x12u8, 0x34, 0x56, 0x78];
        let mut ping_frame = vec![0x80 | OPCODE_PING, 0x80 | 2];
        ping_frame.extend_from_slice(&ping_mask);
        ping_frame.push(b'o' ^ ping_mask[0]);
        ping_frame.push(b'k' ^ ping_mask[1]);
        ws_inner
            .write_all(&ping_frame)
            .map_err(|e| format!("write WS ping: {e}"))?;
        ws_inner
            .flush()
            .map_err(|e| format!("flush WS ping: {e}"))?;
        let (pong_op, pong_payload) = read_server_ws_frame(&mut ws_reader)?;
        assert_eq!(pong_op, OPCODE_PONG);
        assert_eq!(pong_payload, b"ok");

        // Send masked Close frame so server tears down the WS loop cleanly.
        let ws_inner = ws_reader.get_mut();
        ws_inner
            .write_all(&[0x80 | OPCODE_CLOSE, 0x80, 0x11, 0x22, 0x33, 0x44])
            .map_err(|e| format!("write WS close: {e}"))?;
        let _ = ws_inner.flush();
        drop(ws_reader);

        // D. GET /api/stream without Upgrade returns multipart/x-mixed-replace PNG fallback.
        let mut mj_sock = TcpStream::connect(addr).map_err(|e| format!("connect MJPEG: {e}"))?;
        mj_sock
            .set_read_timeout(Some(Duration::from_secs(5)))
            .map_err(|e| format!("MJPEG timeout: {e}"))?;
        write!(
            mj_sock,
            "GET /api/stream HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
        )
        .map_err(|e| format!("write MJPEG request: {e}"))?;
        let mut mj_reader = BufReader::new(mj_sock);
        let mut mj_head = String::new();
        loop {
            let mut line = String::new();
            mj_reader
                .read_line(&mut line)
                .map_err(|e| format!("read MJPEG header: {e}"))?;
            mj_head.push_str(&line);
            if line == "\r\n" || line == "\n" {
                break;
            }
        }
        assert!(mj_head.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(mj_head.contains("multipart/x-mixed-replace; boundary=frame"));
        let mut boundary = String::new();
        mj_reader
            .read_line(&mut boundary)
            .map_err(|e| format!("read MJPEG boundary: {e}"))?;
        assert_eq!(boundary.trim(), "--frame");
        let mut part_len = 0usize;
        loop {
            let mut line = String::new();
            mj_reader
                .read_line(&mut line)
                .map_err(|e| format!("read MJPEG part header: {e}"))?;
            if let Some(v) = line.strip_prefix("Content-Length:") {
                part_len = v
                    .trim()
                    .parse()
                    .map_err(|e| format!("parse MJPEG Content-Length `{v}`: {e}"))?;
            }
            if line == "\r\n" || line == "\n" {
                break;
            }
        }
        assert!(part_len > 8);
        let mut png_part = vec![0u8; part_len];
        mj_reader
            .read_exact(&mut png_part)
            .map_err(|e| format!("read MJPEG PNG part: {e}"))?;
        assert_eq!(png_part.get(..8), Some(&b"\x89PNG\r\n\x1a\n"[..]));
        drop(mj_reader);

        // Switch to Live mode so the stub finishes cleanly.
        let _ = client_bus.dispatch(Command::SetMode {
            mode: ExecMode::Live,
            step_uncapped: None,
            pace_route: None,
        });
        guard.disarm();
        Ok(())
    });

    let mut machine =
        Machine::new(&Title::STUB, &mut control).map_err(|e| format!("live machine: {e}"))?;
    machine
        .load_stub()
        .map_err(|e| format!("live load stub: {e}"))?;
    machine
        .arena
        .write(stub::ENTRY, &prog)
        .map_err(|e| format!("live write stub: {e}"))?;
    machine.recording = Some(Route::new());
    let obs_bus = bus.clone();
    machine.set_flip_observer(Box::new(move |m, h| {
        service_flip_boundary(&obs_bus, m, h);
    }));
    let mut log =
        RunLog::create("spectator-det-live", Trace::Off).map_err(|e| format!("live log: {e}"))?;
    let _log_cleanup = RemoveDirOnDrop(log.dir().to_path_buf());
    let finish = machine.run(&mut control, &mut log, 200_000);
    let digest = machine.state_digest();
    control.mark_finished(&finish, &digest);

    let client_res = client
        .join()
        .map_err(|_| "spectator determinism client panicked".to_owned())?;
    server.stop();
    client_res?;

    // Bit-exact guest determinism: watching over /watch, /api/events, /api/stream (WS + MJPEG)
    // must not change a single cycle, flip, or byte of guest state!
    assert_eq!(finish, base_finish);
    assert_eq!(digest, base_digest);
    Ok(())
}

#[test]
fn head_watch_routes_return_200_with_content_length_and_empty_body() -> Result<(), String> {
    let bus = ControlBus::new(ControlConfig::default());
    let ctx = Arc::new(HttpContext::new(bus, None));
    let mut server =
        HttpServer::start("127.0.0.1:0", ctx).map_err(|e| format!("http start: {e}"))?;
    let addr = server.addr();
    let expected_cl = format!("Content-Length: {}\r\n", WATCH_HTML.len());

    for path in ["/", "/watch", "/watch/"] {
        let mut s = TcpStream::connect(addr).map_err(|e| format!("connect HEAD {path}: {e}"))?;
        s.set_read_timeout(Some(Duration::from_secs(5)))
            .map_err(|e| format!("HEAD {path} timeout: {e}"))?;
        write!(
            s,
            "HEAD {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
        )
        .map_err(|e| format!("write HEAD {path}: {e}"))?;
        let mut resp = Vec::new();
        s.read_to_end(&mut resp)
            .map_err(|e| format!("read HEAD {path}: {e}"))?;
        let text = String::from_utf8(resp).map_err(|e| format!("HEAD {path} non-UTF-8: {e}"))?;
        let (head, body) = text
            .split_once("\r\n\r\n")
            .ok_or_else(|| format!("HEAD {path}: missing header terminator"))?;
        assert!(
            head.starts_with("HTTP/1.1 200 OK\r\n"),
            "HEAD {path}: {head}"
        );
        assert!(
            head.contains("Content-Type: text/html; charset=utf-8\r\n"),
            "HEAD {path}: {head}"
        );
        assert!(
            format!("{head}\r\n").contains(&expected_cl),
            "HEAD {path}: expected `{expected_cl}` in {head}"
        );
        assert!(
            body.is_empty(),
            "HEAD {path} must return an empty body, got {} bytes",
            body.len()
        );
    }

    server.stop();
    Ok(())
}

#[test]
fn ws_stream_frame_locked_pointer_matches_rendered_centroid_for_relative_modes(
) -> Result<(), String> {
    const W: u32 = 320;
    const H: u32 = 240;

    fn wire_png_to_bgra(png: &[u8]) -> Result<Vec<u8>, String> {
        let (pw, ph, bgra) = decode_to_bgra(png)?;
        if (pw, ph) != (W, H) {
            return Err(format!("decoded PNG dims {pw}x{ph} != {W}x{H}"));
        }
        Ok(bgra)
    }

    const SOFT_REL: Title = Title {
        name: "WS SoftwareRelative",
        guide: TitleGuide {
            resolution: (W, H),
            mouse_mode: MouseMode::SoftwareRelative {
                virtual_span: (W, H),
                start_pos: (160, 120),
            },
            ..TitleGuide::EMPTY
        },
        ..Title::STUB
    };
    const REL_STEER: Title = Title {
        name: "WS RelativeSteered",
        guide: TitleGuide {
            resolution: (W, H),
            mouse_mode: MouseMode::RelativeSteered {
                virtual_span: (640, 640),
                recenter: (160, 120),
                start_corner: (0, 240),
            },
            ..TitleGuide::EMPTY
        },
        ..Title::STUB
    };

    for (title, recenter_every_flip, scale) in [
        (&SOFT_REL, false, (1.0f64, 1.0f64)),
        (&REL_STEER, true, (2.0f64, 640.0 / 240.0)),
    ] {
        let mut host = ControlHost::new(
            Headless::new(),
            ControlConfig {
                title,
                mode: ExecMode::Live,
                owner: InputOwner::Agent,
                ..ControlConfig::default()
            },
        );
        let bus = host.bus();
        let ctx = Arc::new(HttpContext::new(bus.clone(), None));
        let mut server =
            HttpServer::start("127.0.0.1:0", ctx).map_err(|e| format!("http start: {e}"))?;
        let addr = server.addr();

        let mut hw = (160i32, 120i32);
        let mut cur = match title.guide.mouse_mode {
            MouseMode::RelativeSteered { start_corner, .. } => (
                f64::from(start_corner.0),
                f64::from((start_corner.1).min(H as i32 - 1)),
            ),
            MouseMode::SoftwareRelative { start_pos, .. } => {
                (f64::from(start_pos.0), f64::from(start_pos.1))
            }
            _ => (160.0, 120.0),
        };
        let present =
            |host: &mut ControlHost<Headless>, flip: u64, cur: (f64, f64), hw: (i32, i32)| {
                let bgra = render_3x3_cursor_bgra(W, H, cur.0.round() as i32, cur.1.round() as i32);
                host.present(&Frame {
                    width: W,
                    height: H,
                    pitch: W * 4,
                    pixels: &bgra,
                });
                host.observe_flip(&FlipMeta {
                    flip,
                    clock_nanos: flip * 16_000_000,
                    cursor: flip * 100,
                    instructions_passed: 0,
                    pointer_shown: false,
                    pointer_pos: hw,
                    route_active: false,
                    route_remaining: 0,
                });
            };

        // Flip 0: initial keyframe.
        present(&mut host, 0, cur, hw);

        // Connect live WS client to /api/stream?fps=60.
        let mut ws_sock = TcpStream::connect(addr).map_err(|e| format!("connect WS: {e}"))?;
        ws_sock
            .set_read_timeout(Some(Duration::from_secs(5)))
            .map_err(|e| format!("WS timeout: {e}"))?;
        let key = "dGhlIHNhbXBsZSBub25jZQ==";
        write!(
            ws_sock,
            "GET /api/stream?fps=60 HTTP/1.1\r\n\
             Host: localhost\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {key}\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        )
        .map_err(|e| format!("write WS upgrade: {e}"))?;
        let mut ws_reader = BufReader::new(ws_sock);
        loop {
            let mut line = String::new();
            ws_reader
                .read_line(&mut line)
                .map_err(|e| format!("read WS header: {e}"))?;
            if line == "\r\n" || line == "\n" {
                break;
            }
        }

        let (op0, raw0) = read_server_ws_frame(&mut ws_reader)?;
        assert_eq!(op0, OPCODE_BINARY);
        let h0 =
            decode_binary_frame(&raw0).ok_or_else(|| "invalid v2 keyframe header".to_owned())?;
        assert_eq!(h0.kind, FRAME_FLAG_PNG_KEYFRAME);
        let (ws_ptr0, ws_shown0) = h0
            .pointer
            .ok_or_else(|| "missing v2 pointer extension on keyframe".to_owned())?;
        assert!(!ws_shown0);
        let snap0 = bus
            .latest_frame()
            .ok_or_else(|| "missing snap0".to_owned())?;
        assert_eq!(u64::from(h0.flip), snap0.flip);
        assert_eq!(ws_ptr0, snap0.pointer_pos);
        let mut prev_bgra = wire_png_to_bgra(h0.payload)?;
        let c0 = find_green_cursor_centroid(&prev_bgra, W, H)?;
        assert!(
            (c0.0 - ws_ptr0.0).abs() <= 1 && (c0.1 - ws_ptr0.1).abs() <= 1,
            "centroid {c0:?} vs ws_ptr0 {ws_ptr0:?}"
        );

        // Drive target move (240, 60) + transition SetCursorPos(160, 120) + move (70, 190).
        let mut saw_delta = false;
        let mut flip = 1u64;
        for target in [(240, 60), (70, 190)] {
            assert!(
                bus.dispatch(Command::Act {
                    action: Action::Move {
                        x: target.0,
                        y: target.1,
                        glide_flips: 1,
                    },
                    auto_step: false,
                })
                .ok
            );
            for _ in 0..4 {
                if recenter_every_flip {
                    hw = (160, 120);
                    host.put_pointer(160, 120);
                }
                for ev in host.poll_input(flip - 1) {
                    if let Input::Move { x, y } = ev {
                        let dx = x - hw.0;
                        let dy = y - hw.1;
                        hw = (x, y);
                        cur.0 = (cur.0 + f64::from(dx) / scale.0).clamp(0.0, f64::from(W - 1));
                        cur.1 = (cur.1 + f64::from(dy) / scale.1).clamp(0.0, f64::from(H - 1));
                    }
                }
                if !recenter_every_flip && target == (240, 60) {
                    // Simulate post-race SetCursorPos(160, 120) transition!
                    hw = (160, 120);
                    host.put_pointer(160, 120);
                }
                present(&mut host, flip, cur, hw);
                flip += 1;
                let latest = bus
                    .latest_frame()
                    .ok_or_else(|| format!("missing latest frame at flip {flip}"))?;
                if latest.bgra.as_slice() != prev_bgra.as_slice() {
                    let (op, frame) = read_server_ws_frame(&mut ws_reader)?;
                    assert_eq!(op, OPCODE_BINARY);
                    let hdr = decode_binary_frame(&frame)
                        .ok_or_else(|| "invalid v2 delta header".to_owned())?;
                    let (ws_ptr, ws_shown) = hdr
                        .pointer
                        .ok_or_else(|| "missing pointer ext on delta".to_owned())?;
                    assert!(!ws_shown);
                    let reconstructed = if hdr.kind == FRAME_FLAG_XOR_RLE_DELTA {
                        saw_delta = true;
                        decode_xor_rle(&prev_bgra, hdr.payload)
                            .map_err(|e| format!("decode xor: {e}"))?
                    } else {
                        wire_png_to_bgra(hdr.payload)?
                    };
                    let centroid = find_green_cursor_centroid(&reconstructed, W, H)?;
                    let snap = bus
                        .latest_frame()
                        .ok_or_else(|| "missing latest snap".to_owned())?;
                    assert_eq!(u64::from(hdr.flip), snap.flip);
                    let png = render_frame_png(
                        &snap,
                        ObserveOptions {
                            cursor: true,
                            ..ObserveOptions::default()
                        },
                        snap.pointer_pos,
                    )?;
                    let cross = crosshair_center(&snap.bgra, &png)?
                        .ok_or_else(|| "crosshair center not detected".to_owned())?;
                    assert!(
                        (centroid.0 - ws_ptr.0).abs() <= 1 && (centroid.1 - ws_ptr.1).abs() <= 1
                    );
                    assert_eq!(ws_ptr, snap.pointer_pos);
                    assert_eq!(ws_ptr, bus.status().pointer_pos);
                    assert_eq!(cross, ws_ptr);
                    prev_bgra = reconstructed;
                }
                if bus.status().pending_actions == 0 {
                    break;
                }
            }
            assert!(
                (bus.status().pointer_pos.0 - target.0).abs() <= 1
                    && (bus.status().pointer_pos.1 - target.1).abs() <= 1,
                "guide={} target={target:?} got={:?}",
                title.name,
                bus.status().pointer_pos
            );
        }
        assert!(
            saw_delta,
            "expected at least one XOR+RLE delta frame for {}",
            title.name
        );

        let ws_inner = ws_reader.get_mut();
        let _ = ws_inner.write_all(&[0x80 | OPCODE_CLOSE, 0x80, 1, 2, 3, 4]);
        let _ = ws_inner.flush();
        drop(ws_reader);
        server.stop();
    }
    Ok(())
}

#[test]
fn ws_audio_stream_matches_headless_pcm_bit_for_bit_and_preserves_determinism() -> Result<(), String>
{
    ensure_runs_root();
    static AUDIO_STUB_TITLE: Title = Title {
        flip_cost: FlipCost::Refresh(60),
        ..Title::STUB
    };

    let prog = multi_flip_stub(12, 0);
    // Distinct stereo PCM tone (6 blocks = ~278 ms at 22,050 Hz).
    let tone_samples: Vec<i16> = (0..(lego_legacy_core::sound::BLOCK_FRAMES * 2 * 6))
        .map(|i| {
            let frame = (i / 2) as i32;
            let left = ((frame * 97) % 24_000 - 12_000) as i16;
            let right = -(((frame * 53) % 20_000 - 10_000) as i16);
            if i % 2 == 0 {
                left
            } else {
                right
            }
        })
        .collect();

    // 1. Baseline unattached run on pure Headless.
    let mut base_host = Headless::new();
    let mut base_machine =
        Machine::new(&AUDIO_STUB_TITLE, &mut base_host).map_err(|e| e.to_string())?;
    base_machine.load_stub().map_err(|e| e.to_string())?;
    base_machine
        .arena
        .write(stub::ENTRY, &prog)
        .map_err(|e| e.to_string())?;
    base_machine.state.mixer.play(1, tone_samples.clone(), 0);
    let mut base_log =
        RunLog::create("spectator-audio-base", Trace::Off).map_err(|e| e.to_string())?;
    let _base_log_cleanup = RemoveDirOnDrop(base_log.dir().to_path_buf());
    let base_finish = base_machine.run(&mut base_host, &mut base_log, 400_000);
    let base_digest = base_machine.state_digest();
    let expected_blocks = base_host.audio_blocks.clone();
    assert!(
        expected_blocks.len() >= 4,
        "expected >= 4 audio blocks from 12 flips at 60 Hz, got {}",
        expected_blocks.len()
    );
    assert!(
        expected_blocks.iter().any(|b| b.iter().any(|&s| s != 0)),
        "expected non-silent stereo PCM samples"
    );

    // 2. Live controlled run with active /api/audio WebSocket spectator.
    let mut control = ControlHost::new(
        Headless::new(),
        ControlConfig {
            title: &AUDIO_STUB_TITLE,
            mode: ExecMode::Step,
            owner: InputOwner::Agent,
            ..ControlConfig::default()
        },
    )
    .with_deferred_pause(true);
    let bus = control.bus();
    bus.set_machine_attached(true);
    let ctx = Arc::new(HttpContext::new(bus.clone(), None));
    let mut server = HttpServer::start("127.0.0.1:0", ctx).map_err(|e| e.to_string())?;
    let addr = server.addr();

    let expected_count = expected_blocks.len();
    let client_bus = bus.clone();
    let client = thread::spawn(move || -> Result<Vec<(u32, u32, Vec<i16>)>, String> {
        let mut guard = CloseOnDrop::new(client_bus.clone());
        let st = client_bus.wait_until_paused(Some(Duration::from_secs(5)));
        if !st.paused || st.flip != Some(0) {
            return Err(format!("expected pause at flip 0, got {st:?}"));
        }

        // A. Plain HTTP GET /api/audio without WebSocket upgrade returns 426 Upgrade Required.
        {
            let mut s = TcpStream::connect(addr).map_err(|e| e.to_string())?;
            s.set_read_timeout(Some(Duration::from_secs(5)))
                .map_err(|e| e.to_string())?;
            write!(
                s,
                "GET /api/audio HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
            )
            .map_err(|e| e.to_string())?;
            let mut resp = String::new();
            s.read_to_string(&mut resp).map_err(|e| e.to_string())?;
            if !resp.starts_with("HTTP/1.1 426 Upgrade Required\r\n") {
                return Err(format!("expected 426 on non-WS /api/audio, got: {resp}"));
            }
        }

        // B. RFC 6455 WebSocket upgrade on GET /api/audio?from=oldest.
        let mut ws_sock = TcpStream::connect(addr).map_err(|e| e.to_string())?;
        ws_sock
            .set_read_timeout(Some(Duration::from_secs(5)))
            .map_err(|e| e.to_string())?;
        let key = "dGhlIHNhbXBsZSBub25jZQ==";
        write!(
            ws_sock,
            "GET /api/audio?from=oldest HTTP/1.1\r\n\
             Host: localhost\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {key}\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        )
        .map_err(|e| e.to_string())?;
        let mut ws_reader = BufReader::new(ws_sock);
        let mut ws_head = String::new();
        loop {
            let mut line = String::new();
            ws_reader.read_line(&mut line).map_err(|e| e.to_string())?;
            ws_head.push_str(&line);
            if line == "\r\n" || line == "\n" {
                break;
            }
        }
        if !ws_head.starts_with("HTTP/1.1 101 Switching Protocols\r\n") {
            return Err(format!("expected 101 handshake, got: {ws_head}"));
        }
        let expected_accept = websocket_accept_key(key);
        if !ws_head.contains(&format!("Sec-WebSocket-Accept: {expected_accept}\r\n")) {
            return Err(format!("missing Sec-WebSocket-Accept in: {ws_head}"));
        }

        // C. Verify client Ping receives Pong while paused.
        {
            let mask = [0x11u8, 0x22, 0x33, 0x44];
            let ping_msg = b"hi";
            let mut ping_wire = vec![0x80 | OPCODE_PING, 0x80 | (ping_msg.len() as u8)];
            ping_wire.extend_from_slice(&mask);
            for (i, &b) in ping_msg.iter().enumerate() {
                ping_wire.push(b ^ mask[i & 3]);
            }
            let sock = ws_reader.get_mut();
            sock.write_all(&ping_wire).map_err(|e| e.to_string())?;
            sock.flush().map_err(|e| e.to_string())?;
        }

        // D. Switch to Live so the stub finishes all 12 flips and emits every audio block.
        let resp = client_bus.dispatch(Command::SetMode {
            mode: ExecMode::Live,
            step_uncapped: None,
            pace_route: None,
        });
        if !resp.ok {
            return Err(resp.error.unwrap_or_else(|| "SetMode failed".to_owned()));
        }

        let mut received = Vec::new();
        let mut saw_pong = false;
        loop {
            let (opcode, payload) = read_server_ws_frame(&mut ws_reader)?;
            match opcode {
                OPCODE_PONG => {
                    if payload == b"hi" {
                        saw_pong = true;
                    }
                }
                OPCODE_BINARY => {
                    let (seq, rate, pcm_bytes) = decode_audio_frame(&payload)
                        .ok_or_else(|| "invalid binary audio frame".to_owned())?;
                    let samples: Vec<i16> = pcm_bytes
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|b| i16::from_le_bytes(*b))
                        .collect();
                    received.push((seq, rate, samples));
                }
                OPCODE_CLOSE => {
                    break;
                }
                other => {
                    return Err(format!("unexpected WS opcode {other:#x}"));
                }
            }
            if received.len() > expected_count + 4 {
                return Err("received more audio blocks than expected".to_owned());
            }
        }

        if !saw_pong {
            return Err("expected Pong reply to client Ping".to_owned());
        }
        guard.disarm();
        Ok(received)
    });

    let mut machine = Machine::new(&AUDIO_STUB_TITLE, &mut control).map_err(|e| e.to_string())?;
    machine.load_stub().map_err(|e| e.to_string())?;
    machine
        .arena
        .write(stub::ENTRY, &prog)
        .map_err(|e| e.to_string())?;
    machine.state.mixer.play(1, tone_samples, 0);
    let obs_bus = bus.clone();
    machine.set_flip_observer(Box::new(move |m, h| {
        service_flip_boundary(&obs_bus, m, h);
    }));
    let mut log = RunLog::create("spectator-audio-live", Trace::Off).map_err(|e| e.to_string())?;
    let _log_cleanup = RemoveDirOnDrop(log.dir().to_path_buf());
    let live_finish = machine.run(&mut control, &mut log, 400_000);
    let live_digest = machine.state_digest();
    control.mark_finished(&live_finish, &live_digest);

    let received = client
        .join()
        .map_err(|_| "client thread panicked".to_owned())??;
    server.stop();

    assert_eq!(live_finish, base_finish);
    assert_eq!(
        live_digest, base_digest,
        "active /api/audio spectator must not alter guest state"
    );
    assert_eq!(received.len(), expected_blocks.len());
    for (idx, ((seq, rate, samples), expected)) in
        received.iter().zip(expected_blocks.iter()).enumerate()
    {
        assert_eq!(*seq, (idx as u32) + 1, "strictly monotonic 1-based seq");
        assert_eq!(*rate, lego_legacy_core::sound::RATE);
        assert_eq!(
            samples, expected,
            "block {idx} PCM must match Headless bit-for-bit"
        );
    }
    Ok(())
}

#[test]
fn multi_flip_stub_loopback_draining_ws_survives_idle_and_delivers_keyframes_and_deltas(
) -> Result<(), String> {
    let scratch = ScratchDir::new("spectator-stub")?.into_owned_path()?;
    let rig = stub_rig(12, scratch)?;
    let bus = rig
        .bus()
        .ok_or_else(|| "in-process rig did not expose ControlBus".to_owned())?;
    let st0 = bus.wait_until_paused(Some(Duration::from_secs(5)));
    assert!(
        st0.paused && st0.flip == Some(0),
        "initial flip 0 pause: {st0:?}"
    );

    // Non-WS HTTP calls work before opening `/api/stream`.
    let pre_meta = rig.http().meta()?;
    let pre_obj = pre_meta
        .as_object()
        .ok_or_else(|| "pre-WS /api/meta not JSON object".to_owned())?;
    assert_eq!(
        json_field(pre_obj, "title", "pre-WS meta")?.as_str(),
        Some("stub")
    );

    let client = rig.connect()?;
    let meta = client.meta()?;
    let meta_obj = meta
        .as_object()
        .ok_or_else(|| "/api/meta not JSON object".to_owned())?;
    assert_eq!(
        json_field(meta_obj, "title", "meta")?.as_str(),
        Some("stub")
    );

    let f0 = client.wait_for_any_frame(Duration::from_secs(5))?;
    assert_eq!(f0.kind, FRAME_FLAG_PNG_KEYFRAME);
    assert_eq!(f0.flip, 0);
    assert_eq!((f0.width, f0.height), (4, 4));
    let snap0 = bus
        .latest_frame()
        .ok_or_else(|| "missing snap 0".to_owned())?;
    assert_eq!(count_diff_pixels(&f0.bgra, &snap0.bgra), 0);

    let png0 = client.frame_png(ObserveOptions::default())?;
    let (pw, ph, bgra0) = decode_to_bgra(&png0)?;
    assert_eq!((pw, ph), (4, 4));
    assert_eq!(bgra0, f0.bgra);

    client.step(1)?;
    let snap1 = bus
        .latest_frame()
        .ok_or_else(|| "missing snap 1".to_owned())?;
    assert_eq!(snap1.flip, 1);
    let f1 = client.wait_for_matching_frame(
        &snap1.bgra,
        snap1.pointer_pos,
        snap1.pointer_shown,
        1,
        1,
        Duration::from_secs(5),
    )?;
    assert_eq!(f1.kind, FRAME_FLAG_XOR_RLE_DELTA);
    assert_eq!(count_diff_pixels(&f1.bgra, &snap1.bgra), 0);
    assert_eq!(count_diff_pixels(&f0.bgra, &f1.bgra), 1);

    // Exceed server STREAM_WRITE_TIMEOUT (2 s) while idle to prove draining WS stays alive.
    thread::sleep(Duration::from_millis(2_300));
    assert!(
        !client.is_closed(),
        "draining WS client must survive > STREAM_WRITE_TIMEOUT (2 s) idle without disconnect"
    );

    client.act(&Action::Move {
        x: 2,
        y: 1,
        glide_flips: 1,
    })?;
    let st_after_move = client.status()?;
    let st_obj = st_after_move
        .as_object()
        .ok_or_else(|| "status not JSON object".to_owned())?;
    let inner_st = json_field(st_obj, "status", "status")?
        .as_object()
        .ok_or_else(|| "status.status not JSON object".to_owned())?;
    let flip_after_move = json_field(inner_st, "flip", "status.status")?
        .as_u64()
        .ok_or_else(|| "status.status.flip not u64".to_owned())?;
    let snap_move = bus
        .latest_frame()
        .ok_or_else(|| "missing post-move snap".to_owned())?;
    let f_move =
        client.wait_for_pixels(flip_after_move, &snap_move.bgra, Duration::from_secs(5))?;
    assert_eq!(count_diff_pixels(&f_move.bgra, &snap_move.bgra), 0);

    client.act_json(
        r#"{"action":"key_hold","key":"Space","hold_flips":1,"wait":true,"auto_step":true}"#,
    )?;
    client.pipe(
        "#lego-legacy-route 1\nflip +1 key Space down\n",
        true,
        false,
    )?;
    client.step(1)?;
    let snap_end = bus
        .latest_frame()
        .ok_or_else(|| "missing end snap".to_owned())?;
    let _ = client.wait_for_pixels(snap_end.flip, &snap_end.bgra, Duration::from_secs(5))?;

    let (keyframes, deltas) = client.counts();
    assert!(
        keyframes >= 1 && deltas >= 1,
        "expected keyframes >= 1 && deltas >= 1, got ({keyframes}, {deltas})"
    );
    Ok(())
}

#[test]
fn in_process_rig_and_client_clean_up_on_panic() -> Result<(), String> {
    let scratch = ScratchDir::new("spectator-panic")?.into_owned_path()?;
    let scratch_check = scratch.clone();
    let addr_slot: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));
    let addr_for_panic = Arc::clone(&addr_slot);
    let setup_err: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let setup_err_for_panic = Arc::clone(&setup_err);

    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let rig = match stub_rig(20, scratch) {
            Ok(r) => r,
            Err(e) => {
                if let Ok(mut slot) = setup_err_for_panic.lock() {
                    *slot = Some(e);
                }
                return;
            }
        };
        if let Ok(mut slot) = addr_for_panic.lock() {
            *slot = Some(rig.addr());
        }
        let Some(bus) = rig.bus() else {
            if let Ok(mut slot) = setup_err_for_panic.lock() {
                *slot = Some("in-process rig missing ControlBus".to_owned());
            }
            return;
        };
        let _ = bus.wait_until_paused(Some(Duration::from_secs(5)));
        let client = match rig.connect() {
            Ok(c) => c,
            Err(e) => {
                if let Ok(mut slot) = setup_err_for_panic.lock() {
                    *slot = Some(format!("connect WS: {e}"));
                }
                return;
            }
        };
        if let Err(e) = client.wait_for_any_frame(Duration::from_secs(5)) {
            if let Ok(mut slot) = setup_err_for_panic.lock() {
                *slot = Some(format!("first frame: {e}"));
            }
            return;
        }
        panic!("intentional test panic to prove Drop cleanup");
    }));
    if let Some(err) = setup_err
        .lock()
        .map_err(|_| "setup_err mutex poisoned".to_owned())?
        .take()
    {
        return Err(err);
    }
    assert!(panicked.is_err(), "closure must panic");
    assert!(
        !scratch_check.exists(),
        "rig-owned scratch dir must be deleted during panic unwind"
    );
    let addr = addr_slot
        .lock()
        .map_err(|_| "addr_slot mutex poisoned".to_owned())?
        .ok_or_else(|| "captured addr missing".to_owned())?;
    assert!(
        TcpStream::connect(addr).is_err(),
        "loopback HTTP server must be stopped and port closed after Drop"
    );
    Ok(())
}

#[test]
fn in_process_default_stub_runs_and_cleans_owned_scratch() -> Result<(), String> {
    ensure_runs_root();
    let cli = Cli {
        stub: true,
        ..Cli::default()
    };
    let rig = ControlRig::in_process(&Title::STUB, cli, 100_000)?;
    assert!(rig.data_root().is_some());
    let bus = rig
        .bus()
        .ok_or_else(|| "in-process rig missing ControlBus".to_owned())?;
    let paused = bus.wait_until_paused(Some(Duration::from_secs(5)));
    assert!(paused.paused && paused.flip == Some(0));
    let client = rig.connect()?;
    let frame = client.wait_for_any_frame(Duration::from_secs(5))?;
    assert_eq!(frame.flip, 0);
    assert_eq!((frame.width, frame.height), (4, 4));
    Ok(())
}

#[test]
fn spawn_binary_cleans_up_data_root_on_early_exit() -> Result<(), String> {
    let data_root = ScratchDir::new("spectator-spawn-fail")?.into_owned_path()?;
    let missing = data_root.join("does-not-exist-binary");
    let err = match ControlRig::spawn_binary(&missing, &data_root, &[]) {
        Ok(_) => return Err("missing binary unexpectedly succeeded".to_owned()),
        Err(e) => e,
    };
    assert!(err.contains("spawn"), "unexpected error: {err}");
    assert!(
        !data_root.exists(),
        "data_root must be removed when spawn_binary fails"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn spawn_binary_parses_control_url_drains_stderr_and_cleans_up_on_drop() -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;

    let script_dir = ScratchDir::new("spectator-spawn-bin")?;
    let script = script_dir.path()?.join("fake-title.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\n\
         echo 'booting fake title...' >&2\n\
         echo 'lego-legacy: control http://127.0.0.1:43210/' >&2\n\
         echo 'extra stderr line' >&2\n\
         exec sleep 30\n",
    )
    .map_err(|e| format!("write fake binary: {e}"))?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("chmod fake binary: {e}"))?;

    let data_root = ScratchDir::new("spectator-spawn-data")?.into_owned_path()?;
    let data_root_check = data_root.clone();
    {
        let rig = ControlRig::spawn_binary(&script, &data_root, &["--stub"])?;
        let expected_addr: SocketAddr = "127.0.0.1:43210"
            .parse()
            .map_err(|e| format!("parse expected addr: {e}"))?;
        assert_eq!(rig.addr(), expected_addr);
        assert!(rig.bus().is_none(), "spawned rig has no in-process bus");
        assert_eq!(rig.data_root(), Some(data_root_check.as_path()));
        assert!(data_root_check.exists());
    }
    assert!(
        !data_root_check.exists(),
        "spawn_binary Drop must remove data_root after killing child"
    );
    Ok(())
}
