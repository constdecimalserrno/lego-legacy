//! Route discovery, disk-over-bundled merging, title probing, and playlist
//! ranking for `lego-tv` (#461).

use lego_legacy_catalog::{BundledRoute, BUNDLED_ROUTES, TITLES};
use lego_legacy_core::disc;
use lego_legacy_core::hash::sha256_hex;
use lego_legacy_core::roster::{self, Found};
use lego_legacy_core::route::Route;
use lego_legacy_core::title::EntryImage;
use lego_legacy_core::Title;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Playlist ordering strategy (`--channel`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChannelMode {
    /// Every qualifying route across runnable titles, ranked longest first.
    #[default]
    All,
    /// Single longest qualifying route per runnable title, ranked longest first.
    Longest,
    /// Shuffled rotation of qualifying routes.
    Shuffle,
}

impl ChannelMode {
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "all" => Some(Self::All),
            "longest" => Some(Self::Longest),
            "shuffle" => Some(Self::Shuffle),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Longest => "longest",
            Self::Shuffle => "shuffle",
        }
    }
}

/// Backing storage for one discovered route.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RouteSource {
    /// Live `.route` file on disk.
    Disk(PathBuf),
    /// Compile-time bundled route from `lego_legacy_catalog::BUNDLED_ROUTES`.
    Bundled(&'static str),
    /// Synthetic in-memory route (used in unit/stub tests).
    Inline(String),
}

impl RouteSource {
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Disk(_) => "disk",
            Self::Bundled(_) => "bundled",
            Self::Inline(_) => "inline",
        }
    }
}

/// One runnable title entry known to the playlist builder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunnableTitle {
    pub key: String,
    pub name: String,
}

/// One scheduled segment in the TV playlist.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaylistEntry {
    pub title_key: String,
    pub title_name: String,
    pub route_name: String,
    pub source: RouteSource,
    pub max_flip: u64,
    pub events: usize,
}

/// Parsed route metrics used for ranking and stub filtering.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RouteStats {
    pub events: usize,
    pub max_flip: u64,
}

/// Configuration for building and refreshing a playlist.
#[derive(Clone, Debug)]
pub struct PlaylistConfig {
    pub routes_dirs: Vec<PathBuf>,
    pub include_default_disk_roots: bool,
    pub data_dir: Option<PathBuf>,
    pub title_filter: Option<String>,
    pub explicit_route: Option<PathBuf>,
    pub channel: ChannelMode,
    pub include_short: bool,
    /// Optional explicit runnable title list (bypasses disc probing for tests).
    pub runnable_override: Option<Vec<RunnableTitle>>,
    /// Optional custom bundled routes slice (defaults to `BUNDLED_ROUTES`).
    pub bundled_routes: &'static [BundledRoute],
    /// Optional deterministic shuffle seed (defaults to wall-clock entropy).
    pub shuffle_seed: Option<u64>,
}

impl Default for PlaylistConfig {
    fn default() -> Self {
        Self {
            routes_dirs: Vec::new(),
            include_default_disk_roots: true,
            data_dir: None,
            title_filter: None,
            explicit_route: None,
            channel: ChannelMode::All,
            include_short: false,
            runnable_override: None,
            bundled_routes: BUNDLED_ROUTES,
            shuffle_seed: None,
        }
    }
}

/// One audio-asset probe note for a title (Red Book CD audio or General MIDI
/// bank), matching the `lego-legacy` launcher roster probe (#496).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioNote {
    pub text: String,
    pub missing: bool,
}

/// Disc verification status for one catalog title (#496).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiscStatus {
    Ready,
    Missing,
    Wrapped,
    Mismatch,
    Error,
}

impl DiscStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Missing => "missing",
            Self::Wrapped => "wrapped",
            Self::Mismatch => "mismatch",
            Self::Error => "error",
        }
    }
}

/// Full probe status for one title in `lego_legacy_catalog::TITLES` (1..=9) (#496).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RosterEntry {
    pub index: usize,
    pub key: String,
    pub short_key: String,
    pub name: String,
    pub pressing: String,
    pub expected_path: String,
    pub status: DiscStatus,
    pub status_detail: String,
    pub binary_available: bool,
    pub route_count: usize,
    pub audio_notes: Vec<AudioNote>,
}

impl RosterEntry {
    #[must_use]
    pub const fn is_ready(&self) -> bool {
        matches!(self.status, DiscStatus::Ready)
    }
}

/// Result of scanning and ranking the playlist.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltPlaylist {
    pub runnable_titles: Vec<RunnableTitle>,
    pub entries: Vec<PlaylistEntry>,
    pub roster: Vec<RosterEntry>,
}

