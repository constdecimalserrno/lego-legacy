//! 3-mode TV state machine (`Script`, `Agent`, `Human`), shared reactive state
//! store for SSE/WS notifications, and JSON status/playlist encoders (#461).

use crate::playlist::{resolve_title_key, PlaylistEntry, RunnableTitle};
use lego_legacy_core::control::json::write_json_str;
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Active ownership / playback mode of LEGO TV.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TvMode {
    /// Unattended script rotation across the playlist.
    Script,
    /// An external agent has claimed live control of the active title.
    Agent,
    /// A human spectator has taken over live control of the active title.
    Human,
}

impl TvMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Script => "script",
            Self::Agent => "agent",
            Self::Human => "human",
        }
    }

    /// Child control-plane mode effect applied right after switching channels in this mode.
    #[must_use]
    pub const fn child_switch_effect(self) -> ChildModeEffect {
        match self {
            Self::Script => ChildModeEffect::None,
            Self::Agent => ChildModeEffect::AbortRoute,
            Self::Human => ChildModeEffect::HumanTakeover,
        }
    }
}

/// Side effect to send to the active child control plane after a mode transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChildModeEffect {
    None,
    /// `POST /api/mode {"abort_route":true}`
    AbortRoute,
    /// `POST /api/mode {"abort_route":true,"clear_queue":true,"owner":"shared","mode":"live","pace":1.0,"resume":true}`
    HumanTakeover,
}

/// Target resolved by `POST /api/tv/tune`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TuneTarget {
    /// Play an existing playlist entry with its route.
    PlaylistIndex(usize),
    /// Launch a runnable title in free-play / live agent mode with NO `--route`.
    FreePlay {
        title: RunnableTitle,
        channel_index: Option<usize>,
    },
}

/// Live telemetry and identity of the currently running child segment.
#[derive(Clone, Debug)]
pub struct NowPlaying {
    pub title: String,
    pub title_name: String,
    pub route: String,
    pub source: String,
    pub max_flip: u64,
    pub events: usize,
    pub started_at_ms: u64,
    pub route_active: bool,
    pub flips: u64,
    pub declared_ms: u64,
    pub child_addr: Option<SocketAddr>,
}

/// Core mutable state of the LEGO TV state machine.
#[derive(Clone, Debug)]
pub struct TvState {
    pub mode: TvMode,
    pub agent_claimed: bool,
    pub last_agent_activity_ms: Option<u64>,
    pub agent_idle_timeout_ms: Option<u64>,
    pub playlist: Vec<PlaylistEntry>,
    pub runnable_titles: Vec<String>,
    pub runnable_title_info: Vec<RunnableTitle>,
    pub channel_index: usize,
    pub generation: u64,
    pub shuffle: bool,
    pub cycle_paused: bool,
    pub now_playing: Option<NowPlaying>,
    /// Incremented on every observable state mutation (for SSE wakeups).
    pub state_version: u64,
    /// Incremented on urgent changes (mode/generation/channel/pause/shuffle) so
    /// SSE pushes immediately without rate-limiting.
    pub urgent_version: u64,
}

impl TvState {
    #[must_use]
    pub fn new(
        playlist: Vec<PlaylistEntry>,
        runnable_titles: Vec<RunnableTitle>,
        shuffle: bool,
        agent_idle_secs: u64,
    ) -> Self {
        let keys = runnable_titles.iter().map(|t| t.key.clone()).collect();
        Self {
            mode: TvMode::Script,
            agent_claimed: false,
            last_agent_activity_ms: None,
            agent_idle_timeout_ms: if agent_idle_secs == 0 {
                None
            } else {
                Some(agent_idle_secs.saturating_mul(1000))
            },
            playlist,
            runnable_titles: keys,
            runnable_title_info: runnable_titles,
            channel_index: 0,
            generation: 0,
            shuffle,
            cycle_paused: false,
            now_playing: None,
            state_version: 1,
            urgent_version: 1,
        }
    }

    fn bump_urgent(&mut self) {
        self.state_version = self.state_version.saturating_add(1);
        self.urgent_version = self.urgent_version.saturating_add(1);
    }

    fn bump_routine(&mut self) {
        self.state_version = self.state_version.saturating_add(1);
    }

