//! Persistent single-port HTTP/1.1 + WebSocket + SSE daemon server for
//! `lego-tv` (#461).

use crate::playlist::{build_playlist, ChannelMode};
use crate::proxy::{
    apply_child_mode_effect_via, child_get_json, child_post_json, forward_http_via,
    is_agent_mutating_request, serve_ws_relay, ChildHttpTransport, RealHttpTransport,
};
use crate::runner::{
    resolve_session_dir, RunnerConfig, SessionRegistry, SupervisorCmd, SupervisorHandle,
};
use crate::state::{ChildModeEffect, SharedState, TvMode, TvState};
use lego_legacy_core::control::http::HttpResponse;
use lego_legacy_core::control::json::{parse_json, write_json_str, JsonValue};
use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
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
/// Timeout when probing an already-bound port for a live `lego-tv` instance.
const HANDOFF_PROBE_TIMEOUT: Duration = Duration::from_millis(500);

/// Structured startup error returned by [`TvServer::start_detailed`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StartError {
    /// Binding `bind` failed with [`io::ErrorKind::AddrInUse`].
    AddrInUse { bind: String, message: String },
    /// Any other startup failure (playlist, socket setup, thread spawn).
    Other(String),
}

impl StartError {
    #[must_use]
    pub fn into_message(self) -> String {
        match self {
            Self::AddrInUse { message, .. } | Self::Other(message) => message,
        }
    }
}

impl fmt::Display for StartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AddrInUse { message, .. } | Self::Other(message) => f.write_str(message),
        }
    }
}

/// Result of handing off a duplicate launch to an already-running `lego-tv` daemon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandoffResult {
    pub addr: SocketAddr,
    pub tv_url: String,
    pub tuned: bool,
    pub tune_error: Option<String>,
}

fn probe_addrs_for_bind(bind: &str) -> Vec<SocketAddr> {
    let Ok(addrs) = bind.to_socket_addrs() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for raw in addrs {
        let addr = match raw.ip() {
            IpAddr::V4(v4) if v4.is_unspecified() => {
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), raw.port())
            }
            IpAddr::V6(v6) if v6.is_unspecified() => {
                SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), raw.port())
            }
            _ => raw,
        };
        if !out.contains(&addr) {
            out.push(addr);
        }
    }
    out
}

fn display_tv_url_for_handoff(bind: &str, addr: SocketAddr) -> String {
    if bind.starts_with("0.0.0.0:") || bind.starts_with("[::]:") {
        format!("http://{addr}/tv")
    } else {
        format!("http://{bind}/tv")
    }
}

fn build_handoff_tune_body(title: Option<&str>, route: Option<&Path>) -> Option<String> {
    let title_trimmed = title.map(str::trim).filter(|s| !s.is_empty());
    let route_name = route.and_then(|p| {
        let raw = p.to_string_lossy();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if p.extension().and_then(|e| e.to_str()) == Some("route") {
            p.file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        } else {
            Some(trimmed.to_owned())
        }
    });
    if title_trimmed.is_none() && route_name.is_none() {
        return None;
    }
    let mut body = String::from("{");
    let mut first = true;
    if let Some(t) = title_trimmed {
        body.push_str("\"title\":");
        write_json_str(&mut body, t);
        first = false;
    }
    if let Some(r) = route_name {
        if !first {
            body.push(',');
        }
        body.push_str("\"route\":");
        write_json_str(&mut body, &r);
    }
    body.push('}');
    Some(body)
}

/// Probe `bind` for a live `lego-tv` instance (`GET /api/tv/status` returning
/// HTTP 200 with `"ok":true`). When found, optionally forward `POST /api/tv/tune`
/// for `title`/`route` and return the handoff details.
///
/// Returns `None` when nothing responds or a non-`lego-tv` service owns the port.
#[must_use]
pub fn handoff_existing_instance(
    bind: &str,
    title: Option<&str>,
    route: Option<&Path>,
) -> Option<HandoffResult> {
    for addr in probe_addrs_for_bind(bind) {
        let Ok(val) = child_get_json(addr, "/api/tv/status", HANDOFF_PROBE_TIMEOUT) else {
            continue;
        };
        let is_live_tv = val
            .as_object()
            .and_then(|o| o.get("ok"))
            .and_then(JsonValue::as_bool)
            == Some(true);
        if !is_live_tv {
            continue;
        }

        let (tuned, tune_error) = if let Some(body) = build_handoff_tune_body(title, route) {
            match child_post_json(addr, "/api/tv/tune", &body, SUPERVISOR_CMD_TIMEOUT) {
                Ok(_) => (true, None),
                Err(e) => (false, Some(e)),
            }
        } else {
            (false, None)
        };

        return Some(HandoffResult {
            addr,
            tv_url: display_tv_url_for_handoff(bind, addr),
            tuned,
            tune_error,
        });
    }
    None
}

/// Embedded zero-dependency HTML/CSS/JS shell served at `GET /` and `GET /tv` (#462).
pub const TV_HTML: &str = include_str!("tv.html");

