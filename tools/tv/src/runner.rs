//! Child process supervisor, ephemeral `--data-root` lifecycle, atomic session
//! registry, and built-in deterministic `--stub-child` mode for `lego-tv` (#461).

use crate::cli::StubChildCli;
use crate::playlist::{build_playlist, PlaylistConfig, RouteSource};
use crate::proxy::{apply_child_mode_effect, child_get_json, child_post_json};
use crate::state::{ChildModeEffect, SharedState, TuneTarget, TvMode, TvState};
use lego_legacy_catalog::TITLES;
use lego_legacy_core::cli::Trace;
use lego_legacy_core::control::json::{write_json_str, JsonValue};
use lego_legacy_core::control::{
    ControlBus, ControlConfig, ControlHost, ExecMode, HttpContext, HttpServer, InputOwner,
};
use lego_legacy_core::guest::GuestMem;
use lego_legacy_core::host::{headless::Headless, Frame, Host, HostError, Input, Mapping};
use lego_legacy_core::machine::Machine;
use lego_legacy_core::route::Route;
use lego_legacy_core::runlog::RunLog;
use lego_legacy_core::{stub, Title};
use std::fmt::Write as _;
use std::io::{self, BufRead, BufReader};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static EPHEMERAL_SEQ: AtomicU64 = AtomicU64::new(1);

/// Timeout waiting for a newly spawned child to announce its control URL.
const CHILD_STARTUP_TIMEOUT: Duration = Duration::from_secs(15);
/// Polling interval inside the supervisor loop.
const SUPERVISOR_TICK: Duration = Duration::from_millis(100);
/// HTTP timeout for routine child `GET /api/status` polls.
const STATUS_POLL_TIMEOUT: Duration = Duration::from_millis(750);

/// Resolve the session discovery directory following:
/// 1. Explicit override (tests)
/// 2. `LEGO_LEGACY_SESSION_DIR`
/// 3. `$HOME/.local/state/lego-legacy/sessions` (or `%USERPROFILE%`),
///    matching `core/src/control/http.rs` and `tools/ctrl/src/sessions.rs`.
#[must_use]
pub fn resolve_session_dir(override_dir: Option<&Path>) -> Option<PathBuf> {
    if let Some(dir) = override_dir {
        return Some(dir.to_path_buf());
    }
    if let Some(env_dir) = std::env::var_os("LEGO_LEGACY_SESSION_DIR") {
        if !env_dir.is_empty() {
            return Some(PathBuf::from(env_dir));
        }
    }
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    if home.is_empty() {
        return None;
    }
    Some(
        PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("lego-legacy")
            .join("sessions"),
    )
}

/// Stable single-session discovery file (`<sessions>/<tv-pid>.json`) matching
/// `core::control::http`'s exact JSON schema so `lego-ctrl` & `lego-mcp`
/// auto-discover LEGO TV with zero changes.
///
/// Updates `title` atomically via temp-file + rename on every channel switch,
/// and removes the session file cleanly via RAII on drop.
pub struct SessionRegistry {
    path: PathBuf,
    tmp_path: PathBuf,
    pid: u32,
    control_url: String,
    watch_url: String,
    started_at: u64,
    write_lock: Mutex<()>,
}

impl SessionRegistry {
    /// Create and immediately write `<dir>/<pid>.json`.
    ///
    /// # Errors
    /// Returns an error if the directory cannot be created or the initial file
    /// cannot be written.
    pub fn create(
        dir: &Path,
        initial_title: &str,
        control_url: String,
        watch_url: String,
    ) -> Result<Self, String> {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("create session dir {}: {e}", dir.display()))?;
        let pid = std::process::id();
        let started_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let path = dir.join(format!("{pid}.json"));
        let tmp_path = dir.join(format!("{pid}.json.tmp"));
        let reg = Self {
            path,
            tmp_path,
            pid,
            control_url,
            watch_url,
            started_at,
            write_lock: Mutex::new(()),
        };
        reg.update_title(initial_title)?;
        Ok(reg)
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Atomically update the `title` field in `<pid>.json`.
    ///
    /// # Errors
    /// Returns any file write or rename error.
    pub fn update_title(&self, title: &str) -> Result<(), String> {
        let _guard = match self.write_lock.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let mut json = String::with_capacity(256);
        let _ = write!(json, "{{\"pid\":{},\"title\":", self.pid);
        write_json_str(&mut json, title);
        json.push_str(",\"control_url\":");
        write_json_str(&mut json, &self.control_url);
        json.push_str(",\"watch_url\":");
        write_json_str(&mut json, &self.watch_url);
        let _ = writeln!(
            json,
            ",\"windowed\":false,\"started_at\":{}}}",
            self.started_at
        );
        std::fs::write(&self.tmp_path, json.as_bytes())
            .map_err(|e| format!("write temp session {}: {e}", self.tmp_path.display()))?;
        std::fs::rename(&self.tmp_path, &self.path).map_err(|e| {
            let _ = std::fs::remove_file(&self.tmp_path);
            format!("rename session to {}: {e}", self.path.display())
        })?;
        Ok(())
    }
}

