//! Live Twitch-Plays Spectator routes (`/watch`, `/api/stream`, `/api/events`)
//! (#310).
//!
//! Implements [`ExtraRoutes`] strictly outside guest state (Golden Rules 1 & 2,
//! ADR-0001): reads immutable [`crate::control::FrameSnapshot`],
//! [`crate::control::ControlStatus`], [`crate::control::AgentState`], and
//! `#296` telemetry snapshots from [`crate::control::ControlBus`] without ever
//! mutating `Machine` or stalling `ControlHost`.

use super::bus::{AgentState, ControlStatus, FrameSnapshot};
use super::http::{ExtraRoutes, HttpContext, HttpRequest, HttpResponse, StreamIo};
use super::json::{write_agent_state, write_json_str, write_status, write_window_metrics};
use super::observe::stuck_loop_warning;
use super::ws::{
    encode_audio_frame_into, encode_binary_frame_with_pointer_state, encode_xor_rle,
    is_websocket_upgrade, read_client_frame, write_handshake_response, write_ws_frame,
    WsClientFrame, AUDIO_FRAME_HEADER_LEN, FRAME_FLAG_PNG_KEYFRAME, FRAME_FLAG_XOR_RLE_DELTA,
    OPCODE_BINARY, OPCODE_CLOSE, OPCODE_PING, OPCODE_PONG,
};
use std::io;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// Embedded single-file HTML/CSS/JS Twitch-Plays spectator UI paired with `/watch.wasm` (#310, #489).
pub const WATCH_HTML: &str = include_str!("watch.html");

/// Embedded zero-crate Rust-to-WASM media & coordinate engine served at
/// `GET /watch.wasm` (#489), compiled from `tools/tv-wasm` by `core/build.rs`.
pub const WATCH_WASM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/watch.wasm"));

/// Force a fresh PNG keyframe after this many consecutive XOR+RLE deltas.
const KEYFRAME_INTERVAL: u32 = 60;
/// Switch to a PNG keyframe if XOR+RLE payload exceeds this byte budget (256 KiB).
const MAX_DELTA_BYTES: usize = 256 * 1024;
/// Switch to a PNG keyframe on scene cuts affecting more than this % of pixels.
const KEYFRAME_DIFF_PCT: f64 = 45.0;
/// Default WebSocket frame push rate cap (Hz).
const DEFAULT_WS_FPS: u32 = 30;
/// Default multipart PNG fallback push rate cap (Hz).
const DEFAULT_MJPEG_FPS: u32 = 15;
/// SSE normal telemetry/flip push cadence (~12.5 Hz).
const SSE_MIN_INTERVAL: Duration = Duration::from_millis(80);
/// Keepalive heartbeat cadence for idle SSE and WebSocket streams.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
/// Idle poll slice when waiting for new frames or state changes.
const IDLE_POLL_SLICE: Duration = Duration::from_millis(16);
/// Write timeout for streaming sockets so stalled clients disconnect cleanly.
const STREAM_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// Default [`ExtraRoutes`] implementation serving the live spectator UI and
/// real-time WebSocket / multipart PNG / SSE streams (#310).
#[derive(Clone, Copy, Debug, Default)]
pub struct SpectatorRoutes;

impl ExtraRoutes for SpectatorRoutes {
    fn handle(
        &self,
        req: &HttpRequest,
        _ctx: &HttpContext,
        stream: &mut dyn io::Write,
    ) -> io::Result<bool> {
        if matches!(req.method.as_str(), "GET" | "HEAD") {
            let head_only = req.method == "HEAD";
            match req.path.as_str() {
                "/" | "/watch" | "/watch/" => {
                    serve_watch_html(stream, head_only)?;
                    return Ok(true);
                }
                "/watch.wasm" => {
                    serve_watch_wasm(stream, head_only)?;
                    return Ok(true);
                }
                _ => {}
            }
        }
        Ok(false)
    }

