//! Command-line parsing for `lego-tv` (#461).

use crate::playlist::ChannelMode;
use std::path::PathBuf;

/// Default HTTP/WS/SSE bind address for `lego-tv`.
pub const DEFAULT_BIND: &str = "127.0.0.1:7777";
/// Default seconds to linger after a route finishes before advancing.
pub const DEFAULT_LINGER_SECS: u64 = 8;
/// Default maximum segment duration in seconds (`0` = unlimited).
pub const DEFAULT_MAX_DURATION_SECS: u64 = 600;
/// Default agent idle timeout in seconds (`0` = disabled).
pub const DEFAULT_AGENT_IDLE_SECS: u64 = 300;

/// Usage text printed by `--help`.
pub const USAGE: &str = "\
usage: lego-tv [flags]

  --bind <HOST:PORT>         HTTP/WS/SSE listen address (default: 127.0.0.1:7777)
  --routes-dir <dir>         scan additional route directory (repeatable; overrides bundled)
  --data-dir <dir>           disc image root (overrides LEGO_LEGACY_GAME_DATA / game-data)
  --title <key>              filter/start on one title (full key or unique short name)
  --route <path>             play one explicit .route file
  --channel all|longest|shuffle
                             playlist ordering mode (default: all)
  --include-short            include 0-event stub routes in rotation
  --linger-secs <u64>        seconds to linger after route completion (default: 8)
  --max-duration <u64>       max seconds per segment; 0 = unlimited (default: 600)
  --agent-idle-secs <u64>    idle seconds before Agent returns to Script; 0 = disabled (default: 300)
  --local-audio              also pass --audio to child title binaries for host speaker output
  --no-session-registry      skip writing ~/.local/state/lego-legacy/sessions/<pid>.json
  --open                     open the TV URL in the system default browser on startup
  --stub                     run built-in deterministic stub child mode (no discs required)
  -V, --version              print version and exit
  -h, --help                 print this help and exit";

/// Parsed daemon configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TvCli {
    pub bind: String,
    pub routes_dirs: Vec<PathBuf>,
    pub data_dir: Option<PathBuf>,
    pub title: Option<String>,
    pub route: Option<PathBuf>,
    pub channel: ChannelMode,
    pub include_short: bool,
    pub linger_secs: u64,
    pub max_duration_secs: u64,
    pub agent_idle_secs: u64,
    pub local_audio: bool,
    pub no_session_registry: bool,
    pub open_browser: bool,
    pub stub: bool,
}

impl Default for TvCli {
    fn default() -> Self {
        Self {
            bind: DEFAULT_BIND.to_owned(),
            routes_dirs: Vec::new(),
            data_dir: None,
            title: None,
            route: None,
            channel: ChannelMode::All,
            include_short: false,
            linger_secs: DEFAULT_LINGER_SECS,
            max_duration_secs: DEFAULT_MAX_DURATION_SECS,
            agent_idle_secs: DEFAULT_AGENT_IDLE_SECS,
            local_audio: false,
            no_session_registry: false,
            open_browser: false,
            stub: false,
        }
    }
}

/// Internal `--stub-child` arguments used when `lego-tv --stub` spawns itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StubChildCli {
    pub title_key: String,
    pub control_bind: String,
    pub route: Option<PathBuf>,
    pub data_root: Option<PathBuf>,
    pub pace_route: bool,
    pub flip_delay_ms: u64,
}

impl Default for StubChildCli {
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

/// Top-level parsed CLI action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParsedCli {
    Help,
    Version,
    Daemon(TvCli),
    StubChild(StubChildCli),
}

fn parse_u64_flag(flag: &str, value: &str) -> Result<u64, String> {
    value
        .parse::<u64>()
        .map_err(|_| format!("`{flag}` requires a non-negative integer, got `{value}`"))
}