impl Drop for SessionRegistry {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.tmp_path);
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Configuration for the child supervisor.
#[derive(Clone, Debug)]
pub struct RunnerConfig {
    pub playlist_config: PlaylistConfig,
    pub linger: Duration,
    pub max_duration: Option<Duration>,
    pub local_audio: bool,
    pub stub_mode: bool,
    /// Optional explicit binary path for `--stub-child` (defaults to `current_exe()`).
    pub stub_exe: Option<PathBuf>,
    /// Per-flip delay in milliseconds for `--stub-child` (default 20ms).
    pub stub_flip_delay_ms: u64,
    /// Optional root directory for ephemeral `--data-root` segment directories.
    pub ephemeral_root: Option<PathBuf>,
}

impl Default for RunnerConfig {
    fn default() -> Self {
        Self {
            playlist_config: PlaylistConfig::default(),
            linger: Duration::from_secs(8),
            max_duration: Some(Duration::from_secs(600)),
            local_audio: false,
            stub_mode: false,
            stub_exe: None,
            stub_flip_delay_ms: 20,
            ephemeral_root: None,
        }
    }
}

/// Commands dispatched from HTTP handlers to the supervisor thread.
pub enum SupervisorCmd {
    Next {
        reply: mpsc::SyncSender<Result<(), String>>,
    },
    Prev {
        reply: mpsc::SyncSender<Result<(), String>>,
    },
    Tune {
        target: TuneTarget,
        agent: Option<bool>,
        human: Option<bool>,
        reply: mpsc::SyncSender<Result<(), String>>,
    },
    RefreshPlaylist {
        reply: mpsc::SyncSender<Result<(), String>>,
    },
    Shutdown,
}

/// Resolve `<title_key>` binary beside `current_exe()`, in `CARGO_TARGET_DIR/release`,
/// in `play-kit/`, or on `PATH`.
#[must_use]
pub fn resolve_title_binary(title_key: &str) -> PathBuf {
    let bin_name = format!("{title_key}{}", std::env::consts::EXE_SUFFIX);
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let beside = dir.join(&bin_name);
            if beside.is_file() {
                return beside;
            }
            if let Some(parent) = dir.parent() {
                let kit = parent.join("play-kit").join(&bin_name);
                if kit.is_file() {
                    return kit;
                }
            }
        }
    }
    if let Some(target_dir) = std::env::var_os("CARGO_TARGET_DIR") {
        let cand = PathBuf::from(target_dir).join("release").join(&bin_name);
        if cand.is_file() {
            return cand;
        }
    }
    for rel in [
        Path::new("target").join("release").join(&bin_name),
        Path::new("play-kit").join(&bin_name),
    ] {
        if rel.is_file() {
            return rel;
        }
    }
    PathBuf::from(bin_name)
}

/// Parse an announced control URL (`control-url http://127.0.0.1:<port>` or
/// `lego-legacy: control http://127.0.0.1:<port>`) from a child output line.
#[must_use]
pub fn parse_announced_control_url(line: &str) -> Option<SocketAddr> {
    let lower = line.to_ascii_lowercase();
    if !lower.contains("control") {
        return None;
    }
    let (_, rest) = line.split_once("http://")?;
    let host_port = rest.split_whitespace().next()?.trim_end_matches('/');
    host_port.parse::<SocketAddr>().ok()
}

