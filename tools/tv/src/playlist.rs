//! Route discovery, disk-over-bundled merging, title probing, and playlist
//! ranking for `lego-tv` (#461).

use lego_legacy_catalog::{BundledRoute, BUNDLED_ROUTES, TITLES};
use lego_legacy_core::disc;
use lego_legacy_core::roster::{self, Found};
use lego_legacy_core::route::Route;
use lego_legacy_core::Title;
use std::collections::{BTreeMap, BTreeSet};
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

/// Result of scanning and ranking the playlist.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltPlaylist {
    pub runnable_titles: Vec<RunnableTitle>,
    pub entries: Vec<PlaylistEntry>,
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
        return override_titles.clone();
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
    let all_runnable = discover_runnable_titles(config);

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
        return Ok(BuiltPlaylist {
            runnable_titles: vec![title],
            entries: vec![entry],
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

    Ok(BuiltPlaylist {
        runnable_titles: selected_titles,
        entries,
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
}
