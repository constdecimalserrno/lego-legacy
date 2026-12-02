//! Shared test-only child simulator and HTTP/WebSocket helpers for `lego-tv`
//! integration tests (#474, `PROG-045`).
//!
//! Zero simulator or stub code ships inside the `lego-tv` binary; integration
//! tests inject [`stub_child_launcher`] into `RunnerConfig::child_launcher`
//! and spawn their own test binary's `#[ignore]` entrypoint.

#![allow(dead_code)]

use lego_legacy_catalog::TITLES;
use lego_legacy_core::cli::Trace;
use lego_legacy_core::control::ws::{
    websocket_accept_key, OPCODE_BINARY, OPCODE_CLOSE, OPCODE_PING, OPCODE_PONG,
};
use lego_legacy_core::control::{
    service_flip_boundary, ControlBus, ControlConfig, ControlHost, ExecMode, HttpContext,
    HttpServer, InputOwner,
};
use lego_legacy_core::guest::GuestMem;
use lego_legacy_core::host::{headless::Headless, Frame, Host, HostError, Input, Mapping};
use lego_legacy_core::machine::Machine;
use lego_legacy_core::route::Route;
use lego_legacy_core::runlog::RunLog;
use lego_legacy_core::{stub, Title};
use lego_tv::runner::{ChildLauncher, ChildSpawnSpec};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

static SCRATCH_SEQ: AtomicU64 = AtomicU64::new(1);
const WS_TEST_KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";

/// Configuration for the test-only deterministic stub child process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StubChildConfig {
    pub title_key: String,
    pub control_bind: String,
    pub route: Option<PathBuf>,
    pub data_root: Option<PathBuf>,
    pub pace_route: bool,
    pub flip_delay_ms: u64,
}

impl Default for StubChildConfig {
    fn default() -> Self {
        Self {
            title_key: "stub".to_owned(),
            control_bind: "127.0.0.1:0".to_owned(),
            route: None,
            data_root: None,
            pace_route: true,
            flip_delay_ms: 20,
        }
    }
}

/// RAII scratch directory guard under `CARGO_TARGET_DIR` (never `/tmp`),
/// ensuring cleanup even on early `?` error returns.
pub struct ScratchDir(PathBuf);

