//! HTTP/1.1 reverse proxy, child control helpers, and persistent RFC 6455
//! WebSocket relays (`/api/stream`, `/api/audio`) for `lego-tv` (#461).

use crate::state::{ChildModeEffect, SharedState};
use lego_legacy_core::control::http::HttpResponse;
use lego_legacy_core::control::json::{parse_json, JsonValue};
use lego_legacy_core::control::ws::{
    read_client_frame, websocket_accept_key, write_handshake_response, write_ws_frame,
    WsClientFrame, OPCODE_BINARY, OPCODE_CLOSE, OPCODE_PING, OPCODE_PONG, OPCODE_TEXT,
};
use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Upper bound on proxied HTTP response body size (32 MiB).
const MAX_PROXY_BODY_BYTES: usize = 32 * 1024 * 1024;
/// Upper bound on a single upstream WS payload (64 MiB).
pub const MAX_WS_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;
/// RFC 6455 client key used when dialing child WebSocket endpoints.
pub const UPSTREAM_WS_KEY: &str = "bGVnby10di11cHN0cmVhbQ==";
/// Socket write timeout for streaming clients.
const STREAM_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
/// Upstream WS poll slice so generation switches and shutdowns wake promptly.
const UPSTREAM_POLL_SLICE: Duration = Duration::from_millis(25);
/// Keepalive ping cadence in milliseconds for idle downstream WS clients.
pub const KEEPALIVE_INTERVAL_MS: u64 = 10_000;
/// Minimum interval in milliseconds between active-stream downstream control polls.
const CTRL_POLL_INTERVAL_MS: u64 = 80;
/// Maximum consecutive `WouldBlock`/`TimedOut` retries mid-frame before failing.
pub const MAX_MID_FRAME_RETRIES: u32 = 80;
/// Maximum consecutive `WouldBlock`/`TimedOut` retries reading a handshake line (~3s at 25ms).
const MAX_HANDSHAKE_LINE_RETRIES: u32 = 120;
/// Upper bound on a single HTTP handshake header line (8 KiB).
const MAX_HANDSHAKE_LINE_BYTES: usize = 8 * 1024;

/// Raw HTTP response read from an upstream child control server.
#[derive(Clone, Debug)]
pub struct RawHttpResponse {
    pub status: u16,
    pub reason: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// Upstream `Content-Length` preserved for `HEAD` responses (where `body` is empty).
    pub content_length_override: Option<usize>,
}

impl RawHttpResponse {
    /// Write this upstream response verbatim to a downstream client stream.
    ///
    /// # Errors
    /// Returns any I/O error writing to `writer`.
    pub fn write_to<W: Write + ?Sized>(&self, writer: &mut W, head_only: bool) -> io::Result<()> {
        let content_type = self
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
            .map_or("application/octet-stream", |(_, v)| v.as_str());
        let content_length = if head_only {
            self.content_length_override.unwrap_or(self.body.len())
        } else {
            self.body.len()
        };
        write!(
            writer,
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n",
            self.status,
            self.reason,
            content_type,
            content_length
        )?;
        for (k, v) in &self.headers {
            if k.eq_ignore_ascii_case("content-type")
                || k.eq_ignore_ascii_case("content-length")
                || k.eq_ignore_ascii_case("connection")
                || k.eq_ignore_ascii_case("cache-control")
                || k.eq_ignore_ascii_case("transfer-encoding")
            {
                continue;
            }
            write!(writer, "{k}: {v}\r\n")?;
        }
        writer.write_all(b"\r\n")?;
        if !head_only && !self.body.is_empty() {
            writer.write_all(&self.body)?;
        }
        writer.flush()
    }
}

/// Return `true` when an incoming `/api/*` HTTP request is an external non-human
/// mutating call that should auto-claim `Agent` mode.
///
/// Covers every mutating `POST` control route from `core/src/control/http.rs`.
/// Requests carrying `"source": "human"` (and `/api/mode` requests setting
/// `"owner": "human"` or `"shared"` without `"source": "agent"`) never claim
/// `Agent` mode so human `/tv` UI controls cannot poison `agent_claimed`.
#[must_use]
pub fn is_agent_mutating_request(method: &str, path: &str, body: &[u8]) -> bool {
    if !method.eq_ignore_ascii_case("POST") {
        return false;
    }
    let is_mutating_route = matches!(
        path,
        "/api/act"
            | "/api/pipe"
            | "/api/clear-queue"
            | "/api/step"
            | "/api/wait"
            | "/api/mode"
            | "/api/agent-state"
            | "/api/bookmark"
            | "/api/rewind"
            | "/api/snapshot"
            | "/api/restore"
    );
    if !is_mutating_route {
        return false;
    }
    if body_has_human_source(body) {
        return false;
    }
    if path == "/api/mode" && body_is_human_mode_request(body) {
        return false;
    }
    true
}

fn body_has_human_source(body: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(body) else {
        return false;
    };
    let Ok(val) = parse_json(text.trim()) else {
        return false;
    };
    val.as_object()
        .and_then(|obj| obj.get("source"))
        .and_then(JsonValue::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("human"))
}

fn body_is_human_mode_request(body: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(body) else {
        return false;
    };
    let Ok(val) = parse_json(text.trim()) else {
        return false;
    };
    let Some(obj) = val.as_object() else {
        return false;
    };
    if obj
        .get("source")
        .and_then(JsonValue::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("agent"))
    {
        return false;
    }
    obj.get("owner")
        .and_then(JsonValue::as_str)
        .is_some_and(|o| o.eq_ignore_ascii_case("human") || o.eq_ignore_ascii_case("shared"))
}