fn split_flag_eq(arg: &str) -> (&str, Option<&str>) {
    if arg.starts_with("--") {
        if let Some((flag, val)) = arg.split_once('=') {
            return (flag, Some(val));
        }
    }
    (arg, None)
}

fn next_flag_value(
    raw: &[String],
    idx: &mut usize,
    flag_name: &str,
    inline: Option<&str>,
) -> Result<String, String> {
    if let Some(v) = inline {
        return Ok(v.to_owned());
    }
    let Some(v) = raw.get(*idx + 1) else {
        return Err(format!("`{flag_name}` requires a value"));
    };
    *idx += 1;
    Ok(v.clone())
}

/// Parse command-line arguments (without program name).
///
/// # Errors
/// Returns a descriptive message on unknown flags, missing values, or invalid values.
pub fn parse_args<I, S>(args: I) -> Result<ParsedCli, String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let raw: Vec<String> = args.into_iter().map(Into::into).collect();
    if raw.iter().any(|a| a == "--stub-child") {
        return parse_stub_child_args(&raw).map(ParsedCli::StubChild);
    }

    let mut cfg = TvCli::default();
    let mut i = 0usize;
    while let Some(arg) = raw.get(i) {
        let (flag, inline_val) = split_flag_eq(arg);

        match flag {
            "-h" | "--help" => return Ok(ParsedCli::Help),
            "-V" | "--version" => return Ok(ParsedCli::Version),
            "--bind" => {
                let v = next_flag_value(&raw, &mut i, "--bind", inline_val)?;
                if v.is_empty() || !v.contains(':') {
                    return Err(format!("`--bind` must be HOST:PORT, got `{v}`"));
                }
                cfg.bind = v;
            }
            "--routes-dir" => {
                let v = next_flag_value(&raw, &mut i, "--routes-dir", inline_val)?;
                if v.is_empty() {
                    return Err("`--routes-dir` must not be empty".to_owned());
                }
                cfg.routes_dirs.push(PathBuf::from(v));
            }
            "--data-dir" => {
                let v = next_flag_value(&raw, &mut i, "--data-dir", inline_val)?;
                if v.is_empty() {
                    return Err("`--data-dir` must not be empty".to_owned());
                }
                cfg.data_dir = Some(PathBuf::from(v));
            }
            "--title" => {
                let v = next_flag_value(&raw, &mut i, "--title", inline_val)?;
                if v.is_empty() {
                    return Err("`--title` must not be empty".to_owned());
                }
                cfg.title = Some(v);
            }
            "--route" => {
                let v = next_flag_value(&raw, &mut i, "--route", inline_val)?;
                if v.is_empty() {
                    return Err("`--route` must not be empty".to_owned());
                }
                cfg.route = Some(PathBuf::from(v));
            }
            "--channel" => {
                let v = next_flag_value(&raw, &mut i, "--channel", inline_val)?;
                cfg.channel = ChannelMode::parse(&v)
                    .ok_or_else(|| format!("`--channel` expects all|longest|shuffle, got `{v}`"))?;
            }
            "--include-short" => cfg.include_short = true,
            "--linger-secs" => {
                let v = next_flag_value(&raw, &mut i, "--linger-secs", inline_val)?;
                cfg.linger_secs = parse_u64_flag("--linger-secs", &v)?;
            }
            "--max-duration" => {
                let v = next_flag_value(&raw, &mut i, "--max-duration", inline_val)?;
                cfg.max_duration_secs = parse_u64_flag("--max-duration", &v)?;
            }
            "--agent-idle-secs" => {
                let v = next_flag_value(&raw, &mut i, "--agent-idle-secs", inline_val)?;
                cfg.agent_idle_secs = parse_u64_flag("--agent-idle-secs", &v)?;
            }
            "--local-audio" => cfg.local_audio = true,
            "--no-session-registry" => cfg.no_session_registry = true,
            "--open" => cfg.open_browser = true,
            "--stub" => cfg.stub = true,
            other => return Err(format!("unknown argument `{other}`")),
        }
        i += 1;
    }

    Ok(ParsedCli::Daemon(cfg))
}