impl ScratchDir {
    pub fn new(label: &str) -> Result<Self, String> {
        let base = std::env::var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let seq = SCRATCH_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("lego-tv-it-{label}-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("create scratch {}: {e}", dir.display()))?;
        Ok(Self(dir))
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Deterministic x86 stub program that loops presenting mutated pixels until closed.
fn looping_stub_program(seed: u32) -> Vec<u8> {
    let mut code = Vec::with_capacity(24);
    code.push(0xb8); // mov eax, seed
    code.extend_from_slice(&seed.to_le_bytes());
    // loop (offset 5):
    code.extend_from_slice(&[0xa3, 0x00, 0x00, 0x10, 0x00]); // mov [0x100000], eax
    code.extend_from_slice(&[0xa3, 0x04, 0x00, 0x10, 0x00]); // mov [0x100004], eax
    code.extend_from_slice(&[0xcd, stub::INT_PRESENT]); // int 0x20
    code.extend_from_slice(&[0x05, 0x07, 0x03, 0x01, 0x00]); // add eax, 0x00010307
    code.extend_from_slice(&[0xeb, (-19i8) as u8]); // jmp short loop (offset 5)
    code
}

fn fnv1a_u32(bytes: &[u8]) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for &b in bytes {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

struct StubAudioHost {
    inner: Headless,
    bus: ControlBus,
    audio_tag: i16,
    audio_flip_seq: u32,
    flip_delay: Duration,
}

impl Host for StubAudioHost {
    fn present(&mut self, frame: &Frame<'_>) {
        self.inner.present(frame);
        self.audio_flip_seq = self.audio_flip_seq.saturating_add(1);
        let mut samples = [0i16; 64];
        for (idx, [left, right]) in samples.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            *left = self.audio_tag;
            *right = (self.audio_flip_seq as i16).wrapping_add(idx as i16);
        }
        self.bus.push_audio(&samples);
        if !self.flip_delay.is_zero() && self.inner.closes() == 0 && !self.bus.status().finished {
            thread::sleep(self.flip_delay);
        }
    }

    fn poll_input(&mut self, flip: u64) -> Vec<Input> {
        self.inner.poll_input(flip)
    }

    fn audio(&mut self, samples: &[i16]) {
        self.inner.audio(samples);
    }

    fn map(&mut self, len: usize) -> Result<Mapping, HostError> {
        self.inner.map(len)
    }
}

/// Run the test-only deterministic stub child emulator server using the exact
/// flip-boundary observer and control URL announcement contract as `core/src/run.rs`.
pub fn run_stub_child(cfg: &StubChildConfig) -> Result<(), String> {
    let title: &'static Title = TITLES
        .iter()
        .copied()
        .find(|t| t.key.eq_ignore_ascii_case(&cfg.title_key))
        .unwrap_or(&Title::STUB);

    let mut seed_input = cfg.title_key.as_bytes().to_vec();
    if let Some(rp) = &cfg.route {
        seed_input.extend_from_slice(rp.to_string_lossy().as_bytes());
    }
    let seed = fnv1a_u32(&seed_input) | 0xff00_0000;
    let audio_tag = ((seed & 0x7fff) as i16).max(1);

    let config = ControlConfig {
        title,
        mode: ExecMode::Live,
        owner: InputOwner::Agent,
        start_paused: false,
        step_uncapped: true,
        pace: 1.0,
        pace_route: cfg.pace_route,
    };

    let bus = ControlBus::new(config);
    bus.set_machine_attached(true);

    let mut inner = Headless::new();
    inner.discard_history();
    let stub_host = StubAudioHost {
        inner,
        bus: bus.clone(),
        audio_tag,
        audio_flip_seq: 0,
        flip_delay: Duration::from_millis(cfg.flip_delay_ms),
    };
    let mut control = ControlHost::with_bus(stub_host, bus.clone()).with_deferred_pause(true);

    let http_ctx = Arc::new(HttpContext::new(bus.clone(), None));
    let mut server = HttpServer::start(&cfg.control_bind, http_ctx)
        .map_err(|e| format!("stub-child bind {}: {e}", cfg.control_bind))?;
    eprintln!("lego-legacy: control {}", server.url());

    let mut log = RunLog::create(title.key, Trace::Off)
        .map_err(|e| format!("stub-child create run log: {e}"))?;
    let mut machine =
        Machine::new(title, &mut control).map_err(|e| format!("stub-child Machine::new: {e}"))?;
    machine
        .load_stub()
        .map_err(|e| format!("stub-child load_stub: {e}"))?;

    let prog = looping_stub_program(seed);
    machine
        .arena
        .write(stub::ENTRY, &prog)
        .map_err(|e| format!("stub-child write program: {e}"))?;

    if let Some(route_path) = &cfg.route {
        let route = Route::load(route_path)?;
        machine.route = Some(route);
    }
    machine.recording = Some(Route::new());

    if let Some(data_root) = &cfg.data_root {
        let _ = machine
            .set_profile(data_root.join("profile"))
            .map_err(|e| format!("stub-child set_profile: {e}"))?;
    }

    let mut last_flips = machine.flips();
    let outcome = loop {
        if let Some(outcome) = machine.step(&mut control, &mut log, u64::MAX, true) {
            break outcome;
        }
        let flips = machine.flips();
        if flips != last_flips {
            last_flips = flips;
            service_flip_boundary(&bus, &mut machine, &mut control);
        }
    };
    let finish = machine.finish(outcome);
    let digest = machine.state_digest();
    control.mark_finished(&finish, &digest);
    server.stop();
    Ok(())
}

/// Read `LEGO_TV_STUB_*` environment variables and execute [`run_stub_child`].
pub fn run_stub_child_from_env() -> Result<(), String> {
    let mut cfg = StubChildConfig::default();
    if let Ok(title) = std::env::var("LEGO_TV_STUB_TITLE") {
        if !title.is_empty() {
            cfg.title_key = title;
        }
    }
    if let Ok(bind) = std::env::var("LEGO_TV_STUB_CONTROL_BIND") {
        if !bind.is_empty() {
            cfg.control_bind = bind;
        }
    }
    if let Ok(route) = std::env::var("LEGO_TV_STUB_ROUTE") {
        if !route.is_empty() {
            cfg.route = Some(PathBuf::from(route));
        }
    }
    if let Ok(data_root) = std::env::var("LEGO_TV_STUB_DATA_ROOT") {
        if !data_root.is_empty() {
            cfg.data_root = Some(PathBuf::from(data_root));
        }
    }
    if let Ok(pace) = std::env::var("LEGO_TV_STUB_PACE_ROUTE") {
        cfg.pace_route = matches!(
            pace.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        );
    }
    if let Ok(delay) = std::env::var("LEGO_TV_STUB_FLIP_DELAY_MS") {
        if !delay.is_empty() {
            cfg.flip_delay_ms = delay
                .parse::<u64>()
                .map_err(|e| format!("invalid LEGO_TV_STUB_FLIP_DELAY_MS `{delay}`: {e}"))?;
        }
    }
    run_stub_child(&cfg)
}

/// Construct a [`ChildLauncher`] that re-invokes the current integration test
/// binary at its `#[ignore]` `entrypoint` with `LEGO_TV_STUB_*` env vars.
#[must_use]
pub fn stub_child_launcher(entrypoint: &'static str, flip_delay_ms: u64) -> ChildLauncher {
    ChildLauncher::custom(move |spec: &ChildSpawnSpec<'_>| {
        let exe = std::env::current_exe()
            .map_err(|e| format!("locate test binary for `{entrypoint}`: {e}"))?;
        let mut cmd = Command::new(exe);
        cmd.args(["--exact", entrypoint, "--ignored", "--nocapture"])
            .env("LEGO_TV_STUB_TITLE", spec.title_key)
            .env("LEGO_TV_STUB_CONTROL_BIND", "127.0.0.1:0")
            .env("LEGO_TV_STUB_DATA_ROOT", spec.ephemeral_dir)
            .env("LEGO_TV_STUB_FLIP_DELAY_MS", flip_delay_ms.to_string())
            .env("LEGO_LEGACY_RUNS", spec.runs_dir);
        if let Some(rp) = spec.route_path {
            cmd.env("LEGO_TV_STUB_ROUTE", rp)
                .env("LEGO_TV_STUB_PACE_ROUTE", "1");
        } else {
            cmd.env_remove("LEGO_TV_STUB_ROUTE")
                .env("LEGO_TV_STUB_PACE_ROUTE", "0");
        }
        Ok(cmd)
    })
}

/// Open an RFC 6455 WebSocket client connection to `addr` + `path`.
pub fn connect_ws(addr: SocketAddr, path: &str) -> Result<BufReader<TcpStream>, String> {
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
        let m = mask.get(i & 3).copied().unwrap_or(0);
        out.push(b ^ m);
    }
    stream.write_all(&out)?;
    stream.flush()
}

/// Read the next RFC 6455 binary frame, answering Ping frames automatically.
pub fn read_ws_binary_frame(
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

/// Perform a raw HTTP/1.1 request and return `(status_code, header_block, body)`.
pub fn raw_http_call(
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

// ---------------------------------------------------------------------------
// In-memory deterministic WebSocket stream & raw wire inspection helpers
// (test-only per `PROG-045`, shared by `tests/sim.rs` and `tests/tv_daemon.rs`)
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum SimWsWireItem {
    Bytes(VecDeque<u8>),
    WouldBlock(u32),
}

#[derive(Debug, Default)]
struct SimWsHalf {
    items: VecDeque<SimWsWireItem>,
    write_closed: bool,
    read_dropped: bool,
}

impl SimWsHalf {
    fn push_bytes(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if let Some(SimWsWireItem::Bytes(q)) = self.items.back_mut() {
            q.extend(data);
        } else {
            self.items
                .push_back(SimWsWireItem::Bytes(data.iter().copied().collect()));
        }
    }

    fn push_would_blocks(&mut self, count: u32) {
        if count == 0 {
            return;
        }
        self.items.push_back(SimWsWireItem::WouldBlock(count));
    }

    fn read_into(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            match self.items.front_mut() {
                Some(SimWsWireItem::Bytes(q)) => {
                    let mut n = 0usize;
                    for slot in out.iter_mut() {
                        match q.pop_front() {
                            Some(b) => {
                                *slot = b;
                                n += 1;
                            }
                            None => break,
                        }
                    }
                    if q.is_empty() {
                        self.items.pop_front();
                    }
                    if n > 0 {
                        return Ok(n);
                    }
                }
                Some(SimWsWireItem::WouldBlock(rem)) => {
                    if *rem == 0 {
                        self.items.pop_front();
                        continue;
                    }
                    *rem -= 1;
                    if *rem == 0 {
                        self.items.pop_front();
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "simulated WS WouldBlock",
                    ));
                }
                None => {
                    if self.write_closed {
                        return Ok(0);
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "simulated WS empty",
                    ));
                }
            }
        }
    }
}