/// Transport seam for exchanging raw HTTP/1.1 bytes with a child control server (`PROG-043`).
pub trait ChildHttpTransport {
    type Stream: io::Read;

    /// Send `request_wire` to `addr` within `timeout` and return the raw response stream.
    ///
    /// # Errors
    /// Returns a descriptive transport error if connecting, writing, or timing out fails.
    fn exchange(
        &self,
        addr: SocketAddr,
        request_wire: &[u8],
        timeout: Duration,
    ) -> Result<Self::Stream, String>;
}

/// Production TCP transport for child HTTP/1.1 control traffic.
#[derive(Clone, Copy, Debug, Default)]
pub struct RealHttpTransport;

impl ChildHttpTransport for RealHttpTransport {
    type Stream = TcpStream;

    fn exchange(
        &self,
        addr: SocketAddr,
        request_wire: &[u8],
        timeout: Duration,
    ) -> Result<Self::Stream, String> {
        let mut stream = TcpStream::connect_timeout(&addr, timeout.min(Duration::from_secs(3)))
            .map_err(|e| format!("connect child {addr}: {e}"))?;
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        stream
            .write_all(request_wire)
            .map_err(|e| format!("write request to child: {e}"))?;
        stream
            .flush()
            .map_err(|e| format!("flush request to child: {e}"))?;
        Ok(stream)
    }
}

/// Format an HTTP/1.1 request wire buffer for forwarding to `child_addr`.
#[must_use]
pub fn format_http_request(
    child_addr: SocketAddr,
    method: &str,
    raw_target: &str,
    req_headers: &BTreeMap<String, String>,
    body: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(128 + body.len());
    let _ = write!(
        out,
        "{method} {raw_target} HTTP/1.1\r\nHost: {child_addr}\r\nConnection: close\r\n"
    );
    if let Some(ct) = req_headers.get("content-type") {
        let _ = write!(out, "Content-Type: {ct}\r\n");
    } else if !body.is_empty() {
        out.extend_from_slice(b"Content-Type: application/json\r\n");
    }
    if let Some(auth) = req_headers.get("authorization") {
        let _ = write!(out, "Authorization: {auth}\r\n");
    }
    if !body.is_empty() || method.eq_ignore_ascii_case("POST") {
        let _ = write!(out, "Content-Length: {}\r\n", body.len());
    }
    out.extend_from_slice(b"\r\n");
    if !body.is_empty() {
        out.extend_from_slice(body);
    }
    out
}

/// Forward an HTTP/1.1 request to `child_addr` via `transport` and return the parsed response.
///
/// # Errors
/// Returns an error if the transport exchange or reading/parsing the upstream response fails.
pub fn forward_http_via<T: ChildHttpTransport + ?Sized>(
    transport: &T,
    child_addr: SocketAddr,
    method: &str,
    raw_target: &str,
    req_headers: &BTreeMap<String, String>,
    body: &[u8],
    timeout: Duration,
) -> Result<RawHttpResponse, String> {
    let wire = format_http_request(child_addr, method, raw_target, req_headers, body);
    let stream = transport.exchange(child_addr, &wire, timeout)?;
    read_raw_http_response(stream, method.eq_ignore_ascii_case("HEAD"))
}

/// Forward an HTTP/1.1 request to `child_addr` and return the parsed upstream response.
///
/// # Errors
/// Returns an error if connecting, writing, or reading/parsing the upstream response fails.
pub fn forward_http_to_child(
    child_addr: SocketAddr,
    method: &str,
    raw_target: &str,
    req_headers: &BTreeMap<String, String>,
    body: &[u8],
    timeout: Duration,
) -> Result<RawHttpResponse, String> {
    forward_http_via(
        &RealHttpTransport,
        child_addr,
        method,
        raw_target,
        req_headers,
        body,
        timeout,
    )
}

fn read_raw_http_response<R: Read>(stream: R, head_only: bool) -> Result<RawHttpResponse, String> {
    read_raw_http_response_with_limit(stream, head_only, MAX_PROXY_BODY_BYTES)
}

fn read_chunked_body<R: BufRead>(reader: &mut R, max_bytes: usize) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .map_err(|e| format!("read chunk size line: {e}"))?;
        if n == 0 {
            return Err("unexpected EOF reading chunked response size".to_owned());
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        let hex_part = trimmed.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(hex_part, 16)
            .map_err(|_| format!("invalid chunk size `{trimmed}`"))?;
        if chunk_len == 0 {
            // Drain optional trailer headers up to terminating blank line.
            loop {
                line.clear();
                let tn = reader
                    .read_line(&mut line)
                    .map_err(|e| format!("read chunked trailer: {e}"))?;
                if tn == 0 || line.trim_end_matches(['\r', '\n']).is_empty() {
                    break;
                }
            }
            break;
        }
        if body
            .len()
            .checked_add(chunk_len)
            .is_none_or(|total| total > max_bytes)
        {
            return Err(format!(
                "chunked child response exceeds {max_bytes} byte limit"
            ));
        }
        let start = body.len();
        body.resize(start + chunk_len, 0);
        if let Some(slot) = body.get_mut(start..start + chunk_len) {
            reader
                .read_exact(slot)
                .map_err(|e| format!("read chunked payload ({chunk_len} bytes): {e}"))?;
        }
        // Consume trailing CRLF (or LF) after chunk data.
        line.clear();
        let crlf = reader
            .read_line(&mut line)
            .map_err(|e| format!("read chunk terminator: {e}"))?;
        if crlf == 0 || !line.trim_end_matches(['\r', '\n']).is_empty() {
            return Err("malformed chunked response terminator".to_owned());
        }
    }
    Ok(body)
}