    /// Explicit or automatic agent claim (e.g. `POST /api/tv/agent/claim` or
    /// first non-human mutating `/api/*` request).
    pub fn claim_agent(&mut self, now_ms: u64) -> ChildModeEffect {
        self.agent_claimed = true;
        self.last_agent_activity_ms = Some(now_ms);
        match self.mode {
            TvMode::Script => {
                self.mode = TvMode::Agent;
                self.bump_urgent();
                ChildModeEffect::AbortRoute
            }
            TvMode::Agent | TvMode::Human => {
                self.bump_routine();
                ChildModeEffect::None
            }
        }
    }

    /// Explicit agent release (`POST /api/tv/agent/release`).
    pub fn release_agent(&mut self) {
        self.agent_claimed = false;
        self.last_agent_activity_ms = None;
        if self.mode == TvMode::Agent {
            self.mode = TvMode::Script;
        }
        self.bump_urgent();
    }

    /// Human spectator takeover (`POST /api/tv/takeover`), works mid-Script or mid-Agent.
    pub fn human_takeover(&mut self) -> ChildModeEffect {
        // Preserve `agent_claimed` so `human_release` restores `Agent` if an agent held claim.
        self.mode = TvMode::Human;
        self.bump_urgent();
        ChildModeEffect::HumanTakeover
    }

    /// Human spectator release (`POST /api/tv/release`).
    pub fn human_release(&mut self, now_ms: u64) {
        if self.mode == TvMode::Human {
            if self.agent_claimed {
                self.mode = TvMode::Agent;
                self.last_agent_activity_ms = Some(now_ms);
            } else {
                self.mode = TvMode::Script;
            }
            self.bump_urgent();
        }
    }

    /// Record child process exit: clears active child address and returns
    /// `Agent` (or `Human`) back to `Script` so the TV resumes cycling.
    pub fn on_child_exit(&mut self) {
        if let Some(np) = &mut self.now_playing {
            np.child_addr = None;
            np.route_active = false;
        }
        if self.mode == TvMode::Agent {
            self.agent_claimed = false;
            self.last_agent_activity_ms = None;
            self.mode = TvMode::Script;
        } else if self.mode == TvMode::Human {
            self.mode = TvMode::Script;
            self.agent_claimed = false;
            self.last_agent_activity_ms = None;
        }
        self.bump_urgent();
    }

    /// Check and enforce `--agent-idle-secs` timeout. Returns `true` if `Agent`
    /// timed out and transitioned back to `Script`.
    pub fn check_agent_idle(&mut self, now_ms: u64) -> bool {
        if self.mode != TvMode::Agent {
            return false;
        }
        let Some(timeout_ms) = self.agent_idle_timeout_ms else {
            return false;
        };
        let Some(last_ms) = self.last_agent_activity_ms else {
            return false;
        };
        if now_ms.saturating_sub(last_ms) >= timeout_ms {
            self.agent_claimed = false;
            self.last_agent_activity_ms = None;
            self.mode = TvMode::Script;
            self.bump_urgent();
            return true;
        }
        false
    }

    /// Compute the desired `(mode, child_effect)` for a tune command without
    /// mutating state yet (so a failed child spawn never leaves state poisoned).
    #[must_use]
    pub fn planned_tune_mode(
        &self,
        agent: Option<bool>,
        human: Option<bool>,
        has_route: bool,
    ) -> (TvMode, ChildModeEffect) {
        let next_mode = if human == Some(true) {
            TvMode::Human
        } else if agent == Some(true) {
            TvMode::Agent
        } else {
            let mut m = self.mode;
            let mut claimed = self.agent_claimed;
            if agent == Some(false) {
                claimed = false;
                if m == TvMode::Agent {
                    m = TvMode::Script;
                }
            }
            if human == Some(false) && m == TvMode::Human {
                m = if claimed {
                    TvMode::Agent
                } else {
                    TvMode::Script
                };
            }
            m
        };
        let effect = match next_mode {
            TvMode::Script => ChildModeEffect::None,
            TvMode::Agent => {
                if has_route {
                    ChildModeEffect::AbortRoute
                } else {
                    ChildModeEffect::None
                }
            }
            TvMode::Human => ChildModeEffect::HumanTakeover,
        };
        (next_mode, effect)
    }

