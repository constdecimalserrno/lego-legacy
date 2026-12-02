//! Persistent single-port HTTP/1.1 + WebSocket + SSE daemon server for
//! `lego-tv` (#461).

use crate::playlist::{build_playlist, ChannelMode};
use crate::proxy::{
    apply_child_mode_effect, forward_http_to_child, is_agent_mutating_request, serve_ws_relay,
};
use crate::runner::{
    resolve_session_dir, RunnerConfig, SessionRegistry, SupervisorCmd, SupervisorHandle,
};
use crate::state::{ChildModeEffect, SharedState, TvMode, TvState};
use lego_legacy_core::control::http::HttpResponse;
use lego_legacy_core::control::json::{parse_json, JsonValue};
use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Maximum incoming HTTP request body size (4 MiB).
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
/// Timeout for proxied synchronous HTTP requests to the active child.
const PROXY_TIMEOUT: Duration = Duration::from_secs(30);
/// Timeout waiting for synchronous supervisor commands (`next`, `prev`, `tune`, `refresh`).
const SUPERVISOR_CMD_TIMEOUT: Duration = Duration::from_secs(20);
/// Minimum interval between routine (non-urgent) SSE telemetry updates.
const SSE_ROUTINE_INTERVAL: Duration = Duration::from_millis(200);
/// Keepalive heartbeat interval for SSE clients.
const SSE_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);