fn read_raw_http_response_with_limit<R: Read>(
    stream: R,
    head_only: bool,
    max_body_bytes: usize,
) -> Result<RawHttpResponse, String> {
    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    let n = reader
        .read_line(&mut status_line)
        .map_err(|e| format!("read child status line: {e}"))?;
    if n == 0 {
        return Err("child closed connection before sending status line".to_owned());
    }
    let trimmed = status_line.trim_end_matches(['\r', '\n']);
    let mut parts = trimmed.splitn(3, ' ');
    let version = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/1.") {
        return Err(format!("malformed child HTTP status line: `{trimmed}`"));
    }
    let status = parts
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| format!("malformed child HTTP status code: `{trimmed}`"))?;
    let reason = parts.next().unwrap_or("OK").to_owned();

    let mut headers = Vec::new();
    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    let mut line = String::new();
    loop {
        line.clear();
        let read = reader
            .read_line(&mut line)
            .map_err(|e| format!("read child response header: {e}"))?;
        if read == 0 {
            break;
        }
        let h = line.trim_end_matches(['\r', '\n']);
        if h.is_empty() {
            break;
        }
        if let Some((name, val)) = h.split_once(':') {
            let k = name.trim().to_owned();
            let v = val.trim().to_owned();
            if k.eq_ignore_ascii_case("content-length") {
                content_length = v.parse::<usize>().ok();
            } else if k.eq_ignore_ascii_case("transfer-encoding")
                && v.split(',')
                    .any(|tok| tok.trim().eq_ignore_ascii_case("chunked"))
            {
                is_chunked = true;
            }
            headers.push((k, v));
        }
    }

    let mut body = Vec::new();
    if !head_only && status != 204 && status != 304 {
        if is_chunked {
            body = read_chunked_body(&mut reader, max_body_bytes)?;
        } else if let Some(len) = content_length {
            if len > max_body_bytes {
                return Err(format!(
                    "child response body {len} exceeds {max_body_bytes} byte limit"
                ));
            }
            body.resize(len, 0);
            reader
                .read_exact(&mut body)
                .map_err(|e| format!("read child response body ({len} bytes): {e}"))?;
        } else {
            let cap = (max_body_bytes as u64).saturating_add(1);
            reader
                .take(cap)
                .read_to_end(&mut body)
                .map_err(|e| format!("read child response body to EOF: {e}"))?;
            if body.len() > max_body_bytes {
                return Err(format!(
                    "child response body exceeds {max_body_bytes} byte limit"
                ));
            }
        }
    }

    Ok(RawHttpResponse {
        status,
        reason,
        headers,
        body,
        content_length_override: if head_only { content_length } else { None },
    })
}

/// Issue a short-timeout `GET <path>` to `child_addr` via `transport` and parse the JSON body.
///
/// # Errors
/// Returns an error if the request fails, returns non-200, or returns invalid JSON.
pub fn child_get_json_via<T: ChildHttpTransport + ?Sized>(
    transport: &T,
    child_addr: SocketAddr,
    path: &str,
    timeout: Duration,
) -> Result<JsonValue, String> {
    let resp = forward_http_via(
        transport,
        child_addr,
        "GET",
        path,
        &BTreeMap::new(),
        &[],
        timeout,
    )?;
    let text =
        String::from_utf8(resp.body).map_err(|e| format!("child GET {path} invalid UTF-8: {e}"))?;
    if resp.status != 200 {
        return Err(format!("child GET {path} returned {}: {text}", resp.status));
    }
    parse_json(&text).map_err(|e| format!("child GET {path} invalid JSON: {e}"))
}

/// Issue a short-timeout `GET <path>` to `child_addr` and parse the JSON body.
///
/// # Errors
/// Returns an error if the request fails, returns non-200, or returns invalid JSON.
pub fn child_get_json(
    child_addr: SocketAddr,
    path: &str,
    timeout: Duration,
) -> Result<JsonValue, String> {
    child_get_json_via(&RealHttpTransport, child_addr, path, timeout)
}

/// Issue a short-timeout `POST <path>` with a JSON body to `child_addr` via `transport`.
///
/// # Errors
/// Returns an error if the request fails or returns non-200.
pub fn child_post_json_via<T: ChildHttpTransport + ?Sized>(
    transport: &T,
    child_addr: SocketAddr,
    path: &str,
    body: &str,
    timeout: Duration,
) -> Result<JsonValue, String> {
    let mut headers = BTreeMap::new();
    headers.insert("content-type".to_owned(), "application/json".to_owned());
    let resp = forward_http_via(
        transport,
        child_addr,
        "POST",
        path,
        &headers,
        body.as_bytes(),
        timeout,
    )?;
    let text = String::from_utf8(resp.body)
        .map_err(|e| format!("child POST {path} invalid UTF-8: {e}"))?;
    if resp.status != 200 {
        return Err(format!(
            "child POST {path} returned {}: {text}",
            resp.status
        ));
    }
    parse_json(&text).map_err(|e| format!("child POST {path} invalid JSON: {e}"))
}

/// Issue a short-timeout `POST <path>` with a JSON body to `child_addr`.
///
/// # Errors
/// Returns an error if the request fails or returns non-200.
pub fn child_post_json(
    child_addr: SocketAddr,
    path: &str,
    body: &str,
    timeout: Duration,
) -> Result<JsonValue, String> {
    child_post_json_via(&RealHttpTransport, child_addr, path, body, timeout)
}