    /// Commit mode flags from a completed `POST /api/tv/tune` call.
    pub fn apply_tune_mode(&mut self, agent: Option<bool>, human: Option<bool>, now_ms: u64) {
        if human == Some(true) {
            if agent == Some(true) {
                self.agent_claimed = true;
                self.last_agent_activity_ms = Some(now_ms);
            } else if agent == Some(false) {
                self.agent_claimed = false;
                self.last_agent_activity_ms = None;
            }
            self.mode = TvMode::Human;
        } else if agent == Some(true) {
            self.agent_claimed = true;
            self.last_agent_activity_ms = Some(now_ms);
            self.mode = TvMode::Agent;
        } else {
            if agent == Some(false) {
                self.agent_claimed = false;
                self.last_agent_activity_ms = None;
                if self.mode == TvMode::Agent {
                    self.mode = TvMode::Script;
                }
            }
            if human == Some(false) && self.mode == TvMode::Human {
                if self.agent_claimed {
                    self.mode = TvMode::Agent;
                    self.last_agent_activity_ms = Some(now_ms);
                } else {
                    self.mode = TvMode::Script;
                }
            }
        }
        self.bump_urgent();
    }

    /// Safely update `channel_index` after a failed auto-advance, clamping to
    /// the current playlist bounds (`0` when empty).
    pub fn set_channel_index_clamped(&mut self, target: usize) {
        self.channel_index = if self.playlist.is_empty() {
            0
        } else {
            target % self.playlist.len()
        };
    }

    /// Begin a new playlist segment, incrementing `generation`.
    pub fn begin_segment(
        &mut self,
        index: usize,
        entry: &PlaylistEntry,
        child_addr: SocketAddr,
        now_ms: u64,
    ) {
        self.set_channel_index_clamped(index);
        self.generation = self.generation.saturating_add(1);
        self.now_playing = Some(NowPlaying {
            title: entry.title_key.clone(),
            title_name: entry.title_name.clone(),
            route: entry.route_name.clone(),
            source: entry.source.label().to_owned(),
            max_flip: entry.max_flip,
            events: entry.events,
            started_at_ms: now_ms,
            route_active: entry.events > 0,
            flips: 0,
            declared_ms: 0,
            child_addr: Some(child_addr),
        });
        self.bump_urgent();
    }

    /// Begin a free-play / live agent segment with NO `--route`, incrementing `generation`.
    pub fn begin_free_play_segment(
        &mut self,
        channel_index: Option<usize>,
        title: &RunnableTitle,
        child_addr: SocketAddr,
        now_ms: u64,
    ) {
        if let Some(idx) = channel_index {
            if idx < self.playlist.len() {
                self.channel_index = idx;
            }
        }
        self.generation = self.generation.saturating_add(1);
        self.now_playing = Some(NowPlaying {
            title: title.key.clone(),
            title_name: title.name.clone(),
            route: String::new(),
            source: "none".to_owned(),
            max_flip: 0,
            events: 0,
            started_at_ms: now_ms,
            route_active: false,
            flips: 0,
            declared_ms: 0,
            child_addr: Some(child_addr),
        });
        self.bump_urgent();
    }

    /// Clear `child_addr` during a channel switch transition.
    pub fn clear_active_child(&mut self) {
        if let Some(np) = &mut self.now_playing {
            np.child_addr = None;
        }
        self.bump_routine();
    }

    /// Update live telemetry polled from the active child's `GET /api/status`.
    pub fn update_telemetry(&mut self, route_active: bool, flips: Option<u64>, declared_ms: u64) {
        let Some(np) = &mut self.now_playing else {
            return;
        };
        let next_flips = flips.unwrap_or(np.flips);
        let urgent = np.route_active != route_active;
        let changed = urgent || np.flips != next_flips || np.declared_ms != declared_ms;
        np.route_active = route_active;
        np.flips = next_flips;
        np.declared_ms = declared_ms;
        if urgent {
            self.bump_urgent();
        } else if changed {
            self.bump_routine();
        }
    }