    fn handle_stream(
        &self,
        req: &HttpRequest,
        ctx: &HttpContext,
        stream: &mut dyn StreamIo,
    ) -> io::Result<bool> {
        if req.method == "HEAD" {
            match req.path.as_str() {
                "/" | "/watch" | "/watch/" => {
                    serve_watch_html(stream, true)?;
                    return Ok(true);
                }
                "/watch.wasm" => {
                    serve_watch_wasm(stream, true)?;
                    return Ok(true);
                }
                _ => return Ok(false),
            }
        }
        if req.method != "GET" {
            return Ok(false);
        }
        match req.path.as_str() {
            "/" | "/watch" | "/watch/" => {
                serve_watch_html(stream, false)?;
                Ok(true)
            }
            "/watch.wasm" => {
                serve_watch_wasm(stream, false)?;
                Ok(true)
            }
            "/api/stream" => {
                if is_websocket_upgrade(req) {
                    serve_websocket_stream(req, ctx, stream)?;
                } else {
                    serve_multipart_png_stream(req, ctx, stream)?;
                }
                Ok(true)
            }
            "/api/stream.mjpeg" => {
                serve_multipart_png_stream(req, ctx, stream)?;
                Ok(true)
            }
            "/api/audio" => {
                serve_websocket_audio(req, ctx, stream)?;
                Ok(true)
            }
            "/api/events" => {
                serve_sse_events(ctx, stream)?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }
}

fn serve_static_asset(
    stream: &mut dyn io::Write,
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

fn serve_watch_html(stream: &mut dyn io::Write, head_only: bool) -> io::Result<()> {
    serve_static_asset(
        stream,
        "text/html; charset=utf-8",
        "no-store",
        WATCH_HTML.as_bytes(),
        head_only,
    )
}

fn serve_watch_wasm(stream: &mut dyn io::Write, head_only: bool) -> io::Result<()> {
    serve_static_asset(
        stream,
        "application/wasm",
        "no-cache",
        WATCH_WASM,
        head_only,
    )
}

fn parse_fps_param(req: &HttpRequest, default_fps: u32) -> Duration {
    let fps = req
        .query
        .get("fps")
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(default_fps)
        .clamp(1, 60);
    Duration::from_millis((1000 / u64::from(fps)).max(16))
}

/// Encode the next spectator binary frame payload, choosing a PNG keyframe on
/// first frame, resize, major scene cut, periodic interval, or oversized delta.
#[must_use]
pub fn encode_stream_frame(
    prev: Option<&FrameSnapshot>,
    curr: &FrameSnapshot,
    deltas_since_keyframe: u32,
) -> (Vec<u8>, bool) {
    let expected = (curr.width as usize)
        .saturating_mul(curr.height as usize)
        .saturating_mul(4);
    let curr_slice = &curr.bgra[..expected.min(curr.bgra.len())];

    let can_delta = prev.is_some_and(|p| {
        p.width == curr.width
            && p.height == curr.height
            && p.bgra.len() >= expected
            && curr.bgra.len() >= expected
            && deltas_since_keyframe < KEYFRAME_INTERVAL
            && curr.diff.diff_pct <= KEYFRAME_DIFF_PCT
    });

    if can_delta {
        if let Some(p) = prev {
            if let Ok(rle) = encode_xor_rle(&p.bgra[..expected], curr_slice) {
                if rle.len() <= MAX_DELTA_BYTES {
                    return (
                        encode_binary_frame_with_pointer_state(
                            FRAME_FLAG_XOR_RLE_DELTA,
                            curr.flip,
                            curr.width,
                            curr.height,
                            curr.pointer_pos,
                            curr.pointer_shown,
                            curr.cursor_blank,
                            &rle,
                        ),
                        false,
                    );
                }
            }
        }
    }

    let png = crate::png::encode(curr.width, curr.height, curr_slice);
    (
        encode_binary_frame_with_pointer_state(
            FRAME_FLAG_PNG_KEYFRAME,
            curr.flip,
            curr.width,
            curr.height,
            curr.pointer_pos,
            curr.pointer_shown,
            curr.cursor_blank,
            &png,
        ),
        true,
    )
}

fn is_new_snapshot(prev: Option<&FrameSnapshot>, curr: &FrameSnapshot) -> bool {
    match prev {
        None => true,
        Some(p) => {
            !Arc::ptr_eq(&p.bgra, &curr.bgra)
                && (p.width != curr.width
                    || p.height != curr.height
                    || p.frame_hash != curr.frame_hash
                    || p.pointer_pos != curr.pointer_pos
                    || p.pointer_shown != curr.pointer_shown
                    || p.cursor_blank != curr.cursor_blank)
        }
    }
}

fn poll_ws_control(stream: &mut dyn StreamIo) -> io::Result<bool> {
    if !stream.supports_read_timeout() {
        return Ok(true);
    }
    match read_client_frame(stream) {
        Ok(Some(WsClientFrame::Close(_))) => {
            let _ = write_ws_frame(stream, OPCODE_CLOSE, &[]);
            Ok(false)
        }
        Ok(Some(WsClientFrame::Ping(data))) => {
            write_ws_frame(stream, OPCODE_PONG, &data)?;
            Ok(true)
        }
        Ok(Some(WsClientFrame::Pong(_) | WsClientFrame::Data { .. }) | None) => Ok(true),
        Err(e) => Err(e),
    }
}

fn serve_websocket_stream(
    req: &HttpRequest,
    ctx: &HttpContext,
    stream: &mut dyn StreamIo,
) -> io::Result<()> {
    let Some(client_key) = req.headers.get("sec-websocket-key") else {
        return HttpResponse::error_json(400, "missing Sec-WebSocket-Key").write_to(stream);
    };
    write_handshake_response(stream, client_key)?;

    let _ = stream.set_stream_nodelay(true);
    let _ = stream.set_stream_write_timeout(Some(STREAM_WRITE_TIMEOUT));
    let _ = stream.set_stream_read_timeout(Some(IDLE_POLL_SLICE));

    let min_interval = parse_fps_param(req, DEFAULT_WS_FPS);
    let mut last_snap: Option<FrameSnapshot> = None;
    let mut deltas_since_keyframe: u32 = 0;
    let mut last_send = Instant::now()
        .checked_sub(min_interval)
        .unwrap_or_else(Instant::now);
    let mut last_ping = Instant::now();
    let mut last_ctrl_poll = Instant::now();

    loop {
        let now = Instant::now();
        let finished = ctx.bus.status().finished;

        if now.duration_since(last_send) >= min_interval || last_snap.is_none() || finished {
            if let Some(snap) = ctx.bus.latest_frame() {
                if snap.width > 0 && snap.height > 0 && is_new_snapshot(last_snap.as_ref(), &snap) {
                    let (frame_bytes, is_keyframe) =
                        encode_stream_frame(last_snap.as_ref(), &snap, deltas_since_keyframe);
                    write_ws_frame(stream, OPCODE_BINARY, &frame_bytes)?;
                    deltas_since_keyframe = if is_keyframe {
                        0
                    } else {
                        deltas_since_keyframe.saturating_add(1)
                    };
                    last_snap = Some(snap);
                    last_send = Instant::now();
                    last_ping = last_send;
                    if !finished {
                        // Periodically service client Close/Ping even under continuous 30 FPS load.
                        if last_send.duration_since(last_ctrl_poll) >= Duration::from_millis(120) {
                            let _ = stream.set_stream_read_timeout(Some(Duration::from_millis(1)));
                            let keep_open = poll_ws_control(stream)?;
                            let _ = stream.set_stream_read_timeout(Some(IDLE_POLL_SLICE));
                            last_ctrl_poll = Instant::now();
                            if !keep_open {
                                break;
                            }
                        }
                        continue;
                    }
                }
            }
        }

        if finished {
            let _ = write_ws_frame(stream, OPCODE_CLOSE, &[]);
            break;
        }

        if Instant::now().duration_since(last_ping) >= KEEPALIVE_INTERVAL {
            write_ws_frame(stream, OPCODE_PING, b"ll")?;
            last_ping = Instant::now();
        }

        // Wait up to `IDLE_POLL_SLICE` while immediately waking on client Close/Ping/EOF.
        if stream.supports_read_timeout() {
            if !poll_ws_control(stream)? {
                break;
            }
            last_ctrl_poll = Instant::now();
        } else {
            thread::sleep(IDLE_POLL_SLICE);
        }
    }
    Ok(())
}

/// Serve the dedicated RFC 6455 WebSocket stereo PCM stream (`GET /api/audio`, #460).
///
/// Decoupled from video frame encoding and `BusState`: reads blocks from
/// [`crate::control::ControlBus::wait_audio_after`] and writes binary WS frames
/// laid out as `[u32 LE seq][u32 LE sample_rate_hz][i16 LE interleaved stereo PCM]`.
fn serve_websocket_audio(
    req: &HttpRequest,
    ctx: &HttpContext,
    stream: &mut dyn StreamIo,
) -> io::Result<()> {
    if !is_websocket_upgrade(req) {
        return HttpResponse::error_json(426, "WebSocket upgrade required")
            .with_header("Upgrade", "websocket")
            .write_to(stream);
    }
    let Some(client_key) = req.headers.get("sec-websocket-key") else {
        return HttpResponse::error_json(400, "missing Sec-WebSocket-Key").write_to(stream);
    };

    // Snapshot the starting cursor before writing `101 Switching Protocols` so
    // any block pushed after the client completes its handshake is delivered.
    let mut last_seq = match req.query.get("from").map(|s| s.trim()) {
        Some(v) if v.eq_ignore_ascii_case("oldest") => 0,
        _ => ctx.bus.latest_audio_seq(),
    };

    write_handshake_response(stream, client_key)?;

    let _ = stream.set_stream_nodelay(true);
    let _ = stream.set_stream_write_timeout(Some(STREAM_WRITE_TIMEOUT));
    let _ = stream.set_stream_read_timeout(Some(Duration::from_millis(1)));

    let mut blocks = Vec::new();
    let mut frame_buf = Vec::with_capacity(AUDIO_FRAME_HEADER_LEN + crate::sound::BLOCK_FRAMES * 4);
    let mut last_ping = Instant::now();
    let mut last_ctrl_poll = Instant::now();

    loop {
        let wait = ctx
            .bus
            .wait_audio_after(last_seq, IDLE_POLL_SLICE, &mut blocks);
        last_seq = wait.last_seq;

        if !blocks.is_empty() {
            for block in &blocks {
                encode_audio_frame_into(
                    block.seq,
                    crate::sound::RATE,
                    &block.samples,
                    &mut frame_buf,
                );
                write_ws_frame(stream, OPCODE_BINARY, &frame_buf)?;
            }
            last_ping = Instant::now();
        }

        if wait.closed {
            let _ = write_ws_frame(stream, OPCODE_CLOSE, &[]);
            break;
        }

        let now = Instant::now();
        if blocks.is_empty() && now.duration_since(last_ping) >= KEEPALIVE_INTERVAL {
            write_ws_frame(stream, OPCODE_PING, b"ll")?;
            last_ping = Instant::now();
        }

        if stream.supports_read_timeout()
            && (blocks.is_empty()
                || now.duration_since(last_ctrl_poll) >= Duration::from_millis(120))
        {
            if !poll_ws_control(stream)? {
                break;
            }
            last_ctrl_poll = Instant::now();
        }
    }
    Ok(())
}

fn serve_multipart_png_stream(
    req: &HttpRequest,
    ctx: &HttpContext,
    stream: &mut dyn StreamIo,
) -> io::Result<()> {
    let _ = stream.set_stream_nodelay(true);
    let _ = stream.set_stream_write_timeout(Some(STREAM_WRITE_TIMEOUT));
    let _ = stream.set_stream_read_timeout(Some(IDLE_POLL_SLICE));

    write!(
        stream,
        "HTTP/1.1 200 OK\r\n\
         Content-Type: multipart/x-mixed-replace; boundary=frame\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n"
    )?;
    stream.flush()?;

    let min_interval = parse_fps_param(req, DEFAULT_MJPEG_FPS);
    let mut last_snap: Option<FrameSnapshot> = None;
    let mut last_send = Instant::now()
        .checked_sub(min_interval)
        .unwrap_or_else(Instant::now);

    loop {
        let now = Instant::now();
        let finished = ctx.bus.status().finished;

        if now.duration_since(last_send) >= min_interval || last_snap.is_none() || finished {
            if let Some(snap) = ctx.bus.latest_frame() {
                if snap.width > 0 && snap.height > 0 && is_new_snapshot(last_snap.as_ref(), &snap) {
                    let expected = (snap.width as usize)
                        .saturating_mul(snap.height as usize)
                        .saturating_mul(4);
                    let png = crate::png::encode(
                        snap.width,
                        snap.height,
                        &snap.bgra[..expected.min(snap.bgra.len())],
                    );
                    write!(
                        stream,
                        "--frame\r\n\
                         Content-Type: image/png\r\n\
                         Content-Length: {}\r\n\
                         X-Flip: {}\r\n\r\n",
                        png.len(),
                        snap.flip
                    )?;
                    stream.write_all(&png)?;
                    stream.write_all(b"\r\n")?;
                    stream.flush()?;
                    last_snap = Some(snap);
                    last_send = Instant::now();
                }
            }
        }

        if finished {
            break;
        }

        if poll_peer_alive(stream) {
            // Peer still connected after idle slice.
        } else {
            break;
        }
    }
    Ok(())
}

/// Wait up to `IDLE_POLL_SLICE` while detecting an immediate TCP peer close.
fn poll_peer_alive(stream: &mut dyn StreamIo) -> bool {
    if !stream.supports_read_timeout() {
        thread::sleep(IDLE_POLL_SLICE);
        return true;
    }
    let mut probe = [0u8; 16];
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

#[derive(Clone, PartialEq)]
struct SseFingerprint {
    flip: Option<u64>,
    paused: bool,
    finished: bool,
    mode: &'static str,
    owner: &'static str,
    pace_bits: u64,
    pace_route: bool,
    step_uncapped: bool,
    route_active: bool,
    pointer_pos: (i32, i32),
    pointer_shown: bool,
    cursor_blank: bool,
    held_keys: Vec<u32>,
    pending_actions: usize,
    unchanged_streak: u64,
    uniform: bool,
    active_driving: bool,
    agent_state: AgentState,
}

impl SseFingerprint {
    fn from_snapshot(
        status: &ControlStatus,
        agent_state: &AgentState,
        uniform: bool,
        active_driving: bool,
    ) -> Self {
        Self {
            flip: status.flip,
            paused: status.paused,
            finished: status.finished,
            mode: status.mode.as_str(),
            owner: status.owner.as_str(),
            pace_bits: status.pace.to_bits(),
            pace_route: status.pace_route,
            step_uncapped: status.step_uncapped,
            route_active: status.route_active,
            pointer_pos: status.pointer_pos,
            pointer_shown: status.pointer_shown,
            cursor_blank: status.cursor_blank,
            held_keys: status.held_keys.clone(),
            pending_actions: status.pending_actions,
            unchanged_streak: status.diff.unchanged_streak,
            uniform,
            active_driving,
            agent_state: agent_state.clone(),
        }
    }

    fn urgent_change(&self, prev: &Self) -> bool {
        self.paused != prev.paused
            || self.finished != prev.finished
            || self.mode != prev.mode
            || self.owner != prev.owner
            || self.pace_bits != prev.pace_bits
            || self.pace_route != prev.pace_route
            || self.route_active != prev.route_active
            || self.step_uncapped != prev.step_uncapped
            || self.uniform != prev.uniform
            || self.active_driving != prev.active_driving
            || self.agent_state != prev.agent_state
    }
}

fn format_sse_event_with_fp(
    ctx: &HttpContext,
) -> (String, ControlStatus, AgentState, SseFingerprint) {
    let (snap, report) = ctx.bus.snapshot_for_sse_with_telemetry();
    let status = snap.status;
    let agent = snap.agent_state;
    let uniform = snap.uniform;
    let active_driving = snap.active_driving;
    let fp = SseFingerprint::from_snapshot(&status, &agent, uniform, active_driving);

    let mut warnings: Vec<String> = Vec::new();
    if uniform {
        warnings.push("uniform_frame: every pixel has the same color".to_owned());
    }
    if let Some(w) = stuck_loop_warning(
        status.diff.unchanged_streak,
        status.paused,
        status.finished,
        active_driving,
    ) {
        warnings.push(w);
    }

    let mut out = String::with_capacity(1024);
    out.push_str("{\"status\":");
    write_status(&mut out, &status);
    out.push_str(",\"telemetry\":");
    write_window_metrics(&mut out, &report.full);
    out.push_str(",\"agent_state\":");
    write_agent_state(&mut out, &agent);
    out.push_str(",\"warnings\":[");
    for (i, w) in warnings.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write_json_str(&mut out, w);
    }
    out.push_str("]}");
    (out, status, agent, fp)
}

/// Format one SSE `data:` JSON payload combining live status, `#296` telemetry,
/// `AgentState`, and stuck/uniform critic warnings.
#[must_use]
pub fn format_sse_event_json(ctx: &HttpContext) -> (String, ControlStatus, AgentState) {
    let (out, status, agent, _) = format_sse_event_with_fp(ctx);
    (out, status, agent)
}

fn serve_sse_events(ctx: &HttpContext, stream: &mut dyn StreamIo) -> io::Result<()> {
    let _ = stream.set_stream_nodelay(true);
    let _ = stream.set_stream_write_timeout(Some(STREAM_WRITE_TIMEOUT));
    let _ = stream.set_stream_read_timeout(Some(IDLE_POLL_SLICE));

    write!(
        stream,
        "HTTP/1.1 200 OK\r\n\
         Content-Type: text/event-stream; charset=utf-8\r\n\
         Cache-Control: no-store\r\n\
         Connection: keep-alive\r\n\
         X-Accel-Buffering: no\r\n\r\n"
    )?;
    stream.flush()?;

    let mut prev_fp: Option<SseFingerprint> = None;
    let mut last_send = Instant::now()
        .checked_sub(SSE_MIN_INTERVAL)
        .unwrap_or_else(Instant::now);
    let mut last_heartbeat = Instant::now();

    loop {
        let (fp, mut finished) = {
            let snap = ctx.bus.snapshot_for_sse();
            let fp = SseFingerprint::from_snapshot(
                &snap.status,
                &snap.agent_state,
                snap.uniform,
                snap.active_driving,
            );
            (fp, snap.status.finished)
        };
        let now = Instant::now();

        let should_push = match &prev_fp {
            None => true,
            Some(prev) if fp.urgent_change(prev) => true,
            Some(prev) if fp != *prev && now.duration_since(last_send) >= SSE_MIN_INTERVAL => true,
            _ => false,
        };

        if should_push {
            let (payload, sent_status, _, sent_fp) = format_sse_event_with_fp(ctx);
            write!(stream, "event: state\ndata: {payload}\n\n")?;
            stream.flush()?;
            prev_fp = Some(sent_fp);
            finished = sent_status.finished;
            last_send = Instant::now();
            last_heartbeat = last_send;
        } else if now.duration_since(last_heartbeat) >= KEEPALIVE_INTERVAL {
            stream.write_all(b": keepalive\n\n")?;
            stream.flush()?;
            last_heartbeat = Instant::now();
        }

        if finished {
            break;
        }

        if !poll_peer_alive(stream) {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::bus::{Command, ControlBus, ControlConfig, ExecMode, InputOwner};
    use crate::control::host::ControlHost;
    use crate::control::http::handle_connection;
    use crate::control::json::parse_json;
    use crate::host::headless::Headless;
    use std::io::{Read, Write};

    #[test]
    fn encode_stream_frame_selects_keyframe_on_first_resize_cut_and_interval() {
        use crate::control::bus::FrameDiff;
        use crate::control::ws::{decode_binary_frame, FRAME_FLAG_HAS_POINTER};
        let mk_snap = |flip: u64, w: u32, h: u32, fill: u8, diff_pct: f64| FrameSnapshot {
            flip,
            width: w,
            height: h,
            bgra: Arc::new(vec![fill; (w * h * 4) as usize]),
            frame_hash: format!("{flip:016x}"),
            diff: FrameDiff {
                diff_pixels: 1,
                total_pixels: u64::from(w) * u64::from(h),
                diff_pct,
                diff_bbox: None,
                unchanged_streak: 0,
            },
            uniform: true,
            pointer_pos: (10 + flip as i32, 20 + flip as i32),
            pointer_shown: flip.is_multiple_of(2),
            cursor_blank: flip == 0,
            cursor_visible: crate::control::cursor::CursorModel::overlay_visible(
                flip.is_multiple_of(2),
                flip == 0,
            ),
        };

        let f0 = mk_snap(0, 16, 12, 0x10, 100.0);
        let (bytes0, kf0) = encode_stream_frame(None, &f0, 0);
        assert!(kf0);
        let h0 = decode_binary_frame(&bytes0).expect("v2 keyframe header");
        assert_eq!(h0.flags, FRAME_FLAG_PNG_KEYFRAME | FRAME_FLAG_HAS_POINTER);
        assert_eq!(h0.kind, FRAME_FLAG_PNG_KEYFRAME);
        assert_eq!(h0.pointer, Some(((10, 20), true)));
        assert!(h0.pointer_blank);
        assert!(!h0.cursor_visible());

        let f1 = mk_snap(1, 16, 12, 0x12, 5.0);
        let (bytes1, kf1) = encode_stream_frame(Some(&f0), &f1, 0);
        assert!(!kf1);
        let h1 = decode_binary_frame(&bytes1).expect("v2 delta header");
        assert_eq!(h1.flags, FRAME_FLAG_XOR_RLE_DELTA | FRAME_FLAG_HAS_POINTER);
        assert_eq!(h1.kind, FRAME_FLAG_XOR_RLE_DELTA);
        assert_eq!(h1.pointer, Some(((11, 21), false)));
        assert!(!h1.pointer_blank);
        assert!(h1.cursor_visible());

        // Resize forces keyframe.
        let f_resize = mk_snap(2, 32, 24, 0x12, 5.0);
        let (bytes_r, kf_r) = encode_stream_frame(Some(&f1), &f_resize, 1);
        assert!(kf_r);
        assert_eq!(
            decode_binary_frame(&bytes_r).unwrap().kind,
            FRAME_FLAG_PNG_KEYFRAME
        );

        // Scene cut (> KEYFRAME_DIFF_PCT) forces keyframe.
        let f_cut = mk_snap(3, 16, 12, 0x80, 60.0);
        let (bytes_c, kf_c) = encode_stream_frame(Some(&f1), &f_cut, 1);
        assert!(kf_c);
        assert_eq!(
            decode_binary_frame(&bytes_c).unwrap().kind,
            FRAME_FLAG_PNG_KEYFRAME
        );

        // Periodic interval forces keyframe.
        let (bytes_i, kf_i) = encode_stream_frame(Some(&f0), &f1, KEYFRAME_INTERVAL);
        assert!(kf_i);
        assert_eq!(
            decode_binary_frame(&bytes_i).unwrap().kind,
            FRAME_FLAG_PNG_KEYFRAME
        );
    }

    #[test]
    fn head_watch_routes_in_memory_return_200_with_content_length_and_empty_body(
    ) -> Result<(), String> {
        struct MemStream {
            input: io::Cursor<Vec<u8>>,
            output: Vec<u8>,
        }
        impl Read for MemStream {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.input.read(buf)
            }
        }
        impl Write for MemStream {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.output.write(buf)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let bus = ControlBus::new(ControlConfig::default());
        let ctx = HttpContext::new(bus, None);
        let expected_cl = format!("Content-Length: {}\r\n", WATCH_HTML.len());

        for path in ["/", "/watch", "/watch/"] {
            let req =
                format!("HEAD {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut mem = MemStream {
                input: io::Cursor::new(req.into_bytes()),
                output: Vec::new(),
            };
            handle_connection(&mut mem, &ctx);
            let text = String::from_utf8(mem.output)
                .map_err(|e| format!("HEAD {path} non-UTF-8 response: {e}"))?;
            let (head, body) = text
                .split_once("\r\n\r\n")
                .ok_or_else(|| format!("HEAD {path}: missing header terminator in {text}"))?;
            if !head.starts_with("HTTP/1.1 200 OK\r\n") {
                return Err(format!("HEAD {path}: expected 200 OK, got {head}"));
            }
            if !head.contains("Content-Type: text/html; charset=utf-8\r\n") {
                return Err(format!("HEAD {path}: missing text/html header in {head}"));
            }
            if !format!("{head}\r\n").contains(&expected_cl) {
                return Err(format!("HEAD {path}: expected `{expected_cl}` in {head}"));
            }
            if !body.is_empty() {
                return Err(format!(
                    "HEAD {path}: expected empty body, got {} bytes",
                    body.len()
                ));
            }
        }

        // Verify GET and HEAD /watch.wasm in memory as well.
        let expected_wasm_cl = format!("Content-Length: {}\r\n", WATCH_WASM.len());
        for method in ["HEAD", "GET"] {
            let req = format!(
                "{method} /watch.wasm HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
            );
            let mut mem = MemStream {
                input: io::Cursor::new(req.into_bytes()),
                output: Vec::new(),
            };
            handle_connection(&mut mem, &ctx);
            let sep = mem
                .output
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .ok_or_else(|| format!("{method} /watch.wasm: missing header terminator"))?;
            let head = std::str::from_utf8(
                mem.output
                    .get(..sep)
                    .ok_or_else(|| format!("{method} /watch.wasm: header slice OOB"))?,
            )
            .map_err(|e| format!("{method} /watch.wasm non-UTF-8 headers: {e}"))?;
            let body = mem
                .output
                .get(sep + 4..)
                .ok_or_else(|| format!("{method} /watch.wasm: body slice OOB"))?;
            if !head.starts_with("HTTP/1.1 200 OK\r\n") {
                return Err(format!("{method} /watch.wasm: expected 200 OK, got {head}"));
            }
            if !head.contains("Content-Type: application/wasm\r\n") {
                return Err(format!(
                    "{method} /watch.wasm: missing application/wasm in {head}"
                ));
            }
            if !head.contains("Cache-Control: no-cache\r\n") {
                return Err(format!(
                    "{method} /watch.wasm: missing Cache-Control: no-cache in {head}"
                ));
            }
            if !format!("{head}\r\n").contains(&expected_wasm_cl) {
                return Err(format!(
                    "{method} /watch.wasm: expected `{expected_wasm_cl}` in {head}"
                ));
            }
            if method == "HEAD" {
                if !body.is_empty() {
                    return Err(format!(
                        "HEAD /watch.wasm: expected empty body, got {} bytes",
                        body.len()
                    ));
                }
            } else if body != WATCH_WASM {
                return Err(format!(
                    "GET /watch.wasm: body mismatch ({} vs {} bytes)",
                    body.len(),
                    WATCH_WASM.len()
                ));
            }
        }
        Ok(())
    }

    #[test]
    fn sse_event_json_suppresses_stuck_loop_while_paused_finished_or_below_180_flips() {
        use crate::control::observe::STUCK_LOOP_THRESHOLD;
        use crate::host::{FlipMeta, Frame, Host};
        use crate::machine::{Finish, Outcome};

        let mut host = ControlHost::new(
            Headless::new(),
            ControlConfig {
                mode: ExecMode::Live,
                owner: InputOwner::Agent,
                ..ControlConfig::default()
            },
        );
        let bus = host.bus();
        let ctx = HttpContext::new(bus.clone(), None);

        let mut pixels = vec![0u8; 64];
        pixels[0] = 0x55;
        let present = |h: &mut ControlHost<Headless>, flip: u64| {
            h.present(&Frame {
                width: 4,
                height: 4,
                pitch: 16,
                pixels: &pixels,
            });
            h.observe_flip(&FlipMeta {
                flip,
                clock_nanos: flip * 16_000_000,
                cursor: flip * 100,
                instructions_passed: 0,
                pointer_shown: true,
                pointer_pos: (320, 240),
                route_active: false,
                route_remaining: 0,
            });
        };

        // 88-flip idle loop in active play: no stuck_loop warning.
        for flip in 0..=88 {
            present(&mut host, flip);
        }
        let (json, _, _) = format_sse_event_json(&ctx);
        let parsed = parse_json(&json).unwrap();
        assert!(parsed.as_object().unwrap()["warnings"]
            .as_array()
            .unwrap()
            .is_empty());

        // Advance past STUCK_LOOP_THRESHOLD and schedule an agent action so
        // active play WOULD emit stuck_loop.
        for flip in 89..=STUCK_LOOP_THRESHOLD {
            present(&mut host, flip);
        }
        assert!(
            bus.dispatch(Command::Act {
                action: crate::control::timeline::Action::KeyHold {
                    key: "Space".to_owned(),
                    hold_flips: 1,
                    hold_ms: None,
                },
                auto_step: false,
            })
            .ok
        );

        // 180+ flips in active play while agent is driving: warning emitted.
        let (json, _, _) = format_sse_event_json(&ctx);
        let parsed = parse_json(&json).unwrap();
        let warnings = parsed.as_object().unwrap()["warnings"].as_array().unwrap();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].as_str().unwrap().starts_with("stuck_loop:"));

        // 180+ flips while paused: suppressed (pause genuinely via ControlHost::observe_flip).
        assert!(bus.dispatch(Command::Pause).ok);
        let pause_pixels = pixels.clone();
        let pause_flip = STUCK_LOOP_THRESHOLD + 1;
        let paused_thread = thread::spawn(move || {
            host.present(&Frame {
                width: 4,
                height: 4,
                pitch: 16,
                pixels: &pause_pixels,
            });
            host.observe_flip(&FlipMeta {
                flip: pause_flip,
                clock_nanos: pause_flip * 16_000_000,
                cursor: pause_flip * 100,
                instructions_passed: 0,
                pointer_shown: true,
                pointer_pos: (320, 240),
                route_active: false,
                route_remaining: 0,
            });
            host
        });
        let st = bus.wait_until_paused(Some(Duration::from_secs(2)));
        assert!(st.paused);
        let (json, _, _) = format_sse_event_json(&ctx);
        let parsed = parse_json(&json).unwrap();
        assert!(parsed.as_object().unwrap()["warnings"]
            .as_array()
            .unwrap()
            .is_empty());
        assert!(bus.dispatch(Command::Resume).ok);
        let host = paused_thread.join().unwrap();

        // 180+ flips once finished: suppressed.
        host.mark_finished(
            &Finish {
                outcome: Outcome::Exited { code: 0 },
                cursor: 0,
                flips: pause_flip,
                declared_millis: pause_flip * 16,
            },
            "0000000000000000",
        );
        let (json, _, _) = format_sse_event_json(&ctx);
        let parsed = parse_json(&json).unwrap();
        assert!(parsed.as_object().unwrap()["warnings"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn sse_event_json_suppresses_stuck_loop_on_static_menu_idle_and_fires_when_agent_stuck() {
        use crate::control::observe::STUCK_LOOP_THRESHOLD;
        use crate::control::timeline::Action;
        use crate::host::{Button, FlipMeta, Frame, Host};

        let mut host = ControlHost::new(
            Headless::new(),
            ControlConfig {
                mode: ExecMode::Live,
                owner: InputOwner::Agent,
                ..ControlConfig::default()
            },
        );
        let bus = host.bus();
        let ctx = HttpContext::new(bus.clone(), None);

        let present_only = |h: &mut ControlHost<Headless>, flip: u64, tag: u8| {
            let mut pixels = vec![0u8; 64];
            pixels[0] = tag;
            pixels[4] = 0xff;
            h.present(&Frame {
                width: 4,
                height: 4,
                pitch: 16,
                pixels: &pixels,
            });
            h.observe_flip(&FlipMeta {
                flip,
                clock_nanos: flip * 16_000_000,
                cursor: flip * 100,
                instructions_passed: 0,
                pointer_shown: true,
                pointer_pos: (320, 240),
                route_active: false,
                route_remaining: 0,
            });
        };
        let step_flip = |h: &mut ControlHost<Headless>, flip: u64, tag: u8| {
            present_only(h, flip, tag);
            let _ = h.poll_input(flip);
        };
        let warnings = || -> Vec<String> {
            let (json, _, _) = format_sse_event_json(&ctx);
            parse_json(&json).unwrap().as_object().unwrap()["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_owned())
                .collect()
        };
        let click = Action::Click {
            x: Some(100),
            y: Some(100),
            button: Button::Left,
            hold_flips: 1,
            hold_ms: None,
            settle_flips: 1,
        };

        // 1. Static menu idle in live 1.0x (empty queue, no agent actions): suppressed even at 300 flips.
        let mut flip = 0u64;
        while flip <= 300 {
            step_flip(&mut host, flip, 1);
            flip += 1;
        }
        assert!(warnings().is_empty(), "idle static menu must not warn");

        // 2. Human Take Over (owner=shared, source="human") queued on static screen: suppressed!
        assert!(bus.dispatch(Command::SetOwner(InputOwner::Shared)).ok);
        assert!(
            bus.dispatch_forced_with_source(
                Command::Act {
                    action: click.clone(),
                    auto_step: false,
                },
                false,
                Some("human"),
            )
            .ok
        );
        assert!(
            warnings().is_empty(),
            "Human Take Over queued action on static menu must not flash stuck_loop"
        );
        assert!(bus.dispatch(Command::ClearQueue).ok);
        assert!(bus.dispatch(Command::SetOwner(InputOwner::Agent)).ok);

        // 3. Agent acted BEFORE frame changed to static menu:
        //    action drains, frame changes (streak resets to 0), then 200 static flips -> suppressed.
        assert!(
            bus.dispatch(Command::Act {
                action: click.clone(),
                auto_step: false,
            })
            .ok
        );
        for _ in 0..5 {
            step_flip(&mut host, flip, 1);
            flip += 1;
        }
        assert_eq!(bus.status().pending_actions, 0);
        // Transition to a new static screen (tag 2) and sit idle for 200 flips.
        for _ in 0..=200 {
            step_flip(&mut host, flip, 2);
            flip += 1;
        }
        assert!(
            warnings().is_empty(),
            "post-transition idle menu must not emit stuck_loop"
        );

        // 4. Agent acts right on transition flip K (act_flip == streak_start) and stays stuck 180 flips:
        //    must fire stuck_loop (no off-by-one miss)!
        present_only(&mut host, flip, 3);
        assert!(
            bus.dispatch(Command::Act {
                action: click.clone(),
                auto_step: false,
            })
            .ok
        );
        let _ = host.poll_input(flip);
        flip += 1;
        for _ in 0..STUCK_LOOP_THRESHOLD {
            step_flip(&mut host, flip, 3);
            flip += 1;
        }
        assert_eq!(bus.status().pending_actions, 0);
        let w = warnings();
        assert_eq!(w.len(), 1);
        assert!(w[0].starts_with("stuck_loop:"));

        // 5. ClearQueue clears driving state and suppresses stuck_loop immediately.
        assert!(bus.dispatch(Command::ClearQueue).ok);
        assert!(warnings().is_empty());

        // 6. Agent acts ON the unchanged static frame, drains its action, emits stuck_loop,
        //    then stops past STUCK_LOOP_THRESHOLD flips -> clears automatically.
        assert!(
            bus.dispatch(Command::Act {
                action: click.clone(),
                auto_step: false,
            })
            .ok
        );
        for _ in 0..5 {
            step_flip(&mut host, flip, 3);
            flip += 1;
        }
        assert_eq!(bus.status().pending_actions, 0);
        assert_eq!(warnings().len(), 1);
        for _ in 0..=STUCK_LOOP_THRESHOLD {
            step_flip(&mut host, flip, 3);
            flip += 1;
        }
        assert!(warnings().is_empty());

        // 7. While owner == Human, stuck_loop is suppressed even with queued actions.
        assert!(bus.dispatch(Command::SetOwner(InputOwner::Human)).ok);
        assert!(
            bus.dispatch(Command::Act {
                action: click,
                auto_step: false,
            })
            .ok
        );
        assert!(warnings().is_empty());
    }

    #[test]
    fn watch_html_includes_collapsible_controls_goals_panel_human_source_and_preserves_viewport() {
        // Collapsible Controls & Goals reference drawer backed by /api/controls & /api/goals.
        assert!(WATCH_HTML.contains("id=\"refDrawer\""));
        assert!(WATCH_HTML.contains("Controls &amp; Goals"));
        assert!(WATCH_HTML.contains("/api/controls"));
        assert!(WATCH_HTML.contains("/api/goals"));

        // Human Take Over action feed styling & source: 'human' tagging.
        assert!(WATCH_HTML.contains(".src-human"));
        assert!(WATCH_HTML.contains("source: 'human'"));

        // Preserves #327 viewport sizing and ResizeObserver intact.
        assert!(WATCH_HTML.contains("box-sizing:content-box"));
        assert!(WATCH_HTML.contains("function fitViewport()"));
        assert!(WATCH_HTML.contains("ResizeObserver"));

        assert!(WATCH_HTML.contains(".viewport.takeover.hide-cursor #stage{cursor:none}"));
        assert!(WATCH_HTML.contains("function syncTakeoverCursor()"));
        assert!(
            WATCH_HTML.contains("takeoverActive && (!pointerShown || !cursorVisible)"),
            "Take Over must hide browser cursor whenever OS cursor is hidden OR blanked via SetCursor(NULL)"
        );
        assert!(WATCH_HTML.contains("function enqueueAct(body)"));
        assert!(!WATCH_HTML.contains("relCursor"));

        // Capability-driven /watch & single-source cursor_visible (#409) + WASM/WebGPU (#489).
        assert!(WATCH_HTML.contains("mouseMode.click_requires_poll_release"));
        assert!(WATCH_HTML.contains("mouseMode.is_relative"));
        assert!(WATCH_HTML.contains("st.cursor_visible"));
        assert!(WATCH_HTML.contains("/watch.wasm"));
        assert!(WATCH_HTML.contains("wasm.video_process_frame"));
        assert!(WATCH_HTML.contains("wasm.video_decode_png_raw"));
        assert!(WATCH_HTML.contains("wasm.stage_map_point"));
        assert!(WATCH_HTML.contains("wasm.cursor_should_hide_native"));
        assert!(!WATCH_HTML.contains("decodeCanvas"));
        assert!(!WATCH_HTML.contains("decodePackBits"));
        assert!(!WATCH_HTML.contains("decodePngBlob"));
        assert!(!WATCH_HTML.contains("createImageBitmap"));
        assert!(!WATCH_HTML.contains("frameQueue"));
        assert!(!WATCH_HTML.contains("absolute_kept"));
        assert!(!WATCH_HTML.contains("software_absolute"));
        assert!(!WATCH_HTML.contains("relative_steered"));
        assert!(!WATCH_HTML.contains("software_relative"));
        assert!(!WATCH_HTML.contains("st.pointer_shown && st.cursor_blank"));
    }

    #[test]
    fn audio_route_in_memory_streams_oldest_live_edge_and_rejects_non_ws() -> Result<(), String> {
        use crate::control::ws::decode_audio_frame;
        use std::collections::BTreeMap;

        struct BufferStream {
            out: Vec<u8>,
        }
        impl Read for BufferStream {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                Ok(0)
            }
        }
        impl Write for BufferStream {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.out.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        impl StreamIo for BufferStream {}

        let make_ws_req = |from: Option<&str>| -> HttpRequest {
            let mut headers = BTreeMap::new();
            headers.insert("upgrade".to_owned(), "websocket".to_owned());
            headers.insert("connection".to_owned(), "Upgrade".to_owned());
            headers.insert(
                "sec-websocket-key".to_owned(),
                "dGhlIHNhbXBsZSBub25jZQ==".to_owned(),
            );
            let mut query = BTreeMap::new();
            if let Some(v) = from {
                query.insert("from".to_owned(), v.to_owned());
            }
            HttpRequest {
                method: "GET".to_owned(),
                path: "/api/audio".to_owned(),
                query,
                headers,
                body: Vec::new(),
            }
        };

        type ParsedWsStream = (String, Vec<(u8, Vec<u8>)>);
        let parse_ws_stream = |bytes: &[u8]| -> Result<ParsedWsStream, String> {
            let sep = bytes
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .ok_or_else(|| "missing HTTP header terminator".to_owned())?;
            let head = String::from_utf8_lossy(&bytes[..sep + 4]).into_owned();
            let mut cursor = io::Cursor::new(&bytes[sep + 4..]);
            let mut frames = Vec::new();
            while (cursor.position() as usize) < bytes.len() - (sep + 4) {
                let mut h = [0u8; 2];
                cursor.read_exact(&mut h).map_err(|e| e.to_string())?;
                let opcode = h[0] & 0x0f;
                let len7 = h[1] & 0x7f;
                let len = match len7 {
                    0..=125 => usize::from(len7),
                    126 => {
                        let mut b = [0u8; 2];
                        cursor.read_exact(&mut b).map_err(|e| e.to_string())?;
                        usize::from(u16::from_be_bytes(b))
                    }
                    _ => {
                        let mut b = [0u8; 8];
                        cursor.read_exact(&mut b).map_err(|e| e.to_string())?;
                        usize::try_from(u64::from_be_bytes(b)).map_err(|e| e.to_string())?
                    }
                };
                let mut payload = vec![0u8; len];
                cursor.read_exact(&mut payload).map_err(|e| e.to_string())?;
                frames.push((opcode, payload));
            }
            Ok((head, frames))
        };

        // 1. Non-WS request gets 426 Upgrade Required.
        let bus = ControlBus::new(ControlConfig::default());
        let ctx = HttpContext::new(bus.clone(), None);
        let non_ws = HttpRequest {
            method: "GET".to_owned(),
            path: "/api/audio".to_owned(),
            query: BTreeMap::new(),
            headers: BTreeMap::new(),
            body: Vec::new(),
        };
        let mut s_426 = BufferStream { out: Vec::new() };
        let handled = SpectatorRoutes
            .handle_stream(&non_ws, &ctx, &mut s_426)
            .map_err(|e| e.to_string())?;
        assert!(handled);
        let resp_426 = String::from_utf8_lossy(&s_426.out);
        assert!(resp_426.starts_with("HTTP/1.1 426 Upgrade Required\r\n"));
        assert!(resp_426.contains("Upgrade: websocket\r\n"));

        // 2. Push 3 blocks, mark finished, and read with ?from=oldest -> receives blocks 1..=3 + Close.
        let b1 = vec![10i16, -10, 20, -20];
        let b2 = vec![30i16, -30, 40, -40];
        let b3 = vec![50i16, -50, 60, -60];
        bus.push_audio(&b1);
        bus.push_audio(&b2);
        bus.push_audio(&b3);
        bus.mark_dropped();

        let mut s_old = BufferStream { out: Vec::new() };
        let handled = SpectatorRoutes
            .handle_stream(&make_ws_req(Some("oldest")), &ctx, &mut s_old)
            .map_err(|e| e.to_string())?;
        assert!(handled);
        let (head, frames) = parse_ws_stream(&s_old.out)?;
        assert!(head.starts_with("HTTP/1.1 101 Switching Protocols\r\n"));
        assert_eq!(frames.len(), 4);
        for (i, expected) in [&b1, &b2, &b3].iter().enumerate() {
            assert_eq!(frames[i].0, OPCODE_BINARY);
            let (seq, rate, pcm) = decode_audio_frame(&frames[i].1)
                .ok_or_else(|| "decode_audio_frame failed".to_owned())?;
            assert_eq!(seq, (i as u32) + 1);
            assert_eq!(rate, crate::sound::RATE);
            let got: Vec<i16> = pcm
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| i16::from_le_bytes(*b))
                .collect();
            assert_eq!(&got, *expected);
        }
        assert_eq!(frames[3].0, OPCODE_CLOSE);

        // 3. Default live-edge connect skips already-emitted blocks and delivers only new ones.
        let live_bus = ControlBus::new(ControlConfig::default());
        live_bus.push_audio(&b1);
        live_bus.push_audio(&b2);
        let live_ctx = HttpContext::new(live_bus.clone(), None);
        let pusher_bus = live_bus.clone();
        let b3_clone = b3.clone();
        let pusher = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            pusher_bus.push_audio(&b3_clone);
            pusher_bus.mark_dropped();
        });
        let mut s_live = BufferStream { out: Vec::new() };
        let handled = SpectatorRoutes
            .handle_stream(&make_ws_req(None), &live_ctx, &mut s_live)
            .map_err(|e| e.to_string())?;
        pusher
            .join()
            .map_err(|_| "pusher thread panicked".to_owned())?;
        assert!(handled);
        let (_, live_frames) = parse_ws_stream(&s_live.out)?;
        assert_eq!(live_frames.len(), 2);
        assert_eq!(live_frames[0].0, OPCODE_BINARY);
        let (seq, rate, pcm) = decode_audio_frame(&live_frames[0].1)
            .ok_or_else(|| "decode_audio_frame failed".to_owned())?;
        assert_eq!(seq, 3);
        assert_eq!(rate, crate::sound::RATE);
        let got: Vec<i16> = pcm
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes(*b))
            .collect();
        assert_eq!(got, b3);
        assert_eq!(live_frames[1].0, OPCODE_CLOSE);
        Ok(())
    }
}