/// Apply a [`ChildModeEffect`] to the active child control endpoint via `transport`.
///
/// # Errors
/// Returns any transport or child error from `POST /api/mode`.
pub fn apply_child_mode_effect_via<T: ChildHttpTransport + ?Sized>(
    transport: &T,
    child_addr: SocketAddr,
    effect: ChildModeEffect,
) -> Result<(), String> {
    let body = match effect {
        ChildModeEffect::None => return Ok(()),
        ChildModeEffect::AbortRoute => "{\"abort_route\":true}",
        ChildModeEffect::HumanTakeover => {
            "{\"abort_route\":true,\"clear_queue\":true,\"owner\":\"shared\",\"mode\":\"live\",\"pace\":1.0,\"resume\":true}"
        }
    };
    let _ = child_post_json_via(
        transport,
        child_addr,
        "/api/mode",
        body,
        Duration::from_secs(3),
    )?;
    Ok(())
}

/// Apply a [`ChildModeEffect`] to the active child control endpoint.
///
/// # Errors
/// Returns any transport or child error from `POST /api/mode`.
pub fn apply_child_mode_effect(
    child_addr: SocketAddr,
    effect: ChildModeEffect,
) -> Result<(), String> {
    apply_child_mode_effect_via(&RealHttpTransport, child_addr, effect)
}

/// Transport seam for dialing an upstream child WebSocket stream (`PROG-043`).
pub trait WsUpstreamTransport {
    type Stream: Read + Write;

    /// Open a raw byte stream to `addr` for the RFC 6455 upgrade of `raw_target`.
    ///
    /// # Errors
    /// Returns any connection or socket configuration error.
    fn connect(&mut self, addr: SocketAddr, raw_target: &str) -> io::Result<Self::Stream>;
}

/// Production TCP transport for upstream child WebSocket relays.
#[derive(Clone, Copy, Debug, Default)]
pub struct RealWsTransport;

impl WsUpstreamTransport for RealWsTransport {
    type Stream = TcpStream;

    fn connect(&mut self, addr: SocketAddr, _raw_target: &str) -> io::Result<Self::Stream> {
        let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(UPSTREAM_POLL_SLICE));
        let _ = stream.set_write_timeout(Some(STREAM_WRITE_TIMEOUT));
        Ok(stream)
    }
}

/// Write a masked client-to-server RFC 6455 control frame to an upstream child WS.
///
/// # Errors
/// Returns any I/O error writing or flushing `stream`.
pub fn write_masked_ws_frame<W: Write + ?Sized>(
    stream: &mut W,
    opcode: u8,
    payload: &[u8],
) -> io::Result<()> {
    let len = payload.len().min(125);
    let mask = [0x37u8, 0xfa, 0x21, 0x3d];
    let mut out = Vec::with_capacity(6 + len);
    out.push(0x80 | (opcode & 0x0f));
    out.push(0x80 | (len as u8));
    out.extend_from_slice(&mask);
    for (i, &b) in payload.iter().take(len).enumerate() {
        let m = mask.get(i & 3).copied().unwrap_or(0);
        out.push(b ^ m);
    }
    stream.write_all(&out)?;
    stream.flush()
}

fn read_handshake_line_retrying<R: BufRead>(reader: &mut R) -> io::Result<String> {
    let mut raw = Vec::new();
    let mut retries = 0u32;
    loop {
        match reader.read_until(b'\n', &mut raw) {
            Ok(0) => {
                return Ok(String::from_utf8_lossy(&raw).into_owned());
            }
            Ok(_) => {
                if raw.len() > MAX_HANDSHAKE_LINE_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "upstream WS handshake header line too long",
                    ));
                }
                if raw.ends_with(b"\n") {
                    return Ok(String::from_utf8_lossy(&raw).into_owned());
                }
                retries = 0;
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                retries += 1;
                if retries > MAX_HANDSHAKE_LINE_RETRIES {
                    return Err(e);
                }
            }
            Err(e) => return Err(e),
        }
    }
}

/// Perform the RFC 6455 client upgrade handshake (`GET <raw_target>`) over an
/// already-connected `stream`, verifying HTTP `101` and `Sec-WebSocket-Accept`.
///
/// # Errors
/// Returns an I/O error on transport failure, rejected upgrade status, EOF
/// during headers, or missing/mismatched `Sec-WebSocket-Accept`.
pub fn dial_upstream_ws_via<S: Read + Write>(
    mut stream: S,
    addr: SocketAddr,
    raw_target: &str,
) -> io::Result<BufReader<S>> {
    write!(
        stream,
        "GET {raw_target} HTTP/1.1\r\n\
         Host: {addr}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: {UPSTREAM_WS_KEY}\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n"
    )?;
    stream.flush()?;

    let mut reader = BufReader::new(stream);
    let status_line = read_handshake_line_retrying(&mut reader)?;
    if status_line.is_empty() || !status_line.contains(" 101 ") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("upstream WS handshake rejected: {}", status_line.trim()),
        ));
    }

    let expected_accept = websocket_accept_key(UPSTREAM_WS_KEY);
    let mut got_accept = false;
    loop {
        let line = read_handshake_line_retrying(&mut reader)?;
        if line.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "upstream WS closed during handshake headers",
            ));
        }
        let h = line.trim_end_matches(['\r', '\n']);
        if h.is_empty() {
            break;
        }
        if let Some((name, val)) = h.split_once(':') {
            if name.trim().eq_ignore_ascii_case("sec-websocket-accept")
                && val.trim() == expected_accept
            {
                got_accept = true;
            }
        }
    }
    if !got_accept {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "upstream WS missing/mismatched Sec-WebSocket-Accept",
        ));
    }
    Ok(reader)
}