    /// Compute the next playlist index and whether it wraps around to the start.
    #[must_use]
    pub fn next_index(&self) -> Option<(usize, bool)> {
        if self.playlist.is_empty() {
            return None;
        }
        if self.playlist.len() == 1 {
            return Some((0, true));
        }
        if self.shuffle {
            // Deterministic step based on generation so repeated calls cycle cleanly.
            let step = ((self.generation.wrapping_mul(2_654_435_761) >> 16) as usize)
                % (self.playlist.len() - 1)
                + 1;
            let next = (self.channel_index + step) % self.playlist.len();
            return Some((next, next == 0));
        }
        let next = (self.channel_index + 1) % self.playlist.len();
        Some((next, next == 0))
    }

    /// Compute the previous playlist index.
    #[must_use]
    pub fn prev_index(&self) -> Option<usize> {
        if self.playlist.is_empty() {
            return None;
        }
        if self.channel_index == 0 {
            Some(self.playlist.len() - 1)
        } else {
            Some(self.channel_index - 1)
        }
    }

    /// Resolve a `POST /api/tv/tune` target (either an existing playlist entry
    /// or a free-play / live-agent launch with NO `--route`).
    ///
    /// # Errors
    /// Returns an error message when no matching playlist entry or runnable title exists.
    pub fn find_tune_target(
        &self,
        index: Option<usize>,
        title: Option<&str>,
        route: Option<&str>,
        agent: Option<bool>,
        human: Option<bool>,
    ) -> Result<TuneTarget, String> {
        if let Some(idx) = index {
            if idx < self.playlist.len() {
                return Ok(TuneTarget::PlaylistIndex(idx));
            }
            return Err(format!(
                "channel index {idx} out of range (playlist_len={})",
                self.playlist.len()
            ));
        }

        let title_trimmed = title.map(str::trim).filter(|s| !s.is_empty());
        let route_trimmed = route.map(str::trim).filter(|s| !s.is_empty());
        if title_trimmed.is_none() && route_trimmed.is_none() {
            return Err("tune requires at least one of `index`, `title`, or `route`".to_owned());
        }

        let want_free_play =
            route_trimmed.is_none() && (agent == Some(true) || human == Some(true));
        if want_free_play {
            if let Some(title_q) = title_trimmed {
                let resolved = resolve_title_key(title_q, &self.runnable_title_info)?;
                let channel_index = self
                    .playlist
                    .iter()
                    .position(|e| e.title_key == resolved.key);
                return Ok(TuneTarget::FreePlay {
                    title: resolved,
                    channel_index,
                });
            }
        }

        let matches_title = |entry: &PlaylistEntry, q: &str| {
            entry.title_key.eq_ignore_ascii_case(q)
                || entry.title_key.strip_prefix("lego-") == Some(q)
                || entry.title_name.eq_ignore_ascii_case(q)
        };
        let title_lower = title_trimmed.map(str::to_ascii_lowercase);
        for (idx, entry) in self.playlist.iter().enumerate() {
            let title_ok = title_lower
                .as_deref()
                .is_none_or(|q| matches_title(entry, q));
            let route_ok = route_trimmed.is_none_or(|q| entry.route_name.eq_ignore_ascii_case(q));
            if title_ok && route_ok {
                return Ok(TuneTarget::PlaylistIndex(idx));
            }
        }

        // Fall back to free-play if the caller asked for a runnable title that has no playlist routes.
        if route_trimmed.is_none() {
            if let Some(title_q) = title_trimmed {
                if let Ok(resolved) = resolve_title_key(title_q, &self.runnable_title_info) {
                    return Ok(TuneTarget::FreePlay {
                        title: resolved,
                        channel_index: None,
                    });
                }
            }
        }

        Err(format!(
            "no playlist entry or runnable title matches title={title:?} route={route:?}"
        ))
    }

    /// Replace playlist after a live disk refresh, preserving the current
    /// `(title, route)` index if still present.
    pub fn apply_refreshed_playlist(
        &mut self,
        entries: Vec<PlaylistEntry>,
        runnable_titles: Vec<RunnableTitle>,
    ) {
        let current_pair = self
            .now_playing
            .as_ref()
            .map(|np| (np.title.clone(), np.route.clone()));
        self.playlist = entries;
        self.runnable_titles = runnable_titles.iter().map(|t| t.key.clone()).collect();
        self.runnable_title_info = runnable_titles;
        if let Some((title, route)) = current_pair {
            if let Some(pos) = self
                .playlist
                .iter()
                .position(|e| e.title_key == title && e.route_name == route)
            {
                self.channel_index = pos;
            } else if self.channel_index >= self.playlist.len() {
                self.channel_index = 0;
            }
        } else if self.channel_index >= self.playlist.len() {
            self.channel_index = 0;
        }
        self.bump_urgent();
    }