/// Embedded zero-crate Rust-to-WASM media & coordinate engine served at
/// `GET /tv.wasm` (#462), compiled from `tools/tv-wasm` by `build.rs`.
pub const TV_WASM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/tv.wasm"));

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
        Self::start_detailed(config).map_err(StartError::into_message)
    }

    /// Same as [`TvServer::start`], preserving [`StartError::AddrInUse`] so
    /// callers can perform single-instance handoff when another `lego-tv`
    /// already owns `config.bind`.
    ///
    /// # Errors
    /// Returns [`StartError::AddrInUse`] if binding `config.bind` fails with
    /// `AddrInUse`, or [`StartError::Other`] on any other startup failure.
    pub fn start_detailed(config: ServerConfig) -> Result<Self, StartError> {
        let listener = TcpListener::bind(&config.bind).map_err(|e| {
            let message = format!("bind {}: {e}", config.bind);
            if e.kind() == io::ErrorKind::AddrInUse {
                StartError::AddrInUse {
                    bind: config.bind.clone(),
                    message,
                }
            } else {
                StartError::Other(message)
            }
        })?;
        let addr = listener
            .local_addr()
            .map_err(|e| StartError::Other(format!("local_addr: {e}")))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| StartError::Other(format!("set_nonblocking: {e}")))?;

        let built = build_playlist(&config.runner.playlist_config).map_err(StartError::Other)?;
        let initial_title = built
            .entries
            .first()
            .map_or("lego-tv", |e| e.title_key.as_str())
            .to_owned();
        let shuffle = config.runner.playlist_config.channel == ChannelMode::Shuffle;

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

        let state = SharedState::new(
            TvState::new(
                built.entries,
                built.runnable_titles,
                shuffle,
                config.agent_idle_secs,
            )
            .with_roster(built.roster)
            .with_local_audio(config.runner.local_audio),
        );
        let stop = Arc::new(AtomicBool::new(false));

        let supervisor = SupervisorHandle::spawn(
            config.runner,
            state.clone(),
            session.clone(),
            Arc::clone(&stop),
        )
        .map_err(|e| StartError::Other(format!("spawn supervisor: {e}")))?;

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
                StartError::Other(format!("spawn tv-http thread: {e}"))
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

fn serve_static_asset<W: Write + ?Sized>(
    stream: &mut W,
    content_type: &str,
    cache_control: &str,
    body: &[u8],
    head_only: bool,
) -> io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 200 OK\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: {cache_control}\r\n\
         Connection: close\r\n\r\n",
        body.len()
    )?;
    if !head_only && !body.is_empty() {
        stream.write_all(body)?;
    }
    stream.flush()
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

    // Embedded Rust-to-WASM `/tv` web client at `/` and `/tv`.
    if matches!(req.method.as_str(), "GET" | "HEAD")
        && matches!(req.path.as_str(), "/" | "/tv" | "/tv/")
    {
        let _ = serve_static_asset(
            &mut stream,
            "text/html; charset=utf-8",
            "no-store",
            TV_HTML.as_bytes(),
            req.method == "HEAD",
        );
        return;
    }

    // Embedded zero-crate Rust-to-WASM engine at `/tv.wasm`.
    if matches!(req.method.as_str(), "GET" | "HEAD") && req.path == "/tv.wasm" {
        let _ = serve_static_asset(
            &mut stream,
            "application/wasm",
            "no-cache",
            TV_WASM,
            req.method == "HEAD",
        );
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

fn call_supervisor_with<F>(
    send_supervisor: F,
    build: impl FnOnce(mpsc::SyncSender<Result<(), String>>) -> SupervisorCmd,
) -> Result<(), HttpResponse>
where
    F: FnOnce(SupervisorCmd) -> Result<(), HttpResponse>,
{
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    send_supervisor(build(reply_tx))?;
    match reply_rx.recv_timeout(SUPERVISOR_CMD_TIMEOUT) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => {
            let code = if e.starts_with("native game ") {
                409
            } else {
                503
            };
            Err(HttpResponse::error_json(code, &e))
        }
        Err(_) => Err(HttpResponse::error_json(
            504,
            "timed out waiting for supervisor command",
        )),
    }
}

fn call_supervisor_status_with<F>(
    send_supervisor: F,
    build: impl FnOnce(mpsc::SyncSender<Result<(), (u16, String)>>) -> SupervisorCmd,
) -> Result<(), HttpResponse>
where
    F: FnOnce(SupervisorCmd) -> Result<(), HttpResponse>,
{
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    send_supervisor(build(reply_tx))?;
    match reply_rx.recv_timeout(SUPERVISOR_CMD_TIMEOUT) {
        Ok(Ok(())) => Ok(()),
        Ok(Err((code, msg))) => Err(HttpResponse::error_json(code, &msg)),
        Err(_) => Err(HttpResponse::error_json(
            504,
            "timed out waiting for supervisor command",
        )),
    }
}

fn native_running_conflict(state: &SharedState) -> Option<HttpResponse> {
    state.read(|s| {
        s.native_playing.as_ref().map(|native| {
            HttpResponse::error_json(
                409,
                &format!(
                    "native game `{}` is running; close it first",
                    native.title_name
                ),
            )
        })
    })
}