fn create_ephemeral_dir(root_override: Option<&Path>) -> Result<PathBuf, String> {
    let root = if let Some(r) = root_override {
        r.to_path_buf()
    } else if let Some(env_root) = std::env::var_os("LEGO_TV_TMPDIR") {
        if env_root.is_empty() {
            std::env::temp_dir().join("lego-tv")
        } else {
            PathBuf::from(env_root)
        }
    } else {
        std::env::temp_dir().join("lego-tv")
    };
    let seq = EPHEMERAL_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = root.join(format!("seg-{}-{seq}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("create ephemeral data-root {}: {e}", dir.display()))?;
    Ok(dir)
}

/// One running child emulator process with its ephemeral `--data-root` and
/// stdout/stderr drainer threads. Always stops and deletes its ephemeral dir on drop.
pub struct ManagedChild {
    child: Child,
    control_addr: SocketAddr,
    ephemeral_dir: PathBuf,
    stdout_drainer: Option<JoinHandle<()>>,
    stderr_drainer: Option<JoinHandle<()>>,
    stopped: bool,
}

impl ManagedChild {
    /// Spawn a child process for `title_key` with an optional `route` (omitting
    /// `--route` and `--pace-route` when `None` for clean free-play / live agent
    /// launches), wait for its announced control URL, and return a RAII [`ManagedChild`].
    ///
    /// # Errors
    /// Returns an error (after killing any partial child and removing the
    /// ephemeral dir) if spawning fails, the child exits early, or startup times out.
    pub fn spawn(
        title_key: &str,
        route: Option<&RouteSource>,
        config: &RunnerConfig,
        stop: &AtomicBool,
    ) -> Result<Self, String> {
        let ephemeral_dir = create_ephemeral_dir(config.ephemeral_root.as_deref())?;
        let route_path = match route {
            None => None,
            Some(RouteSource::Disk(path)) => Some(path.clone()),
            Some(RouteSource::Bundled(text)) => {
                let p = ephemeral_dir.join("segment.route");
                if let Err(e) = std::fs::write(&p, text) {
                    let _ = std::fs::remove_dir_all(&ephemeral_dir);
                    return Err(format!("materialize bundled route {}: {e}", p.display()));
                }
                Some(p)
            }
            Some(RouteSource::Inline(text)) => {
                let p = ephemeral_dir.join("segment.route");
                if let Err(e) = std::fs::write(&p, text) {
                    let _ = std::fs::remove_dir_all(&ephemeral_dir);
                    return Err(format!("materialize inline route {}: {e}", p.display()));
                }
                Some(p)
            }
        };

        let runs_dir = ephemeral_dir.join("runs");
        let mut cmd = if config.stub_mode {
            let exe = match &config.stub_exe {
                Some(p) => p.clone(),
                None => std::env::current_exe().map_err(|e| {
                    let _ = std::fs::remove_dir_all(&ephemeral_dir);
                    format!("locate current_exe for --stub-child: {e}")
                })?,
            };
            let mut c = Command::new(&exe);
            c.arg("--stub-child")
                .arg("--stub-title")
                .arg(title_key)
                .arg("--stub-flip-delay-ms")
                .arg(config.stub_flip_delay_ms.to_string());
            c
        } else {
            let program = resolve_title_binary(title_key);
            Command::new(program)
        };

        cmd.args([
            "--headless",
            "--control",
            "127.0.0.1:0",
            "--control-mode",
            "live",
            "--no-session-registry",
        ])
        .arg("--data-root")
        .arg(&ephemeral_dir)
        .env("LEGO_LEGACY_RUNS", &runs_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

        if let Some(rp) = &route_path {
            cmd.arg("--pace-route").arg("--route").arg(rp);
        }

        if config.local_audio {
            cmd.arg("--audio");
        }
        if let Some(data_dir) = &config.playlist_config.data_dir {
            cmd.env("LEGO_LEGACY_GAME_DATA", data_dir);
        }

        let mut child = cmd.spawn().map_err(|e| {
            let _ = std::fs::remove_dir_all(&ephemeral_dir);
            format!("spawn child for `{title_key}`: {e}")
        })?;

        let (url_tx, url_rx) = mpsc::channel::<SocketAddr>();
        let err_tail = Arc::new(Mutex::new(String::new()));

        let stdout_drainer = child.stdout.take().map(|out| {
            let tx = url_tx.clone();
            thread::spawn(move || drain_pipe(out, tx, None))
        });
        let stderr_drainer = child.stderr.take().map(|err| {
            let tx = url_tx;
            let tail = Arc::clone(&err_tail);
            thread::spawn(move || drain_pipe(err, tx, Some(tail)))
        });

        let deadline = Instant::now() + CHILD_STARTUP_TIMEOUT;
        let control_addr = loop {
            if stop.load(Ordering::Relaxed) {
                cleanup_failed_spawn(child, stdout_drainer, stderr_drainer, &ephemeral_dir);
                return Err("shutdown requested while starting child".to_owned());
            }
            if let Ok(addr) = url_rx.recv_timeout(Duration::from_millis(25)) {
                break addr;
            }
            if let Ok(Some(status)) = child.try_wait() {
                cleanup_failed_spawn(child, stdout_drainer, stderr_drainer, &ephemeral_dir);
                let tail = err_tail.lock().map(|g| g.clone()).unwrap_or_default();
                return Err(format!(
                    "child `{title_key}` exited early ({status}) before announcing control URL; stderr: {}",
                    tail.trim()
                ));
            }
            if Instant::now() >= deadline {
                cleanup_failed_spawn(child, stdout_drainer, stderr_drainer, &ephemeral_dir);
                return Err(format!("timed out waiting for `{title_key}` control URL"));
            }
        };

        Ok(Self {
            child,
            control_addr,
            ephemeral_dir,
            stdout_drainer,
            stderr_drainer,
            stopped: false,
        })
    }

    #[must_use]
    pub const fn control_addr(&self) -> SocketAddr {
        self.control_addr
    }

    #[must_use]
    pub fn ephemeral_dir(&self) -> &Path {
        &self.ephemeral_dir
    }

    /// Non-blocking check whether the child process has exited.
    pub fn try_exited(&mut self) -> bool {
        if self.stopped {
            return true;
        }
        matches!(self.child.try_wait(), Ok(Some(_)))
    }

    /// Gracefully stop the child (`POST /api/mode {"close":true}` -> grace wait
    /// -> kill+wait), join drainer threads, and delete its ephemeral `--data-root`.
    pub fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;

        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = child_post_json(
                self.control_addr,
                "/api/mode",
                "{\"close\":true}",
                Duration::from_millis(400),
            );
            let grace_deadline = Instant::now() + Duration::from_millis(750);
            let mut exited = false;
            while Instant::now() < grace_deadline {
                if matches!(self.child.try_wait(), Ok(Some(_))) {
                    exited = true;
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            if !exited {
                let _ = child_post_json(
                    self.control_addr,
                    "/api/mode",
                    "{\"close\":true,\"force\":true}",
                    Duration::from_millis(300),
                );
                let force_deadline = Instant::now() + Duration::from_millis(400);
                while Instant::now() < force_deadline {
                    if matches!(self.child.try_wait(), Ok(Some(_))) {
                        exited = true;
                        break;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            }
            if !exited {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }

        if let Some(h) = self.stdout_drainer.take() {
            let _ = h.join();
        }
        if let Some(h) = self.stderr_drainer.take() {
            let _ = h.join();
        }
        let _ = std::fs::remove_dir_all(&self.ephemeral_dir);
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        self.stop();
    }
}

fn cleanup_failed_spawn(
    mut child: Child,
    stdout_drainer: Option<JoinHandle<()>>,
    stderr_drainer: Option<JoinHandle<()>>,
    ephemeral_dir: &Path,
) {
    let _ = child.kill();
    let _ = child.wait();
    if let Some(h) = stdout_drainer {
        let _ = h.join();
    }
    if let Some(h) = stderr_drainer {
        let _ = h.join();
    }
    let _ = std::fs::remove_dir_all(ephemeral_dir);
}

fn drain_pipe<R: io::Read>(
    pipe: R,
    tx: mpsc::Sender<SocketAddr>,
    err_tail: Option<Arc<Mutex<String>>>,
) {
    let mut reader = BufReader::new(pipe);
    let mut buf = Vec::new();
    let mut announced = false;
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let line = String::from_utf8_lossy(&buf);
                if !announced {
                    if let Some(addr) = parse_announced_control_url(&line) {
                        let _ = tx.send(addr);
                        announced = true;
                    }
                }
                if let Some(tail) = &err_tail {
                    if let Ok(mut guard) = tail.lock() {
                        if guard.len() < 2048 {
                            guard.push_str(&line);
                        }
                    }
                }
            }
        }
    }
}

/// Active segment tracking internal to the supervisor thread.
struct ActiveSegment {
    child: ManagedChild,
    started_at: Instant,
    max_flip: u64,
    events: usize,
    saw_route_active: bool,
    route_done_at: Option<Instant>,
}

/// Running supervisor handle owned by `TvServer`.
pub struct SupervisorHandle {
    cmd_tx: mpsc::Sender<SupervisorCmd>,
    thread: Option<JoinHandle<()>>,
}

impl SupervisorHandle {
    /// Start the background child supervisor thread.
    ///
    /// # Errors
    /// Returns an error if the OS thread cannot be spawned.
    pub fn spawn(
        config: RunnerConfig,
        state: SharedState,
        session: Option<Arc<SessionRegistry>>,
        stop: Arc<AtomicBool>,
    ) -> io::Result<Self> {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let handle = thread::Builder::new()
            .name("tv-supervisor".to_owned())
            .spawn(move || {
                run_supervisor_loop(config, state, session, stop, cmd_rx);
            })?;
        Ok(Self {
            cmd_tx,
            thread: Some(handle),
        })
    }

    #[must_use]
    pub fn sender(&self) -> mpsc::Sender<SupervisorCmd> {
        self.cmd_tx.clone()
    }

    pub fn stop(&mut self) {
        let _ = self.cmd_tx.send(SupervisorCmd::Shutdown);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for SupervisorHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

struct ChildStatusSample {
    route_active: bool,
    flips: Option<u64>,
    declared_ms: u64,
    finished: bool,
    walled: bool,
}

fn poll_child_status(addr: SocketAddr) -> Option<ChildStatusSample> {
    let val = child_get_json(addr, "/api/status", STATUS_POLL_TIMEOUT).ok()?;
    let obj = val.as_object()?;
    let status_obj = obj.get("status").and_then(JsonValue::as_object);
    let route_active = obj
        .get("route_active")
        .and_then(JsonValue::as_bool)
        .or_else(|| {
            status_obj
                .and_then(|s| s.get("route_active"))
                .and_then(JsonValue::as_bool)
        })
        .unwrap_or(false);
    let flips = obj.get("flip").and_then(JsonValue::as_u64).or_else(|| {
        status_obj
            .and_then(|s| s.get("flip"))
            .and_then(JsonValue::as_u64)
    });
    let declared_ms = obj
        .get("declared_ms")
        .and_then(JsonValue::as_u64)
        .or_else(|| {
            status_obj
                .and_then(|s| s.get("declared_ms"))
                .and_then(JsonValue::as_u64)
        })
        .unwrap_or(0);
    let finished = status_obj
        .and_then(|s| s.get("finished"))
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    let outcome = obj.get("outcome").and_then(JsonValue::as_str).or_else(|| {
        status_obj
            .and_then(|s| s.get("outcome"))
            .and_then(JsonValue::as_str)
    });
    let walled = outcome.is_some_and(|o| o.to_ascii_lowercase().contains("wall"));
    Some(ChildStatusSample {
        route_active,
        flips,
        declared_ms,
        finished,
        walled,
    })
}

/// Update `saw_route_active` and `route_done_at` from one child status poll.
///
/// Real titles announce their control URL before ISO/CAB `setup()` finishes,
/// reporting `flip: null, route_active: false` until flip 0. Never arm
/// `route_done_at` until either `route_active` has been observed `true` or
/// `flips.is_some()` confirms the guest has finished `setup()`.
pub(crate) fn update_route_done_at(
    saw_route_active: &mut bool,
    route_done_at: &mut Option<Instant>,
    events: usize,
    max_flip: u64,
    route_active: bool,
    flips: Option<u64>,
    now: Instant,
) {
    if route_active {
        *saw_route_active = true;
        *route_done_at = None;
    } else if route_done_at.is_none() {
        let finished_after_boot = flips.is_some_and(|f| events == 0 || f > max_flip);
        if *saw_route_active || finished_after_boot {
            *route_done_at = Some(now);
        }
    }
}

/// Choose the next playlist index when advancing or retrying after a failed spawn.
pub(crate) fn select_next_retry_index(
    state: &TvState,
    has_active: bool,
    initial_attempted: bool,
) -> Option<(usize, bool)> {
    if !has_active && !initial_attempted {
        if state.playlist.is_empty() {
            None
        } else {
            Some((state.channel_index % state.playlist.len(), false))
        }
    } else {
        state.next_index()
    }
}

fn switch_to_index(
    index: usize,
    active: &mut Option<ActiveSegment>,
    config: &RunnerConfig,
    state: &SharedState,
    session: Option<&Arc<SessionRegistry>>,
    stop: &AtomicBool,
    post_effect: ChildModeEffect,
) -> Result<(), String> {
    // Stop previous child first so its ephemeral dir and port are freed cleanly.
    state.write(TvState::clear_active_child);
    if let Some(mut prev) = active.take() {
        prev.child.stop();
    }

    let maybe_entry = state.read(|s| s.playlist.get(index).cloned());
    let Some(entry) = maybe_entry else {
        return Err(format!("playlist index {index} unavailable"));
    };

    let child = ManagedChild::spawn(&entry.title_key, Some(&entry.source), config, stop)?;
    let addr = child.control_addr();

    if post_effect != ChildModeEffect::None {
        if let Err(e) = apply_child_mode_effect(addr, post_effect) {
            eprintln!("lego-tv: warning: failed to apply post-switch mode effect: {e}");
        }
    }

    let now = Instant::now();
    state.write(|s| {
        s.begin_segment(index, &entry, addr, now);
        if post_effect != ChildModeEffect::None {
            if let Some(np) = &mut s.now_playing {
                np.route_active = false;
            }
        }
    });
    if let Some(reg) = session {
        if let Err(e) = reg.update_title(&entry.title_key) {
            eprintln!("lego-tv: warning: failed to update session registry: {e}");
        }
    }

    *active = Some(ActiveSegment {
        child,
        started_at: now,
        max_flip: entry.max_flip,
        events: entry.events,
        saw_route_active: false,
        route_done_at: None,
    });
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn switch_to_tune_target(
    target: &TuneTarget,
    agent: Option<bool>,
    human: Option<bool>,
    active: &mut Option<ActiveSegment>,
    config: &RunnerConfig,
    state: &SharedState,
    session: Option<&Arc<SessionRegistry>>,
    stop: &AtomicBool,
) -> Result<(), String> {
    let has_route = matches!(target, TuneTarget::PlaylistIndex(_));
    let (_, post_effect) = state.read(|s| s.planned_tune_mode(agent, human, has_route));

    // Stop previous child before spawning the new one.
    state.write(TvState::clear_active_child);
    if let Some(mut prev) = active.take() {
        prev.child.stop();
    }

    match target {
        TuneTarget::PlaylistIndex(index) => {
            let maybe_entry = state.read(|s| s.playlist.get(*index).cloned());
            let Some(entry) = maybe_entry else {
                return Err(format!("playlist index {index} unavailable"));
            };
            let child = ManagedChild::spawn(&entry.title_key, Some(&entry.source), config, stop)?;
            let addr = child.control_addr();
            if post_effect != ChildModeEffect::None {
                apply_child_mode_effect(addr, post_effect)?;
            }
            let now = Instant::now();
            state.write(|s| {
                s.apply_tune_mode(agent, human, now);
                s.begin_segment(*index, &entry, addr, now);
                if post_effect != ChildModeEffect::None {
                    if let Some(np) = &mut s.now_playing {
                        np.route_active = false;
                    }
                }
            });
            if let Some(reg) = session {
                if let Err(e) = reg.update_title(&entry.title_key) {
                    eprintln!("lego-tv: warning: failed to update session registry: {e}");
                }
            }
            *active = Some(ActiveSegment {
                child,
                started_at: now,
                max_flip: entry.max_flip,
                events: entry.events,
                saw_route_active: false,
                route_done_at: None,
            });
            Ok(())
        }
        TuneTarget::FreePlay {
            title,
            channel_index,
        } => {
            let child = ManagedChild::spawn(&title.key, None, config, stop)?;
            let addr = child.control_addr();
            if post_effect != ChildModeEffect::None {
                apply_child_mode_effect(addr, post_effect)?;
            }
            let now = Instant::now();
            state.write(|s| {
                s.apply_tune_mode(agent, human, now);
                s.begin_free_play_segment(*channel_index, title, addr, now);
            });
            if let Some(reg) = session {
                if let Err(e) = reg.update_title(&title.key) {
                    eprintln!("lego-tv: warning: failed to update session registry: {e}");
                }
            }
            *active = Some(ActiveSegment {
                child,
                started_at: now,
                max_flip: 0,
                events: 0,
                saw_route_active: false,
                route_done_at: None,
            });
            Ok(())
        }
    }
}

fn do_refresh_playlist(config: &RunnerConfig, state: &SharedState) -> Result<(), String> {
    let built = build_playlist(&config.playlist_config)?;
    state.write(|s| s.apply_refreshed_playlist(built.entries, built.runnable_titles));
    Ok(())
}

fn run_supervisor_loop(
    config: RunnerConfig,
    state: SharedState,
    session: Option<Arc<SessionRegistry>>,
    stop: Arc<AtomicBool>,
    cmd_rx: mpsc::Receiver<SupervisorCmd>,
) {
    let mut active: Option<ActiveSegment> = None;
    let mut consecutive_failures: usize = 0;
    let mut initial_attempted = false;

    // Start initial segment immediately if playlist is non-empty.
    if !state.read(|s| s.playlist.is_empty()) && !stop.load(Ordering::Relaxed) {
        initial_attempted = true;
        let initial_idx = state.read(|s| s.channel_index);
        if let Err(e) = switch_to_index(
            initial_idx,
            &mut active,
            &config,
            &state,
            session.as_ref(),
            &stop,
            ChildModeEffect::None,
        ) {
            eprintln!("lego-tv: initial segment failed: {e}");
            consecutive_failures = 1;
        }
    }

    while !stop.load(Ordering::Relaxed) {
        match cmd_rx.recv_timeout(SUPERVISOR_TICK) {
            Ok(SupervisorCmd::Shutdown) => break,
            Ok(SupervisorCmd::Next { reply }) => {
                initial_attempted = true;
                let res = match state.read(|s| s.next_index()) {
                    Some((next_idx, wrapped)) => {
                        if wrapped {
                            let _ = do_refresh_playlist(&config, &state);
                        }
                        let len = state.read(|s| s.playlist.len());
                        let target = if len == 0 { 0 } else { next_idx % len };
                        let effect = state.read(|s| s.mode.child_switch_effect());
                        switch_to_index(
                            target,
                            &mut active,
                            &config,
                            &state,
                            session.as_ref(),
                            &stop,
                            effect,
                        )
                    }
                    None => Err("playlist is empty".to_owned()),
                };
                if res.is_ok() {
                    consecutive_failures = 0;
                }
                let _ = reply.send(res);
                continue;
            }
            Ok(SupervisorCmd::Prev { reply }) => {
                initial_attempted = true;
                let res = match state.read(|s| s.prev_index()) {
                    Some(prev_idx) => {
                        let effect = state.read(|s| s.mode.child_switch_effect());
                        switch_to_index(
                            prev_idx,
                            &mut active,
                            &config,
                            &state,
                            session.as_ref(),
                            &stop,
                            effect,
                        )
                    }
                    None => Err("playlist is empty".to_owned()),
                };
                if res.is_ok() {
                    consecutive_failures = 0;
                }
                let _ = reply.send(res);
                continue;
            }
            Ok(SupervisorCmd::Tune {
                target,
                agent,
                human,
                reply,
            }) => {
                initial_attempted = true;
                let res = switch_to_tune_target(
                    &target,
                    agent,
                    human,
                    &mut active,
                    &config,
                    &state,
                    session.as_ref(),
                    &stop,
                );
                if res.is_ok() {
                    consecutive_failures = 0;
                }
                let _ = reply.send(res);
                continue;
            }
            Ok(SupervisorCmd::RefreshPlaylist { reply }) => {
                let res = do_refresh_playlist(&config, &state);
                let _ = reply.send(res);
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }

        if stop.load(Ordering::Relaxed) {
            break;
        }

        // Enforce `--agent-idle-secs`.
        let now = Instant::now();
        let _ = state.write(|s| s.check_agent_idle(now));

        // Monitor active child or launch next segment.
        let mut should_advance = false;
        if let Some(seg) = active.as_mut() {
            if seg.child.try_exited() {
                if let Some(mut dead) = active.take() {
                    dead.child.stop();
                }
                state.write(TvState::on_child_exit);
                should_advance = true;
            } else if let Some(sample) = poll_child_status(seg.child.control_addr()) {
                state.write(|s| {
                    s.update_telemetry(sample.route_active, sample.flips, sample.declared_ms);
                });
                update_route_done_at(
                    &mut seg.saw_route_active,
                    &mut seg.route_done_at,
                    seg.events,
                    seg.max_flip,
                    sample.route_active,
                    sample.flips,
                    now,
                );

                let (mode, cycle_paused) = state.read(|s| (s.mode, s.cycle_paused));
                if mode == TvMode::Script && !cycle_paused {
                    if sample.finished || sample.walled {
                        if sample.walled {
                            eprintln!("lego-tv: child hit wall; advancing to next segment");
                        }
                        should_advance = true;
                    } else if seg
                        .route_done_at
                        .is_some_and(|done| now.saturating_duration_since(done) >= config.linger)
                        || config
                            .max_duration
                            .is_some_and(|cap| now.saturating_duration_since(seg.started_at) >= cap)
                    {
                        should_advance = true;
                    }
                }
            }
        } else {
            let (playlist_len, mode, cycle_paused) =
                state.read(|s| (s.playlist.len(), s.mode, s.cycle_paused));
            if playlist_len > 0 && mode == TvMode::Script && !cycle_paused {
                should_advance = true;
            }
        }

        if should_advance && !stop.load(Ordering::Relaxed) {
            let playlist_len = state.read(|s| s.playlist.len());
            if playlist_len == 0 {
                continue;
            }
            if consecutive_failures >= playlist_len {
                thread::sleep(Duration::from_millis(500));
                consecutive_failures = 0;
            }
            let next_target =
                state.read(|s| select_next_retry_index(s, active.is_some(), initial_attempted));
            initial_attempted = true;
            if let Some((next_idx, wrapped)) = next_target {
                if wrapped {
                    let _ = do_refresh_playlist(&config, &state);
                }
                let len = state.read(|s| s.playlist.len());
                if len > 0 {
                    let target = next_idx % len;
                    match switch_to_index(
                        target,
                        &mut active,
                        &config,
                        &state,
                        session.as_ref(),
                        &stop,
                        ChildModeEffect::None,
                    ) {
                        Ok(()) => consecutive_failures = 0,
                        Err(e) => {
                            eprintln!("lego-tv: skipping segment {target}: {e}");
                            consecutive_failures = consecutive_failures.saturating_add(1);
                            state.write(|s| {
                                s.channel_index = target;
                            });
                        }
                    }
                }
            }
        }
    }

    // Final cleanup on shutdown: always stop child and remove ephemeral dir.
    state.write(TvState::clear_active_child);
    if let Some(mut seg) = active.take() {
        seg.child.stop();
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
        for (idx, pair) in samples.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            pair[0] = self.audio_tag;
            pair[1] = (self.audio_flip_seq as i16).wrapping_add(idx as i16);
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

/// Run the built-in deterministic `--stub-child` emulator server for disc-less
/// `lego-tv --stub` operation and loopback integration tests (#461).
///
/// # Errors
/// Returns an error if the control server, stub machine, or route fails to initialize.
pub fn run_stub_child(cfg: &StubChildCli) -> Result<(), String> {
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
    let mut control = ControlHost::with_bus(stub_host, bus.clone());

    let http_ctx = Arc::new(HttpContext::new(bus, None));
    let mut server = HttpServer::start(&cfg.control_bind, http_ctx)
        .map_err(|e| format!("stub-child bind {}: {e}", cfg.control_bind))?;
    eprintln!("lego-legacy: control-url {}", server.url());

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

    let finish = machine.run(&mut control, &mut log, u64::MAX);
    let digest = machine.state_digest();
    control.mark_finished(&finish, &digest);
    server.stop();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lego_legacy_core::control::json::parse_json;

    #[test]
    fn parses_both_control_url_and_legacy_control_announcements() {
        assert_eq!(
            parse_announced_control_url("lego-legacy: control-url http://127.0.0.1:41234"),
            "127.0.0.1:41234".parse().ok()
        );
        assert_eq!(
            parse_announced_control_url("control-url http://127.0.0.1:5555/"),
            "127.0.0.1:5555".parse().ok()
        );
        assert_eq!(
            parse_announced_control_url("lego-legacy: control http://127.0.0.1:7777"),
            "127.0.0.1:7777".parse().ok()
        );
        assert_eq!(
            parse_announced_control_url("some unrelated http://127.0.0.1:8080 log"),
            None
        );
    }

    #[test]
    fn session_registry_writes_updates_atomically_and_removes_on_drop() -> Result<(), String> {
        let base = std::env::var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let dir = base.join(format!("lego-tv-session-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let reg = SessionRegistry::create(
            &dir,
            "lego-racers",
            "http://127.0.0.1:7777".to_owned(),
            "http://127.0.0.1:7777/tv".to_owned(),
        )?;
        let path = reg.path().to_path_buf();
        assert!(path.is_file());

        let first_text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
        let first_val = parse_json(&first_text)?;
        let first_obj = first_val.as_object().ok_or("session not object")?;
        assert_eq!(
            first_obj.get("title").and_then(JsonValue::as_str),
            Some("lego-racers")
        );
        assert_eq!(
            first_obj.get("control_url").and_then(JsonValue::as_str),
            Some("http://127.0.0.1:7777")
        );
        assert_eq!(
            first_obj.get("watch_url").and_then(JsonValue::as_str),
            Some("http://127.0.0.1:7777/tv")
        );
        assert_eq!(
            first_obj.get("windowed").and_then(JsonValue::as_bool),
            Some(false)
        );

        reg.update_title("lego-island")?;
        let second_text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
        let second_val = parse_json(&second_text)?;
        let second_obj = second_val.as_object().ok_or("session not object")?;
        assert_eq!(
            second_obj.get("title").and_then(JsonValue::as_str),
            Some("lego-island")
        );

        drop(reg);
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn setup_with_null_flip_and_route_active_false_does_not_arm_route_done_at() {
        let t0 = Instant::now();
        let mut saw_active = false;
        let mut route_done_at = None;

        // During ISO/CAB setup(), child reports `flip: null, route_active: false`.
        update_route_done_at(
            &mut saw_active,
            &mut route_done_at,
            20,
            500,
            false,
            None,
            t0,
        );
        assert!(!saw_active);
        assert!(route_done_at.is_none());

        // Even for a 0-event route, `flip: null` during setup() must NOT arm `route_done_at`.
        update_route_done_at(&mut saw_active, &mut route_done_at, 0, 0, false, None, t0);
        assert!(route_done_at.is_none());

        // Once flip 0 arrives on a 0-event route, `route_done_at` arms cleanly.
        let t1 = t0 + Duration::from_secs(3);
        update_route_done_at(
            &mut saw_active,
            &mut route_done_at,
            0,
            0,
            false,
            Some(0),
            t1,
        );
        assert_eq!(route_done_at, Some(t1));

        // On a normal route: active -> inactive transition arms `route_done_at`.
        let mut saw2 = false;
        let mut done2 = None;
        update_route_done_at(&mut saw2, &mut done2, 10, 500, true, Some(1), t0);
        assert!(saw2);
        assert!(done2.is_none());
        let t2 = t0 + Duration::from_secs(5);
        update_route_done_at(&mut saw2, &mut done2, 10, 500, false, Some(501), t2);
        assert_eq!(done2, Some(t2));
    }

    #[test]
    fn failed_initial_segment_advances_to_next_segment_instead_of_retrying_zero() {
        use crate::playlist::{PlaylistEntry, RunnableTitle};

        let entries = vec![
            PlaylistEntry {
                title_key: "lego-racers".to_owned(),
                title_name: "LEGO Racers".to_owned(),
                route_name: "broken-seg".to_owned(),
                source: RouteSource::Bundled(""),
                max_flip: 100,
                events: 2,
            },
            PlaylistEntry {
                title_key: "lego-island".to_owned(),
                title_name: "LEGO Island".to_owned(),
                route_name: "good-seg".to_owned(),
                source: RouteSource::Bundled(""),
                max_flip: 80,
                events: 2,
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
        let mut st = TvState::new(entries, titles, false, 300);

        // Before initial attempt: selects segment 0.
        assert_eq!(select_next_retry_index(&st, false, false), Some((0, false)));
        // After segment 0 fails (still `generation == 0`, `has_active == false`):
        // must advance to segment 1, NOT retry segment 0 forever.
        assert_eq!(select_next_retry_index(&st, false, true), Some((1, false)));
        // If segment 1 also fails, channel_index becomes 1 and next wraps cleanly to 0.
        st.channel_index = 1;
        assert_eq!(select_next_retry_index(&st, false, true), Some((0, true)));
    }
}
