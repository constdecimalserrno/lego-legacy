//! Child process supervisor, ephemeral `--data-root` lifecycle, and atomic
//! session registry for `lego-tv` (#461, #474).

use crate::playlist::{
    binary_available_in, build_playlist, BuiltPlaylist, PlaylistConfig, RouteSource,
};
use crate::proxy::{
    apply_child_mode_effect_via, child_get_json_via, child_post_json, ChildHttpTransport,
    RealHttpTransport,
};
use crate::state::{ChildModeEffect, SharedState, TuneTarget, TvMode, TvState};
use lego_legacy_core::control::json::{write_json_str, JsonValue};
use std::fmt::Write as _;
use std::io::{self, BufRead, BufReader};
use std::net::{SocketAddr, TcpStream};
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
/// Backoff applied after a full playlist sweep of consecutive spawn failures.
const SPAWN_FAILURE_BACKOFF_MS: u64 = 500;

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

/// Parameters passed to a [`ChildLauncher`] when spawning one title segment.
#[derive(Clone, Copy, Debug)]
pub struct ChildSpawnSpec<'a> {
    pub title_key: &'a str,
    pub route_path: Option<&'a Path>,
    pub ephemeral_dir: &'a Path,
    pub runs_dir: &'a Path,
    pub local_audio: bool,
    pub data_dir: Option<&'a Path>,
    /// When `true`, pass `--data-root <ephemeral_dir>` so automated Script/Agent
    /// runs stay deterministic and never touch player saves. When `false`
    /// (Human Free Play), omit `--data-root` so saves persist in `game-data/`.
    pub ephemeral_data_root: bool,
}

type ChildLaunchFn = dyn Fn(&ChildSpawnSpec<'_>) -> Result<Command, String> + Send + Sync;

/// Constructor-injected strategy for building a segment child [`Command`].
///
/// Defaults to [`ChildLauncher::real`], which launches the real sibling
/// `<title_key>` binary. Integration tests inject a test-only simulator via
/// [`ChildLauncher::custom`] so zero stub code ships in `lego-tv` (`PROG-045`).
#[derive(Clone)]
pub struct ChildLauncher {
    inner: Option<Arc<ChildLaunchFn>>,
}

impl ChildLauncher {
    /// Default launcher that runs the real sibling title binary.
    #[must_use]
    pub fn real() -> Self {
        Self { inner: None }
    }

    /// Custom launcher callback (used by integration tests).
    #[must_use]
    pub fn custom<F>(f: F) -> Self
    where
        F: Fn(&ChildSpawnSpec<'_>) -> Result<Command, String> + Send + Sync + 'static,
    {
        Self {
            inner: Some(Arc::new(f)),
        }
    }

    /// Build the child [`Command`] for `spec`.
    ///
    /// # Errors
    /// Propagates any error returned by the configured launcher callback.
    pub fn build(&self, spec: &ChildSpawnSpec<'_>) -> Result<Command, String> {
        match &self.inner {
            Some(f) => f(spec),
            None => real_title_command(spec),
        }
    }
}

impl Default for ChildLauncher {
    fn default() -> Self {
        Self::real()
    }
}

impl std::fmt::Debug for ChildLauncher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.inner {
            Some(_) => f.write_str("ChildLauncher::Custom(<fn>)"),
            None => f.write_str("ChildLauncher::Real"),
        }
    }
}

/// Build the standard [`Command`] that launches a real `<title_key>` binary
/// under the headless live control plane.
///
/// # Errors
/// Returns `Ok` for all valid specs; signature matches [`ChildLauncher::custom`]
/// so callers can compose or wrap real title launches uniformly.
pub fn real_title_command(spec: &ChildSpawnSpec<'_>) -> Result<Command, String> {
    let program = resolve_title_binary(spec.title_key);
    let mut cmd = Command::new(program);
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
}

/// Parameters passed to a [`NativeChildLauncher`] when spawning a native
/// host-window title (#500).
#[derive(Clone, Copy, Debug)]
pub struct NativeSpawnSpec<'a> {
    pub title_key: &'a str,
    pub audio: bool,
    pub data_dir: Option<&'a Path>,
}

type NativeChildLaunchFn = dyn Fn(&NativeSpawnSpec<'_>) -> Result<Command, String> + Send + Sync;

/// Constructor-injected strategy for building a native host-window [`Command`] (#500).
///
/// Defaults to [`NativeChildLauncher::real`], which spawns the sibling
/// `<title_key>` binary directly without headless/control flags. Integration
/// tests inject a stub process via [`NativeChildLauncher::custom`].
#[derive(Clone)]
pub struct NativeChildLauncher {
    inner: Option<Arc<NativeChildLaunchFn>>,
}

impl NativeChildLauncher {
    /// Default launcher that runs the real sibling title binary in a native window.
    #[must_use]
    pub fn real() -> Self {
        Self { inner: None }
    }

    /// Custom launcher callback (used by integration tests).
    #[must_use]
    pub fn custom<F>(f: F) -> Self
    where
        F: Fn(&NativeSpawnSpec<'_>) -> Result<Command, String> + Send + Sync + 'static,
    {
        Self {
            inner: Some(Arc::new(f)),
        }
    }

    /// Returns `true` when a custom callback launcher is configured.
    #[must_use]
    pub const fn is_custom(&self) -> bool {
        self.inner.is_some()
    }

    /// Build the native host-window [`Command`] for `spec`.
    ///
    /// # Errors
    /// Propagates any error returned by a custom launcher callback.
    pub fn build(&self, spec: &NativeSpawnSpec<'_>) -> Result<Command, String> {
        match &self.inner {
            Some(f) => f(spec),
            None => {
                let exe = resolve_title_binary(spec.title_key);
                Ok(real_native_title_command(&exe, spec.audio, spec.data_dir))
            }
        }
    }
}

impl Default for NativeChildLauncher {
    fn default() -> Self {
        Self::real()
    }
}

impl std::fmt::Debug for NativeChildLauncher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.inner {
            Some(_) => f.write_str("NativeChildLauncher::Custom(<fn>)"),
            None => f.write_str("NativeChildLauncher::Real"),
        }
    }
}

/// Build the [`Command`] that launches a native host-window `<title_key>` binary
/// directly (no `--headless`, `--control`, `--route`, or `--data-root`) so it
/// opens a native window with full host performance and persistent saves (#500).
#[must_use]
pub fn real_native_title_command(exe: &Path, audio: bool, data_dir: Option<&Path>) -> Command {
    let mut cmd = Command::new(exe);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env_remove("LEGO_LEGACY_TOKEN");
    if audio {
        cmd.arg("--audio");
    }
    if let Some(dir) = data_dir {
        cmd.env("LEGO_LEGACY_GAME_DATA", dir);
    }
    cmd
}

/// Configuration for the child supervisor.
#[derive(Clone, Debug)]
pub struct RunnerConfig {
    pub playlist_config: PlaylistConfig,
    pub linger: Duration,
    pub max_duration: Option<Duration>,
    pub local_audio: bool,
    pub child_launcher: ChildLauncher,
    pub native_launcher: NativeChildLauncher,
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
            child_launcher: ChildLauncher::real(),
            native_launcher: NativeChildLauncher::real(),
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
    LaunchNative {
        title: String,
        audio: bool,
        reply: mpsc::SyncSender<Result<(), (u16, String)>>,
    },
    RefreshPlaylist {
        reply: mpsc::SyncSender<Result<(), String>>,
    },
    Shutdown,
}