/// Paired in-memory bidirectional byte stream for deterministic WebSocket
/// simulation (`PROG-045`): returns `WouldBlock` when open & empty and `Ok(0)`
/// when the peer has closed and all buffered bytes are drained.
#[derive(Debug)]
pub struct SimWsStream {
    rx: Rc<RefCell<SimWsHalf>>,
    tx: Rc<RefCell<SimWsHalf>>,
}

impl SimWsStream {
    #[must_use]
    pub fn pair() -> (Self, Self) {
        let a_to_b = Rc::new(RefCell::new(SimWsHalf::default()));
        let b_to_a = Rc::new(RefCell::new(SimWsHalf::default()));
        let a = Self {
            rx: Rc::clone(&b_to_a),
            tx: Rc::clone(&a_to_b),
        };
        let b = Self {
            rx: a_to_b,
            tx: b_to_a,
        };
        (a, b)
    }

    /// Queue `count` consecutive `WouldBlock` read stalls onto the peer's receive buffer.
    pub fn inject_would_blocks(&mut self, count: u32) {
        self.tx.borrow_mut().push_would_blocks(count);
    }

    /// Half-close the outbound direction (peer observes `Ok(0)` EOF once buffered bytes drain).
    pub fn close_write(&mut self) {
        self.tx.borrow_mut().write_closed = true;
    }