/// Minimal status/placeholder HTML page served at `GET /` and `GET /tv`
/// (will be replaced by the Rust-to-WASM `/tv` client in #462).
pub const TV_PLACEHOLDER_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width,initial-scale=1">
  <title>LEGO TV</title>
  <style>
    body { font-family: system-ui, -apple-system, sans-serif; background: #111318; color: #eceff4; margin: 2rem; }
    h1 { color: #f6c431; margin-bottom: 0.25rem; }
    code { background: #1e222b; padding: 0.15rem 0.4rem; border-radius: 4px; }
    a { color: #6ab0f3; }
    pre { background: #1a1e26; padding: 1rem; border-radius: 6px; overflow: auto; }
  </style>
</head>
<body>
  <h1>LEGO TV</h1>
  <p>Persistent TV daemon active. Endpoints:</p>
  <ul>
    <li><a href="/api/tv/status"><code>GET /api/tv/status</code></a></li>
    <li><a href="/api/tv/playlist"><code>GET /api/tv/playlist</code></a></li>
    <li><a href="/api/tv/events"><code>GET /api/tv/events</code></a> (SSE)</li>
    <li><code>WS /api/stream</code> (persistent video relay)</li>
    <li><code>WS /api/audio</code> (persistent stereo PCM relay)</li>
  </ul>
  <pre id="status">Loading /api/tv/status...</pre>
  <script>
    const el = document.getElementById('status');
    async function poll() {
      try {
        const res = await fetch('/api/tv/status');
        el.textContent = JSON.stringify(await res.json(), null, 2);
      } catch (e) {
        el.textContent = String(e);
      }
    }
    poll();
    const es = new EventSource('/api/tv/events');
    es.addEventListener('tv', (ev) => {
      try { el.textContent = JSON.stringify(JSON.parse(ev.data), null, 2); } catch (_) {}
    });
  </script>
</body>
</html>
"#;

/// Parsed HTTP/1.1 request retaining the exact raw request target for proxying.
#[derive(Clone, Debug)]
pub struct ParsedRequest {
    pub method: String,
    pub path: String,
    pub raw_target: String,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

impl ParsedRequest {
    #[must_use]
    pub fn is_websocket_upgrade(&self) -> bool {
        let has_upgrade = self
            .headers
            .get("upgrade")
            .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
        let has_conn = self.headers.get("connection").is_some_and(|v| {
            v.split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("upgrade"))
        });
        let has_key = self
            .headers
            .get("sec-websocket-key")
            .is_some_and(|k| !k.trim().is_empty());
        has_upgrade && has_conn && has_key
    }
}

/// Configuration for starting [`TvServer`].
#[derive(Clone, Debug)]
pub struct ServerConfig {
    pub bind: String,
    pub runner: RunnerConfig,
    pub agent_idle_secs: u64,
    pub no_session_registry: bool,
    /// Optional override for the session registry directory (used in tests).
    pub session_dir_override: Option<PathBuf>,
}

struct ServerContext {
    state: SharedState,
    supervisor_tx: mpsc::Sender<SupervisorCmd>,
    stop: Arc<AtomicBool>,
}

/// Running LEGO TV daemon server (HTTP/1.1 + WS relays + SSE + child supervisor
/// + atomic session registry).
pub struct TvServer {
    addr: SocketAddr,
    state: SharedState,
    stop: Arc<AtomicBool>,
    accept_handle: Option<JoinHandle<()>>,
    supervisor: Option<SupervisorHandle>,
    session: Option<Arc<SessionRegistry>>,
}

impl TvServer {
    /// Build the initial playlist, bind the TCP listener, register the session
    /// file (unless disabled), and start the supervisor and HTTP accept loop.
    ///
    /// # Errors
    /// Returns an error if playlist setup, TCP bind, session registration, or
    /// thread spawning fails.
    pub fn start(config: ServerConfig) -> Result<Self, String> {
        let built = build_playlist(&config.runner.playlist_config)?;
        let initial_title = built
            .entries
            .first()
            .map_or("lego-tv", |e| e.title_key.as_str())
            .to_owned();
        let shuffle = config.runner.playlist_config.channel == ChannelMode::Shuffle;

        let listener =
            TcpListener::bind(&config.bind).map_err(|e| format!("bind {}: {e}", config.bind))?;
        let addr = listener
            .local_addr()
            .map_err(|e| format!("local_addr: {e}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("set_nonblocking: {e}"))?;

        let session = if config.no_session_registry {
            None
        } else if let Some(dir) = resolve_session_dir(config.session_dir_override.as_deref()) {
            let control_url = format!("http://{addr}");
            let watch_url = format!("http://{addr}/tv");
            match SessionRegistry::create(&dir, &initial_title, control_url, watch_url) {
                Ok(reg) => Some(Arc::new(reg)),
                Err(e) => {
                    eprintln!("lego-tv: warning: session registry disabled: {e}");
                    None
                }
            }
        } else {
            None
        };

        let state = SharedState::new(TvState::new(
            built.entries,
            built.runnable_titles,
            shuffle,
            config.agent_idle_secs,
        ));
        let stop = Arc::new(AtomicBool::new(false));

        let supervisor = SupervisorHandle::spawn(
            config.runner,
            state.clone(),
            session.clone(),
            Arc::clone(&stop),
        )
        .map_err(|e| format!("spawn supervisor: {e}"))?;

        let ctx = Arc::new(ServerContext {
            state: state.clone(),
            supervisor_tx: supervisor.sender(),
            stop: Arc::clone(&stop),
        });

        let accept_stop = Arc::clone(&stop);
        let accept_handle = thread::Builder::new()
            .name("tv-http".to_owned())
            .spawn(move || {
                while !accept_stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
                            let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
                            let conn_ctx = Arc::clone(&ctx);
                            let _ = thread::Builder::new()
                                .name("tv-http-conn".to_owned())
                                .spawn(move || {
                                    handle_connection(stream, &conn_ctx);
                                });
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => {
                            if accept_stop.load(Ordering::Relaxed) {
                                break;
                            }
                            thread::sleep(Duration::from_millis(25));
                        }
                    }
                }
            })
            .map_err(|e| {
                stop.store(true, Ordering::Relaxed);
                state.notify_all();
                format!("spawn tv-http thread: {e}")
            })?;

        Ok(Self {
            addr,
            state,
            stop,
            accept_handle: Some(accept_handle),
            supervisor: Some(supervisor),
            session,
        })
    }

    #[must_use]
    pub const fn addr(&self) -> SocketAddr {
        self.addr
    }

    #[must_use]
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    #[must_use]
    pub fn tv_url(&self) -> String {
        format!("http://{}/tv", self.addr)
    }

    #[must_use]
    pub fn session_path(&self) -> Option<PathBuf> {
        self.session.as_ref().map(|s| s.path().to_path_buf())
    }

    #[must_use]
    pub fn state(&self) -> &SharedState {
        &self.state
    }

    /// Gracefully stop the HTTP server, child supervisor, active child, and
    /// remove the session registry file.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.state.notify_all();
        if let Some(mut sup) = self.supervisor.take() {
            sup.stop();
        }
        if let Some(h) = self.accept_handle.take() {
            let _ = h.join();
        }
        // Drop the final Arc<SessionRegistry> so `<pid>.json` is removed immediately.
        let _ = self.session.take();
    }
}

impl Drop for TvServer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Read and parse one HTTP/1.1 request from `stream`.
pub fn read_http_request<R: Read>(stream: &mut R) -> Result<Option<ParsedRequest>, (u16, String)> {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    match reader.read_line(&mut request_line) {
        Ok(0) => return Ok(None),
        Ok(_) => {}
        Err(e) => return Err((400, format!("read error: {e}"))),
    }
    let trimmed = request_line.trim_end_matches(['\r', '\n']);
    let mut parts = trimmed.split_whitespace();
    let Some(method) = parts.next() else {
        return Err((400, "empty request line".to_owned()));
    };
    let Some(target) = parts.next() else {
        return Err((400, "missing request target".to_owned()));
    };

    let mut headers = BTreeMap::new();
    let mut line = String::new();
    let mut count = 0usize;
    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .map_err(|e| (400, format!("header read error: {e}")))?;
        if n == 0 {
            break;
        }
        let h = line.trim_end_matches(['\r', '\n']);
        if h.is_empty() {
            break;
        }
        count += 1;
        if count > 128 {
            return Err((400, "too many headers".to_owned()));
        }
        if let Some((name, val)) = h.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), val.trim().to_owned());
        }
    }

    let content_len: usize = match headers.get("content-length") {
        Some(v) => v
            .parse::<usize>()
            .map_err(|_| (400, "invalid Content-Length".to_owned()))?,
        None => 0,
    };
    if content_len > MAX_BODY_BYTES {
        return Err((
            413,
            format!("request body exceeds {MAX_BODY_BYTES} byte limit"),
        ));
    }

    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        reader
            .read_exact(&mut body)
            .map_err(|e| (400, format!("body read error: {e}")))?;
    }

    let (raw_path, _) = target.split_once('?').unwrap_or((target, ""));
    Ok(Some(ParsedRequest {
        method: method.to_ascii_uppercase(),
        path: percent_decode_path(raw_path),
        raw_target: target.to_owned(),
        headers,
        body,
    }))
}