/// Read exact bytes into `buf`, retrying transient `WouldBlock`/`TimedOut`/`Interrupted`
/// up to [`MAX_MID_FRAME_RETRIES`] consecutive times while honoring `stop`.
///
/// # Errors
/// Returns `UnexpectedEof` if the peer closes mid-frame, `Interrupted` if `stop`
/// is set while retrying, or the underlying I/O error if retries are exhausted.
pub fn read_exact_retrying<R: Read>(
    reader: &mut R,
    mut buf: &mut [u8],
    stop: &AtomicBool,
) -> io::Result<()> {
    let mut timeouts = 0u32;
    while !buf.is_empty() {
        match reader.read(buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "upstream WS closed mid-frame",
                ));
            }
            Ok(n) => {
                let Some(rest) = buf.get_mut(n..) else {
                    return Err(io::Error::other("upstream WS read length overflow"));
                };
                buf = rest;
                timeouts = 0;
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                if stop.load(Ordering::Relaxed) {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "shutting down"));
                }
                timeouts += 1;
                if timeouts > MAX_MID_FRAME_RETRIES {
                    return Err(e);
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Poll one unmasked server-to-client WebSocket frame from upstream.
/// Returns `Ok(None)` when a read timeout expires before any frame header byte arrives.
///
/// # Errors
/// Returns `UnexpectedEof` on close, `InvalidData` on fragmented (`FIN=0`),
/// masked server, or oversized (`> MAX_WS_PAYLOAD_BYTES`) frames, or any I/O error.
pub fn read_upstream_ws_frame<R: Read>(
    reader: &mut R,
    stop: &AtomicBool,
) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut first = [0u8; 1];
    match reader.read(&mut first) {
        Ok(0) => {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "upstream WS closed",
            ));
        }
        Ok(_) => {}
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
            ) =>
        {
            return Ok(None);
        }
        Err(e) => return Err(e),
    }

    let mut second = [0u8; 1];
    read_exact_retrying(reader, &mut second, stop)?;

    let [b0] = first;
    let [b1] = second;

    if (b0 & 0x80) == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported fragmented upstream WS frame (FIN=0)",
        ));
    }
    let opcode = b0 & 0x0f;
    let masked = (b1 & 0x80) != 0;
    if masked {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "upstream server sent masked WS frame",
        ));
    }
    let len7 = b1 & 0x7f;
    let len: usize = match len7 {
        0..=125 => usize::from(len7),
        126 => {
            let mut ext = [0u8; 2];
            read_exact_retrying(reader, &mut ext, stop)?;
            usize::from(u16::from_be_bytes(ext))
        }
        _ => {
            let mut ext = [0u8; 8];
            read_exact_retrying(reader, &mut ext, stop)?;
            let raw = u64::from_be_bytes(ext);
            usize::try_from(raw)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "WS length overflow"))?
        }
    };
    if len > MAX_WS_PAYLOAD_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "upstream WS frame exceeds max payload limit",
        ));
    }
    let mut payload = vec![0u8; len];
    if len > 0 {
        read_exact_retrying(reader, &mut payload, stop)?;
    }
    Ok(Some((opcode, payload)))
}

/// Poll one downstream client control frame, answering `Ping` with unmasked `Pong`
/// and returning `Ok(false)` on `Close`.
///
/// # Errors
/// Returns any underlying I/O or client protocol error.
pub fn poll_downstream_control<S: Read + Write>(client: &mut S) -> io::Result<bool> {
    match read_client_frame(client) {
        Ok(Some(WsClientFrame::Close(_))) => {
            let _ = write_ws_frame(client, OPCODE_CLOSE, &[]);
            Ok(false)
        }
        Ok(Some(WsClientFrame::Ping(data))) => {
            write_ws_frame(client, OPCODE_PONG, &data)?;
            Ok(true)
        }
        Ok(Some(WsClientFrame::Pong(_) | WsClientFrame::Data { .. }) | None) => Ok(true),
        Err(e) => Err(e),
    }
}

/// Outcome of one bounded step of [`WsRelaySession::step`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WsStepOutcome {
    /// Forward progress occurred (dialed upstream, relayed a frame, answered ping,
    /// or dropped a closed/faulted upstream ready for immediate re-dial).
    Continue,
    /// Idle: waiting for an active child, dial backoff, or upstream data.
    Wait,
    /// Session closed cleanly due to downstream `OPCODE_CLOSE` or `stop` flag.
    Closed,
}

struct ActiveUpstream<S: Read + Write> {
    generation: u64,
    addr: SocketAddr,
    reader: BufReader<S>,
}

/// Steppable RFC 6455 WebSocket relay session that seamlessly re-dials the active
/// child across generation switches without disconnecting the downstream client.
pub struct WsRelaySession<T: WsUpstreamTransport> {
    transport: T,
    raw_target: String,
    upstream: Option<ActiveUpstream<T::Stream>>,
    last_ping_ms: u64,
    last_ctrl_poll_ms: u64,
    ctrl_poll_initialized: bool,
}

impl<T: WsUpstreamTransport> WsRelaySession<T> {
    /// Construct a new relay session for `raw_target` starting at monotonic `now_ms`.
    #[must_use]
    pub const fn new(transport: T, raw_target: String, now_ms: u64) -> Self {
        Self {
            transport,
            raw_target,
            upstream: None,
            last_ping_ms: now_ms,
            last_ctrl_poll_ms: now_ms,
            ctrl_poll_initialized: false,
        }
    }