/// Dispatch one `/api/tv/*` control request using an injected child HTTP
/// transport, monotonic millisecond clock callback, and supervisor command
/// sender. Captures a fresh timestamp AFTER blocking `next`/`prev`/`tune`
/// supervisor commands so `status_json_at` reflects post-switch time (#496).
pub fn dispatch_tv_api_with_clock<T, C, F>(
    req: &ParsedRequest,
    state: &SharedState,
    transport: &T,
    mut now_ms_fn: C,
    send_supervisor: F,
) -> HttpResponse
where
    T: ChildHttpTransport + ?Sized,
    C: FnMut() -> u64,
    F: FnOnce(SupervisorCmd) -> Result<(), HttpResponse>,
{
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/tv/status") => HttpResponse::json(200, state.status_json_at(now_ms_fn())),
        ("GET", "/api/tv/playlist") => HttpResponse::json(200, state.playlist_json()),
        ("GET", "/api/tv/roster") => HttpResponse::json(200, state.roster_json()),
        ("POST", "/api/tv/next") => {
            if let Err(resp) =
                call_supervisor_with(send_supervisor, |reply| SupervisorCmd::Next { reply })
            {
                return resp;
            }
            let now_ms = now_ms_fn();
            HttpResponse::json(200, state.status_json_at(now_ms))
        }
        ("POST", "/api/tv/prev") => {
            if let Err(resp) =
                call_supervisor_with(send_supervisor, |reply| SupervisorCmd::Prev { reply })
            {
                return resp;
            }
            let now_ms = now_ms_fn();
            HttpResponse::json(200, state.status_json_at(now_ms))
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
            let target = match state.read(|s| s.find_tune_target(index, title, route, agent, human))
            {
                Ok(t) => t,
                Err(e) => return HttpResponse::error_json(404, &e),
            };
            if let Err(resp) = call_supervisor_with(send_supervisor, |reply| SupervisorCmd::Tune {
                target,
                agent,
                human,
                reply,
            }) {
                return resp;
            }
            let now_ms = now_ms_fn();
            HttpResponse::json(200, state.status_json_at(now_ms))
        }
        ("POST", "/api/tv/launch-native") => {
            let obj = match parse_optional_json_object(&req.body) {
                Ok(o) => o,
                Err(resp) => return resp,
            };
            let Some(title) = obj
                .get("title")
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return HttpResponse::error_json(
                    400,
                    "`title` is required and must be a non-empty string",
                );
            };
            let audio = match obj.get("audio") {
                None | Some(JsonValue::Null) => true,
                Some(JsonValue::Bool(b)) => *b,
                Some(_) => return HttpResponse::error_json(400, "`audio` must be a boolean"),
            };
            let resolved = match state.read(|s| s.resolve_runnable_title(title)) {
                Ok(t) => t,
                Err(e) => return HttpResponse::error_json(404, &e),
            };
            if let Err(resp) =
                call_supervisor_status_with(send_supervisor, |reply| SupervisorCmd::LaunchNative {
                    title: resolved.key,
                    audio,
                    reply,
                })
            {
                return resp;
            }
            let now_ms = now_ms_fn();
            HttpResponse::json(200, state.status_json_at(now_ms))
        }
        ("POST", "/api/tv/takeover") => {
            // Capture generation before blocking child I/O and re-check under lock
            // so a concurrent channel switch or idle/mid-switch state cannot leave
            // TvState.mode out of sync with the child.
            let (gen_before, maybe_addr) = state.active_child();
            let Some(addr) = maybe_addr else {
                if let Some(conflict) = native_running_conflict(state) {
                    return conflict;
                }
                return HttpResponse::error_json(409, "no active game ready for takeover; retry");
            };
            if let Err(e) =
                apply_child_mode_effect_via(transport, addr, ChildModeEffect::HumanTakeover)
            {
                return HttpResponse::error_json(503, &format!("child takeover failed: {e}"));
            }
            let committed = state.write(|s| {
                if s.generation != gen_before {
                    return false;
                }
                let _ = s.human_takeover();
                if let Some(np) = &mut s.now_playing {
                    np.route_active = false;
                }
                true
            });
            if !committed {
                return HttpResponse::error_json(409, "channel switched during takeover; retry");
            }
            let now_ms = now_ms_fn();
            HttpResponse::json(200, state.status_json_at(now_ms))
        }
        ("POST", "/api/tv/release") => {
            let now_ms = now_ms_fn();
            state.write(|s| s.human_release(now_ms));
            HttpResponse::json(200, state.status_json_at(now_ms))
        }
        ("POST", "/api/tv/agent/claim") => {
            let (gen_before, needs_abort, maybe_addr) = state.read(|s| {
                (
                    s.generation,
                    s.mode == TvMode::Script,
                    s.now_playing.as_ref().and_then(|np| np.child_addr),
                )
            });
            let Some(addr) = maybe_addr else {
                if let Some(conflict) = native_running_conflict(state) {
                    return conflict;
                }
                return HttpResponse::error_json(
                    409,
                    "no active game ready for agent claim; retry",
                );
            };
            if needs_abort {
                if let Err(e) =
                    apply_child_mode_effect_via(transport, addr, ChildModeEffect::AbortRoute)
                {
                    return HttpResponse::error_json(
                        503,
                        &format!("child agent claim abort_route failed: {e}"),
                    );
                }
            }
            let now_ms = now_ms_fn();
            let committed = state.write(|s| {
                if s.generation != gen_before {
                    return false;
                }
                if !needs_abort
                    && s.mode == TvMode::Script
                    && s.now_playing
                        .as_ref()
                        .and_then(|np| np.child_addr)
                        .is_some()
                {
                    return false;
                }
                let _ = s.claim_agent(now_ms);
                if needs_abort {
                    if let Some(np) = &mut s.now_playing {
                        np.route_active = false;
                    }
                }
                true
            });
            if !committed {
                return HttpResponse::error_json(409, "channel switched during agent claim; retry");
            }
            HttpResponse::json(200, state.status_json_at(now_ms))
        }
        ("POST", "/api/tv/agent/release") => {
            state.write(TvState::release_agent);
            HttpResponse::json(200, state.status_json_at(now_ms_fn()))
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
            state.write(|s| s.set_shuffle(enabled));
            HttpResponse::json(200, state.status_json_at(now_ms_fn()))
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
            state.write(|s| s.set_cycle_paused(paused));
            HttpResponse::json(200, state.status_json_at(now_ms_fn()))
        }
        ("POST", "/api/tv/refresh-playlist") => {
            if let Err(resp) = call_supervisor_with(send_supervisor, |reply| {
                SupervisorCmd::RefreshPlaylist { reply }
            }) {
                return resp;
            }
            HttpResponse::json(200, state.playlist_json())
        }
        _ => HttpResponse::error_json(404, &format!("no route for {} {}", req.method, req.path)),
    }
}