fn percent_decode_path(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while let Some(&b) = bytes.get(i) {
        if b == b'%' {
            if let Some(hex_bytes) = bytes.get(i + 1..i + 3) {
                if let Some(val) = std::str::from_utf8(hex_bytes)
                    .ok()
                    .and_then(|h| u8::from_str_radix(h, 16).ok())
                {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(b);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn handle_connection(mut stream: TcpStream, ctx: &ServerContext) {
    let req = match read_http_request(&mut stream) {
        Ok(Some(r)) => r,
        Ok(None) => return,
        Err((status, msg)) => {
            let _ = HttpResponse::error_json(status, &msg).write_to(&mut stream);
            return;
        }
    };

    if req.method == "OPTIONS" {
        let resp = HttpResponse::raw(204, "text/plain", Vec::new())
            .with_header("Allow", "GET, POST, HEAD, OPTIONS");
        let _ = resp.write_to(&mut stream);
        return;
    }

    // Minimal placeholder HTML status page at `/` and `/tv`.
    if matches!(req.method.as_str(), "GET" | "HEAD")
        && matches!(req.path.as_str(), "/" | "/tv" | "/tv/")
    {
        if req.method == "HEAD" {
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
                TV_PLACEHOLDER_HTML.len()
            );
            let _ = stream.flush();
        } else {
            let _ = HttpResponse::raw(
                200,
                "text/html; charset=utf-8",
                TV_PLACEHOLDER_HTML.as_bytes().to_vec(),
            )
            .write_to(&mut stream);
        }
        return;
    }

    // Unified SSE `/api/tv/events`.
    if req.method == "GET" && req.path == "/api/tv/events" {
        let _ = serve_tv_sse(&mut stream, &ctx.state, &ctx.stop);
        return;
    }

    // Persistent RFC 6455 WebSocket relays (`/api/stream` and `/api/audio`).
    if req.method == "GET" && req.path == "/api/stream" {
        if req.is_websocket_upgrade() {
            let _ = serve_ws_relay(
                &req.headers,
                &req.raw_target,
                &mut stream,
                &ctx.state,
                &ctx.stop,
            );
        } else {
            let _ = HttpResponse::error_json(426, "WebSocket upgrade required")
                .with_header("Upgrade", "websocket")
                .write_to(&mut stream);
        }
        return;
    }
    if req.method == "GET" && req.path == "/api/audio" {
        if req.is_websocket_upgrade() {
            let _ = serve_ws_relay(
                &req.headers,
                &req.raw_target,
                &mut stream,
                &ctx.state,
                &ctx.stop,
            );
        } else {
            let _ = HttpResponse::error_json(426, "WebSocket upgrade required")
                .with_header("Upgrade", "websocket")
                .write_to(&mut stream);
        }
        return;
    }
    if req.method == "GET" && req.path == "/api/stream.mjpeg" {
        let _ = HttpResponse::error_json(
            501,
            "multipart MJPEG stream is not proxied by lego-tv; use WebSocket /api/stream",
        )
        .write_to(&mut stream);
        return;
    }
    if req.method == "GET" && req.path == "/api/events" {
        let _ = HttpResponse::error_json(
            501,
            "per-child /api/events is not proxied by lego-tv; use unified SSE /api/tv/events",
        )
        .write_to(&mut stream);
        return;
    }

    // TV control endpoints (`/api/tv/*`).
    if req.path.starts_with("/api/tv/") {
        let resp = dispatch_tv_api(&req, ctx);
        let _ = resp.write_to(&mut stream);
        return;
    }

    // Transparent proxy for all standard `/api/*` endpoints.
    if req.path.starts_with("/api/") {
        handle_proxy_http(&req, ctx, &mut stream);
        return;
    }

    let _ = HttpResponse::error_json(404, &format!("no route for {} {}", req.method, req.path))
        .write_to(&mut stream);
}

fn parse_optional_json_object(body: &[u8]) -> Result<BTreeMap<String, JsonValue>, HttpResponse> {
    let text = std::str::from_utf8(body)
        .map_err(|_| HttpResponse::error_json(400, "body must be valid UTF-8"))?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(BTreeMap::new());
    }
    let val = parse_json(trimmed).map_err(|e| HttpResponse::error_json(400, &e))?;
    match val {
        JsonValue::Object(map) => Ok(map),
        _ => Err(HttpResponse::error_json(
            400,
            "request body must be a JSON object",
        )),
    }
}

fn call_supervisor(
    tx: &mpsc::Sender<SupervisorCmd>,
    build: impl FnOnce(mpsc::SyncSender<Result<(), String>>) -> SupervisorCmd,
) -> Result<(), HttpResponse> {
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    tx.send(build(reply_tx))
        .map_err(|_| HttpResponse::error_json(503, "supervisor is shutting down"))?;
    match reply_rx.recv_timeout(SUPERVISOR_CMD_TIMEOUT) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(HttpResponse::error_json(503, &e)),
        Err(_) => Err(HttpResponse::error_json(
            504,
            "timed out waiting for supervisor command",
        )),
    }
}

fn dispatch_tv_api(req: &ParsedRequest, ctx: &ServerContext) -> HttpResponse {
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/tv/status") => HttpResponse::json(200, ctx.state.status_json()),
        ("GET", "/api/tv/playlist") => HttpResponse::json(200, ctx.state.playlist_json()),
        ("POST", "/api/tv/next") => {
            if let Err(resp) =
                call_supervisor(&ctx.supervisor_tx, |reply| SupervisorCmd::Next { reply })
            {
                return resp;
            }
            HttpResponse::json(200, ctx.state.status_json())
        }
        ("POST", "/api/tv/prev") => {
            if let Err(resp) =
                call_supervisor(&ctx.supervisor_tx, |reply| SupervisorCmd::Prev { reply })
            {
                return resp;
            }
            HttpResponse::json(200, ctx.state.status_json())
        }
        ("POST", "/api/tv/tune") => {
            let obj = match parse_optional_json_object(&req.body) {
                Ok(o) => o,
                Err(resp) => return resp,
            };
            let index = match obj.get("index") {
                None | Some(JsonValue::Null) => None,
                Some(v) => match v.as_u64().and_then(|n| usize::try_from(n).ok()) {
                    Some(i) => Some(i),
                    None => {
                        return HttpResponse::error_json(
                            400,
                            "`index` must be a non-negative integer",
                        );
                    }
                },
            };
            let title = obj.get("title").and_then(JsonValue::as_str);
            let route = obj.get("route").and_then(JsonValue::as_str);
            let agent = match obj.get("agent") {
                None | Some(JsonValue::Null) => None,
                Some(JsonValue::Bool(b)) => Some(*b),
                Some(_) => return HttpResponse::error_json(400, "`agent` must be a boolean"),
            };
            let human = match obj.get("human") {
                None | Some(JsonValue::Null) => None,
                Some(JsonValue::Bool(b)) => Some(*b),
                Some(_) => return HttpResponse::error_json(400, "`human` must be a boolean"),
            };
            let target = match ctx
                .state
                .read(|s| s.find_tune_target(index, title, route, agent, human))
            {
                Ok(t) => t,
                Err(e) => return HttpResponse::error_json(404, &e),
            };
            if let Err(resp) = call_supervisor(&ctx.supervisor_tx, |reply| SupervisorCmd::Tune {
                target,
                agent,
                human,
                reply,
            }) {
                return resp;
            }
            HttpResponse::json(200, ctx.state.status_json())
        }
        ("POST", "/api/tv/takeover") => {
            // Confirm child takeover BEFORE committing Human mode so a child failure never poisons state.
            if let (_, Some(addr)) = ctx.state.active_child() {
                if let Err(e) = apply_child_mode_effect(addr, ChildModeEffect::HumanTakeover) {
                    return HttpResponse::error_json(503, &format!("child takeover failed: {e}"));
                }
            }
            ctx.state.write(|s| {
                let _ = s.human_takeover();
                if let Some(np) = &mut s.now_playing {
                    np.route_active = false;
                }
            });
            HttpResponse::json(200, ctx.state.status_json())
        }
        ("POST", "/api/tv/release") => {
            ctx.state.write(|s| s.human_release(Instant::now()));
            HttpResponse::json(200, ctx.state.status_json())
        }
        ("POST", "/api/tv/agent/claim") => {
            let needs_abort = ctx.state.read(|s| s.mode == TvMode::Script);
            if needs_abort {
                if let (_, Some(addr)) = ctx.state.active_child() {
                    if let Err(e) = apply_child_mode_effect(addr, ChildModeEffect::AbortRoute) {
                        return HttpResponse::error_json(
                            503,
                            &format!("child agent claim abort_route failed: {e}"),
                        );
                    }
                }
            }
            ctx.state.write(|s| {
                let _ = s.claim_agent(Instant::now());
                if needs_abort {
                    if let Some(np) = &mut s.now_playing {
                        np.route_active = false;
                    }
                }
            });
            HttpResponse::json(200, ctx.state.status_json())
        }
        ("POST", "/api/tv/agent/release") => {
            ctx.state.write(TvState::release_agent);
            HttpResponse::json(200, ctx.state.status_json())
        }
        ("POST", "/api/tv/shuffle") => {
            let obj = match parse_optional_json_object(&req.body) {
                Ok(o) => o,
                Err(resp) => return resp,
            };
            let enabled = match obj.get("enabled") {
                None | Some(JsonValue::Null) => None,
                Some(JsonValue::Bool(b)) => Some(*b),
                Some(_) => return HttpResponse::error_json(400, "`enabled` must be a boolean"),
            };
            ctx.state.write(|s| s.set_shuffle(enabled));
            HttpResponse::json(200, ctx.state.status_json())
        }
        ("POST", "/api/tv/pause-cycle") => {
            let obj = match parse_optional_json_object(&req.body) {
                Ok(o) => o,
                Err(resp) => return resp,
            };
            let paused = match obj.get("paused") {
                None | Some(JsonValue::Null) => None,
                Some(JsonValue::Bool(b)) => Some(*b),
                Some(_) => return HttpResponse::error_json(400, "`paused` must be a boolean"),
            };
            ctx.state.write(|s| s.set_cycle_paused(paused));
            HttpResponse::json(200, ctx.state.status_json())
        }
        ("POST", "/api/tv/refresh-playlist") => {
            if let Err(resp) = call_supervisor(&ctx.supervisor_tx, |reply| {
                SupervisorCmd::RefreshPlaylist { reply }
            }) {
                return resp;
            }
            HttpResponse::json(200, ctx.state.playlist_json())
        }
        _ => HttpResponse::error_json(404, &format!("no route for {} {}", req.method, req.path)),
    }
}

fn handle_proxy_http(req: &ParsedRequest, ctx: &ServerContext, stream: &mut TcpStream) {
    let (_, maybe_addr) = ctx.state.active_child();
    let Some(child_addr) = maybe_addr else {
        let _ = HttpResponse::error_json(503, "no active child").write_to(stream);
        return;
    };

    if is_agent_mutating_request(&req.method, &req.path, &req.body) {
        let needs_abort = ctx.state.read(|s| s.mode == TvMode::Script);
        if needs_abort {
            if let Err(e) = apply_child_mode_effect(child_addr, ChildModeEffect::AbortRoute) {
                let _ = HttpResponse::error_json(
                    503,
                    &format!("failed to abort active route on agent claim: {e}"),
                )
                .write_to(stream);
                return;
            }
        }
        ctx.state.write(|s| {
            let _ = s.claim_agent(Instant::now());
            if needs_abort {
                if let Some(np) = &mut s.now_playing {
                    np.route_active = false;
                }
            }
        });
    }

    match forward_http_to_child(
        child_addr,
        &req.method,
        &req.raw_target,
        &req.headers,
        &req.body,
        PROXY_TIMEOUT,
    ) {
        Ok(resp) => {
            let _ = resp.write_to(stream, req.method == "HEAD");
        }
        Err(e) => {
            let _ =
                HttpResponse::error_json(503, &format!("child unavailable: {e}")).write_to(stream);
        }
    }
}

fn peer_still_connected(stream: &mut TcpStream) -> bool {
    let mut probe = [0u8; 8];
    match stream.read(&mut probe) {
        Ok(0) => false,
        Ok(_) => true,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
            ) =>
        {
            true
        }
        Err(_) => false,
    }
}