    /// Borrow the underlying upstream transport.
    #[must_use]
    pub const fn transport(&self) -> &T {
        &self.transport
    }

    /// Mutably borrow the underlying upstream transport.
    pub fn transport_mut(&mut self) -> &mut T {
        &mut self.transport
    }

    /// Return `true` when currently connected to an upstream child WebSocket.
    #[must_use]
    pub const fn is_connected(&self) -> bool {
        self.upstream.is_some()
    }

    /// Return the active upstream child's generation when connected.
    #[must_use]
    pub fn active_generation(&self) -> Option<u64> {
        self.upstream.as_ref().map(|u| u.generation)
    }

    fn close_upstream(&mut self) {
        if let Some(mut up) = self.upstream.take() {
            let _ = write_masked_ws_frame(up.reader.get_mut(), OPCODE_CLOSE, &[]);
        }
    }

    fn maybe_send_keepalive<W: Write>(&mut self, client: &mut W, now_ms: u64) -> io::Result<()> {
        if now_ms.saturating_sub(self.last_ping_ms) >= KEEPALIVE_INTERVAL_MS {
            write_ws_frame(client, OPCODE_PING, b"tv")?;
            self.last_ping_ms = now_ms;
        }
        Ok(())
    }

    /// Advance the relay by one bounded step using monotonic timestamp `now_ms`.
    ///
    /// Checks `state.active_child()` BEFORE reading upstream so generation switches
    /// while upstream is idle immediately send masked `OPCODE_CLOSE` to the old
    /// upstream and re-dial the new child without waiting for upstream data.
    ///
    /// # Errors
    /// Returns any unrecoverable downstream client I/O error.
    pub fn step(
        &mut self,
        client: &mut (impl Read + Write),
        state: &SharedState,
        stop: &AtomicBool,
        now_ms: u64,
    ) -> io::Result<WsStepOutcome> {
        if stop.load(Ordering::Relaxed) {
            self.close_upstream();
            let _ = write_ws_frame(client, OPCODE_CLOSE, &[]);
            return Ok(WsStepOutcome::Closed);
        }

        let mut polled_downstream = false;
        let due_ctrl_poll = self.upstream.is_none()
            || !self.ctrl_poll_initialized
            || now_ms.saturating_sub(self.last_ctrl_poll_ms) >= CTRL_POLL_INTERVAL_MS;
        if due_ctrl_poll {
            polled_downstream = true;
            self.last_ctrl_poll_ms = now_ms;
            self.ctrl_poll_initialized = true;
            match poll_downstream_control(client) {
                Ok(true) => {}
                Ok(false) => {
                    self.close_upstream();
                    return Ok(WsStepOutcome::Closed);
                }
                Err(e) => {
                    self.close_upstream();
                    return Err(e);
                }
            }
        }

        let (cur_gen, maybe_addr) = state.active_child();
        if let Some(up) = &self.upstream {
            if up.generation != cur_gen || Some(up.addr) != maybe_addr {
                self.close_upstream();
            }
        }

        if self.upstream.is_none() {
            let Some(upstream_addr) = maybe_addr else {
                self.maybe_send_keepalive(client, now_ms)?;
                return Ok(WsStepOutcome::Wait);
            };
            return match self
                .transport
                .connect(upstream_addr, &self.raw_target)
                .and_then(|stream| dial_upstream_ws_via(stream, upstream_addr, &self.raw_target))
            {
                Ok(reader) => {
                    self.upstream = Some(ActiveUpstream {
                        generation: cur_gen,
                        addr: upstream_addr,
                        reader,
                    });
                    Ok(WsStepOutcome::Continue)
                }
                Err(_) => {
                    self.maybe_send_keepalive(client, now_ms)?;
                    Ok(WsStepOutcome::Wait)
                }
            };
        }

        let read_res = match &mut self.upstream {
            Some(up) => read_upstream_ws_frame(&mut up.reader, stop),
            None => return Ok(WsStepOutcome::Wait),
        };

        match read_res {
            Ok(Some((OPCODE_BINARY, payload))) => {
                if let Err(e) = write_ws_frame(client, OPCODE_BINARY, &payload) {
                    self.close_upstream();
                    return Err(e);
                }
                self.last_ping_ms = now_ms;
                Ok(WsStepOutcome::Continue)
            }
            Ok(Some((OPCODE_TEXT, payload))) => {
                if let Err(e) = write_ws_frame(client, OPCODE_TEXT, &payload) {
                    self.close_upstream();
                    return Err(e);
                }
                self.last_ping_ms = now_ms;
                Ok(WsStepOutcome::Continue)
            }
            Ok(Some((OPCODE_PING, payload))) => {
                if let Some(up) = &mut self.upstream {
                    let _ = write_masked_ws_frame(up.reader.get_mut(), OPCODE_PONG, &payload);
                }
                Ok(WsStepOutcome::Continue)
            }
            Ok(Some((OPCODE_PONG, _))) => Ok(WsStepOutcome::Continue),
            Ok(Some((OPCODE_CLOSE, _))) | Err(_) => {
                // Upstream closed (e.g. child exiting or switching) or faulted:
                // keep downstream open and re-dial cleanly on the next step.
                self.upstream = None;
                if stop.load(Ordering::Relaxed) {
                    let _ = write_ws_frame(client, OPCODE_CLOSE, &[]);
                    return Ok(WsStepOutcome::Closed);
                }
                Ok(WsStepOutcome::Continue)
            }
            Ok(Some(_)) => Ok(WsStepOutcome::Continue),
            Ok(None) => {
                if let Err(e) = self.maybe_send_keepalive(client, now_ms) {
                    self.close_upstream();
                    return Err(e);
                }
                if !polled_downstream {
                    self.last_ctrl_poll_ms = now_ms;
                    self.ctrl_poll_initialized = true;
                    match poll_downstream_control(client) {
                        Ok(true) => {}
                        Ok(false) => {
                            self.close_upstream();
                            return Ok(WsStepOutcome::Closed);
                        }
                        Err(e) => {
                            self.close_upstream();
                            return Err(e);
                        }
                    }
                }
                Ok(WsStepOutcome::Wait)
            }
        }
    }
}