/// Map a [`Found`] disc probe outcome to `(DiscStatus, status_detail)`.
#[must_use]
pub fn classify_found(found: &Found) -> (DiscStatus, String) {
    match found {
        Found::Runnable { pressing } => (DiscStatus::Ready, pressing.clone()),
        Found::Absent { looked_at } => (DiscStatus::Missing, format!("no rip at {looked_at}")),
        Found::Wrapped { pressing, scheme } => (
            DiscStatus::Wrapped,
            format!("{pressing} is wrapped in {scheme} and will not be run"),
        ),
        Found::WrongBytes { pressing, found } => {
            let prefix: String = found.chars().take(16).collect();
            (
                DiscStatus::Mismatch,
                format!("{pressing} holds different bytes ({prefix}...)"),
            )
        }
        Found::Unreadable { why } => (DiscStatus::Error, why.clone()),
    }
}

/// Check whether `key` (with platform executable suffix) exists beside `exe_dir`
/// or in any directory listed in `path_var` (matching `launcher/src/main.rs`).
#[must_use]
pub fn binary_available_in(key: &str, exe_dir: Option<&Path>, path_var: Option<&OsStr>) -> bool {
    let file_name = format!("{key}{}", std::env::consts::EXE_SUFFIX);
    if exe_dir.is_some_and(|dir| dir.join(&file_name).is_file()) {
        return true;
    }
    path_var.is_some_and(|paths| {
        std::env::split_paths(paths)
            .filter(|dir| !dir.as_os_str().is_empty())
            .any(|dir| dir.join(&file_name).is_file())
    })
}

fn open_red_book_in(disc_dir: &str, pressing: &str, data_dir: Option<&Path>) -> Result<(), String> {
    let Some(root) = data_dir else {
        return disc::open_red_book(disc_dir, pressing)
            .map(|_| ())
            .map_err(|e| e.to_string());
    };
    let image = root
        .join(disc_dir)
        .join(pressing)
        .join(format!("{pressing}.iso"));
    let (cue_path, bin) = (image.with_extension("cue"), image.with_extension("bin"));
    let missing = |path: &Path, e: io::Error| match e.kind() {
        io::ErrorKind::NotFound => disc::DiscError::Missing(path.to_path_buf()),
        _ => disc::DiscError::Io(e),
    };
    let _cue = std::fs::read_to_string(&cue_path).map_err(|e| missing(&cue_path, e).to_string())?;
    let _len = std::fs::metadata(&bin)
        .map_err(|e| missing(&bin, e).to_string())?
        .len();
    Ok(())
}

fn find_bank_in(
    places: &'static [EntryImage],
    data_dir: Option<&Path>,
) -> Result<&'static EntryImage, String> {
    let Some(root) = data_dir else {
        return roster::find_bank(places).map(|(place, _)| place);
    };
    let mut held = Vec::new();
    for place in places {
        let path = root
            .join(place.disc_dir)
            .join(place.pressing)
            .join(format!("{}.iso", place.pressing));
        let mut iso = match disc::Iso::open(&path) {
            Ok(iso) => iso,
            Err(disc::DiscError::Missing(_)) => continue,
            Err(e) => {
                held.push(format!("the {} rip will not open: {e}", place.pressing));
                continue;
            }
        };
        match place.read(&mut iso) {
            Ok(bytes) => {
                let got = sha256_hex(&bytes);
                if got == place.sha256 {
                    return Ok(place);
                }
                let prefix: String = got.chars().take(16).collect();
                held.push(format!(
                    "the {} rip holds other bytes at {} ({prefix}…)",
                    place.pressing, place.path
                ));
            }
            Err(e) => held.push(format!(
                "the {} rip will not give it up: {e}",
                place.pressing
            )),
        }
    }
    if held.is_empty() {
        return Err(match places {
            [] => "no bank pressings declared".to_owned(),
            [only] => format!("no rip of the {} pressing", only.pressing),
            many => {
                let pressings: Vec<&str> = many.iter().map(|p| p.pressing).collect();
                format!("no rip of the {} pressings", pressings.join(", "))
            }
        });
    }
    Err(held.join("; "))
}

fn expected_iso_path(title: &Title) -> String {
    format!(
        "game-data/{}/{}/{}.iso",
        title.image.disc_dir, title.image.pressing, title.image.pressing
    )
}