    /// Set or toggle `shuffle`.
    pub fn set_shuffle(&mut self, enabled: Option<bool>) {
        self.shuffle = enabled.unwrap_or(!self.shuffle);
        self.bump_urgent();
    }

    /// Set or toggle `cycle_paused`.
    pub fn set_cycle_paused(&mut self, paused: Option<bool>) {
        self.cycle_paused = paused.unwrap_or(!self.cycle_paused);
        self.bump_urgent();
    }

    /// Serialize `GET /api/tv/status` JSON payload.
    #[must_use]
    pub fn status_json(&self, now_ms: u64) -> String {
        let mut out = String::with_capacity(512);
        out.push_str("{\"ok\":true,\"mode\":");
        write_json_str(&mut out, self.mode.as_str());
        let _ = write!(
            out,
            ",\"channel_index\":{},\"generation\":{},\"now_playing\":",
            self.channel_index, self.generation
        );
        match &self.now_playing {
            Some(np) => {
                let started_secs = now_ms.saturating_sub(np.started_at_ms) / 1000;
                out.push_str("{\"title\":");
                write_json_str(&mut out, &np.title);
                out.push_str(",\"title_name\":");
                write_json_str(&mut out, &np.title_name);
                out.push_str(",\"route\":");
                write_json_str(&mut out, &np.route);
                out.push_str(",\"source\":");
                write_json_str(&mut out, &np.source);
                let _ = write!(
                    out,
                    ",\"max_flip\":{},\"events\":{},\"started_secs\":{},\"route_active\":{},\"flips\":{},\"declared_ms\":{}}}",
                    np.max_flip, np.events, started_secs, np.route_active, np.flips, np.declared_ms
                );
            }
            None => out.push_str("null"),
        }

        out.push_str(",\"up_next\":");
        match self
            .next_index()
            .and_then(|(idx, _)| self.playlist.get(idx).map(|entry| (idx, entry)))
        {
            Some((idx, entry)) => {
                out.push_str("{\"index\":");
                let _ = write!(out, "{idx},\"title\":");
                write_json_str(&mut out, &entry.title_key);
                out.push_str(",\"title_name\":");
                write_json_str(&mut out, &entry.title_name);
                out.push_str(",\"route\":");
                write_json_str(&mut out, &entry.route_name);
                out.push_str(",\"source\":");
                write_json_str(&mut out, entry.source.label());
                let _ = write!(
                    out,
                    ",\"max_flip\":{},\"events\":{}}}",
                    entry.max_flip, entry.events
                );
            }
            None => out.push_str("null"),
        }

        let _ = write!(
            out,
            ",\"shuffle\":{},\"cycle_paused\":{},\"agent_claimed\":{},\"runnable_titles\":[",
            self.shuffle, self.cycle_paused, self.agent_claimed
        );
        for (i, title) in self.runnable_titles.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            write_json_str(&mut out, title);
        }
        let _ = write!(out, "],\"playlist_len\":{}}}", self.playlist.len());
        out
    }

    /// Serialize `GET /api/tv/playlist` JSON payload.
    #[must_use]
    pub fn playlist_json(&self) -> String {
        let mut out = String::with_capacity(256 + self.playlist.len() * 128);
        let _ = write!(
            out,
            "{{\"ok\":true,\"channel_index\":{},\"playlist_len\":{},\"runnable_titles\":[",
            self.channel_index,
            self.playlist.len()
        );
        for (i, title) in self.runnable_titles.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            write_json_str(&mut out, title);
        }
        out.push_str("],\"entries\":[");
        for (idx, entry) in self.playlist.iter().enumerate() {
            if idx > 0 {
                out.push(',');
            }
            let _ = write!(out, "{{\"index\":{idx},\"title\":");
            write_json_str(&mut out, &entry.title_key);
            out.push_str(",\"title_name\":");
            write_json_str(&mut out, &entry.title_name);
            out.push_str(",\"route\":");
            write_json_str(&mut out, &entry.route_name);
            out.push_str(",\"source\":");
            write_json_str(&mut out, entry.source.label());
            let _ = write!(
                out,
                ",\"max_flip\":{},\"events\":{}}}",
                entry.max_flip, entry.events
            );
        }
        out.push_str("]}");
        out
    }
}