/// Serve a persistent RFC 6455 WebSocket relay (`/api/stream` or `/api/audio`)
/// that seamlessly re-dials the active child across channel switches without
/// disconnecting the downstream browser client.
///
/// # Errors
/// Returns any unrecoverable downstream socket I/O error.
pub fn serve_ws_relay(
    headers: &BTreeMap<String, String>,
    raw_target: &str,
    client: &mut TcpStream,
    state: &SharedState,
    stop: &Arc<AtomicBool>,
) -> io::Result<()> {
    let Some(client_key) = headers.get("sec-websocket-key") else {
        return HttpResponse::error_json(400, "missing Sec-WebSocket-Key").write_to(client);
    };
    write_handshake_response(client, client_key)?;

    let _ = client.set_nodelay(true);
    let _ = client.set_write_timeout(Some(STREAM_WRITE_TIMEOUT));
    let _ = client.set_read_timeout(Some(Duration::from_millis(1)));

    let mut session = WsRelaySession::new(RealWsTransport, raw_target.to_owned(), state.now_ms());
    loop {
        match session.step(client, state, stop, state.now_ms())? {
            WsStepOutcome::Continue => {}
            WsStepOutcome::Wait => {
                if !session.is_connected() {
                    let ver = state.read(|s| s.state_version);
                    let _ = state.wait_for_change(ver, Duration::from_millis(35));
                }
            }
            WsStepOutcome::Closed => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_human_act_from_agent_mutating_calls() {
        // Non-human mutating calls auto-claim Agent.
        assert!(is_agent_mutating_request(
            "POST",
            "/api/act",
            br#"{"action":"click","x":10,"y":20}"#
        ));
        assert!(is_agent_mutating_request(
            "POST",
            "/api/act",
            br#"{"action":"click","source":"agent"}"#
        ));
        assert!(is_agent_mutating_request(
            "POST",
            "/api/pipe",
            b"flip 1 down"
        ));
        assert!(is_agent_mutating_request(
            "POST",
            "/api/step",
            b"{\"flips\":1}"
        ));
        assert!(is_agent_mutating_request(
            "POST",
            "/api/mode",
            b"{\"mode\":\"step\"}"
        ));
        assert!(is_agent_mutating_request(
            "POST",
            "/api/agent-state",
            b"{\"goal\":\"win\"}"
        ));

        // Additional mutating control endpoints also auto-claim Agent unless human-sourced.
        for path in [
            "/api/clear-queue",
            "/api/wait",
            "/api/bookmark",
            "/api/rewind",
            "/api/snapshot",
            "/api/restore",
        ] {
            assert!(is_agent_mutating_request("POST", path, b"{}"), "{path}");
            assert!(
                !is_agent_mutating_request("POST", path, br#"{"source":"human"}"#),
                "{path} human"
            );
        }

        // Human `/api/act` and `/api/mode` UI controls do NOT auto-claim Agent.
        assert!(!is_agent_mutating_request(
            "POST",
            "/api/act",
            br#"{"action":"click","x":10,"y":20,"source":"human"}"#
        ));
        assert!(!is_agent_mutating_request(
            "POST",
            "/api/act",
            br#"{"action":"key_hold","key":"Space","source":"HUMAN"}"#
        ));
        assert!(!is_agent_mutating_request(
            "POST",
            "/api/mode",
            br#"{"pace":2.0,"source":"human"}"#
        ));
        assert!(!is_agent_mutating_request(
            "POST",
            "/api/mode",
            br#"{"owner":"human","pace":1.0}"#
        ));
        assert!(!is_agent_mutating_request(
            "POST",
            "/api/mode",
            br#"{"owner":"shared","resume":true}"#
        ));
        // Explicit agent source on `/api/mode` still claims Agent even with `owner: shared`.
        assert!(is_agent_mutating_request(
            "POST",
            "/api/mode",
            br#"{"owner":"shared","source":"agent"}"#
        ));

        // Read-only GETs never auto-claim Agent.
        assert!(!is_agent_mutating_request("GET", "/api/status", b""));
        assert!(!is_agent_mutating_request("GET", "/api/frame.png", b""));
        assert!(!is_agent_mutating_request("GET", "/api/agent-state", b""));
    }

    #[test]
    fn parses_raw_upstream_http_response_cleanly() -> Result<(), String> {
        let wire = b"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nX-Flip: 42\r\nContent-Length: 4\r\n\r\n\x89PNG";
        let resp = read_raw_http_response(&wire[..], false)?;
        assert_eq!(resp.status, 200);
        assert_eq!(resp.reason, "OK");
        assert_eq!(resp.body, b"\x89PNG");
        assert!(resp.headers.iter().any(|(k, v)| k == "X-Flip" && v == "42"));

        let mut out = Vec::new();
        resp.write_to(&mut out, false)
            .map_err(|e| format!("write_to: {e}"))?;
        let text = String::from_utf8_lossy(&out);
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(text.contains("Content-Type: image/png\r\n"));
        assert!(text.contains("X-Flip: 42\r\n"));
        assert!(text.contains("Content-Length: 4\r\n"));
        Ok(())
    }

    #[test]
    fn decodes_chunked_encoding_enforces_overflow_and_preserves_head_content_length(
    ) -> Result<(), String> {
        // 1. Transfer-Encoding: chunked decodes cleanly and emits exact Content-Length.
        let chunked = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6;ext=1\r\n world\r\n0\r\nX-Trailer: ok\r\n\r\n";
        let resp = read_raw_http_response_with_limit(&chunked[..], false, 64)?;
        assert_eq!(resp.body, b"hello world");
        let mut out = Vec::new();
        resp.write_to(&mut out, false)
            .map_err(|e| format!("write_to: {e}"))?;
        let wire_out = String::from_utf8_lossy(&out);
        assert!(wire_out.contains("Content-Length: 11\r\n"));
        assert!(!wire_out.contains("Transfer-Encoding"));

        // 2. Chunked overflow returns error instead of truncating.
        assert!(read_raw_http_response_with_limit(&chunked[..], false, 8).is_err());

        // 3. EOF-delimited body exceeding max limit returns error instead of silently truncating.
        let eof_big = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\n0123456789ABCDEF";
        assert!(read_raw_http_response_with_limit(&eof_big[..], false, 8).is_err());
        let eof_ok = read_raw_http_response_with_limit(&eof_big[..], false, 16)?;
        assert_eq!(eof_ok.body.len(), 16);

        // 4. HEAD preserves upstream Content-Length instead of emitting 0.
        let head_resp_wire =
            b"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 12345\r\n\r\n";
        let head_resp = read_raw_http_response(&head_resp_wire[..], true)?;
        assert!(head_resp.body.is_empty());
        assert_eq!(head_resp.content_length_override, Some(12345));
        let mut head_out = Vec::new();
        head_resp
            .write_to(&mut head_out, true)
            .map_err(|e| format!("write_to head: {e}"))?;
        let head_text = String::from_utf8_lossy(&head_out);
        assert!(head_text.contains("Content-Length: 12345\r\n"));
        Ok(())
    }

    struct DuplexCursor {
        rx: io::Cursor<Vec<u8>>,
        tx: Vec<u8>,
    }

    impl DuplexCursor {
        fn new(rx_bytes: Vec<u8>) -> Self {
            Self {
                rx: io::Cursor::new(rx_bytes),
                tx: Vec::new(),
            }
        }
    }

    impl Read for DuplexCursor {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.rx.read(buf)
        }
    }

    impl Write for DuplexCursor {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.tx.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn dial_upstream_ws_via_validates_101_and_accept_key() -> Result<(), String> {
        let addr: SocketAddr = "127.0.0.1:41234"
            .parse()
            .map_err(|e| format!("parse addr: {e}"))?;
        let accept = websocket_accept_key(UPSTREAM_WS_KEY);
        let ok_wire = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        let reader = dial_upstream_ws_via(
            DuplexCursor::new(ok_wire.into_bytes()),
            addr,
            "/api/stream?fps=30",
        )
        .map_err(|e| format!("expected 101 handshake to succeed: {e}"))?;
        let sent = String::from_utf8_lossy(&reader.get_ref().tx);
        assert!(sent.starts_with("GET /api/stream?fps=30 HTTP/1.1\r\n"));
        assert!(sent.contains(&format!("Sec-WebSocket-Key: {UPSTREAM_WS_KEY}\r\n")));

        let bad_status = b"HTTP/1.1 503 Service Unavailable\r\n\r\n".to_vec();
        assert!(dial_upstream_ws_via(DuplexCursor::new(bad_status), addr, "/api/stream").is_err());

        let bad_accept =
            b"HTTP/1.1 101 Switching Protocols\r\nSec-WebSocket-Accept: wrong==\r\n\r\n".to_vec();
        assert!(dial_upstream_ws_via(DuplexCursor::new(bad_accept), addr, "/api/stream").is_err());
        Ok(())
    }

    #[test]
    fn read_upstream_ws_frame_rejects_fragmented_masked_and_oversized() -> Result<(), String> {
        let stop = AtomicBool::new(false);

        // Fragmented FIN=0 frame rejected.
        let mut frag = io::Cursor::new(vec![0x02u8, 0x02, b'a', b'b']);
        assert!(read_upstream_ws_frame(&mut frag, &stop).is_err());

        // Masked server frame rejected.
        let mut masked = io::Cursor::new(vec![0x82u8, 0x82, 1, 2, 3, 4, 5, 6]);
        assert!(read_upstream_ws_frame(&mut masked, &stop).is_err());

        // Oversized payload rejected before allocation.
        let mut over = vec![0x82u8, 127];
        over.extend_from_slice(&((MAX_WS_PAYLOAD_BYTES as u64) + 1).to_be_bytes());
        let mut over_cursor = io::Cursor::new(over);
        assert!(read_upstream_ws_frame(&mut over_cursor, &stop).is_err());

        // Valid unmasked binary frame decodes cleanly.
        let mut ok_wire = vec![0x82u8, 3, 0x10, 0x20, 0x30];
        let mut ok_cursor = io::Cursor::new(std::mem::take(&mut ok_wire));
        let frame = read_upstream_ws_frame(&mut ok_cursor, &stop)
            .map_err(|e| format!("valid frame failed: {e}"))?;
        assert_eq!(frame, Some((OPCODE_BINARY, vec![0x10, 0x20, 0x30])));
        Ok(())
    }
}