    /// Return `true` when any unread bytes are buffered on the receive side.
    #[must_use]
    pub fn has_pending_rx(&self) -> bool {
        !self.rx.borrow().items.is_empty()
    }
}

impl Read for SimWsStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.rx.borrow_mut().read_into(buf)
    }
}

impl Write for SimWsStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut tx = self.tx.borrow_mut();
        if tx.write_closed || tx.read_dropped {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "simulated WS peer closed",
            ));
        }
        tx.push_bytes(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for SimWsStream {
    fn drop(&mut self) {
        self.tx.borrow_mut().write_closed = true;
        self.rx.borrow_mut().read_dropped = true;
    }
}

/// Decoded raw RFC 6455 wire frame preserving FIN and mask-bit metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SimWsFrame {
    pub fin: bool,
    pub opcode: u8,
    pub masked: bool,
    pub payload: Vec<u8>,
}

/// Drain a complete HTTP/1.1 header block (`...\r\n\r\n`) from `stream`,
/// returning the header text.
pub fn drain_sim_http_headers(stream: &mut impl Read) -> Result<String, String> {
    let mut raw = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match stream.read(&mut byte) {
            Ok(0) => return Err("unexpected EOF reading simulated HTTP headers".to_owned()),
            Ok(_) => {
                let [b] = byte;
                raw.push(b);
                if raw.ends_with(b"\r\n\r\n") {
                    return String::from_utf8(raw)
                        .map_err(|e| format!("non-UTF-8 simulated HTTP headers: {e}"));
                }
                if raw.len() > 16 * 1024 {
                    return Err("simulated HTTP header block exceeded 16 KiB".to_owned());
                }
            }
            Err(e) => return Err(format!("read simulated HTTP headers: {e}")),
        }
    }
}

/// Non-blocking read of one raw RFC 6455 frame from `stream`.
/// Returns `Ok(None)` when no header byte is buffered (`WouldBlock`), and
/// `Err(UnexpectedEof)` on peer EOF.
pub fn read_sim_ws_frame_raw(stream: &mut impl Read) -> io::Result<Option<SimWsFrame>> {
    let mut first = [0u8; 1];
    match stream.read(&mut first) {
        Ok(0) => {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "sim WS peer closed",
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
        Err(e) => return Err(e),
    }
    let mut second = [0u8; 1];
    stream.read_exact(&mut second)?;

    let [b0] = first;
    let [b1] = second;
    let fin = (b0 & 0x80) != 0;
    let opcode = b0 & 0x0f;
    let masked = (b1 & 0x80) != 0;
    let len7 = b1 & 0x7f;
    let len: usize = match len7 {
        0..=125 => usize::from(len7),
        126 => {
            let mut ext = [0u8; 2];
            stream.read_exact(&mut ext)?;
            usize::from(u16::from_be_bytes(ext))
        }
        _ => {
            let mut ext = [0u8; 8];
            stream.read_exact(&mut ext)?;
            usize::try_from(u64::from_be_bytes(ext))
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "sim WS len overflow"))?
        }
    };
    let mut mask_key = [0u8; 4];
    if masked {
        stream.read_exact(&mut mask_key)?;
    }
    let mut payload = vec![0u8; len];
    if len > 0 {
        stream.read_exact(&mut payload)?;
        if masked {
            for (i, b) in payload.iter_mut().enumerate() {
                let m = mask_key.get(i & 3).copied().unwrap_or(0);
                *b ^= m;
            }
        }
    }
    Ok(Some(SimWsFrame {
        fin,
        opcode,
        masked,
        payload,
    }))
}