/// Probe every title in `titles` (1-based catalog order) using injected disc,
/// sibling binary, Red Book audio, and General MIDI bank probes (#496).
#[must_use]
pub fn discover_roster_with<FFound, FBin, FRedBook, FBank>(
    titles: &[&Title],
    mut probe_found: FFound,
    mut probe_binary: FBin,
    mut probe_red_book: FRedBook,
    mut probe_bank: FBank,
) -> Vec<RosterEntry>
where
    FFound: FnMut(&Title) -> Found,
    FBin: FnMut(&str) -> bool,
    FRedBook: FnMut(&str, &str) -> Result<(), String>,
    FBank: FnMut(&'static [EntryImage]) -> Result<&'static EntryImage, String>,
{
    titles
        .iter()
        .enumerate()
        .map(|(idx, title)| {
            let found = probe_found(title);
            let (status, status_detail) = classify_found(&found);
            let binary_available = probe_binary(title.key);
            let mut audio_notes = Vec::new();
            if let Some(pressing) = title.red_book {
                match probe_red_book(title.image.disc_dir, pressing) {
                    Err(e) => audio_notes.push(AudioNote {
                        text: format!("music: {pressing} Red Book missing ({e})"),
                        missing: true,
                    }),
                    Ok(()) if pressing != title.image.pressing => audio_notes.push(AudioNote {
                        text: format!("music: {pressing} (Red Book)"),
                        missing: false,
                    }),
                    Ok(()) => {}
                }
            }
            if let Some(first) = title.bank.first() {
                match probe_bank(title.bank) {
                    Ok(place) => {
                        let file = place.path.rsplit('/').next().unwrap_or(place.path);
                        audio_notes.push(AudioNote {
                            text: format!("music: {file} from {}", place.pressing),
                            missing: false,
                        });
                    }
                    Err(why) => {
                        let file = first.path.rsplit('/').next().unwrap_or(first.path);
                        audio_notes.push(AudioNote {
                            text: format!("music: needs {file} ({why})"),
                            missing: true,
                        });
                    }
                }
            }
            let short_key = title
                .key
                .strip_prefix("lego-")
                .unwrap_or(title.key)
                .to_owned();
            RosterEntry {
                index: idx + 1,
                key: title.key.to_owned(),
                short_key,
                name: title.name.to_owned(),
                pressing: title.image.pressing.to_owned(),
                expected_path: expected_iso_path(title),
                status,
                status_detail,
                binary_available,
                route_count: 0,
                audio_notes,
            }
        })
        .collect()
}

/// Probe every title in `lego_legacy_catalog::TITLES` (all 9 titles in catalog
/// order 1..=9) against `data_dir` (or `LEGO_LEGACY_GAME_DATA` / `game-data`)
/// for disc status, sibling binary availability, and audio assets (#496).
#[must_use]
pub fn discover_roster(data_dir: Option<&Path>) -> Vec<RosterEntry> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let path_var = std::env::var_os("PATH");
    discover_roster_with(
        TITLES,
        |title| look_for_in(title, data_dir),
        |key| binary_available_in(key, exe_dir.as_deref(), path_var.as_deref()),
        |disc_dir, pressing| open_red_book_in(disc_dir, pressing, data_dir),
        |places| find_bank_in(places, data_dir),
    )
}

/// Synthesize a deterministic 9-title roster from a test `runnable_override`
/// without probing host discs or `PATH`.
#[must_use]
pub fn roster_from_runnable_override(runnable: &[RunnableTitle]) -> Vec<RosterEntry> {
    let ready_keys: BTreeSet<&str> = runnable.iter().map(|t| t.key.as_str()).collect();
    TITLES
        .iter()
        .enumerate()
        .map(|(idx, title)| {
            let expected_path = expected_iso_path(title);
            let is_ready = ready_keys.contains(title.key);
            let (status, status_detail) = if is_ready {
                (DiscStatus::Ready, title.image.pressing.to_owned())
            } else {
                (DiscStatus::Missing, format!("no rip at {expected_path}"))
            };
            RosterEntry {
                index: idx + 1,
                key: title.key.to_owned(),
                short_key: title
                    .key
                    .strip_prefix("lego-")
                    .unwrap_or(title.key)
                    .to_owned(),
                name: title.name.to_owned(),
                pressing: title.image.pressing.to_owned(),
                expected_path,
                status,
                status_detail,
                binary_available: is_ready,
                route_count: 0,
                audio_notes: Vec::new(),
            }
        })
        .collect()
}

/// Attach `route_count` to each roster entry from discovered playlist entries.
pub fn attach_roster_route_counts(roster: &mut [RosterEntry], entries: &[PlaylistEntry]) {
    for item in roster.iter_mut() {
        item.route_count = entries.iter().filter(|e| e.title_key == item.key).count();
    }
}

/// Probe `title` against `data_dir` (or `LEGO_LEGACY_GAME_DATA` / `game-data` when `None`).
#[must_use]
pub fn look_for_in(title: &Title, data_dir: Option<&Path>) -> Found {
    let Some(root) = data_dir else {
        return roster::look_for(title);
    };
    let path = root
        .join(title.image.disc_dir)
        .join(title.image.pressing)
        .join(format!("{}.iso", title.image.pressing));
    let mut iso = match disc::Iso::open(&path) {
        Ok(iso) => iso,
        Err(disc::DiscError::Missing(_)) => {
            return Found::Absent {
                looked_at: path.display().to_string(),
            };
        }
        Err(e) => return Found::Unreadable { why: e.to_string() },
    };
    if title.declared.joliet {
        if let Err(e) = iso.read_joliet() {
            return Found::Unreadable { why: e.to_string() };
        }
    }
    match title.image.read(&mut iso) {
        Ok(bytes) => roster::judge(&title.image, &bytes),
        Err(e) => Found::Unreadable {
            why: iso.wall().unwrap_or_else(|| e.to_string()),
        },
    }
}