fn serve_tv_sse(
    stream: &mut TcpStream,
    state: &SharedState,
    stop: &Arc<AtomicBool>,
) -> io::Result<()> {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_read_timeout(Some(Duration::from_millis(10)));

    write!(
        stream,
        "HTTP/1.1 200 OK\r\n\
         Content-Type: text/event-stream; charset=utf-8\r\n\
         Cache-Control: no-store\r\n\
         Connection: keep-alive\r\n\
         X-Accel-Buffering: no\r\n\r\n"
    )?;
    stream.flush()?;

    let mut last_ver = 0u64;
    let mut last_urgent = 0u64;
    let mut last_send = Instant::now()
        .checked_sub(SSE_ROUTINE_INTERVAL)
        .unwrap_or_else(Instant::now);
    let mut last_keepalive = Instant::now();

    while !stop.load(Ordering::Relaxed) {
        let (ver, urgent) = state.read(|s| (s.state_version, s.urgent_version));
        let now = Instant::now();
        let should_send = last_ver == 0
            || urgent != last_urgent
            || (ver != last_ver
                && now.saturating_duration_since(last_send) >= SSE_ROUTINE_INTERVAL);

        if should_send {
            let payload = state.status_json();
            write!(stream, "event: tv\ndata: {payload}\n\n")?;
            stream.flush()?;
            last_ver = ver;
            last_urgent = urgent;
            last_send = Instant::now();
            last_keepalive = last_send;
        } else if now.saturating_duration_since(last_keepalive) >= SSE_KEEPALIVE_INTERVAL {
            stream.write_all(b": keepalive\n\n")?;
            stream.flush()?;
            last_keepalive = Instant::now();
        }

        if !peer_still_connected(stream) {
            break;
        }
        let wait_dur = if ver != last_ver {
            let elapsed = Instant::now().saturating_duration_since(last_send);
            SSE_ROUTINE_INTERVAL
                .saturating_sub(elapsed)
                .min(Duration::from_millis(120))
        } else {
            Duration::from_millis(120)
        };
        if !wait_dur.is_zero() {
            let _ = state.wait_for_change(ver, wait_dur);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_http_request_preserving_raw_target_and_body() -> Result<(), String> {
        let raw = b"POST /api/act?foo=1&bar=2 HTTP/1.1\r\nHost: 127.0.0.1:7777\r\nContent-Type: application/json\r\nContent-Length: 17\r\n\r\n{\"action\":\"step\"}";
        let mut cursor = io::Cursor::new(&raw[..]);
        let req = read_http_request(&mut cursor)
            .map_err(|(_, m)| m)?
            .ok_or("expected request")?;
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/api/act");
        assert_eq!(req.raw_target, "/api/act?foo=1&bar=2");
        assert_eq!(req.body, br#"{"action":"step"}"#);
        assert!(!req.is_websocket_upgrade());
        Ok(())
    }

    #[test]
    fn percent_decodes_path_so_encoded_mutating_endpoints_cannot_bypass_claim() -> Result<(), String>
    {
        let raw = b"POST /api/%61ct?wait=1 HTTP/1.1\r\nHost: 127.0.0.1:7777\r\nContent-Length: 2\r\n\r\n{}";
        let mut cursor = io::Cursor::new(&raw[..]);
        let req = read_http_request(&mut cursor)
            .map_err(|(_, m)| m)?
            .ok_or("expected request")?;
        assert_eq!(req.path, "/api/act");
        assert_eq!(req.raw_target, "/api/%61ct?wait=1");
        assert!(is_agent_mutating_request(&req.method, &req.path, &req.body));
        Ok(())
    }

    #[test]
    fn detects_websocket_upgrade_headers() -> Result<(), String> {
        let raw = b"GET /api/stream?fps=30 HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: keep-alive, Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n";
        let mut cursor = io::Cursor::new(&raw[..]);
        let req = read_http_request(&mut cursor)
            .map_err(|(_, m)| m)?
            .ok_or("expected request")?;
        assert_eq!(req.path, "/api/stream");
        assert_eq!(req.raw_target, "/api/stream?fps=30");
        assert!(req.is_websocket_upgrade());
        Ok(())
    }
}