/// Dispatch one `/api/tv/*` control request using an injected child HTTP
/// transport, fixed monotonic millisecond timestamp, and supervisor command sender.
pub fn dispatch_tv_api_with<T, F>(
    req: &ParsedRequest,
    state: &SharedState,
    transport: &T,
    now_ms: u64,
    send_supervisor: F,
) -> HttpResponse
where
    T: ChildHttpTransport + ?Sized,
    F: FnOnce(SupervisorCmd) -> Result<(), HttpResponse>,
{
    dispatch_tv_api_with_clock(req, state, transport, || now_ms, send_supervisor)
}

fn dispatch_tv_api(req: &ParsedRequest, ctx: &ServerContext) -> HttpResponse {
    dispatch_tv_api_with_clock(
        req,
        &ctx.state,
        &RealHttpTransport,
        || ctx.state.now_ms(),
        |cmd| {
            ctx.supervisor_tx
                .send(cmd)
                .map_err(|_| HttpResponse::error_json(503, "supervisor is shutting down"))
        },
    )
}

/// Proxy one standard `/api/*` request through `transport` and write the raw
/// HTTP/1.1 response to `stream`, auto-claiming `Agent` mode on non-human
/// mutating requests.
pub fn handle_proxy_http_with<T, W>(
    req: &ParsedRequest,
    state: &SharedState,
    transport: &T,
    now_ms: u64,
    stream: &mut W,
) where
    T: ChildHttpTransport + ?Sized,
    W: Write + ?Sized,
{
    let (gen_before, maybe_addr) = state.active_child();
    let Some(child_addr) = maybe_addr else {
        let _ = HttpResponse::error_json(503, "no active child").write_to(stream);
        return;
    };

    if is_agent_mutating_request(&req.method, &req.path, &req.body) {
        let needs_abort = state.read(|s| s.mode == TvMode::Script);
        if needs_abort {
            if let Err(e) =
                apply_child_mode_effect_via(transport, child_addr, ChildModeEffect::AbortRoute)
            {
                let _ = HttpResponse::error_json(
                    503,
                    &format!("failed to abort active route on agent claim: {e}"),
                )
                .write_to(stream);
                return;
            }
        }
        let committed = state.write(|s| {
            if s.generation != gen_before {
                return false;
            }
            if !needs_abort && s.mode == TvMode::Script {
                return false;
            }
            let _ = s.claim_agent(now_ms);
            if needs_abort {
                if let Some(np) = &mut s.now_playing {
                    np.route_active = false;
                }
            }
            true
        });
        if !committed {
            let _ = HttpResponse::error_json(409, "channel switched during agent claim; retry")
                .write_to(stream);
            return;
        }
    }

    match forward_http_via(
        transport,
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

fn handle_proxy_http(req: &ParsedRequest, ctx: &ServerContext, stream: &mut TcpStream) {
    handle_proxy_http_with(
        req,
        &ctx.state,
        &RealHttpTransport,
        ctx.state.now_ms(),
        stream,
    );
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

    #[test]
    fn embedded_wasm_and_html_assets_are_valid_and_served_with_expected_headers(
    ) -> Result<(), String> {
        const WASM_MAGIC: [u8; 8] = [0x00, b'a', b's', b'm', 0x01, 0x00, 0x00, 0x00];
        assert!(
            TV_WASM.len() > WASM_MAGIC.len(),
            "embedded tv.wasm must be non-empty"
        );
        assert_eq!(
            TV_WASM.get(..WASM_MAGIC.len()),
            Some(WASM_MAGIC.as_slice()),
            "embedded tv.wasm must start with WebAssembly v1 magic header"
        );

        for needle in [
            "/tv.wasm",
            "/api/stream?fps=60",
            "/api/audio",
            "/api/tv/events",
            "/api/tv/takeover",
            "/api/tv/release",
            "/api/tv/refresh-playlist",
            "/api/tv/launch-native",
        ] {
            assert!(
                TV_HTML.contains(needle),
                "tv.html missing expected reference `{needle}`"
            );
        }

        let mut head_buf = Vec::new();
        serve_static_asset(&mut head_buf, "application/wasm", "no-cache", TV_WASM, true)
            .map_err(|e| e.to_string())?;
        let head_str = String::from_utf8(head_buf).map_err(|e| e.to_string())?;
        assert!(head_str.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(head_str.contains("Content-Type: application/wasm\r\n"));
        assert!(head_str.contains("Cache-Control: no-cache\r\n"));
        assert!(head_str.contains(&format!("Content-Length: {}\r\n", TV_WASM.len())));
        assert!(head_str.ends_with("\r\n\r\n"));

        let mut get_buf = Vec::new();
        serve_static_asset(&mut get_buf, "application/wasm", "no-cache", TV_WASM, false)
            .map_err(|e| e.to_string())?;
        assert!(get_buf.ends_with(TV_WASM));
        Ok(())
    }

    #[test]
    fn wasm_decoders_match_core_ws_video_delta_and_audio_encoders_bit_for_bit() -> Result<(), String>
    {
        use lego_legacy_core::control::ws::{
            encode_audio_frame, encode_binary_frame_with_pointer_state, encode_xor_rle,
            FRAME_FLAG_PNG_KEYFRAME, FRAME_FLAG_XOR_RLE_DELTA,
        };
        use lego_tv_wasm::audio::AudioDecoder;
        use lego_tv_wasm::video::{ProcessOutcome, VideoDecoder};

        let (w, h) = (32u32, 24u32);
        let pixels = (w * h) as usize;
        let mut bgra1 = Vec::with_capacity(pixels * 4);
        for i in 0..pixels {
            bgra1.extend_from_slice(&[
                (i as u8).wrapping_mul(11),
                (i as u8).wrapping_mul(17),
                (i as u8).wrapping_mul(23),
                0xff,
            ]);
        }
        let mut bgra2 = bgra1.clone();
        for px in (0..pixels).step_by(5) {
            let base = px * 4;
            if let Some(chunk) = bgra2.get_mut(base..base + 4) {
                for b in chunk {
                    *b = b.wrapping_add(37);
                }
            }
        }
        let bgra_to_rgba = |bgra: &[u8]| -> Vec<u8> {
            let mut out = Vec::with_capacity(bgra.len());
            let (chunks, _) = bgra.as_chunks::<4>();
            for &[b, g, r, _] in chunks {
                out.extend_from_slice(&[r, g, b, 255]);
            }
            out
        };

        let mut vdec = VideoDecoder::new();
        let kf_png = lego_legacy_core::png::encode(w, h, &bgra1);
        let kf_wire = encode_binary_frame_with_pointer_state(
            FRAME_FLAG_PNG_KEYFRAME,
            10,
            w,
            h,
            (12, 18),
            true,
            false,
            &kf_png,
        );
        let kf_res = vdec
            .process_slice(&kf_wire, 1000.0)
            .map_err(|e| format!("kf parse: {e:?}"))?;
        assert_eq!(
            kf_res,
            ProcessOutcome::Keyframe {
                width: w,
                height: h
            }
        );
        assert!(vdec.has_keyframe());
        assert_eq!(vdec.framebuffer(), bgra_to_rgba(&bgra1).as_slice());

        let delta_payload = encode_xor_rle(&bgra1, &bgra2)?;
        let delta_wire = encode_binary_frame_with_pointer_state(
            FRAME_FLAG_XOR_RLE_DELTA,
            11,
            w,
            h,
            (15, 20),
            true,
            true,
            &delta_payload,
        );
        let delta_res = vdec
            .process_slice(&delta_wire, 1016.0)
            .map_err(|e| format!("delta apply: {e:?}"))?;
        assert_eq!(delta_res, ProcessOutcome::DeltaApplied);
        assert_eq!(vdec.framebuffer(), bgra_to_rgba(&bgra2).as_slice());
        assert_eq!(
            (vdec.last_flip(), vdec.pointer_x(), vdec.pointer_y()),
            (11, 15, 20)
        );
        assert!(vdec.pointer_shown());
        assert!(vdec.cursor_blank());
        assert!(!vdec.cursor_visible());

        // Audio parity against core::control::ws::encode_audio_frame
        let samples: Vec<i16> = vec![16_384, -16_384, 8_192, -8_192];
        let a_wire1 = encode_audio_frame(1, lego_legacy_core::sound::RATE, &samples);
        let a_wire2 = encode_audio_frame(2, lego_legacy_core::sound::RATE, &samples);
        let mut adec = AudioDecoder::new();
        let r1 = adec
            .decode_slice(&a_wire1)
            .map_err(|e| format!("audio1: {e:?}"))?;
        assert_eq!((r1.seq, r1.sample_rate_hz, r1.frames), (1, 22_050, 2));
        assert!(r1.discontinuity);
        let r2 = adec
            .decode_slice(&a_wire2)
            .map_err(|e| format!("audio2: {e:?}"))?;
        assert_eq!((r2.seq, r2.frames), (2, 2));
        assert!(!r2.discontinuity);
        let l0 = adec.left().first().copied().unwrap_or(0.0);
        let r0 = adec.right().first().copied().unwrap_or(0.0);
        assert!((l0 - 0.5).abs() < 1e-6);
        assert!((r0 - (-0.5)).abs() < 1e-6);
        Ok(())
    }

    fn make_req(method: &str, path: &str, body: &[u8]) -> ParsedRequest {
        ParsedRequest {
            method: method.to_owned(),
            path: path.to_owned(),
            raw_target: path.to_owned(),
            headers: BTreeMap::new(),
            body: body.to_vec(),
        }
    }

    fn parse_response_json(resp: HttpResponse) -> Result<(u16, JsonValue), String> {
        let mut wire = Vec::new();
        resp.write_to(&mut wire).map_err(|e| e.to_string())?;
        let sep = wire
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or("missing HTTP header terminator")?;
        let head =
            std::str::from_utf8(wire.get(..sep).ok_or("head slice")?).map_err(|e| e.to_string())?;
        let status = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u16>().ok())
            .ok_or("missing status code")?;
        let body = std::str::from_utf8(wire.get(sep + 4..).unwrap_or_default())
            .map_err(|e| e.to_string())?;
        let json = parse_json(body)?;
        Ok((status, json))
    }

    #[test]
    fn dispatch_tv_api_serves_roster_and_local_audio() -> Result<(), String> {
        use crate::playlist::{
            roster_from_runnable_override, PlaylistEntry, RouteSource, RunnableTitle,
        };

        let entries = vec![
            PlaylistEntry {
                title_key: "lego-racers".to_owned(),
                title_name: "LEGO Racers".to_owned(),
                route_name: "first-race".to_owned(),
                source: RouteSource::Bundled(""),
                max_flip: 900,
                events: 10,
            },
            PlaylistEntry {
                title_key: "lego-island".to_owned(),
                title_name: "LEGO Island".to_owned(),
                route_name: "pizza-delivery".to_owned(),
                source: RouteSource::Bundled(""),
                max_flip: 500,
                events: 8,
            },
        ];
        let titles = vec![
            RunnableTitle {
                key: "lego-racers".to_owned(),
                name: "LEGO Racers".to_owned(),
            },
            RunnableTitle {
                key: "lego-island".to_owned(),
                name: "LEGO Island".to_owned(),
            },
        ];
        let roster = roster_from_runnable_override(&titles);
        let state = SharedState::new(
            TvState::new(entries, titles, false, 300)
                .with_roster(roster)
                .with_local_audio(true),
        );

        let (code, roster_val) = parse_response_json(dispatch_tv_api_with(
            &make_req("GET", "/api/tv/roster", b""),
            &state,
            &RealHttpTransport,
            1_000,
            |_| Err(HttpResponse::error_json(500, "unexpected supervisor call")),
        ))?;
        assert_eq!(code, 200);
        let robj = roster_val.as_object().ok_or("roster not object")?;
        assert_eq!(robj.get("ok").and_then(JsonValue::as_bool), Some(true));
        assert_eq!(
            robj.get("ready_titles").and_then(JsonValue::as_u64),
            Some(2)
        );
        assert_eq!(
            robj.get("total_titles").and_then(JsonValue::as_u64),
            Some(9)
        );
        assert_eq!(
            robj.get("local_audio").and_then(JsonValue::as_bool),
            Some(true)
        );
        let arr = robj
            .get("roster")
            .and_then(JsonValue::as_array)
            .ok_or("missing roster array")?;
        assert_eq!(arr.len(), 9);

        let (status_code, status_val) = parse_response_json(dispatch_tv_api_with(
            &make_req("GET", "/api/tv/status", b""),
            &state,
            &RealHttpTransport,
            1_000,
            |_| Err(HttpResponse::error_json(500, "unexpected supervisor call")),
        ))?;
        assert_eq!(status_code, 200);
        assert_eq!(
            status_val
                .as_object()
                .and_then(|o| o.get("local_audio"))
                .and_then(JsonValue::as_bool),
            Some(true)
        );

        let (pl_code, pl_val) = parse_response_json(dispatch_tv_api_with(
            &make_req("GET", "/api/tv/playlist", b""),
            &state,
            &RealHttpTransport,
            1_000,
            |_| Err(HttpResponse::error_json(500, "unexpected supervisor call")),
        ))?;
        assert_eq!(pl_code, 200);
        let pl_roster = pl_val
            .as_object()
            .and_then(|o| o.get("roster"))
            .and_then(JsonValue::as_array)
            .ok_or("playlist missing roster")?;
        assert_eq!(pl_roster.len(), 9);
        Ok(())
    }

    #[test]
    fn dispatch_tv_api_captures_fresh_now_ms_after_blocking_next_prev_and_tune(
    ) -> Result<(), String> {
        use crate::playlist::{PlaylistEntry, RouteSource, RunnableTitle};
        use std::sync::atomic::AtomicU64;

        let entries = vec![
            PlaylistEntry {
                title_key: "lego-racers".to_owned(),
                title_name: "LEGO Racers".to_owned(),
                route_name: "first-race".to_owned(),
                source: RouteSource::Bundled(""),
                max_flip: 900,
                events: 10,
            },
            PlaylistEntry {
                title_key: "lego-island".to_owned(),
                title_name: "LEGO Island".to_owned(),
                route_name: "pizza-delivery".to_owned(),
                source: RouteSource::Bundled(""),
                max_flip: 500,
                events: 8,
            },
        ];
        let titles = vec![
            RunnableTitle {
                key: "lego-racers".to_owned(),
                name: "LEGO Racers".to_owned(),
            },
            RunnableTitle {
                key: "lego-island".to_owned(),
                name: "LEGO Island".to_owned(),
            },
        ];
        let state = SharedState::new(TvState::new(entries.clone(), titles, false, 300));
        let child_addr: SocketAddr = "127.0.0.1:41240"
            .parse()
            .map_err(|e: std::net::AddrParseError| e.to_string())?;
        let clock_ms = AtomicU64::new(1_000);

        for (path, body, target_idx, started_at, post_now, expected_secs) in [
            ("/api/tv/next", &b"{}"[..], 1usize, 2_000u64, 6_000u64, 4u64),
            (
                "/api/tv/prev",
                &b"{}"[..],
                0usize,
                7_000u64,
                10_000u64,
                3u64,
            ),
            (
                "/api/tv/tune",
                &b"{\"index\":1}"[..],
                1usize,
                12_000u64,
                17_000u64,
                5u64,
            ),
        ] {
            clock_ms.store(started_at - 1_000, Ordering::Relaxed);
            let resp = dispatch_tv_api_with_clock(
                &make_req("POST", path, body),
                &state,
                &RealHttpTransport,
                || clock_ms.load(Ordering::Relaxed),
                |cmd| {
                    // Simulate blocking child startup advancing the monotonic clock.
                    state.write(|s| {
                        s.begin_segment(target_idx, &entries[target_idx], child_addr, started_at);
                    });
                    clock_ms.store(post_now, Ordering::Relaxed);
                    match cmd {
                        SupervisorCmd::Next { reply }
                        | SupervisorCmd::Prev { reply }
                        | SupervisorCmd::Tune { reply, .. } => {
                            let _ = reply.send(Ok(()));
                        }
                        _ => return Err(HttpResponse::error_json(500, "unexpected cmd")),
                    }
                    Ok(())
                },
            );
            let (code, val) = parse_response_json(resp)?;
            assert_eq!(code, 200, "path={path}");
            let started_secs = val
                .as_object()
                .and_then(|o| o.get("now_playing"))
                .and_then(JsonValue::as_object)
                .and_then(|np| np.get("started_secs"))
                .and_then(JsonValue::as_u64);
            assert_eq!(
                started_secs,
                Some(expected_secs),
                "expected fresh post-command timestamp for {path}"
            );
        }
        Ok(())
    }

    #[test]
    fn takeover_and_agent_claim_reject_stale_generation_toctou() -> Result<(), String> {
        use crate::playlist::{PlaylistEntry, RouteSource, RunnableTitle};

        struct RacingTransport {
            state: SharedState,
            next_entry: PlaylistEntry,
            next_addr: SocketAddr,
        }
        impl ChildHttpTransport for RacingTransport {
            type Stream = io::Cursor<Vec<u8>>;
            fn exchange(
                &self,
                _addr: SocketAddr,
                _request_wire: &[u8],
                _timeout: Duration,
            ) -> Result<Self::Stream, String> {
                // Simulate supervisor switching channels while `POST /api/mode` is in flight.
                self.state.write(|s| {
                    s.begin_segment(0, &self.next_entry, self.next_addr, 2_000);
                });
                let body = r#"{"ok":true}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                Ok(io::Cursor::new(resp.into_bytes()))
            }
        }

        let entry = PlaylistEntry {
            title_key: "lego-racers".to_owned(),
            title_name: "LEGO Racers".to_owned(),
            route_name: "first-race".to_owned(),
            source: RouteSource::Bundled(""),
            max_flip: 500,
            events: 10,
        };
        let title = RunnableTitle {
            key: "lego-racers".to_owned(),
            name: "LEGO Racers".to_owned(),
        };
        let addr1: SocketAddr = "127.0.0.1:41001"
            .parse()
            .map_err(|e: std::net::AddrParseError| e.to_string())?;
        let addr2: SocketAddr = "127.0.0.1:41002"
            .parse()
            .map_err(|e: std::net::AddrParseError| e.to_string())?;

        for path in ["/api/tv/takeover", "/api/tv/agent/claim"] {
            let state = SharedState::new(TvState::new(
                vec![entry.clone()],
                vec![title.clone()],
                false,
                300,
            ));
            state.write(|s| s.begin_segment(0, &entry, addr1, 1_000));
            let transport = RacingTransport {
                state: state.clone(),
                next_entry: entry.clone(),
                next_addr: addr2,
            };
            let req = ParsedRequest {
                method: "POST".to_owned(),
                path: path.to_owned(),
                raw_target: path.to_owned(),
                headers: BTreeMap::new(),
                body: Vec::new(),
            };
            let resp = dispatch_tv_api_with(&req, &state, &transport, 2_500, |_| {
                Err(HttpResponse::error_json(500, "unused"))
            });
            let mut wire = Vec::new();
            resp.write_to(&mut wire).map_err(|e| e.to_string())?;
            let wire_str = String::from_utf8(wire).map_err(|e| e.to_string())?;
            assert!(
                wire_str.starts_with("HTTP/1.1 409 "),
                "expected 409 Conflict on generation race for {path}, got:\n{wire_str}"
            );
            state.read(|s| {
                assert_eq!(
                    s.mode,
                    TvMode::Script,
                    "{path} must not mutate mode on race"
                );
                assert!(
                    !s.agent_claimed,
                    "{path} must not mutate agent_claimed on race"
                );
                assert_eq!(s.generation, 2);
                assert_eq!(
                    s.now_playing.as_ref().map(|np| np.route_active),
                    Some(true),
                    "{path} must preserve new generation's route_active"
                );
            });
        }
        Ok(())
    }

    #[test]
    fn builds_handoff_tune_body_and_display_url() {
        assert_eq!(build_handoff_tune_body(None, None), None);
        assert_eq!(
            build_handoff_tune_body(Some("racers"), None).as_deref(),
            Some(r#"{"title":"racers"}"#)
        );
        assert_eq!(
            build_handoff_tune_body(Some("racers"), Some(Path::new("/a/b/first-race.route")))
                .as_deref(),
            Some(r#"{"title":"racers","route":"first-race"}"#)
        );
        assert_eq!(
            build_handoff_tune_body(None, Some(Path::new("pizza-delivery"))).as_deref(),
            Some(r#"{"route":"pizza-delivery"}"#)
        );

        let loop_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 7777);
        assert_eq!(
            display_tv_url_for_handoff("127.0.0.1:7777", loop_addr),
            "http://127.0.0.1:7777/tv"
        );
        assert_eq!(
            display_tv_url_for_handoff("0.0.0.0:7777", loop_addr),
            "http://127.0.0.1:7777/tv"
        );
    }

    #[test]
    fn launch_native_validates_request_maps_400_404_409_and_blocks_competing_controls(
    ) -> Result<(), String> {
        use crate::playlist::{PlaylistEntry, RouteSource, RunnableTitle};

        let entries = vec![PlaylistEntry {
            title_key: "lego-racers".to_owned(),
            title_name: "LEGO Racers".to_owned(),
            route_name: "first-race".to_owned(),
            source: RouteSource::Bundled(""),
            max_flip: 500,
            events: 10,
        }];
        let titles = vec![RunnableTitle {
            key: "lego-racers".to_owned(),
            name: "LEGO Racers".to_owned(),
        }];
        let state = SharedState::new(TvState::new(entries, titles, false, 300));

        // 1. Missing/empty title -> 400 Bad Request.
        for bad_body in [
            &b"{}"[..],
            &b"{\"title\":\"   \"}"[..],
            &b"{\"title\":\"racers\",\"audio\":\"yes\"}"[..],
        ] {
            let (code, _) = parse_response_json(dispatch_tv_api_with(
                &make_req("POST", "/api/tv/launch-native", bad_body),
                &state,
                &RealHttpTransport,
                1_000,
                |_| Err(HttpResponse::error_json(500, "unexpected supervisor call")),
            ))?;
            assert_eq!(
                code,
                400,
                "expected 400 for body {:?}",
                std::str::from_utf8(bad_body)
            );
        }

        // 2. Unknown title -> 404 Not Found.
        let (code_404, _) = parse_response_json(dispatch_tv_api_with(
            &make_req(
                "POST",
                "/api/tv/launch-native",
                br#"{"title":"not-a-game"}"#,
            ),
            &state,
            &RealHttpTransport,
            1_000,
            |_| Err(HttpResponse::error_json(500, "unexpected supervisor call")),
        ))?;
        assert_eq!(code_404, 404);

        // 3. Valid title launches native with default audio=true and returns 200 with native_playing.
        let (code_ok, val_ok) = parse_response_json(dispatch_tv_api_with(
            &make_req("POST", "/api/tv/launch-native", br#"{"title":"racers"}"#),
            &state,
            &RealHttpTransport,
            4_500,
            |cmd| match cmd {
                SupervisorCmd::LaunchNative {
                    title,
                    audio,
                    reply,
                } => {
                    assert_eq!(title, "lego-racers");
                    assert!(audio, "audio must default to true");
                    state.write(|s| s.begin_native(&title, "LEGO Racers", 5555, 2_000));
                    let _ = reply.send(Ok(()));
                    Ok(())
                }
                _ => Err(HttpResponse::error_json(500, "unexpected cmd")),
            },
        ))?;
        assert_eq!(code_ok, 200);
        let native_obj = val_ok
            .as_object()
            .and_then(|o| o.get("native_playing"))
            .and_then(JsonValue::as_object)
            .ok_or("missing native_playing in 200 response")?;
        assert_eq!(
            native_obj.get("title").and_then(JsonValue::as_str),
            Some("lego-racers")
        );
        assert_eq!(
            native_obj.get("pid").and_then(JsonValue::as_u64),
            Some(5555)
        );
        assert_eq!(
            native_obj.get("started_secs").and_then(JsonValue::as_u64),
            Some(2)
        );

        // 4. While native_playing is active, supervisor returns 409 for launch-native/tune/next/prev
        //    (so exited native processes can be reaped immediately without stale pre-check 409s),
        //    and takeover/agent/claim return 409 because no active headless child exists.
        for (path, body) in [
            ("/api/tv/launch-native", &br#"{"title":"lego-racers"}"#[..]),
            ("/api/tv/tune", &br#"{"title":"lego-racers"}"#[..]),
            ("/api/tv/next", &b"{}"[..]),
            ("/api/tv/prev", &b"{}"[..]),
            ("/api/tv/takeover", &b"{}"[..]),
            ("/api/tv/agent/claim", &b"{}"[..]),
        ] {
            let (code, _) = parse_response_json(dispatch_tv_api_with(
                &make_req("POST", path, body),
                &state,
                &RealHttpTransport,
                5_000,
                |cmd| {
                    match cmd {
                        SupervisorCmd::LaunchNative { reply, .. } => {
                            let _ = reply.send(Err((
                                409,
                                "native game `LEGO Racers` is already running; close it first"
                                    .to_owned(),
                            )));
                        }
                        SupervisorCmd::Next { reply }
                        | SupervisorCmd::Prev { reply }
                        | SupervisorCmd::Tune { reply, .. } => {
                            let _ = reply
                                .send(Err("native game `LEGO Racers` is running; close it first"
                                    .to_owned()));
                        }
                        _ => {
                            return Err(HttpResponse::error_json(500, "unexpected supervisor call"))
                        }
                    }
                    Ok(())
                },
            ))?;
            assert_eq!(
                code, 409,
                "expected 409 Conflict for {path} while native running"
            );
        }
        Ok(())
    }
}