/// Resolve a full catalog key or unique short/suffix name (matching `lego-legacy` launcher).
///
/// # Errors
/// Returns an error if the query matches zero titles or is ambiguous.
pub fn resolve_title_key(
    query: &str,
    candidates: &[RunnableTitle],
) -> Result<RunnableTitle, String> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return Err("empty title filter".to_owned());
    }

    if let Some(t) = candidates.iter().find(|t| t.key.eq_ignore_ascii_case(&q)) {
        return Ok(t.clone());
    }
    if let Some(t) = candidates
        .iter()
        .find(|t| t.key.strip_prefix("lego-") == Some(q.as_str()))
    {
        return Ok(t.clone());
    }

    let prefix_pat = format!("{q}-");
    let tail_pat = format!("-{q}");
    let matches: Vec<&RunnableTitle> = candidates
        .iter()
        .filter(|t| {
            let short = t.key.strip_prefix("lego-").unwrap_or(&t.key);
            t.key.starts_with(&prefix_pat)
                || t.key.ends_with(&tail_pat)
                || short.starts_with(&prefix_pat)
        })
        .collect();
    match matches.as_slice() {
        [only] => Ok((*only).clone()),
        [] => Err(format!("no runnable title matches `{query}`")),
        many => {
            let names: Vec<&str> = many.iter().map(|t| t.key.as_str()).collect();
            Err(format!(
                "ambiguous title `{query}` (matches: {})",
                names.join(", ")
            ))
        }
    }
}

/// Parse `#lego-legacy-route 1` text and return `(events, max_flip)`.
///
/// # Errors
/// Returns a descriptive error if the route text is malformed.
pub fn parse_route_stats(text: &str) -> Result<RouteStats, String> {
    let route = Route::parse(text).map_err(|e| e.to_string())?;
    let mut max_flip = 0u64;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut words = line.split_whitespace();
        if words.next() == Some("flip") {
            if let Some(num) = words.next().and_then(|w| w.parse::<u64>().ok()) {
                if num > max_flip {
                    max_flip = num;
                }
            }
        }
    }
    Ok(RouteStats {
        events: route.len(),
        max_flip,
    })
}

/// Discover runnable titles according to `config`.
#[must_use]
pub fn discover_runnable_titles(config: &PlaylistConfig) -> Vec<RunnableTitle> {
    if let Some(override_titles) = &config.runnable_override {
        return override_titles
            .iter()
            .map(|t| {
                if !t.name.is_empty() {
                    return t.clone();
                }
                let catalog_name = TITLES
                    .iter()
                    .find(|c| c.key.eq_ignore_ascii_case(&t.key))
                    .map_or_else(|| t.key.clone(), |c| c.name.to_owned());
                RunnableTitle {
                    key: t.key.clone(),
                    name: catalog_name,
                }
            })
            .collect();
    }
    TITLES
        .iter()
        .filter(|t| {
            matches!(
                look_for_in(t, config.data_dir.as_deref()),
                Found::Runnable { .. }
            )
        })
        .map(|t| RunnableTitle {
            key: t.key.to_owned(),
            name: t.name.to_owned(),
        })
        .collect()
}

fn user_routes_dir() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
        if !xdg.is_empty() {
            return Some(PathBuf::from(xdg).join("lego-legacy").join("routes"));
        }
    }
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    if home.is_empty() {
        return None;
    }
    Some(
        PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("lego-legacy")
            .join("routes"),
    )
}

fn scan_route_dir_for_title_with<FList, FRead>(
    dir: &Path,
    title: &RunnableTitle,
    merged: &mut BTreeMap<(String, String), PlaylistEntry>,
    list_dir: &mut FList,
    read_file: &mut FRead,
) where
    FList: FnMut(&Path) -> io::Result<Vec<PathBuf>>,
    FRead: FnMut(&Path) -> io::Result<String>,
{
    let Ok(raw_paths) = list_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = raw_paths
        .into_iter()
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("route"))
        .collect();
    paths.sort();

    for path in paths {
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let key = (title.key.clone(), stem.to_owned());
        if merged.contains_key(&key) {
            continue;
        }
        let Ok(text) = read_file(&path) else {
            eprintln!("lego-tv: warning: failed to read route {}", path.display());
            continue;
        };
        match parse_route_stats(&text) {
            Ok(stats) => {
                merged.insert(
                    key,
                    PlaylistEntry {
                        title_key: title.key.clone(),
                        title_name: title.name.clone(),
                        route_name: stem.to_owned(),
                        source: RouteSource::Disk(path),
                        max_flip: stats.max_flip,
                        events: stats.events,
                    },
                );
            }
            Err(err) => {
                eprintln!(
                    "lego-tv: warning: skipping invalid route {}: {err}",
                    path.display()
                );
            }
        }
    }
}

fn real_list_dir(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let read_dir = std::fs::read_dir(dir)?;
    Ok(read_dir
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .collect())
}