/// Resolve `<title_key>` binary beside `current_exe()`, in its parent profile
/// directory when running under `deps/`, in `CARGO_TARGET_DIR/release`, in
/// `play-kit/`, or on `PATH`.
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
                if dir.file_name().and_then(|n| n.to_str()) == Some("deps") {
                    let in_profile = parent.join(&bin_name);
                    if in_profile.is_file() {
                        return in_profile;
                    }
                }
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
    /// When `ephemeral_data_root` is `false` (Human Free Play), the child uses
    /// the player's persistent `game-data/` profile instead of `--data-root`;
    /// only the temporary scratch dir (for `LEGO_LEGACY_RUNS`) is deleted on stop.
    ///
    /// # Errors
    /// Returns an error (after killing any partial child and removing the
    /// ephemeral dir) if spawning fails, the child exits early, or startup times out.
    pub fn spawn(
        title_key: &str,
        route: Option<&RouteSource>,
        ephemeral_data_root: bool,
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
        let spec = ChildSpawnSpec {
            title_key,
            route_path: route_path.as_deref(),
            ephemeral_dir: &ephemeral_dir,
            runs_dir: &runs_dir,
            local_audio: config.local_audio,
            data_dir: config.playlist_config.data_dir.as_deref(),
            ephemeral_data_root,
        };
        let mut cmd = match config.child_launcher.build(&spec) {
            Ok(cmd) => cmd,
            Err(err) => {
                let _ = std::fs::remove_dir_all(&ephemeral_dir);
                return Err(err);
            }
        };

        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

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

/// Minimal lifecycle handle for one running child segment managed by [`SupervisorEngine`].
pub trait ChildHandle {
    fn control_addr(&self) -> SocketAddr;
    fn try_exited(&mut self) -> bool;
    fn stop(&mut self);
}

impl ChildHandle for ManagedChild {
    fn control_addr(&self) -> SocketAddr {
        Self::control_addr(self)
    }

    fn try_exited(&mut self) -> bool {
        Self::try_exited(self)
    }

    fn stop(&mut self) {
        Self::stop(self);
    }
}

/// Minimal lifecycle handle for one running native host-window process managed
/// by [`SupervisorEngine`] (#500).
pub trait NativeChildHandle {
    fn pid(&self) -> u32;
    fn try_wait(&mut self) -> bool;
    fn stop(&mut self);
}

/// One running native host-window game process launched from LEGO TV (#500).
/// Always kills and reaps the child on drop if still running.
pub struct ManagedNativeChild {
    child: Child,
    pid: u32,
    stopped: bool,
}

impl ManagedNativeChild {
    /// Spawn a native host-window process for `title_key`.
    ///
    /// # Errors
    /// Returns an error if building the command or spawning the process fails.
    pub fn spawn(title_key: &str, audio: bool, config: &RunnerConfig) -> Result<Self, String> {
        let spec = NativeSpawnSpec {
            title_key,
            audio,
            data_dir: config.playlist_config.data_dir.as_deref(),
        };
        let mut cmd = config.native_launcher.build(&spec)?;
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = cmd
            .spawn()
            .map_err(|e| format!("spawn native child for `{title_key}`: {e}"))?;
        let pid = child.id();
        Ok(Self {
            child,
            pid,
            stopped: false,
        })
    }

    #[must_use]
    pub const fn pid(&self) -> u32 {
        self.pid
    }

    /// Non-blocking check whether the native process has exited.
    pub fn try_wait(&mut self) -> bool {
        if self.stopped {
            return true;
        }
        match self.child.try_wait() {
            Ok(Some(_)) | Err(_) => {
                self.stopped = true;
                true
            }
            Ok(None) => false,
        }
    }

    /// Kill and reap the native child if still running.
    pub fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

impl Drop for ManagedNativeChild {
    fn drop(&mut self) {
        self.stop();
    }
}

impl NativeChildHandle for ManagedNativeChild {
    fn pid(&self) -> u32 {
        Self::pid(self)
    }

    fn try_wait(&mut self) -> bool {
        Self::try_wait(self)
    }

    fn stop(&mut self) {
        Self::stop(self);
    }
}

/// External process, playlist, session, and HTTP seam for [`SupervisorEngine`].
pub trait SupervisorBackend: ChildHttpTransport {
    type Child: ChildHandle;
    type NativeChild: NativeChildHandle;

    /// Spawn one child segment for `title_key` and optional `route`.
    ///
    /// # Errors
    /// Returns an error if spawning fails or startup aborts/times out.
    fn spawn_child(
        &mut self,
        title_key: &str,
        route: Option<&RouteSource>,
        ephemeral_data_root: bool,
        stop: &AtomicBool,
    ) -> Result<Self::Child, String>;

    /// Verify that a native host binary for `title_key` is available before
    /// stopping the active headless broadcast (#500).
    ///
    /// # Errors
    /// Returns an error if the native binary is missing or cannot be located.
    fn native_binary_available(&self, _title_key: &str) -> Result<(), String> {
        Ok(())
    }

    /// Spawn one native host-window game for `title_key` (#500).
    ///
    /// # Errors
    /// Returns an error if spawning the native process fails.
    fn spawn_native_child(
        &mut self,
        title_key: &str,
        audio: bool,
    ) -> Result<Self::NativeChild, String>;

    /// Refresh the playlist from its backing route store.
    ///
    /// # Errors
    /// Returns an error if playlist discovery fails.
    fn refresh_playlist(&mut self) -> Result<BuiltPlaylist, String>;

    /// Update the external session registry title after a segment switch.
    ///
    /// # Errors
    /// Returns an error if updating the session registry fails.
    fn update_session_title(&mut self, title_key: &str) -> Result<(), String>;
}

/// Production [`SupervisorBackend`] backed by OS child processes, disk route
/// scanning, TCP HTTP transport, and [`SessionRegistry`].
pub struct RealSupervisorBackend {
    config: RunnerConfig,
    session: Option<Arc<SessionRegistry>>,
}

impl RealSupervisorBackend {
    #[must_use]
    pub const fn new(config: RunnerConfig, session: Option<Arc<SessionRegistry>>) -> Self {
        Self { config, session }
    }
}

impl ChildHttpTransport for RealSupervisorBackend {
    type Stream = TcpStream;

    fn exchange(
        &self,
        addr: SocketAddr,
        request_wire: &[u8],
        timeout: Duration,
    ) -> Result<Self::Stream, String> {
        RealHttpTransport.exchange(addr, request_wire, timeout)
    }
}

impl SupervisorBackend for RealSupervisorBackend {
    type Child = ManagedChild;
    type NativeChild = ManagedNativeChild;

    fn spawn_child(
        &mut self,
        title_key: &str,
        route: Option<&RouteSource>,
        ephemeral_data_root: bool,
        stop: &AtomicBool,
    ) -> Result<Self::Child, String> {
        ManagedChild::spawn(title_key, route, ephemeral_data_root, &self.config, stop)
    }

    fn native_binary_available(&self, title_key: &str) -> Result<(), String> {
        if self.config.native_launcher.is_custom() {
            return Ok(());
        }
        let resolved = resolve_title_binary(title_key);
        if resolved.is_file() {
            return Ok(());
        }
        if binary_available_in(title_key, None, std::env::var_os("PATH").as_deref()) {
            return Ok(());
        }
        Err(format!(
            "native title binary `{title_key}` not found (checked beside executable, play-kit/, target/release/, and PATH)"
        ))
    }

    fn spawn_native_child(
        &mut self,
        title_key: &str,
        audio: bool,
    ) -> Result<Self::NativeChild, String> {
        ManagedNativeChild::spawn(title_key, audio, &self.config)
    }

    fn refresh_playlist(&mut self) -> Result<BuiltPlaylist, String> {
        build_playlist(&self.config.playlist_config)
    }

    fn update_session_title(&mut self, title_key: &str) -> Result<(), String> {
        if let Some(reg) = &self.session {
            reg.update_title(title_key)?;
        }
        Ok(())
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

/// Active segment tracking internal to [`SupervisorEngine`].
struct ActiveSegment<C: ChildHandle> {
    child: C,
    started_at_ms: u64,
    /// `Some((events, max_flip))` for scheduled/explicit route segments;
    /// `None` for Free Play segments (`now_playing.source == "none"`).
    route_bounds: Option<(usize, u64)>,
    saw_route_active: bool,
    route_done_at_ms: Option<u64>,
}

/// Active native host-window process tracking internal to [`SupervisorEngine`] (#500).
struct ActiveNative<N: NativeChildHandle> {
    child: N,
    title_name: String,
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

fn poll_child_status_via<T: ChildHttpTransport + ?Sized>(
    transport: &T,
    addr: SocketAddr,
) -> Option<ChildStatusSample> {
    let val = child_get_json_via(transport, addr, "/api/status", STATUS_POLL_TIMEOUT).ok()?;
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
    let finished = obj
        .get("finished")
        .and_then(JsonValue::as_bool)
        .or_else(|| {
            status_obj
                .and_then(|s| s.get("finished"))
                .and_then(JsonValue::as_bool)
        })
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

/// Update `saw_route_active` and `route_done_at_ms` from one child status poll.
///
/// Real titles announce their control URL before ISO/CAB `setup()` finishes,
/// reporting `flip: null, route_active: false` until flip 0. Never arm
/// `route_done_at_ms` until either `route_active` has been observed `true` or
/// `flips.is_some()` confirms the guest has finished `setup()`.
///
/// When `route_bounds` is `None` (Free Play with `now_playing.source == "none"`),
/// there is no route to complete, so `route_done_at_ms` is never armed.
pub(crate) fn update_route_done_at(
    saw_route_active: &mut bool,
    route_done_at_ms: &mut Option<u64>,
    route_bounds: Option<(usize, u64)>,
    route_active: bool,
    flips: Option<u64>,
    now_ms: u64,
) {
    let Some((events, max_flip)) = route_bounds else {
        return;
    };
    if route_active {
        *saw_route_active = true;
        *route_done_at_ms = None;
    } else if route_done_at_ms.is_none() {
        let finished_after_boot = flips.is_some_and(|f| events == 0 || f > max_flip);
        if *saw_route_active || finished_after_boot {
            *route_done_at_ms = Some(now_ms);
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

/// Steppable supervisor state machine driven by monotonic millisecond timestamps
/// and a [`SupervisorBackend`] seam.
pub struct SupervisorEngine<B: SupervisorBackend> {
    backend: B,
    state: SharedState,
    stop: Arc<AtomicBool>,
    linger_ms: u64,
    max_duration_ms: Option<u64>,
    active: Option<ActiveSegment<B::Child>>,
    native: Option<ActiveNative<B::NativeChild>>,
    consecutive_failures: usize,
    initial_attempted: bool,
    backoff_until_ms: Option<u64>,
}

impl<B: SupervisorBackend> SupervisorEngine<B> {
    #[must_use]
    pub fn new(
        backend: B,
        state: SharedState,
        stop: Arc<AtomicBool>,
        linger: Duration,
        max_duration: Option<Duration>,
    ) -> Self {
        Self {
            backend,
            state,
            stop,
            linger_ms: u64::try_from(linger.as_millis()).unwrap_or(u64::MAX),
            max_duration_ms: max_duration.map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
            active: None,
            native: None,
            consecutive_failures: 0,
            initial_attempted: false,
            backoff_until_ms: None,
        }
    }

    #[must_use]
    pub const fn backend(&self) -> &B {
        &self.backend
    }

    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    /// Diagnostic view of the active segment: `(saw_route_active, route_done_at_ms)`.
    #[must_use]
    pub fn active_segment_diag(&self) -> Option<(bool, Option<u64>)> {
        self.active
            .as_ref()
            .map(|seg| (seg.saw_route_active, seg.route_done_at_ms))
    }

    #[must_use]
    pub const fn backoff_until_ms(&self) -> Option<u64> {
        self.backoff_until_ms
    }

    fn switch_to_index(
        &mut self,
        index: usize,
        post_effect: ChildModeEffect,
        now_ms: u64,
    ) -> Result<(), String> {
        self.switch_to_index_inner(index, post_effect, now_ms, false)
    }

    fn switch_to_index_inner(
        &mut self,
        index: usize,
        post_effect: ChildModeEffect,
        now_ms: u64,
        from_prev: bool,
    ) -> Result<(), String> {
        let maybe_entry = self.state.read(|s| s.playlist.get(index).cloned());
        let Some(entry) = maybe_entry else {
            return Err(format!("playlist index {index} unavailable"));
        };

        // Stop previous child first so its ephemeral dir and port are freed cleanly.
        self.state.write(TvState::clear_active_child);
        if let Some(mut prev) = self.active.take() {
            prev.child.stop();
        }

        let child =
            self.backend
                .spawn_child(&entry.title_key, Some(&entry.source), true, &self.stop)?;
        let addr = child.control_addr();

        let effective_post = if post_effect != ChildModeEffect::None {
            post_effect
        } else {
            self.state.read(|s| s.mode.child_switch_effect())
        };
        if effective_post != ChildModeEffect::None {
            if let Err(e) = apply_child_mode_effect_via(&self.backend, addr, effective_post) {
                eprintln!("lego-tv: warning: failed to apply post-switch mode effect: {e}");
            }
        }

        self.state.write(|s| {
            if from_prev {
                s.begin_prev_segment(index, &entry, addr, now_ms);
            } else {
                s.begin_segment(index, &entry, addr, now_ms);
            }
            if effective_post != ChildModeEffect::None {
                if let Some(np) = &mut s.now_playing {
                    np.route_active = false;
                }
            }
        });
        if let Err(e) = self.backend.update_session_title(&entry.title_key) {
            eprintln!("lego-tv: warning: failed to update session registry: {e}");
        }

        self.active = Some(ActiveSegment {
            child,
            started_at_ms: now_ms,
            route_bounds: Some((entry.events, entry.max_flip)),
            saw_route_active: false,
            route_done_at_ms: None,
        });
        Ok(())
    }

    fn switch_to_tune_target(
        &mut self,
        target: &TuneTarget,
        agent: Option<bool>,
        human: Option<bool>,
        now_ms: u64,
    ) -> Result<(), String> {
        let has_route = matches!(target, TuneTarget::PlaylistIndex(_));
        let (next_mode, post_effect) = self
            .state
            .read(|s| s.planned_tune_mode(agent, human, has_route));

        match target {
            TuneTarget::PlaylistIndex(index) => {
                let maybe_entry = self.state.read(|s| s.playlist.get(*index).cloned());
                let Some(entry) = maybe_entry else {
                    return Err(format!("playlist index {index} unavailable"));
                };
                // Stop previous child before spawning the new one.
                self.state.write(TvState::clear_active_child);
                if let Some(mut prev) = self.active.take() {
                    prev.child.stop();
                }

                let mut child = self.backend.spawn_child(
                    &entry.title_key,
                    Some(&entry.source),
                    true,
                    &self.stop,
                )?;
                let addr = child.control_addr();
                if post_effect != ChildModeEffect::None {
                    if let Err(e) = apply_child_mode_effect_via(&self.backend, addr, post_effect) {
                        child.stop();
                        return Err(e);
                    }
                }
                self.state.write(|s| {
                    s.apply_tune_mode(agent, human, now_ms);
                    s.begin_segment(*index, &entry, addr, now_ms);
                    if post_effect != ChildModeEffect::None {
                        if let Some(np) = &mut s.now_playing {
                            np.route_active = false;
                        }
                    }
                });
                if let Err(e) = self.backend.update_session_title(&entry.title_key) {
                    eprintln!("lego-tv: warning: failed to update session registry: {e}");
                }
                self.active = Some(ActiveSegment {
                    child,
                    started_at_ms: now_ms,
                    route_bounds: Some((entry.events, entry.max_flip)),
                    saw_route_active: false,
                    route_done_at_ms: None,
                });
                Ok(())
            }
            TuneTarget::FreePlay {
                title,
                channel_index,
            } => {
                // Stop previous child before spawning the new one.
                self.state.write(TvState::clear_active_child);
                if let Some(mut prev) = self.active.take() {
                    prev.child.stop();
                }

                // Human Free Play uses the player's persistent game-data profile
                // (`ephemeral_data_root = false`); Script and Agent stay ephemeral.
                let ephemeral_data_root = next_mode != TvMode::Human;
                let mut child =
                    self.backend
                        .spawn_child(&title.key, None, ephemeral_data_root, &self.stop)?;
                let addr = child.control_addr();
                if post_effect != ChildModeEffect::None {
                    if let Err(e) = apply_child_mode_effect_via(&self.backend, addr, post_effect) {
                        child.stop();
                        return Err(e);
                    }
                }
                self.state.write(|s| {
                    s.apply_tune_mode(agent, human, now_ms);
                    s.begin_free_play_segment(*channel_index, title, addr, now_ms);
                });
                if let Err(e) = self.backend.update_session_title(&title.key) {
                    eprintln!("lego-tv: warning: failed to update session registry: {e}");
                }
                self.active = Some(ActiveSegment {
                    child,
                    started_at_ms: now_ms,
                    route_bounds: None,
                    saw_route_active: false,
                    route_done_at_ms: None,
                });
                Ok(())
            }
        }
    }

    fn do_refresh_playlist(&mut self) -> Result<(), String> {
        let built = self.backend.refresh_playlist()?;
        self.state.write(|s| {
            s.apply_refreshed_playlist_with_roster(
                built.entries,
                built.runnable_titles,
                built.roster,
            );
        });
        Ok(())
    }

    /// Launch the initial playlist segment if non-empty.
    pub fn start_initial(&mut self, now_ms: u64) {
        if !self.state.read(|s| s.playlist.is_empty()) && !self.stop.load(Ordering::Relaxed) {
            self.initial_attempted = true;
            let initial_idx = self.state.read(|s| s.channel_index);
            if let Err(e) = self.switch_to_index(initial_idx, ChildModeEffect::None, now_ms) {
                eprintln!("lego-tv: initial segment failed: {e}");
                self.consecutive_failures = 1;
            }
        }
    }

    /// Poll any active native process for exit and clear native state immediately
    /// when it has terminated so incoming commands never see a stale `409` (#500).
    fn reap_exited_native(&mut self) -> bool {
        let exited = self
            .native
            .as_mut()
            .is_some_and(|native| native.child.try_wait());
        if exited {
            if let Some(mut finished_native) = self.native.take() {
                finished_native.child.stop();
            }
            self.state.write(TvState::clear_native);
            true
        } else {
            false
        }
    }

    fn launch_native(
        &mut self,
        title: &str,
        audio: bool,
        now_ms: u64,
    ) -> Result<(), (u16, String)> {
        self.reap_exited_native();
        if let Some(native) = &self.native {
            return Err((
                409,
                format!(
                    "native game `{}` is already running; close it first",
                    native.title_name
                ),
            ));
        }
        let resolved = self
            .state
            .read(|s| s.resolve_runnable_title(title))
            .map_err(|e| (404, e))?;

        // Verify native binary availability BEFORE stopping the live headless
        // broadcast so a missing binary never disrupts active playback.
        self.backend
            .native_binary_available(&resolved.key)
            .map_err(|e| (500, e))?;

        // Stop any active headless broadcast child first so the native game gets
        // 100% of host CPU/GPU and zero competing background audio.
        self.state.write(TvState::clear_active_child);
        if let Some(mut prev) = self.active.take() {
            prev.child.stop();
        }

        let child = match self.backend.spawn_native_child(&resolved.key, audio) {
            Ok(child) => child,
            Err(e) => {
                // If playlist is empty, clear stale `now_playing` & mode right
                // away instead of leaving a dead Human/Agent segment behind.
                if self.state.read(|s| s.playlist.is_empty()) {
                    self.state.write(|s| {
                        s.on_child_exit();
                        s.now_playing = None;
                    });
                }
                return Err((500, e));
            }
        };
        let pid = child.pid();
        self.state
            .write(|s| s.begin_native(&resolved.key, &resolved.name, pid, now_ms));
        self.native = Some(ActiveNative {
            child,
            title_name: resolved.name,
        });
        self.consecutive_failures = 0;
        self.backoff_until_ms = None;
        Ok(())
    }

    /// Process one [`SupervisorCmd`]. Returns `false` when [`SupervisorCmd::Shutdown`]
    /// requests termination of the supervisor loop.
    pub fn handle_cmd(&mut self, cmd: SupervisorCmd, now_ms: u64) -> bool {
        match cmd {
            SupervisorCmd::Shutdown => false,
            SupervisorCmd::Next { reply } => {
                self.reap_exited_native();
                if let Some(native) = &self.native {
                    let _ = reply.send(Err(format!(
                        "native game `{}` is running; close it first",
                        native.title_name
                    )));
                    return true;
                }
                self.initial_attempted = true;
                let res = match self.state.read(|s| s.next_index()) {
                    Some((next_idx, wrapped)) => {
                        if wrapped {
                            let _ = self.do_refresh_playlist();
                        }
                        let len = self.state.read(|s| s.playlist.len());
                        let target = if len == 0 { 0 } else { next_idx % len };
                        let effect = self.state.read(|s| s.mode.child_switch_effect());
                        self.switch_to_index(target, effect, now_ms)
                    }
                    None => Err("playlist is empty".to_owned()),
                };
                if res.is_ok() {
                    self.consecutive_failures = 0;
                    self.backoff_until_ms = None;
                }
                let _ = reply.send(res);
                true
            }
            SupervisorCmd::Prev { reply } => {
                self.reap_exited_native();
                if let Some(native) = &self.native {
                    let _ = reply.send(Err(format!(
                        "native game `{}` is running; close it first",
                        native.title_name
                    )));
                    return true;
                }
                self.initial_attempted = true;
                let res = match self.state.read(|s| s.prev_index()) {
                    Some(prev_idx) => {
                        let effect = self.state.read(|s| s.mode.child_switch_effect());
                        self.switch_to_index_inner(prev_idx, effect, now_ms, true)
                    }
                    None => Err("playlist is empty".to_owned()),
                };
                if res.is_ok() {
                    self.consecutive_failures = 0;
                    self.backoff_until_ms = None;
                }
                let _ = reply.send(res);
                true
            }
            SupervisorCmd::Tune {
                target,
                agent,
                human,
                reply,
            } => {
                self.reap_exited_native();
                if let Some(native) = &self.native {
                    let _ = reply.send(Err(format!(
                        "native game `{}` is running; close it first",
                        native.title_name
                    )));
                    return true;
                }
                self.initial_attempted = true;
                let res = self.switch_to_tune_target(&target, agent, human, now_ms);
                if res.is_ok() {
                    self.consecutive_failures = 0;
                    self.backoff_until_ms = None;
                }
                let _ = reply.send(res);
                true
            }
            SupervisorCmd::LaunchNative {
                title,
                audio,
                reply,
            } => {
                self.initial_attempted = true;
                let res = self.launch_native(&title, audio, now_ms);
                let _ = reply.send(res);
                true
            }
            SupervisorCmd::RefreshPlaylist { reply } => {
                let res = self.do_refresh_playlist();
                let _ = reply.send(res);
                true
            }
        }
    }

    /// Run one periodic supervisor tick at `now_ms`: enforce agent idle timeout,
    /// monitor/poll the active child, and advance or recover via virtual-time backoff.
    pub fn tick(&mut self, now_ms: u64) {
        if self.stop.load(Ordering::Relaxed) {
            return;
        }

        // While a native host-window game is running, pause headless broadcast
        // cycling until the native process exits (#500).
        if self.native.is_some() && !self.reap_exited_native() {
            return;
        }

        // Enforce `--agent-idle-secs`.
        let _ = self.state.write(|s| s.check_agent_idle(now_ms));

        // Monitor active child or launch next segment.
        let mut should_advance = false;
        if let Some(seg) = self.active.as_mut() {
            if seg.child.try_exited() {
                if let Some(mut dead) = self.active.take() {
                    dead.child.stop();
                }
                self.state.write(TvState::on_child_exit);
                should_advance = true;
            } else if let Some(sample) =
                poll_child_status_via(&self.backend, seg.child.control_addr())
            {
                self.state.write(|s| {
                    s.update_telemetry(sample.route_active, sample.flips, sample.declared_ms);
                });
                update_route_done_at(
                    &mut seg.saw_route_active,
                    &mut seg.route_done_at_ms,
                    seg.route_bounds,
                    sample.route_active,
                    sample.flips,
                    now_ms,
                );

                let (mode, cycle_paused) = self.state.read(|s| (s.mode, s.cycle_paused));
                if mode == TvMode::Script && !cycle_paused {
                    if sample.finished || sample.walled {
                        if sample.walled {
                            eprintln!("lego-tv: child hit wall; advancing to next segment");
                        }
                        should_advance = true;
                    } else if seg
                        .route_done_at_ms
                        .is_some_and(|done| now_ms.saturating_sub(done) >= self.linger_ms)
                        || self
                            .max_duration_ms
                            .is_some_and(|cap| now_ms.saturating_sub(seg.started_at_ms) >= cap)
                    {
                        should_advance = true;
                    }
                }
            }
        } else {
            let (playlist_len, mode, cycle_paused, cur_idx) = self
                .state
                .read(|s| (s.playlist.len(), s.mode, s.cycle_paused, s.channel_index));
            if playlist_len > 0 {
                if mode != TvMode::Script {
                    // No active child remains (e.g. a failed Human/Agent tune or channel
                    // switch stopped the old child and could not spawn its replacement).
                    // Restore Script mode so auto-recovery resumes instead of sticking in 503.
                    self.state.write(TvState::on_child_exit);
                }
                if cycle_paused {
                    // `cycle_paused` pins the current show rather than leaving the TV
                    // dead on 503 with zero active child (e.g. after a failed native
                    // spawn or post-native resume). Restart `cur_idx` with backoff (#500).
                    if !self.stop.load(Ordering::Relaxed) {
                        if let Some(until_ms) = self.backoff_until_ms {
                            if now_ms < until_ms {
                                return;
                            }
                            self.backoff_until_ms = None;
                        }
                        if self.consecutive_failures >= playlist_len {
                            self.backoff_until_ms =
                                Some(now_ms.saturating_add(SPAWN_FAILURE_BACKOFF_MS));
                            self.consecutive_failures = 0;
                            return;
                        }
                        let target = cur_idx % playlist_len;
                        match self.switch_to_index(target, ChildModeEffect::None, now_ms) {
                            Ok(()) => {
                                self.consecutive_failures = 0;
                                self.backoff_until_ms = None;
                            }
                            Err(e) => {
                                eprintln!("lego-tv: pinned segment {target} restart failed: {e}");
                                self.consecutive_failures =
                                    self.consecutive_failures.saturating_add(1);
                            }
                        }
                    }
                    return;
                }
                should_advance = true;
            } else if mode != TvMode::Script || self.state.read(|s| s.now_playing.is_some()) {
                self.state.write(|s| {
                    s.on_child_exit();
                    s.now_playing = None;
                });
            }
        }

        if should_advance && !self.stop.load(Ordering::Relaxed) {
            let playlist_len = self.state.read(|s| s.playlist.len());
            if playlist_len == 0 {
                return;
            }
            if let Some(until_ms) = self.backoff_until_ms {
                if now_ms < until_ms {
                    return;
                }
                self.backoff_until_ms = None;
            }
            if self.consecutive_failures >= playlist_len {
                self.backoff_until_ms = Some(now_ms.saturating_add(SPAWN_FAILURE_BACKOFF_MS));
                self.consecutive_failures = 0;
                return;
            }
            let next_target = self.state.read(|s| {
                select_next_retry_index(s, self.active.is_some(), self.initial_attempted)
            });
            self.initial_attempted = true;
            if let Some((next_idx, wrapped)) = next_target {
                if wrapped {
                    let _ = self.do_refresh_playlist();
                }
                let len = self.state.read(|s| s.playlist.len());
                if len > 0 {
                    let target = next_idx % len;
                    match self.switch_to_index(target, ChildModeEffect::None, now_ms) {
                        Ok(()) => {
                            self.consecutive_failures = 0;
                            self.backoff_until_ms = None;
                        }
                        Err(e) => {
                            eprintln!("lego-tv: skipping segment {target}: {e}");
                            self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                            self.state.write(|s| {
                                s.set_channel_index_clamped(target);
                            });
                        }
                    }
                }
            }
        }
    }

    /// Stop any active headless or native child and clear active state.
    pub fn shutdown(&mut self) {
        self.state.write(TvState::clear_active_child);
        if let Some(mut seg) = self.active.take() {
            seg.child.stop();
        }
        if let Some(mut native) = self.native.take() {
            native.child.stop();
            self.state.write(TvState::clear_native);
        }
    }
}

impl<B: SupervisorBackend> Drop for SupervisorEngine<B> {
    fn drop(&mut self) {
        if let Some(mut seg) = self.active.take() {
            seg.child.stop();
        }
        if let Some(mut native) = self.native.take() {
            native.child.stop();
        }
    }
}

fn run_supervisor_loop(
    config: RunnerConfig,
    state: SharedState,
    session: Option<Arc<SessionRegistry>>,
    stop: Arc<AtomicBool>,
    cmd_rx: mpsc::Receiver<SupervisorCmd>,
) {
    let linger = config.linger;
    let max_duration = config.max_duration;
    let backend = RealSupervisorBackend::new(config, session);
    let mut engine = SupervisorEngine::new(
        backend,
        state.clone(),
        Arc::clone(&stop),
        linger,
        max_duration,
    );
    engine.start_initial(state.now_ms());

    while !stop.load(Ordering::Relaxed) {
        match cmd_rx.recv_timeout(SUPERVISOR_TICK) {
            Ok(cmd) => {
                if !engine.handle_cmd(cmd, state.now_ms()) {
                    break;
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }

        if stop.load(Ordering::Relaxed) {
            break;
        }
        engine.tick(state.now_ms());
    }

    engine.shutdown();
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
        let t0 = 1_000u64;
        let mut saw_active = false;
        let mut route_done_at_ms = None;

        // During ISO/CAB setup(), child reports `flip: null, route_active: false`.
        update_route_done_at(
            &mut saw_active,
            &mut route_done_at_ms,
            Some((20, 500)),
            false,
            None,
            t0,
        );
        assert!(!saw_active);
        assert!(route_done_at_ms.is_none());

        // Even for a 0-event route, `flip: null` during setup() must NOT arm `route_done_at_ms`.
        update_route_done_at(
            &mut saw_active,
            &mut route_done_at_ms,
            Some((0, 0)),
            false,
            None,
            t0,
        );
        assert!(route_done_at_ms.is_none());

        // Once flip 0 arrives on a 0-event route, `route_done_at_ms` arms cleanly.
        let t1 = t0 + 3_000;
        update_route_done_at(
            &mut saw_active,
            &mut route_done_at_ms,
            Some((0, 0)),
            false,
            Some(0),
            t1,
        );
        assert_eq!(route_done_at_ms, Some(t1));

        // On a normal route: active -> inactive transition arms `route_done_at_ms`.
        let mut saw2 = false;
        let mut done2 = None;
        update_route_done_at(&mut saw2, &mut done2, Some((10, 500)), true, Some(1), t0);
        assert!(saw2);
        assert!(done2.is_none());
        let t2 = t0 + 5_000;
        update_route_done_at(&mut saw2, &mut done2, Some((10, 500)), false, Some(501), t2);
        assert_eq!(done2, Some(t2));
    }

    #[test]
    fn zero_route_free_play_does_not_arm_route_done_at_on_flip_zero() {
        let t0 = 1_000u64;
        let mut saw_active = false;
        let mut route_done_at_ms = None;

        for (flip, ts) in [(None, t0), (Some(0), t0 + 1_000), (Some(500), t0 + 12_000)] {
            update_route_done_at(
                &mut saw_active,
                &mut route_done_at_ms,
                None,
                false,
                flip,
                ts,
            );
            assert!(
                route_done_at_ms.is_none(),
                "0-route FreePlay must never arm route_done_at_ms (flip={flip:?}, ts={ts})"
            );
        }
    }

    #[test]
    fn real_title_command_distinguishes_ephemeral_vs_persistent_and_strips_token(
    ) -> Result<(), String> {
        use std::ffi::OsStr;

        let eph_dir = Path::new("/tmp/lego-tv-test-eph");
        let runs_dir = Path::new("/tmp/lego-tv-test-eph/runs");
        let route_path = Path::new("/tmp/lego-tv-test-eph/seg.route");

        let eph_cmd = real_title_command(&ChildSpawnSpec {
            title_key: "lego-racers",
            route_path: Some(route_path),
            ephemeral_dir: eph_dir,
            runs_dir,
            local_audio: false,
            data_dir: None,
            ephemeral_data_root: true,
        })?;
        let eph_args: Vec<&OsStr> = eph_cmd.get_args().collect();
        assert!(eph_args.contains(&OsStr::new("--data-root")));
        assert!(eph_args.contains(&eph_dir.as_os_str()));
        assert!(eph_args.contains(&OsStr::new("--route")));
        assert!(
            eph_cmd
                .get_envs()
                .any(|(k, v)| k == OsStr::new("LEGO_LEGACY_TOKEN") && v.is_none()),
            "expected LEGO_LEGACY_TOKEN to be explicitly removed"
        );

        let persistent_cmd = real_title_command(&ChildSpawnSpec {
            title_key: "lego-racers",
            route_path: None,
            ephemeral_dir: eph_dir,
            runs_dir,
            local_audio: true,
            data_dir: None,
            ephemeral_data_root: false,
        })?;
        let persistent_args: Vec<&OsStr> = persistent_cmd.get_args().collect();
        assert!(
            !persistent_args.contains(&OsStr::new("--data-root")),
            "Human Free Play must omit --data-root to preserve game-data saves, got {persistent_args:?}"
        );
        assert!(!persistent_args.contains(&OsStr::new("--route")));
        assert!(persistent_args.contains(&OsStr::new("--audio")));
        assert!(
            persistent_cmd
                .get_envs()
                .any(|(k, v)| k == OsStr::new("LEGO_LEGACY_TOKEN") && v.is_none()),
            "expected LEGO_LEGACY_TOKEN to be explicitly removed"
        );
        Ok(())
    }

    #[test]
    fn failed_tune_in_human_or_agent_mode_recovers_to_script_on_next_tick() -> Result<(), String> {
        use crate::playlist::{PlaylistEntry, RunnableTitle};
        use std::net::{IpAddr, Ipv4Addr};

        struct MiniChild(SocketAddr);
        impl ChildHandle for MiniChild {
            fn control_addr(&self) -> SocketAddr {
                self.0
            }
            fn try_exited(&mut self) -> bool {
                false
            }
            fn stop(&mut self) {}
        }

        struct MiniNativeChild {
            pid: u32,
            exited: Arc<AtomicBool>,
            stopped: Arc<AtomicBool>,
        }
        impl NativeChildHandle for MiniNativeChild {
            fn pid(&self) -> u32 {
                self.pid
            }
            fn try_wait(&mut self) -> bool {
                self.exited.load(Ordering::Relaxed) || self.stopped.load(Ordering::Relaxed)
            }
            fn stop(&mut self) {
                self.stopped.store(true, Ordering::Relaxed);
            }
        }

        struct MiniBackend {
            next_port: u16,
            fail_next: bool,
            spawns: Vec<(String, bool, bool)>,
            native_spawns: Vec<(String, bool)>,
            native_exited: Arc<AtomicBool>,
            native_stopped: Arc<AtomicBool>,
        }
        impl ChildHttpTransport for MiniBackend {
            type Stream = io::Cursor<Vec<u8>>;
            fn exchange(
                &self,
                _addr: SocketAddr,
                _request_wire: &[u8],
                _timeout: Duration,
            ) -> Result<Self::Stream, String> {
                let body = r#"{"ok":true,"flip":1,"route_active":false,"declared_ms":100,"finished":false}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                Ok(io::Cursor::new(resp.into_bytes()))
            }
        }
        impl SupervisorBackend for MiniBackend {
            type Child = MiniChild;
            type NativeChild = MiniNativeChild;
            fn spawn_child(
                &mut self,
                title_key: &str,
                route: Option<&RouteSource>,
                ephemeral_data_root: bool,
                _stop: &AtomicBool,
            ) -> Result<Self::Child, String> {
                self.spawns
                    .push((title_key.to_owned(), route.is_some(), ephemeral_data_root));
                if self.fail_next {
                    self.fail_next = false;
                    return Err("simulated spawn failure".to_owned());
                }
                let port = self.next_port;
                self.next_port = self.next_port.saturating_add(1);
                Ok(MiniChild(SocketAddr::new(
                    IpAddr::V4(Ipv4Addr::LOCALHOST),
                    port,
                )))
            }
            fn spawn_native_child(
                &mut self,
                title_key: &str,
                audio: bool,
            ) -> Result<Self::NativeChild, String> {
                self.native_spawns.push((title_key.to_owned(), audio));
                Ok(MiniNativeChild {
                    pid: 9001,
                    exited: Arc::clone(&self.native_exited),
                    stopped: Arc::clone(&self.native_stopped),
                })
            }
            fn refresh_playlist(&mut self) -> Result<BuiltPlaylist, String> {
                Err("unused".to_owned())
            }
            fn update_session_title(&mut self, _title_key: &str) -> Result<(), String> {
                Ok(())
            }
        }

        let entries = vec![PlaylistEntry {
            title_key: "lego-racers".to_owned(),
            title_name: "LEGO Racers".to_owned(),
            route_name: "first-race".to_owned(),
            source: RouteSource::Bundled(""),
            max_flip: 100,
            events: 2,
        }];
        let titles = vec![
            RunnableTitle {
                key: "lego-racers".to_owned(),
                name: "LEGO Racers".to_owned(),
            },
            RunnableTitle {
                key: "lego-chess".to_owned(),
                name: "LEGO Chess".to_owned(),
            },
        ];
        let state = SharedState::new(TvState::new(entries, titles, false, 300));
        let stop = Arc::new(AtomicBool::new(false));
        let native_exited = Arc::new(AtomicBool::new(false));
        let native_stopped = Arc::new(AtomicBool::new(false));
        let backend = MiniBackend {
            next_port: 42_000,
            fail_next: false,
            spawns: Vec::new(),
            native_spawns: Vec::new(),
            native_exited: Arc::clone(&native_exited),
            native_stopped: Arc::clone(&native_stopped),
        };
        let mut engine =
            SupervisorEngine::new(backend, state.clone(), stop, Duration::from_secs(8), None);
        engine.start_initial(1_000);
        assert!(state.active_child().1.is_some());

        // Enter Human mode via FreePlay -> ephemeral_data_root must be false.
        let (tx, rx) = mpsc::sync_channel(1);
        engine.handle_cmd(
            SupervisorCmd::Tune {
                target: TuneTarget::FreePlay {
                    title: RunnableTitle {
                        key: "lego-chess".to_owned(),
                        name: "LEGO Chess".to_owned(),
                    },
                    channel_index: None,
                },
                agent: None,
                human: Some(true),
                reply: tx,
            },
            2_000,
        );
        rx.recv().map_err(|e| e.to_string())??;
        assert_eq!(state.read(|s| s.mode), TvMode::Human);
        assert_eq!(
            engine.backend().spawns.last(),
            Some(&("lego-chess".to_owned(), false, false))
        );

        // Now fail a tune while in Human mode -> active child is cleared, tune returns Err,
        // and the next tick restores Script mode and spawns a replacement child cleanly.
        engine.backend_mut().fail_next = true;
        let (tx2, rx2) = mpsc::sync_channel(1);
        engine.handle_cmd(
            SupervisorCmd::Tune {
                target: TuneTarget::FreePlay {
                    title: RunnableTitle {
                        key: "lego-racers".to_owned(),
                        name: "LEGO Racers".to_owned(),
                    },
                    channel_index: Some(0),
                },
                agent: None,
                human: Some(true),
                reply: tx2,
            },
            3_000,
        );
        assert!(rx2.recv().map_err(|e| e.to_string())?.is_err());
        assert!(state.active_child().1.is_none());

        engine.tick(3_100);
        assert_eq!(state.read(|s| s.mode), TvMode::Script);
        assert!(
            state.active_child().1.is_some(),
            "supervisor must recover from failed Human tune instead of staying stuck in 503"
        );
        Ok(())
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

    #[test]
    fn real_native_title_command_omits_headless_flags_and_handles_audio_and_env() {
        use std::ffi::OsStr;

        let exe = Path::new("/opt/lego/lego-racers");
        let data_dir = Path::new("/opt/lego/game-data");

        let with_audio = real_native_title_command(exe, true, Some(data_dir));
        assert_eq!(with_audio.get_program(), exe.as_os_str());
        let args_on: Vec<&OsStr> = with_audio.get_args().collect();
        assert_eq!(args_on, vec![OsStr::new("--audio")]);
        for forbidden in ["--headless", "--control", "--route", "--data-root"] {
            assert!(
                !args_on.contains(&OsStr::new(forbidden)),
                "native command must never pass `{forbidden}`, got {args_on:?}"
            );
        }
        assert!(
            with_audio
                .get_envs()
                .any(|(k, v)| k == OsStr::new("LEGO_LEGACY_TOKEN") && v.is_none()),
            "native command must strip LEGO_LEGACY_TOKEN"
        );
        assert!(
            with_audio
                .get_envs()
                .any(|(k, v)| k == OsStr::new("LEGO_LEGACY_GAME_DATA")
                    && v == Some(data_dir.as_os_str())),
            "native command must forward LEGO_LEGACY_GAME_DATA when data_dir is Some"
        );

        let without_audio = real_native_title_command(exe, false, None);
        let args_off: Vec<&OsStr> = without_audio.get_args().collect();
        assert!(
            args_off.is_empty(),
            "native command with audio=false should pass zero args, got {args_off:?}"
        );
        assert!(
            without_audio
                .get_envs()
                .any(|(k, v)| k == OsStr::new("LEGO_LEGACY_TOKEN") && v.is_none()),
            "native command must strip LEGO_LEGACY_TOKEN"
        );
        assert!(
            !without_audio
                .get_envs()
                .any(|(k, _)| k == OsStr::new("LEGO_LEGACY_GAME_DATA")),
            "native command must omit LEGO_LEGACY_GAME_DATA when data_dir is None"
        );
    }

    #[test]
    fn supervisor_pauses_broadcast_for_native_rejects_competing_cmds_and_resumes_on_exit(
    ) -> Result<(), String> {
        use crate::playlist::{PlaylistEntry, RunnableTitle};
        use std::net::{IpAddr, Ipv4Addr};

        struct StubChild {
            addr: SocketAddr,
            stopped: Arc<AtomicBool>,
        }
        impl ChildHandle for StubChild {
            fn control_addr(&self) -> SocketAddr {
                self.addr
            }
            fn try_exited(&mut self) -> bool {
                self.stopped.load(Ordering::Relaxed)
            }
            fn stop(&mut self) {
                self.stopped.store(true, Ordering::Relaxed);
            }
        }
        struct StubNative {
            pid: u32,
            exited: Arc<AtomicBool>,
            stopped: Arc<AtomicBool>,
        }
        impl NativeChildHandle for StubNative {
            fn pid(&self) -> u32 {
                self.pid
            }
            fn try_wait(&mut self) -> bool {
                self.exited.load(Ordering::Relaxed) || self.stopped.load(Ordering::Relaxed)
            }
            fn stop(&mut self) {
                self.stopped.store(true, Ordering::Relaxed);
            }
        }
        struct TestBackend {
            next_port: u16,
            headless_spawns: usize,
            last_headless_stopped: Option<Arc<AtomicBool>>,
            native_exited: Arc<AtomicBool>,
            native_stopped: Arc<AtomicBool>,
            native_spawns: Vec<(String, bool)>,
        }
        impl ChildHttpTransport for TestBackend {
            type Stream = io::Cursor<Vec<u8>>;
            fn exchange(
                &self,
                _addr: SocketAddr,
                _request_wire: &[u8],
                _timeout: Duration,
            ) -> Result<Self::Stream, String> {
                let body =
                    r#"{"ok":true,"flip":5,"route_active":true,"declared_ms":50,"finished":false}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                Ok(io::Cursor::new(resp.into_bytes()))
            }
        }
        impl SupervisorBackend for TestBackend {
            type Child = StubChild;
            type NativeChild = StubNative;
            fn spawn_child(
                &mut self,
                _title_key: &str,
                _route: Option<&RouteSource>,
                _ephemeral_data_root: bool,
                _stop: &AtomicBool,
            ) -> Result<Self::Child, String> {
                self.headless_spawns += 1;
                let port = self.next_port;
                self.next_port = self.next_port.saturating_add(1);
                let stopped = Arc::new(AtomicBool::new(false));
                self.last_headless_stopped = Some(Arc::clone(&stopped));
                Ok(StubChild {
                    addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
                    stopped,
                })
            }
            fn spawn_native_child(
                &mut self,
                title_key: &str,
                audio: bool,
            ) -> Result<Self::NativeChild, String> {
                self.native_spawns.push((title_key.to_owned(), audio));
                Ok(StubNative {
                    pid: 7777,
                    exited: Arc::clone(&self.native_exited),
                    stopped: Arc::clone(&self.native_stopped),
                })
            }
            fn refresh_playlist(&mut self) -> Result<BuiltPlaylist, String> {
                Err("unused".to_owned())
            }
            fn update_session_title(&mut self, _title_key: &str) -> Result<(), String> {
                Ok(())
            }
        }

        let entries = vec![PlaylistEntry {
            title_key: "lego-racers".to_owned(),
            title_name: "LEGO Racers".to_owned(),
            route_name: "first-race".to_owned(),
            source: RouteSource::Bundled(""),
            max_flip: 100,
            events: 2,
        }];
        let titles = vec![RunnableTitle {
            key: "lego-racers".to_owned(),
            name: "LEGO Racers".to_owned(),
        }];
        let state = SharedState::new(TvState::new(entries, titles, false, 300));
        let stop = Arc::new(AtomicBool::new(false));
        let native_exited = Arc::new(AtomicBool::new(false));
        let native_stopped = Arc::new(AtomicBool::new(false));
        let backend = TestBackend {
            next_port: 43_000,
            headless_spawns: 0,
            last_headless_stopped: None,
            native_exited: Arc::clone(&native_exited),
            native_stopped: Arc::clone(&native_stopped),
            native_spawns: Vec::new(),
        };
        let mut engine =
            SupervisorEngine::new(backend, state.clone(), stop, Duration::from_secs(8), None);
        engine.start_initial(1_000);
        assert_eq!(engine.backend().headless_spawns, 1);
        let first_headless_stopped = engine
            .backend()
            .last_headless_stopped
            .clone()
            .ok_or("missing first headless child")?;

        // Launch native game -> stops active headless child and sets native_playing.
        let (tx, rx) = mpsc::sync_channel(1);
        engine.handle_cmd(
            SupervisorCmd::LaunchNative {
                title: "racers".to_owned(),
                audio: true,
                reply: tx,
            },
            2_000,
        );
        rx.recv().map_err(|e| e.to_string())?.map_err(|(_, m)| m)?;
        assert!(first_headless_stopped.load(Ordering::Relaxed));
        assert_eq!(
            engine.backend().native_spawns,
            vec![("lego-racers".to_owned(), true)]
        );
        assert!(state.active_child().1.is_none());
        assert_eq!(
            state.read(|s| s.native_playing.as_ref().map(|n| n.pid)),
            Some(7777)
        );

        // Second LaunchNative returns 409; Next/Prev/Tune return errors; ticks do not spawn headless.
        let (tx2, rx2) = mpsc::sync_channel(1);
        engine.handle_cmd(
            SupervisorCmd::LaunchNative {
                title: "racers".to_owned(),
                audio: true,
                reply: tx2,
            },
            2_500,
        );
        assert_eq!(
            rx2.recv().map_err(|e| e.to_string())?.err().map(|(c, _)| c),
            Some(409)
        );

        let (tx_next, rx_next) = mpsc::sync_channel(1);
        engine.handle_cmd(SupervisorCmd::Next { reply: tx_next }, 2_600);
        assert!(rx_next.recv().map_err(|e| e.to_string())?.is_err());

        engine.tick(3_000);
        engine.tick(4_000);
        assert_eq!(engine.backend().headless_spawns, 1);

        // Native exits -> next tick clears native_playing and resumes headless broadcast!
        native_exited.store(true, Ordering::Relaxed);
        engine.tick(5_000);
        assert!(state.read(|s| s.native_playing.is_none()));
        assert_eq!(engine.backend().headless_spawns, 2);
        assert!(state.active_child().1.is_some());
        Ok(())
    }

    #[test]
    fn launch_native_reaps_exited_before_cmd_preserves_broadcast_on_missing_bin_and_recovers_pinned(
    ) -> Result<(), String> {
        use crate::playlist::{PlaylistEntry, RunnableTitle};
        use std::net::{IpAddr, Ipv4Addr};

        struct StubChild {
            addr: SocketAddr,
            stopped: Arc<AtomicBool>,
        }
        impl ChildHandle for StubChild {
            fn control_addr(&self) -> SocketAddr {
                self.addr
            }
            fn try_exited(&mut self) -> bool {
                self.stopped.load(Ordering::Relaxed)
            }
            fn stop(&mut self) {
                self.stopped.store(true, Ordering::Relaxed);
            }
        }
        struct StubNative {
            pid: u32,
            exited: Arc<AtomicBool>,
        }
        impl NativeChildHandle for StubNative {
            fn pid(&self) -> u32 {
                self.pid
            }
            fn try_wait(&mut self) -> bool {
                self.exited.load(Ordering::Relaxed)
            }
            fn stop(&mut self) {
                self.exited.store(true, Ordering::Relaxed);
            }
        }
        struct EdgeBackend {
            next_port: u16,
            headless_spawns: usize,
            last_headless_stopped: Option<Arc<AtomicBool>>,
            binary_ok: bool,
            fail_native_spawn: bool,
            session_updates: Vec<String>,
            native_exited: Arc<AtomicBool>,
        }
        impl ChildHttpTransport for EdgeBackend {
            type Stream = io::Cursor<Vec<u8>>;
            fn exchange(
                &self,
                _addr: SocketAddr,
                _request_wire: &[u8],
                _timeout: Duration,
            ) -> Result<Self::Stream, String> {
                let body =
                    r#"{"ok":true,"flip":5,"route_active":true,"declared_ms":50,"finished":false}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                Ok(io::Cursor::new(resp.into_bytes()))
            }
        }
        impl SupervisorBackend for EdgeBackend {
            type Child = StubChild;
            type NativeChild = StubNative;
            fn spawn_child(
                &mut self,
                _title_key: &str,
                _route: Option<&RouteSource>,
                _ephemeral_data_root: bool,
                _stop: &AtomicBool,
            ) -> Result<Self::Child, String> {
                self.headless_spawns += 1;
                let port = self.next_port;
                self.next_port = self.next_port.saturating_add(1);
                let stopped = Arc::new(AtomicBool::new(false));
                self.last_headless_stopped = Some(Arc::clone(&stopped));
                Ok(StubChild {
                    addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
                    stopped,
                })
            }
            fn native_binary_available(&self, title_key: &str) -> Result<(), String> {
                if self.binary_ok {
                    Ok(())
                } else {
                    Err(format!("missing binary `{title_key}`"))
                }
            }
            fn spawn_native_child(
                &mut self,
                _title_key: &str,
                _audio: bool,
            ) -> Result<Self::NativeChild, String> {
                if self.fail_native_spawn {
                    return Err("simulated spawn_native_child error".to_owned());
                }
                self.native_exited.store(false, Ordering::Relaxed);
                Ok(StubNative {
                    pid: 8888,
                    exited: Arc::clone(&self.native_exited),
                })
            }
            fn refresh_playlist(&mut self) -> Result<BuiltPlaylist, String> {
                Err("unused".to_owned())
            }
            fn update_session_title(&mut self, title_key: &str) -> Result<(), String> {
                self.session_updates.push(title_key.to_owned());
                Ok(())
            }
        }

        let entries = vec![PlaylistEntry {
            title_key: "lego-racers".to_owned(),
            title_name: "LEGO Racers".to_owned(),
            route_name: "first-race".to_owned(),
            source: RouteSource::Bundled(""),
            max_flip: 100,
            events: 2,
        }];
        let titles = vec![RunnableTitle {
            key: "lego-racers".to_owned(),
            name: "LEGO Racers".to_owned(),
        }];
        let state = SharedState::new(TvState::new(entries, titles, false, 300));
        let stop = Arc::new(AtomicBool::new(false));
        let native_exited = Arc::new(AtomicBool::new(false));
        let backend = EdgeBackend {
            next_port: 44_000,
            headless_spawns: 0,
            last_headless_stopped: None,
            binary_ok: false,
            fail_native_spawn: false,
            session_updates: Vec::new(),
            native_exited: Arc::clone(&native_exited),
        };
        let mut engine =
            SupervisorEngine::new(backend, state.clone(), stop, Duration::from_secs(8), None);
        engine.start_initial(1_000);
        let initial_stopped = engine
            .backend()
            .last_headless_stopped
            .clone()
            .ok_or("missing initial child")?;
        assert_eq!(engine.backend().session_updates.len(), 1);

        // 1. Missing native binary returns 500 WITHOUT killing the live headless broadcast.
        let (tx, rx) = mpsc::sync_channel(1);
        engine.handle_cmd(
            SupervisorCmd::LaunchNative {
                title: "racers".to_owned(),
                audio: true,
                reply: tx,
            },
            1_500,
        );
        assert_eq!(
            rx.recv().map_err(|e| e.to_string())?.err().map(|(c, _)| c),
            Some(500)
        );
        assert!(!initial_stopped.load(Ordering::Relaxed));
        assert!(state.active_child().1.is_some());

        // 2. Launch native does NOT overwrite SessionRegistry with non-controllable native title.
        engine.backend_mut().binary_ok = true;
        let (tx2, rx2) = mpsc::sync_channel(1);
        engine.handle_cmd(
            SupervisorCmd::LaunchNative {
                title: "racers".to_owned(),
                audio: true,
                reply: tx2,
            },
            2_000,
        );
        rx2.recv().map_err(|e| e.to_string())?.map_err(|(_, m)| m)?;
        assert_eq!(engine.backend().session_updates.len(), 1);

        // 3. When native exits, incoming command IMMEDIATELY reaps it before checking 409 (no tick needed).
        native_exited.store(true, Ordering::Relaxed);
        let (tx3, rx3) = mpsc::sync_channel(1);
        engine.handle_cmd(SupervisorCmd::Next { reply: tx3 }, 2_010);
        rx3.recv().map_err(|e| e.to_string())??;
        assert!(state.read(|s| s.native_playing.is_none()));
        assert!(state.active_child().1.is_some());

        // 4. Under `cycle_paused = true`, a failed `spawn_native_child` recovers on next `tick()`
        //    instead of deadlocking on 503 with zero active child.
        state.write(|s| s.set_cycle_paused(Some(true)));
        engine.backend_mut().fail_native_spawn = true;
        let (tx4, rx4) = mpsc::sync_channel(1);
        engine.handle_cmd(
            SupervisorCmd::LaunchNative {
                title: "racers".to_owned(),
                audio: true,
                reply: tx4,
            },
            3_000,
        );
        assert_eq!(
            rx4.recv().map_err(|e| e.to_string())?.err().map(|(c, _)| c),
            Some(500)
        );
        assert!(state.active_child().1.is_none());

        engine.tick(3_100);
        assert!(
            state.active_child().1.is_some(),
            "pinned show must restart on next tick after failed native spawn"
        );
        Ok(())
    }
}