/// Thread-safe shared wrapper around [`TvState`] with `Condvar` change wakeup.
#[derive(Clone)]
pub struct SharedState {
    inner: Arc<(Mutex<TvState>, Condvar)>,
    origin: Instant,
}

impl SharedState {
    #[must_use]
    pub fn new(state: TvState) -> Self {
        Self {
            inner: Arc::new((Mutex::new(state), Condvar::new())),
            origin: Instant::now(),
        }
    }

    /// Monotonic milliseconds elapsed since this [`SharedState`] was created.
    #[must_use]
    pub fn now_ms(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    pub fn read<R>(&self, f: impl FnOnce(&TvState) -> R) -> R {
        let guard = match self.inner.0.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        f(&guard)
    }

    pub fn write<R>(&self, f: impl FnOnce(&mut TvState) -> R) -> R {
        let res = {
            let mut guard = match self.inner.0.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            f(&mut guard)
        };
        self.inner.1.notify_all();
        res
    }

    /// Wake all waiters (used on shutdown).
    pub fn notify_all(&self) {
        self.inner.1.notify_all();
    }

    #[must_use]
    pub fn generation(&self) -> u64 {
        self.read(|s| s.generation)
    }

    #[must_use]
    pub fn active_child(&self) -> (u64, Option<SocketAddr>) {
        self.read(|s| {
            (
                s.generation,
                s.now_playing.as_ref().and_then(|np| np.child_addr),
            )
        })
    }

    #[must_use]
    pub fn status_json_at(&self, now_ms: u64) -> String {
        self.read(|s| s.status_json(now_ms))
    }

    #[must_use]
    pub fn status_json(&self) -> String {
        let now_ms = self.now_ms();
        self.status_json_at(now_ms)
    }

    #[must_use]
    pub fn playlist_json(&self) -> String {
        self.read(TvState::playlist_json)
    }

    /// Wait up to `timeout` for `state_version` to advance beyond `last_version`.
    /// Returns `(state_version, urgent_version)`.
    #[must_use]
    pub fn wait_for_change(&self, last_version: u64, timeout: Duration) -> (u64, u64) {
        let guard = match self.inner.0.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard.state_version != last_version {
            return (guard.state_version, guard.urgent_version);
        }
        let guard = match self.inner.1.wait_timeout(guard, timeout) {
            Ok((g, _)) => g,
            Err(poisoned) => poisoned.into_inner().0,
        };
        (guard.state_version, guard.urgent_version)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playlist::RouteSource;
    use lego_legacy_core::control::json::parse_json;

    fn sample_state(agent_idle_secs: u64) -> TvState {
        let entries = vec![
            PlaylistEntry {
                title_key: "lego-racers".to_owned(),
                title_name: "LEGO Racers".to_owned(),
                route_name: "first-race".to_owned(),
                source: RouteSource::Bundled(""),
                max_flip: 1000,
                events: 25,
            },
            PlaylistEntry {
                title_key: "lego-island".to_owned(),
                title_name: "LEGO Island".to_owned(),
                route_name: "pizza-delivery".to_owned(),
                source: RouteSource::Bundled(""),
                max_flip: 800,
                events: 15,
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
        TvState::new(entries, titles, false, agent_idle_secs)
    }

    #[test]
    fn three_mode_transitions_preserve_agent_claim_across_human_takeover() {
        let mut st = sample_state(300);
        let t0 = 10_000u64;
        assert_eq!(st.mode, TvMode::Script);
        assert!(!st.agent_claimed);

        // 1. Human takeover mid-Script -> Human -> release -> Script.
        assert_eq!(st.human_takeover(), ChildModeEffect::HumanTakeover);
        assert_eq!(st.mode, TvMode::Human);
        assert!(!st.agent_claimed);
        st.human_release(t0 + 5_000);
        assert_eq!(st.mode, TvMode::Script);

        // 2. Agent claim from Script -> Agent + AbortRoute.
        assert_eq!(st.claim_agent(t0 + 10_000), ChildModeEffect::AbortRoute);
        assert_eq!(st.mode, TvMode::Agent);
        assert!(st.agent_claimed);

        // Repeated agent claim while already Agent refreshes activity without re-aborting.
        assert_eq!(st.claim_agent(t0 + 12_000), ChildModeEffect::None);
        assert_eq!(st.mode, TvMode::Agent);

        // 3. Human takeover mid-Agent -> Human (preserving agent_claimed) -> release -> Agent!
        assert_eq!(st.human_takeover(), ChildModeEffect::HumanTakeover);
        assert_eq!(st.mode, TvMode::Human);
        assert!(st.agent_claimed);

        st.human_release(t0 + 20_000);
        assert_eq!(st.mode, TvMode::Agent);
        assert!(st.agent_claimed);

        // 4. Explicit agent release -> Script.
        st.release_agent();
        assert_eq!(st.mode, TvMode::Script);
        assert!(!st.agent_claimed);
    }

    #[test]
    fn agent_idle_timeout_returns_to_script() {
        let mut st = sample_state(60);
        let t0 = 5_000u64;
        assert_eq!(st.claim_agent(t0), ChildModeEffect::AbortRoute);
        assert!(!st.check_agent_idle(t0 + 59_999));
        assert_eq!(st.mode, TvMode::Agent);

        assert!(st.check_agent_idle(t0 + 60_000));
        assert_eq!(st.mode, TvMode::Script);
        assert!(!st.agent_claimed);

        // Disabled idle timeout (`0`) never times out.
        let mut disabled = sample_state(0);
        assert_eq!(disabled.claim_agent(t0), ChildModeEffect::AbortRoute);
        assert!(!disabled.check_agent_idle(t0 + 100_000_000));
        assert_eq!(disabled.mode, TvMode::Agent);
    }

    #[test]
    fn status_and_playlist_json_serialize_all_required_fields() -> Result<(), String> {
        let mut st = sample_state(300);
        let now_ms = 1_000u64;
        let first = st.playlist.first().cloned().ok_or("missing entry")?;
        let addr: SocketAddr = "127.0.0.1:41234"
            .parse()
            .map_err(|e: std::net::AddrParseError| e.to_string())?;
        st.begin_segment(0, &first, addr, now_ms);
        st.update_telemetry(true, Some(123), 4560);

        let status_val = parse_json(&st.status_json(now_ms + 3_000))?;
        let obj = status_val
            .as_object()
            .ok_or("status JSON is not an object")?;
        assert_eq!(obj.get("ok").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(obj.get("mode").and_then(|v| v.as_str()), Some("script"));
        assert_eq!(obj.get("channel_index").and_then(|v| v.as_u64()), Some(0));
        assert_eq!(obj.get("generation").and_then(|v| v.as_u64()), Some(1));
        assert_eq!(obj.get("playlist_len").and_then(|v| v.as_u64()), Some(2));
        assert_eq!(obj.get("shuffle").and_then(|v| v.as_bool()), Some(false));
        assert_eq!(
            obj.get("cycle_paused").and_then(|v| v.as_bool()),
            Some(false)
        );
        assert_eq!(
            obj.get("agent_claimed").and_then(|v| v.as_bool()),
            Some(false)
        );
        let np = obj
            .get("now_playing")
            .and_then(|v| v.as_object())
            .ok_or("missing now_playing")?;
        assert_eq!(
            np.get("title").and_then(|v| v.as_str()),
            Some("lego-racers")
        );
        assert_eq!(np.get("route").and_then(|v| v.as_str()), Some("first-race"));
        assert_eq!(np.get("flips").and_then(|v| v.as_u64()), Some(123));
        assert_eq!(np.get("declared_ms").and_then(|v| v.as_u64()), Some(4560));
        assert_eq!(np.get("started_secs").and_then(|v| v.as_u64()), Some(3));
        assert_eq!(np.get("route_active").and_then(|v| v.as_bool()), Some(true));

        let playlist_val = parse_json(&st.playlist_json())?;
        let pobj = playlist_val
            .as_object()
            .ok_or("playlist JSON is not an object")?;
        assert_eq!(pobj.get("playlist_len").and_then(|v| v.as_u64()), Some(2));
        let entries = pobj
            .get("entries")
            .and_then(|v| v.as_array())
            .ok_or("missing entries")?;
        assert_eq!(entries.len(), 2);
        Ok(())
    }

    #[test]
    fn tune_target_supports_free_play_without_route_and_explicit_route() -> Result<(), String> {
        let mut st = sample_state(300);
        // Add a third runnable title with NO playlist entries.
        st.runnable_titles.push("lego-chess".to_owned());
        st.runnable_title_info.push(RunnableTitle {
            key: "lego-chess".to_owned(),
            name: "LEGO Chess".to_owned(),
        });

        // Tuning with `agent: true` and no `route` produces FreePlay (no --route race).
        let agent_target = st.find_tune_target(None, Some("racers"), None, Some(true), None)?;
        assert_eq!(
            agent_target,
            TuneTarget::FreePlay {
                title: RunnableTitle {
                    key: "lego-racers".to_owned(),
                    name: "LEGO Racers".to_owned(),
                },
                channel_index: Some(0),
            }
        );

        // Tuning with `human: true` and explicit `route` selects that playlist entry.
        let explicit = st.find_tune_target(
            None,
            Some("lego-island"),
            Some("pizza-delivery"),
            None,
            Some(true),
        )?;
        assert_eq!(explicit, TuneTarget::PlaylistIndex(1));

        // Tuning a runnable title with zero playlist entries falls back to FreePlay.
        let no_route_title = st.find_tune_target(None, Some("chess"), None, None, None)?;
        assert_eq!(
            no_route_title,
            TuneTarget::FreePlay {
                title: RunnableTitle {
                    key: "lego-chess".to_owned(),
                    name: "LEGO Chess".to_owned(),
                },
                channel_index: None,
            }
        );

        assert_eq!(TvMode::Script.child_switch_effect(), ChildModeEffect::None);
        assert_eq!(
            TvMode::Agent.child_switch_effect(),
            ChildModeEffect::AbortRoute
        );
        assert_eq!(
            TvMode::Human.child_switch_effect(),
            ChildModeEffect::HumanTakeover
        );
        Ok(())
    }

    #[test]
    fn guards_free_play_index_clamps_failed_advance_and_clears_agent_with_human_tune(
    ) -> Result<(), String> {
        let mut st = sample_state(300);
        let addr: SocketAddr = "127.0.0.1:41235"
            .parse()
            .map_err(|e: std::net::AddrParseError| e.to_string())?;
        let title = RunnableTitle {
            key: "lego-racers".to_owned(),
            name: "LEGO Racers".to_owned(),
        };

        // 1. Out-of-bounds `channel_index` in `begin_free_play_segment` is ignored.
        st.channel_index = 1;
        st.begin_free_play_segment(Some(99), &title, addr, 1000);
        assert_eq!(st.channel_index, 1);
        // Valid in-bounds index updates `channel_index`.
        st.begin_free_play_segment(Some(0), &title, addr, 2000);
        assert_eq!(st.channel_index, 0);

        // 2. Clamped channel index stays in bounds on non-empty and empty playlists.
        st.set_channel_index_clamped(5);
        assert_eq!(st.channel_index, 1);
        st.playlist.clear();
        st.set_channel_index_clamped(5);
        assert_eq!(st.channel_index, 0);
        st.begin_free_play_segment(Some(0), &title, addr, 3000);
        assert_eq!(st.channel_index, 0);

        // 3. `apply_tune_mode` with `human=Some(true)` and `agent=Some(false)` clears agent claim.
        let _ = st.claim_agent(4000);
        assert!(st.agent_claimed);
        assert_eq!(st.last_agent_activity_ms, Some(4000));
        st.apply_tune_mode(Some(false), Some(true), 5000);
        assert_eq!(st.mode, TvMode::Human);
        assert!(!st.agent_claimed);
        assert_eq!(st.last_agent_activity_ms, None);
        st.human_release(6000);
        assert_eq!(st.mode, TvMode::Script);
        Ok(())
    }
}