fn infer_title_from_route_path(path: &Path, titles: &[RunnableTitle]) -> Option<RunnableTitle> {
    let components: Vec<String> = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    for comp in components.iter().rev() {
        if let Some(t) = titles.iter().find(|t| t.key.eq_ignore_ascii_case(comp)) {
            return Some(t.clone());
        }
    }
    None
}

fn xorshift64(state: &mut u64) -> u64 {
    let mut x = *state;
    if x == 0 {
        x = 0x9e37_79b9_7f4a_7c15;
    }
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

/// Deterministic Fisher-Yates shuffle using pure-`std` xorshift64.
pub fn shuffle_entries(entries: &mut [PlaylistEntry], seed: u64) {
    if entries.len() <= 1 {
        return;
    }
    let mut state = seed;
    for i in (1..entries.len()).rev() {
        let j = (xorshift64(&mut state) as usize) % (i + 1);
        entries.swap(i, j);
    }
}

fn default_shuffle_seed() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    nanos ^ u64::from(std::process::id()).wrapping_mul(0x517c_c1b7_2722_0a95)
}

/// Scan route roots + bundled routes using injected directory/file readers and
/// fallback shuffle entropy (`PROG-039`), returning the ranked playlist.
///
/// # Errors
/// Returns an error if `--title` does not match any runnable title or if an
/// explicit `--route` file cannot be read, parsed, or associated with a title.
pub fn build_playlist_with<FList, FRead, FSeed>(
    config: &PlaylistConfig,
    mut list_dir: FList,
    mut read_file: FRead,
    fallback_seed: FSeed,
) -> Result<BuiltPlaylist, String>
where
    FList: FnMut(&Path) -> io::Result<Vec<PathBuf>>,
    FRead: FnMut(&Path) -> io::Result<String>,
    FSeed: FnOnce() -> u64,
{
    let (all_runnable, mut roster) = if config.runnable_override.is_some() {
        let runnable = discover_runnable_titles(config);
        let roster = roster_from_runnable_override(&runnable);
        (runnable, roster)
    } else {
        let roster = discover_roster(config.data_dir.as_deref());
        let runnable = roster
            .iter()
            .filter(|r| r.is_ready())
            .map(|r| RunnableTitle {
                key: r.key.clone(),
                name: r.name.clone(),
            })
            .collect();
        (runnable, roster)
    };

    // Handle explicit single-route override (`--route <path>`).
    if let Some(route_path) = &config.explicit_route {
        let text = read_file(route_path)
            .map_err(|e| format!("failed to read --route {}: {e}", route_path.display()))?;
        let stats = parse_route_stats(&text)
            .map_err(|e| format!("invalid --route {}: {e}", route_path.display()))?;
        let title = if let Some(filter) = &config.title_filter {
            resolve_title_key(filter, &all_runnable)?
        } else if let Some(inferred) = infer_title_from_route_path(route_path, &all_runnable) {
            inferred
        } else if all_runnable.len() == 1 {
            all_runnable
                .first()
                .cloned()
                .ok_or_else(|| "no runnable title available".to_owned())?
        } else {
            return Err(format!(
                "cannot infer title for `--route {}`; pass `--title <key>`",
                route_path.display()
            ));
        };
        let route_name = route_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("route")
            .to_owned();
        let entry = PlaylistEntry {
            title_key: title.key.clone(),
            title_name: title.name.clone(),
            route_name,
            source: RouteSource::Disk(route_path.clone()),
            max_flip: stats.max_flip,
            events: stats.events,
        };
        let entries = vec![entry];
        attach_roster_route_counts(&mut roster, &entries);
        return Ok(BuiltPlaylist {
            runnable_titles: vec![title],
            entries,
            roster,
        });
    }

    let selected_titles: Vec<RunnableTitle> = if let Some(filter) = &config.title_filter {
        vec![resolve_title_key(filter, &all_runnable)?]
    } else {
        all_runnable
    };

    let mut merged: BTreeMap<(String, String), PlaylistEntry> = BTreeMap::new();

    // 1. Explicit `--routes-dir` directories in CLI order (highest priority).
    for root in &config.routes_dirs {
        for title in &selected_titles {
            scan_route_dir_for_title_with(
                &root.join(&title.key),
                title,
                &mut merged,
                &mut list_dir,
                &mut read_file,
            );
            scan_route_dir_for_title_with(
                &root.join(&title.key).join("routes"),
                title,
                &mut merged,
                &mut list_dir,
                &mut read_file,
            );
            scan_route_dir_for_title_with(
                &root.join("titles").join(&title.key).join("routes"),
                title,
                &mut merged,
                &mut list_dir,
                &mut read_file,
            );
        }
    }

    // 2. `./titles/<key>/routes/` and `~/.local/share/lego-legacy/routes/<key>/`.
    if config.include_default_disk_roots {
        for title in &selected_titles {
            scan_route_dir_for_title_with(
                &Path::new("titles").join(&title.key).join("routes"),
                title,
                &mut merged,
                &mut list_dir,
                &mut read_file,
            );
        }
        if let Some(user_root) = user_routes_dir() {
            for title in &selected_titles {
                scan_route_dir_for_title_with(
                    &user_root.join(&title.key),
                    title,
                    &mut merged,
                    &mut list_dir,
                    &mut read_file,
                );
            }
        }
    }

    // 3. Fallback to compile-time `BUNDLED_ROUTES` (lowest priority; overridden by disk).
    let selected_map: BTreeMap<&str, &RunnableTitle> = selected_titles
        .iter()
        .map(|t| (t.key.as_str(), t))
        .collect();
    for bundled in config.bundled_routes {
        let Some(title) = selected_map.get(bundled.title) else {
            continue;
        };
        let key = (title.key.clone(), bundled.name.to_owned());
        if merged.contains_key(&key) {
            continue;
        }
        if let Ok(stats) = parse_route_stats(bundled.text) {
            merged.insert(
                key,
                PlaylistEntry {
                    title_key: title.key.clone(),
                    title_name: title.name.clone(),
                    route_name: bundled.name.to_owned(),
                    source: RouteSource::Bundled(bundled.text),
                    max_flip: stats.max_flip,
                    events: stats.events,
                },
            );
        }
    }

    // Filter out 0-event stubs unless `--include-short`.
    let mut entries: Vec<PlaylistEntry> = merged
        .into_values()
        .filter(|e| config.include_short || e.events > 0)
        .collect();

    // Rank longest gameplay routes first (`max_flip` desc, `events` desc, deterministic tie-break).
    entries.sort_by(|a, b| {
        b.max_flip
            .cmp(&a.max_flip)
            .then_with(|| b.events.cmp(&a.events))
            .then_with(|| a.title_key.cmp(&b.title_key))
            .then_with(|| a.route_name.cmp(&b.route_name))
    });

    match config.channel {
        ChannelMode::All => {}
        ChannelMode::Longest => {
            let mut seen_titles = BTreeSet::new();
            entries.retain(|e| seen_titles.insert(e.title_key.clone()));
        }
        ChannelMode::Shuffle => {
            let seed = config.shuffle_seed.unwrap_or_else(fallback_seed);
            shuffle_entries(&mut entries, seed);
        }
    }

    attach_roster_route_counts(&mut roster, &entries);

    Ok(BuiltPlaylist {
        runnable_titles: selected_titles,
        entries,
        roster,
    })
}