fn parse_stub_child_args(raw: &[String]) -> Result<StubChildCli, String> {
    let mut cfg = StubChildCli::default();
    let mut i = 0usize;
    while let Some(arg) = raw.get(i) {
        let (flag, inline_val) = split_flag_eq(arg);
        match flag {
            "--stub-child" | "--headless" | "--no-session-registry" | "--audio" => {}
            "--pace-route" => cfg.pace_route = true,
            "--control-mode" => {
                let _ = next_flag_value(raw, &mut i, "--control-mode", inline_val)?;
            }
            "--control" => {
                cfg.control_bind = next_flag_value(raw, &mut i, "--control", inline_val)?;
            }
            "--route" => {
                cfg.route = Some(PathBuf::from(next_flag_value(
                    raw, &mut i, "--route", inline_val,
                )?));
            }
            "--data-root" => {
                cfg.data_root = Some(PathBuf::from(next_flag_value(
                    raw,
                    &mut i,
                    "--data-root",
                    inline_val,
                )?));
            }
            "--stub-title" => {
                cfg.title_key = next_flag_value(raw, &mut i, "--stub-title", inline_val)?;
            }
            "--stub-flip-delay-ms" => {
                let v = next_flag_value(raw, &mut i, "--stub-flip-delay-ms", inline_val)?;
                cfg.flip_delay_ms = parse_u64_flag("--stub-flip-delay-ms", &v)?;
            }
            other => return Err(format!("unknown --stub-child argument `{other}`")),
        }
        i += 1;
    }
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_defaults_and_all_flags() -> Result<(), String> {
        let defaults = parse_args(Vec::<String>::new())?;
        assert_eq!(defaults, ParsedCli::Daemon(TvCli::default()));

        let parsed = parse_args([
            "--bind",
            "127.0.0.1:8888",
            "--routes-dir",
            "/a/routes",
            "--routes-dir=/b/routes",
            "--data-dir",
            "/discs",
            "--title",
            "racers",
            "--route",
            "custom.route",
            "--channel",
            "shuffle",
            "--include-short",
            "--linger-secs",
            "3",
            "--max-duration",
            "0",
            "--agent-idle-secs",
            "45",
            "--local-audio",
            "--no-session-registry",
            "--open",
            "--stub",
        ])?;
        assert_eq!(
            parsed,
            ParsedCli::Daemon(TvCli {
                bind: "127.0.0.1:8888".to_owned(),
                routes_dirs: vec![PathBuf::from("/a/routes"), PathBuf::from("/b/routes")],
                data_dir: Some(PathBuf::from("/discs")),
                title: Some("racers".to_owned()),
                route: Some(PathBuf::from("custom.route")),
                channel: ChannelMode::Shuffle,
                include_short: true,
                linger_secs: 3,
                max_duration_secs: 0,
                agent_idle_secs: 45,
                local_audio: true,
                no_session_registry: true,
                open_browser: true,
                stub: true,
            })
        );
        Ok(())
    }

    #[test]
    fn parses_help_version_and_rejects_bad_values() -> Result<(), String> {
        assert_eq!(parse_args(["--help"])?, ParsedCli::Help);
        assert_eq!(parse_args(["-h"])?, ParsedCli::Help);
        assert_eq!(parse_args(["--version"])?, ParsedCli::Version);
        assert_eq!(parse_args(["-V"])?, ParsedCli::Version);

        assert!(parse_args(["--unknown"]).is_err());
        assert!(parse_args(["--bind", "no-port"]).is_err());
        assert!(parse_args(["--channel", "turbo"]).is_err());
        assert!(parse_args(["--linger-secs", "-1"]).is_err());
        assert!(parse_args(["--routes-dir"]).is_err());
        Ok(())
    }
}