/// Scan disk route roots + bundled routes and build the ranked playlist.
///
/// # Errors
/// Returns an error if `--title` does not match any runnable title or if an
/// explicit `--route` file cannot be read, parsed, or associated with a title.
pub fn build_playlist(config: &PlaylistConfig) -> Result<BuiltPlaylist, String> {
    build_playlist_with(
        config,
        real_list_dir,
        |path| std::fs::read_to_string(path),
        default_shuffle_seed,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_scratch_dir(name: &str) -> Result<PathBuf, String> {
        let base = std::env::var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let dir = base.join(format!("lego-tv-playlist-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("create test dir {}: {e}", dir.display()))?;
        Ok(dir)
    }

    static TEST_BUNDLED: &[BundledRoute] = &[
        BundledRoute {
            title: "lego-racers",
            name: "first-light",
            text: "#lego-legacy-route 1\n# 0-event stub\n",
        },
        BundledRoute {
            title: "lego-racers",
            name: "first-race",
            text: "#lego-legacy-route 1\nflip 100 key Space down\nflip 120 key Space up\n",
        },
        BundledRoute {
            title: "lego-island",
            name: "pizza-delivery",
            text: "#lego-legacy-route 1\nflip 500 down\nflip 510 up\n",
        },
    ];

    fn stub_runnable() -> Vec<RunnableTitle> {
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

    #[test]
    fn merges_disk_routes_over_bundled_filters_stubs_and_ranks_longest_first() -> Result<(), String>
    {
        let dir = test_scratch_dir("merge-rank")?;
        let racers_dir = dir.join("lego-racers");
        std::fs::create_dir_all(&racers_dir).map_err(|e| e.to_string())?;
        // Override bundled `first-race` with a much longer disk version.
        std::fs::write(
            racers_dir.join("first-race.route"),
            "#lego-legacy-route 1\nflip 900 key Space down\nflip 950 key Space up\n",
        )
        .map_err(|e| e.to_string())?;

        let cfg = PlaylistConfig {
            routes_dirs: vec![dir.clone()],
            include_default_disk_roots: false,
            runnable_override: Some(stub_runnable()),
            bundled_routes: TEST_BUNDLED,
            ..PlaylistConfig::default()
        };

        let built = build_playlist(&cfg)?;
        // 0-event stub `first-light` excluded by default.
        assert_eq!(built.entries.len(), 2);
        let first = built.entries.first().ok_or("missing first entry")?;
        let second = built.entries.get(1).ok_or("missing second entry")?;

        // Disk override of `first-race` (max_flip 950) beats bundled `pizza-delivery` (510).
        assert_eq!(first.title_key, "lego-racers");
        assert_eq!(first.route_name, "first-race");
        assert_eq!(first.max_flip, 950);
        assert_eq!(first.source.label(), "disk");

        assert_eq!(second.title_key, "lego-island");
        assert_eq!(second.route_name, "pizza-delivery");
        assert_eq!(second.max_flip, 510);
        assert_eq!(second.source.label(), "bundled");

        // Adding a brand new longer script on disk enters rotation at rank #1 on refresh.
        let island_dir = dir.join("lego-island");
        std::fs::create_dir_all(&island_dir).map_err(|e| e.to_string())?;
        std::fs::write(
            island_dir.join("marathon.route"),
            "#lego-legacy-route 1\nflip 5000 down\nflip 5010 up\n",
        )
        .map_err(|e| e.to_string())?;

        let refreshed = build_playlist(&cfg)?;
        assert_eq!(refreshed.entries.len(), 3);
        let top = refreshed.entries.first().ok_or("missing top entry")?;
        assert_eq!(top.route_name, "marathon");
        assert_eq!(top.max_flip, 5010);
        assert_eq!(top.source.label(), "disk");

        // `--include-short` brings back the 0-event stub at the bottom.
        let with_short = build_playlist(&PlaylistConfig {
            include_short: true,
            ..cfg.clone()
        })?;
        assert_eq!(with_short.entries.len(), 4);
        assert_eq!(
            with_short.entries.last().map(|e| e.route_name.as_str()),
            Some("first-light")
        );

        // `ChannelMode::Longest` keeps only 1 longest route per title.
        let longest = build_playlist(&PlaylistConfig {
            channel: ChannelMode::Longest,
            ..cfg
        })?;
        assert_eq!(longest.entries.len(), 2);
        assert_eq!(
            longest.entries.first().map(|e| e.route_name.as_str()),
            Some("marathon")
        );
        assert_eq!(
            longest.entries.get(1).map(|e| e.route_name.as_str()),
            Some("first-race")
        );

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn supports_title_short_filter_and_explicit_route() -> Result<(), String> {
        let dir = test_scratch_dir("filter-explicit")?;
        let explicit = dir.join("custom.route");
        std::fs::write(&explicit, "#lego-legacy-route 1\nflip 42 down\n")
            .map_err(|e| e.to_string())?;

        let filtered = build_playlist(&PlaylistConfig {
            include_default_disk_roots: false,
            runnable_override: Some(stub_runnable()),
            bundled_routes: TEST_BUNDLED,
            title_filter: Some("racers".to_owned()),
            ..PlaylistConfig::default()
        })?;
        assert_eq!(filtered.entries.len(), 1);
        assert_eq!(
            filtered.entries.first().map(|e| e.title_key.as_str()),
            Some("lego-racers")
        );

        let explicit_built = build_playlist(&PlaylistConfig {
            include_default_disk_roots: false,
            runnable_override: Some(stub_runnable()),
            bundled_routes: TEST_BUNDLED,
            title_filter: Some("island".to_owned()),
            explicit_route: Some(explicit),
            ..PlaylistConfig::default()
        })?;
        assert_eq!(explicit_built.entries.len(), 1);
        let e = explicit_built.entries.first().ok_or("missing entry")?;
        assert_eq!(e.title_key, "lego-island");
        assert_eq!(e.route_name, "custom");
        assert_eq!(e.max_flip, 42);

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn discover_roster_with_probes_all_nine_titles_statuses_binaries_and_audio_notes(
    ) -> Result<(), String> {
        let roster = discover_roster_with(
            TITLES,
            |title| match title.key {
                "lego-rock-raiders" => Found::Runnable {
                    pressing: title.image.pressing.to_owned(),
                },
                "hotwheels-stunt-track-driver" => Found::Wrapped {
                    pressing: title.image.pressing.to_owned(),
                    scheme: "SafeDisc".to_owned(),
                },
                "lego-alpha-team" => Found::WrongBytes {
                    pressing: title.image.pressing.to_owned(),
                    found: "0123456789abcdef9999999999999999".to_owned(),
                },
                "lego-island" => Found::Unreadable {
                    why: "corrupt iso".to_owned(),
                },
                _ => Found::Absent {
                    looked_at: expected_iso_path(title),
                },
            },
            |key| key == "lego-rock-raiders" || key == "lego-chess",
            |_disc_dir, pressing| {
                if pressing == "original-us" {
                    Ok(())
                } else {
                    Err("no cue sheet".to_owned())
                }
            },
            |places| {
                if let Some(first) = places.first() {
                    Ok(first)
                } else {
                    Err("empty".to_owned())
                }
            },
        );

        assert_eq!(roster.len(), 9);
        for (i, entry) in roster.iter().enumerate() {
            assert_eq!(entry.index, i + 1);
            assert!(entry.expected_path.starts_with("game-data/"));
            assert!(entry.expected_path.ends_with(".iso"));
        }

        let rr = roster.first().ok_or("missing title 1")?;
        assert_eq!(rr.key, "lego-rock-raiders");
        assert_eq!(rr.short_key, "rock-raiders");
        assert_eq!(rr.status, DiscStatus::Ready);
        assert_eq!(rr.status.as_str(), "ready");
        assert_eq!(rr.status_detail, rr.pressing);
        assert!(rr.binary_available);

        let hw = roster.get(1).ok_or("missing title 2")?;
        assert_eq!(hw.key, "hotwheels-stunt-track-driver");
        assert_eq!(hw.short_key, "hotwheels-stunt-track-driver");
        assert_eq!(hw.status, DiscStatus::Wrapped);
        assert_eq!(hw.status.as_str(), "wrapped");
        assert!(hw.status_detail.contains("SafeDisc"));
        assert!(!hw.binary_available);

        let alpha = roster.get(2).ok_or("missing title 3")?;
        assert_eq!(alpha.status, DiscStatus::Mismatch);
        assert_eq!(alpha.status.as_str(), "mismatch");
        assert!(alpha.status_detail.contains("0123456789abcdef"));

        let island = roster.get(3).ok_or("missing title 4")?;
        assert_eq!(island.status, DiscStatus::Error);
        assert_eq!(island.status.as_str(), "error");
        assert_eq!(island.status_detail, "corrupt iso");

        let chess = roster.get(4).ok_or("missing title 5")?;
        assert_eq!(chess.key, "lego-chess");
        assert_eq!(chess.short_key, "chess");
        assert_eq!(chess.status, DiscStatus::Missing);
        assert_eq!(chess.status.as_str(), "missing");
        assert!(chess.status_detail.starts_with("no rip at "));
        assert!(chess.binary_available);
        // LEGO Chess declares a General MIDI bank (`GM16`), which our probe resolved.
        assert!(
            chess
                .audio_notes
                .iter()
                .any(|n| !n.missing && n.text.contains("from")),
            "expected resolved bank note on lego-chess, got {:?}",
            chess.audio_notes
        );

        Ok(())
    }

    #[test]
    fn binary_available_in_checks_exe_dir_and_path() -> Result<(), String> {
        let dir = test_scratch_dir("bin-avail")?;
        let exe_dir = dir.join("exe");
        let path_dir = dir.join("path");
        std::fs::create_dir_all(&exe_dir).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(&path_dir).map_err(|e| e.to_string())?;

        let suffix = std::env::consts::EXE_SUFFIX;
        std::fs::write(exe_dir.join(format!("lego-racers{suffix}")), b"bin")
            .map_err(|e| e.to_string())?;
        std::fs::write(path_dir.join(format!("lego-island{suffix}")), b"bin")
            .map_err(|e| e.to_string())?;
        let joined_path = std::env::join_paths([&path_dir]).map_err(|e| e.to_string())?;

        assert!(binary_available_in(
            "lego-racers",
            Some(&exe_dir),
            Some(joined_path.as_os_str())
        ));
        assert!(binary_available_in(
            "lego-island",
            Some(&exe_dir),
            Some(joined_path.as_os_str())
        ));
        assert!(!binary_available_in(
            "lego-chess",
            Some(&exe_dir),
            Some(joined_path.as_os_str())
        ));

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn discover_roster_with_empty_data_dir_and_build_playlist_route_counts() -> Result<(), String> {
        let dir = test_scratch_dir("roster-empty-data")?;
        let roster = discover_roster(Some(&dir));
        assert_eq!(roster.len(), 9);
        assert!(roster.iter().all(|r| r.status == DiscStatus::Missing));
        // Titles with declared Red Book or GM bank should report missing audio notes.
        assert!(roster
            .iter()
            .any(|r| r.audio_notes.iter().any(|n| n.missing)));

        let built = build_playlist(&PlaylistConfig {
            include_default_disk_roots: false,
            runnable_override: Some(stub_runnable()),
            bundled_routes: TEST_BUNDLED,
            ..PlaylistConfig::default()
        })?;
        assert_eq!(built.roster.len(), 9);
        let racers = built
            .roster
            .iter()
            .find(|r| r.key == "lego-racers")
            .ok_or("missing lego-racers in roster")?;
        assert_eq!(racers.status, DiscStatus::Ready);
        assert_eq!(racers.route_count, 1);
        let island = built
            .roster
            .iter()
            .find(|r| r.key == "lego-island")
            .ok_or("missing lego-island in roster")?;
        assert_eq!(island.status, DiscStatus::Ready);
        assert_eq!(island.route_count, 1);
        let chess = built
            .roster
            .iter()
            .find(|r| r.key == "lego-chess")
            .ok_or("missing lego-chess in roster")?;
        assert_eq!(chess.status, DiscStatus::Missing);
        assert_eq!(chess.route_count, 0);

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
