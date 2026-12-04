//! `lego-legacy`: the one front door.
//!
//! Opens LEGO TV (`lego-tv --open`) by default for browser broadcast and
//! launching, offers an interactive terminal picker via `--tui` / `--pick`,
//! resolves full or unique short title names from `lego_legacy_catalog::TITLES`,
//! and forwards flags to the chosen binary.

mod term;

use lego_legacy_catalog::TITLES;
use lego_legacy_core::roster::{self, Found};
use lego_legacy_core::Title;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

/// Sibling binary name for the LEGO TV broadcast daemon.
const TV_BINARY: &str = "lego-tv";
/// Display label for LEGO TV in the interactive launcher menu.
const TV_NAME: &str = "LEGO TV";

const RESET: &str = "\x1b[0m";
const DIM: &str = "\x1b[2m";
const RED_BOLD: &str = "\x1b[1;31m";
const GREEN_BOLD: &str = "\x1b[1;32m";
const YELLOW: &str = "\x1b[33m";
const YELLOW_BOLD: &str = "\x1b[1;33m";
const BLUE_BOLD: &str = "\x1b[1;34m";
const WHITE_BOLD: &str = "\x1b[1;97m";

fn sgr(color: bool, code: &'static str) -> &'static str {
    if color {
        code
    } else {
        ""
    }
}

#[derive(Debug, PartialEq, Eq)]
enum TitleError {
    Unknown(String),
    Ambiguous {
        query: String,
        matches: Vec<&'static str>,
    },
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Help,
    DefaultTv {
        flags: Vec<String>,
    },
    Tv {
        flags: Vec<String>,
    },
    Launch {
        key: &'static str,
        flags: Vec<String>,
    },
    Pick {
        flags: Vec<String>,
    },
    Error(TitleError),
}

struct AudioNote {
    text: String,
    missing: bool,
}

struct TitleStatus {
    title: &'static Title,
    found: Found,
    notes: Vec<AudioNote>,
}

/// Availability state of LEGO TV in the launcher menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TvStatus {
    /// At least one title is runnable and the `lego-tv` binary was found.
    Ready {
        /// Number of catalog titles with a verified runnable disc rip.
        ready_titles: usize,
        /// Total number of titles in the catalog.
        total_titles: usize,
    },
    /// No catalog title has a runnable disc rip yet.
    NoTitles,
    /// At least one title is runnable, but the `lego-tv` binary was not found.
    MissingBinary,
}

impl TvStatus {
    /// Return the human-readable reason LEGO TV cannot be started, or `None` when ready.
    fn missing_reason(self) -> Option<&'static str> {
        match self {
            Self::Ready { .. } => None,
            Self::NoTitles => Some("no discs ripped yet"),
            Self::MissingBinary => Some("lego-tv binary not found"),
        }
    }
}

/// Selection parsed from line-mode picker input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MenuChoice {
    /// Zero-based index into the probed title roster.
    Title(usize),
    /// Launch LEGO TV.
    Tv,
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let color = term::color_enabled();

    match parse_args(&args) {
        Action::Help => {
            print_help();
            ExitCode::SUCCESS
        }
        Action::DefaultTv { flags } => {
            if tv_binary_available() {
                let tv_flags = tv_default_flags(&flags);
                start(TV_BINARY, &tv_flags)
            } else {
                eprintln!(
                    "lego-legacy: `{TV_BINARY}` not found; falling back to terminal picker (`--tui`)"
                );
                pick_and_start(&flags, color)
            }
        }
        Action::Tv { flags } => start(TV_BINARY, &flags),
        Action::Launch { key, flags } => start(key, &flags),
        Action::Error(err) => {
            match err {
                TitleError::Unknown(query) => {
                    eprintln!("lego-legacy: no supported title is called `{query}`");
                }
                TitleError::Ambiguous { query, matches } => {
                    eprintln!(
                        "lego-legacy: ambiguous title `{query}` (matches: {})",
                        matches.join(", ")
                    );
                }
            }
            let statuses = probe_roster();
            let tv = probe_tv_status(&statuses, tv_binary_available());
            print!("{}", render_banner(color));
            print!("{}", render_menu(&statuses, &tv, None, color));
            ExitCode::FAILURE
        }
        Action::Pick { flags } => pick_and_start(&flags, color),
    }
}

fn print_help() {
    println!("usage: lego-legacy [tv-flags...]");
    println!("       lego-legacy --tui [flags...]");
    println!("       lego-legacy [flags...] <title> [flags...]");
    println!("       lego-legacy tv [flags...]");
    println!();
    println!("with no title, opens LEGO TV (`lego-tv --open`) by default — a browser");
    println!("broadcast & launcher for all titles (translating `--audio` to `--local-audio`,");
    println!("and falling back to the terminal picker if `lego-tv` is unavailable).");
    println!();
    println!("options:");
    println!(
        "  --tui, --pick [flags...]         open the interactive terminal picker (all titles + LEGO TV)"
    );
    println!("  -h, --help                       print this help and exit");
    println!();
    println!("subcommands:");
    println!(
        "  tv, lego-tv [flags...]           start LEGO TV (`lego-tv`) with flags forwarded verbatim"
    );
    println!();
    println!("titles (full key or unique short name, e.g. `racers`, `chess`, `hotwheels`):");
    for title in TITLES {
        println!("  {:<32} {}", title.key, title.name);
    }
}

/// Mirrors value-taking flags in `core::cli` and `lego-tv` so leading flags like
/// `--route foo.route` or `--channel shuffle` do not treat their value as a title name.
fn flag_takes_value(flag: &str) -> bool {
    matches!(
        flag,
        "--route"
            | "--data-root"
            | "--trace"
            | "--screenshot"
            | "--screenshot-every"
            | "--snapshot-every"
            | "--fps-window"
            | "--control-unix"
            | "--token"
            | "--guest-args"
            | "--control-mode"
            | "--bind"
            | "--routes-dir"
            | "--data-dir"
            | "--title"
            | "--channel"
            | "--linger-secs"
            | "--max-duration"
            | "--agent-idle-secs"
    )
}

/// Parse launcher arguments, accepting optional flags before or after a title.
///
/// With no positional title, opens LEGO TV by default (`Action::DefaultTv`), or
/// opens the interactive terminal picker (`Action::Pick`) when `--tui` / `--pick`
/// is passed (consuming those flags without forwarding them to child binaries).
///
/// Once a positional title or `tv`/`lego-tv` subcommand is resolved, every
/// remaining argument after it is forwarded verbatim to the target binary
/// (including `--help`). Leading `--audio` flags before `tv`/`lego-tv` are
/// translated to `--local-audio`.
fn parse_args(args: &[String]) -> Action {
    let mut flags = Vec::new();
    let mut saw_help = false;
    let mut want_pick = false;
    let mut i = 0;

    while i < args.len() {
        let arg = &args[i];
        if arg == "--help" || arg == "-h" {
            if i == 0 {
                return Action::Help;
            }
            saw_help = true;
            flags.push(arg.clone());
            i += 1;
            continue;
        }
        if arg == "--tui" || arg == "--pick" {
            want_pick = true;
            i += 1;
            continue;
        }
        if arg.starts_with('-') {
            flags.push(arg.clone());
            let takes_next = args.get(i + 1).is_some_and(|val| {
                flag_takes_value(arg)
                    || (arg == "--control" && !val.starts_with('-') && val.contains(':'))
            });
            if takes_next {
                flags.push(args[i + 1].clone());
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }

        if arg.eq_ignore_ascii_case("tv") || arg.eq_ignore_ascii_case("lego-tv") {
            let trailing = &args[i + 1..];
            let trailing_has_local_audio = trailing.iter().any(|f| f == "--local-audio");
            let mut tv_flags = Vec::with_capacity(flags.len() + trailing.len());
            let mut has_local_audio = false;
            for flag in flags {
                if flag == "--audio" || flag == "--local-audio" {
                    if !has_local_audio && !trailing_has_local_audio {
                        has_local_audio = true;
                        tv_flags.push("--local-audio".to_owned());
                    }
                } else {
                    tv_flags.push(flag);
                }
            }
            tv_flags.extend_from_slice(trailing);
            return Action::Tv { flags: tv_flags };
        }

        return match resolve_title(arg) {
            Ok(entry) => {
                flags.extend_from_slice(&args[i + 1..]);
                Action::Launch {
                    key: entry.key,
                    flags,
                }
            }
            Err(err) => Action::Error(err),
        };
    }

    if saw_help {
        Action::Help
    } else if want_pick {
        Action::Pick { flags }
    } else {
        Action::DefaultTv { flags }
    }
}

/// Resolve a full catalog key or a unique short/suffix name:
/// exact key -> exact `lego-`-stripped suffix -> hyphen-boundary prefix or suffix.
fn resolve_title(query: &str) -> Result<&'static Title, TitleError> {
    let q = query.to_ascii_lowercase();
    if q.is_empty() {
        return Err(TitleError::Unknown(query.to_owned()));
    }

    if let Some(title) = TITLES
        .iter()
        .copied()
        .find(|t| t.key.eq_ignore_ascii_case(&q))
    {
        return Ok(title);
    }

    if let Some(title) = TITLES
        .iter()
        .copied()
        .find(|t| t.key.strip_prefix("lego-") == Some(q.as_str()))
    {
        return Ok(title);
    }

    let prefix_pat = format!("{q}-");
    let tail_pat = format!("-{q}");
    let boundary_matches: Vec<&'static Title> = TITLES
        .iter()
        .copied()
        .filter(|t| {
            let short = t.key.strip_prefix("lego-").unwrap_or(t.key);
            t.key.starts_with(&prefix_pat)
                || t.key.ends_with(&tail_pat)
                || short.starts_with(&prefix_pat)
        })
        .collect();
    match boundary_matches.as_slice() {
        [only] => Ok(only),
        [] => Err(TitleError::Unknown(query.to_owned())),
        many => Err(TitleError::Ambiguous {
            query: query.to_owned(),
            matches: many.iter().map(|t| t.key).collect(),
        }),
    }
}

fn probe_roster() -> Vec<TitleStatus> {
    TITLES
        .iter()
        .copied()
        .map(|title| {
            let found = roster::look_for(title);
            let mut notes = Vec::new();
            if let Some(pressing) = title.red_book {
                match lego_legacy_core::disc::open_red_book(title.image.disc_dir, pressing) {
                    Err(e) => notes.push(AudioNote {
                        text: format!("music: {pressing} Red Book missing ({e})"),
                        missing: true,
                    }),
                    Ok(_) if pressing != title.image.pressing => notes.push(AudioNote {
                        text: format!("music: {pressing} (Red Book)"),
                        missing: false,
                    }),
                    Ok(_) => {}
                }
            }
            if let Some(first) = title.bank.first() {
                match roster::find_bank(title.bank) {
                    Ok((place, _)) => {
                        let file = place.path.rsplit('/').next().unwrap_or(place.path);
                        notes.push(AudioNote {
                            text: format!("music: {file} from {}", place.pressing),
                            missing: false,
                        });
                    }
                    Err(why) => {
                        let file = first.path.rsplit('/').next().unwrap_or(first.path);
                        notes.push(AudioNote {
                            text: format!("music: needs {file} ({why})"),
                            missing: true,
                        });
                    }
                }
            }
            TitleStatus {
                title,
                found,
                notes,
            }
        })
        .collect()
}

fn render_banner(color: bool) -> String {
    const STUDS: &str = "     .===.  .===.  .===.  .===.";
    const BORDER: &str = "+------------------------------+";
    const LEGO_ROWS: [&str; 4] = [
        "   _      ___    ___    ___   ",
        "  | |    | __|  / __|  / _ \\  ",
        "  | |__  | _|  | (_ | | (_) | ",
        "  |____| |___|  \\___|  \\___/  ",
    ];
    const LEGACY_ROWS: [&str; 4] = [
        " _      ___    ___     _      ___  __   __",
        "| |    | __|  / __|   /_\\    / __| \\ \\ / /",
        "| |__  | _|  | (_ |  / _ \\  | (__   \\ V /",
        "|____| |___|  \\___| /_/ \\_\\  \\___|   |_|",
    ];
    const TAGLINE: &str = "bring your own disc  |  zero crates";

    let (red, white, yellow, blue, rst) = (
        sgr(color, RED_BOLD),
        sgr(color, WHITE_BOLD),
        sgr(color, YELLOW_BOLD),
        sgr(color, BLUE_BOLD),
        sgr(color, RESET),
    );
    let mut out = String::new();
    let _ = writeln!(out, "{red}{STUDS}{rst}");
    let _ = writeln!(out, "  {red}{BORDER}{rst}");
    for (lego, legacy) in LEGO_ROWS.iter().zip(LEGACY_ROWS.iter()) {
        let _ = writeln!(
            out,
            "  {red}|{rst}{white}{lego}{rst}{red}|{rst}  {yellow}{legacy}{rst}"
        );
    }
    let _ = writeln!(out, "  {red}{BORDER}{rst}  {blue}{TAGLINE}{rst}");
    out.push('\n');
    out
}

fn format_found(found: &Found, color: bool) -> String {
    let (green, yellow, red, dim, rst) = (
        sgr(color, GREEN_BOLD),
        sgr(color, YELLOW),
        sgr(color, RED_BOLD),
        sgr(color, DIM),
        sgr(color, RESET),
    );
    match found {
        Found::Runnable { pressing } => format!("{green}[ready]{rst}    {dim}{pressing}{rst}"),
        Found::Absent { looked_at } => {
            format!("{yellow}[missing]{rst}  {dim}no rip at {looked_at}{rst}")
        }
        Found::Wrapped { pressing, scheme } => {
            format!("{red}[wrapped]{rst}  {pressing} is wrapped in {scheme} and will not be run")
        }
        Found::WrongBytes { pressing, found } => {
            let prefix = &found[..16.min(found.len())];
            format!("{red}[mismatch]{rst} {pressing} holds different bytes ({prefix}...)")
        }
        Found::Unreadable { why } => format!("{red}[error]{rst}    {why}"),
    }
}

/// Check whether `key` (with platform executable suffix) exists beside `exe_dir`
/// or in any directory listed in `path_var`.
fn binary_available_in(key: &str, exe_dir: Option<&Path>, path_var: Option<&OsStr>) -> bool {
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

/// Return true if the `lego-tv` binary sits beside this executable or on `PATH`.
fn tv_binary_available() -> bool {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let path_var = std::env::var_os("PATH");
    binary_available_in(TV_BINARY, exe_dir.as_deref(), path_var.as_deref())
}

/// Derive LEGO TV menu readiness from probed title statuses and binary availability.
fn probe_tv_status(statuses: &[TitleStatus], binary_available: bool) -> TvStatus {
    let ready_titles = statuses
        .iter()
        .filter(|s| matches!(s.found, Found::Runnable { .. }))
        .count();
    if ready_titles == 0 {
        TvStatus::NoTitles
    } else if !binary_available {
        TvStatus::MissingBinary
    } else {
        TvStatus::Ready {
            ready_titles,
            total_titles: statuses.len(),
        }
    }
}

/// Adapt launcher flags for a default or interactive LEGO TV launch: ensure
/// `--open` is present and translate `--audio` to `--local-audio` without
/// duplicating either, forwarding all other TV flags (such as `--bind`,
/// `--routes-dir`, `--data-dir`, `--title`, `--route`, `--channel`,
/// `--include-short`, `--linger-secs`, `--max-duration`, `--agent-idle-secs`,
/// `--no-session-registry`).
fn tv_default_flags(flags: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(flags.len().checked_add(1).unwrap_or(flags.len()));
    let mut has_open = false;
    let mut has_local_audio = false;
    let mut i = 0;
    while i < flags.len() {
        let flag = &flags[i];
        if flag == "--open" {
            if !has_open {
                has_open = true;
                out.push(flag.clone());
            }
            i += 1;
        } else if flag == "--audio" || flag == "--local-audio" {
            if !has_local_audio {
                has_local_audio = true;
                out.push("--local-audio".to_owned());
            }
            i += 1;
        } else {
            out.push(flag.clone());
            if flag_takes_value(flag) {
                if let Some(val) = flags.get(i + 1) {
                    out.push(val.clone());
                    i += 2;
                    continue;
                }
            }
            i += 1;
        }
    }
    if !has_open {
        out.push("--open".to_owned());
    }
    out
}

/// Parse one line of picker input into a title index (`1..=title_count`) or
/// LEGO TV (`t`, `tv`, `lego-tv`, or `title_count + 1`).
fn parse_line_choice(input: &str, title_count: usize) -> Option<MenuChoice> {
    let trimmed = input.trim();
    if trimmed.eq_ignore_ascii_case("t")
        || trimmed.eq_ignore_ascii_case("tv")
        || trimmed.eq_ignore_ascii_case("lego-tv")
    {
        return Some(MenuChoice::Tv);
    }
    match trimmed.parse::<usize>() {
        Ok(n) if n >= 1 && n <= title_count => n.checked_sub(1).map(MenuChoice::Title),
        Ok(n) if title_count.checked_add(1) == Some(n) => Some(MenuChoice::Tv),
        _ => None,
    }
}

/// Format the aligned status badge and detail text for the LEGO TV menu row.
fn format_tv_status(tv: &TvStatus, color: bool) -> String {
    let (green, yellow, dim, rst) = (
        sgr(color, GREEN_BOLD),
        sgr(color, YELLOW),
        sgr(color, DIM),
        sgr(color, RESET),
    );
    match tv {
        TvStatus::Ready {
            ready_titles,
            total_titles,
        } => format!(
            "{green}[ready]{rst}    {dim}browser broadcast ({ready_titles}/{total_titles} titles · opens browser){rst}"
        ),
        other => {
            let reason = other.missing_reason().unwrap_or("unavailable");
            format!("{yellow}[missing]{rst}  {dim}{reason}{rst}")
        }
    }
}

fn render_menu(
    statuses: &[TitleStatus],
    tv: &TvStatus,
    selected: Option<usize>,
    color: bool,
) -> String {
    let column = statuses
        .iter()
        .map(|s| s.title.name.len())
        .chain(std::iter::once(TV_NAME.len()))
        .max()
        .unwrap_or(0);
    let (yellow_b, white_b, yellow, dim, rst) = (
        sgr(color, YELLOW_BOLD),
        sgr(color, WHITE_BOLD),
        sgr(color, YELLOW),
        sgr(color, DIM),
        sgr(color, RESET),
    );
    let mut out = String::new();
    for (i, status) in statuses.iter().enumerate() {
        let badge = format_found(&status.found, color);
        if selected == Some(i) {
            let _ = writeln!(
                out,
                "  {yellow_b}>{rst} {white_b}{}. {:<column$}{rst}  {badge}",
                i + 1,
                status.title.name
            );
        } else {
            let prefix = if selected.is_some() { "    " } else { "  " };
            let _ = writeln!(
                out,
                "{prefix}{}. {:<column$}  {badge}",
                i + 1,
                status.title.name
            );
        }
        let note_indent = if selected.is_some() {
            "       "
        } else {
            "     "
        };
        for note in &status.notes {
            let style = if note.missing { yellow } else { dim };
            let _ = writeln!(out, "{note_indent}{style}{}{rst}", note.text);
        }
    }
    if !statuses.is_empty() {
        out.push('\n');
    }
    let tv_badge = format_tv_status(tv, color);
    if selected == Some(statuses.len()) {
        let _ = writeln!(
            out,
            "  {yellow_b}>{rst} {white_b}t. {TV_NAME:<column$}{rst}  {tv_badge}"
        );
    } else {
        let prefix = if selected.is_some() { "    " } else { "  " };
        let _ = writeln!(out, "{prefix}t. {TV_NAME:<column$}  {tv_badge}");
    }
    out
}

/// Format the interactive picker footer hint with dynamic title range and `t: tv`.
#[cfg(any(
    target_os = "macos",
    all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "x86",
            target_arch = "arm",
            target_arch = "riscv64"
        )
    ),
    test
))]
fn interactive_footer(title_count: usize, color: bool) -> String {
    let (dim, rst) = (sgr(color, DIM), sgr(color, RESET));
    format!(
        "\n  {dim}up/down or j/k: move   1-{title_count}: pick   t: tv   enter: play   q/esc: quit{rst}\n"
    )
}

/// Count visual terminal rows occupied by `content` on a `cols`-wide terminal,
/// ignoring ANSI CSI sequences so wrapped lines rewind cleanly on redraw.
#[cfg(any(
    target_os = "macos",
    all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "x86",
            target_arch = "arm",
            target_arch = "riscv64"
        )
    ),
    test
))]
fn visual_rows(content: &str, cols: usize) -> usize {
    let width = cols.max(1);
    content
        .lines()
        .map(|line| {
            let mut visible = 0usize;
            let mut chars = line.chars().peekable();
            while let Some(c) = chars.next() {
                if c == '\x1b' && chars.peek() == Some(&'[') {
                    chars.next();
                    for next in chars.by_ref() {
                        if (0x40..=0x7e).contains(&(next as u32)) {
                            break;
                        }
                    }
                } else {
                    visible += 1;
                }
            }
            visible.max(1).div_ceil(width)
        })
        .sum()
}

fn pick_and_start(flags: &[String], color: bool) -> ExitCode {
    let statuses = probe_roster();
    let tv = probe_tv_status(&statuses, tv_binary_available());
    print!("{}", render_banner(color));
    if !flags.is_empty() {
        let (dim, blue, rst) = (sgr(color, DIM), sgr(color, BLUE_BOLD), sgr(color, RESET));
        println!("  {dim}flags:{rst} {blue}{}{rst}\n", flags.join(" "));
    }

    let first_ready = statuses
        .iter()
        .position(|s| matches!(s.found, Found::Runnable { .. }));
    let Some(initial) = first_ready else {
        print!("{}", render_menu(&statuses, &tv, None, color));
        println!("\nNothing can be started yet. Rip your own discs into game-data/ first.");
        return ExitCode::FAILURE;
    };

    #[cfg(any(
        target_os = "macos",
        all(
            target_os = "linux",
            any(
                target_arch = "x86_64",
                target_arch = "aarch64",
                target_arch = "x86",
                target_arch = "arm",
                target_arch = "riscv64"
            )
        )
    ))]
    if let Some(code) = run_interactive(&statuses, &tv, initial, flags, color) {
        return code;
    }
    let _ = initial;
    run_line_mode(&statuses, &tv, flags, color)
}

#[cfg(any(
    target_os = "macos",
    all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "x86",
            target_arch = "arm",
            target_arch = "riscv64"
        )
    )
))]
fn run_interactive(
    statuses: &[TitleStatus],
    tv: &TvStatus,
    initial: usize,
    flags: &[String],
    color: bool,
) -> Option<ExitCode> {
    let guard = term::unix::RawModeGuard::enter()?;

    let title_count = statuses.len();
    let tv_index = title_count;
    let mut cursor = initial;
    let mut notice: Option<String> = None;
    let mut rendered_rows: usize = 0;
    let (dim, red, bold, rst) = (
        sgr(color, DIM),
        sgr(color, RED_BOLD),
        sgr(color, "\x1b[1m"),
        sgr(color, RESET),
    );

    enum Outcome {
        LaunchTitle(&'static Title),
        LaunchTv,
        Quit,
        Interrupt,
    }

    let outcome = loop {
        let mut content = render_menu(statuses, tv, Some(cursor), color);
        content.push_str(&interactive_footer(title_count, color));
        if let Some(msg) = &notice {
            let _ = writeln!(content, "  {red}{msg}{rst}");
        }

        let mut frame = String::new();
        if rendered_rows > 0 {
            let _ = write!(frame, "\x1b[{rendered_rows}A\r\x1b[J");
        }
        frame.push_str(&content);
        rendered_rows = visual_rows(&content, term::unix::terminal_cols());

        let mut stdout = std::io::stdout();
        let _ = stdout.write_all(frame.as_bytes());
        let _ = stdout.flush();

        let Some(key) = term::unix::read_key() else {
            break Outcome::Quit;
        };
        notice = None;
        match key {
            term::Key::Up => {
                cursor = cursor.checked_sub(1).unwrap_or(tv_index);
            }
            term::Key::Down => {
                cursor = cursor
                    .checked_add(1)
                    .filter(|&next| next <= tv_index)
                    .unwrap_or(0);
            }
            term::Key::Enter | term::Key::Digit(_) | term::Key::Tv => {
                match key {
                    term::Key::Digit(idx) => {
                        if idx >= title_count {
                            continue;
                        }
                        cursor = idx;
                    }
                    term::Key::Tv => {
                        cursor = tv_index;
                    }
                    _ => {}
                }
                if cursor == tv_index {
                    match tv.missing_reason() {
                        None => break Outcome::LaunchTv,
                        Some(reason) => {
                            notice = Some(format!("{TV_NAME} cannot be started: {reason}"));
                        }
                    }
                } else if let Some(chosen) = statuses.get(cursor) {
                    match &chosen.found {
                        Found::Runnable { .. } => {
                            break Outcome::LaunchTitle(chosen.title);
                        }
                        other => {
                            notice =
                                Some(format!("{} cannot be started: {other}", chosen.title.name));
                        }
                    }
                }
            }
            term::Key::Quit => break Outcome::Quit,
            term::Key::Interrupt => break Outcome::Interrupt,
            term::Key::Other => {}
        }
    };

    // Restore terminal mode and cursor visibility before printing launch output
    // or spawning the chosen binary.
    drop(guard);

    match outcome {
        Outcome::LaunchTitle(entry) => {
            if flags.is_empty() {
                println!("\n  {bold}Launching {}...{rst}", entry.name);
            } else {
                println!(
                    "\n  {bold}Launching {}{rst} {dim}({}){rst}...",
                    entry.name,
                    flags.join(" ")
                );
            }
            Some(start(entry.key, flags))
        }
        Outcome::LaunchTv => {
            let tv_flags = tv_default_flags(flags);
            println!(
                "\n  {bold}Launching {TV_NAME}{rst} {dim}({}){rst}...",
                tv_flags.join(" ")
            );
            Some(start(TV_BINARY, &tv_flags))
        }
        Outcome::Quit => Some(ExitCode::SUCCESS),
        Outcome::Interrupt => Some(ExitCode::from(130)),
    }
}

fn run_line_mode(
    statuses: &[TitleStatus],
    tv: &TvStatus,
    flags: &[String],
    color: bool,
) -> ExitCode {
    print!("{}", render_menu(statuses, tv, None, color));
    print!("\nWhich one (1-{} or t)? ", statuses.len());
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    if std::io::stdin().lock().read_line(&mut line).is_err() {
        return ExitCode::FAILURE;
    }
    match parse_line_choice(&line, statuses.len()) {
        Some(MenuChoice::Title(choice)) => {
            let Some(chosen) = statuses.get(choice) else {
                eprintln!("lego-legacy: not one of the choices above");
                return ExitCode::FAILURE;
            };
            match &chosen.found {
                Found::Runnable { .. } => start(chosen.title.key, flags),
                other => {
                    eprintln!(
                        "lego-legacy: {} cannot be started: {other}",
                        chosen.title.name
                    );
                    ExitCode::FAILURE
                }
            }
        }
        Some(MenuChoice::Tv) => match tv.missing_reason() {
            None => {
                let tv_flags = tv_default_flags(flags);
                start(TV_BINARY, &tv_flags)
            }
            Some(reason) => {
                eprintln!("lego-legacy: {TV_NAME} cannot be started: {reason}");
                ExitCode::FAILURE
            }
        },
        None => {
            eprintln!("lego-legacy: not one of the choices above");
            ExitCode::FAILURE
        }
    }
}

/// Start a sibling binary (a title executable or `lego-tv`), passing on the given flags.
fn start(key: &str, flags: &[String]) -> ExitCode {
    // The title's binary sits beside this one, which is where cargo puts it
    // and where an install would too; on Windows it is `<title>.exe` (#107).
    let beside = std::env::current_exe().ok().and_then(|p| {
        p.parent()
            .map(|d| d.join(format!("{key}{}", std::env::consts::EXE_SUFFIX)))
    });
    let program = match beside {
        Some(path) if path.is_file() => path,
        _ => PathBuf::from(key),
    };
    match Command::new(&program).args(flags).status() {
        Ok(status) => ExitCode::from(u8::try_from(status.code().unwrap_or(1)).unwrap_or(1)),
        Err(e) => {
            eprintln!("lego-legacy: could not start {}: {e}", program.display());
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| (*a).to_owned()).collect()
    }

    fn strip_ansi(input: &str) -> String {
        let mut out = String::with_capacity(input.len());
        let mut chars = input.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\x1b' && chars.peek() == Some(&'[') {
                chars.next();
                for next in chars.by_ref() {
                    if (0x40..=0x7e).contains(&(next as u32)) {
                        break;
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    #[test]
    fn resolves_exact_keys_and_short_names() {
        let cases = [
            ("lego-rock-raiders", "lego-rock-raiders"),
            ("rock-raiders", "lego-rock-raiders"),
            ("rock", "lego-rock-raiders"),
            ("raiders", "lego-rock-raiders"),
            (
                "hotwheels-stunt-track-driver",
                "hotwheels-stunt-track-driver",
            ),
            ("hotwheels", "hotwheels-stunt-track-driver"),
            ("lego-alpha-team", "lego-alpha-team"),
            ("alpha-team", "lego-alpha-team"),
            ("alpha", "lego-alpha-team"),
            ("lego-island", "lego-island"),
            ("island", "lego-island"),
            ("lego-island-2", "lego-island-2"),
            ("island-2", "lego-island-2"),
            ("ISLAND-2", "lego-island-2"),
            ("lego-chess", "lego-chess"),
            ("chess", "lego-chess"),
            ("lego-racers", "lego-racers"),
            ("racers", "lego-racers"),
            ("RACERS", "lego-racers"),
            ("legoland", "legoland"),
            ("LEGOLAND", "legoland"),
            ("lego-stunt-rally", "lego-stunt-rally"),
            ("stunt-rally", "lego-stunt-rally"),
            ("rally", "lego-stunt-rally"),
            ("stunt", "lego-stunt-rally"),
            ("STUNT-RALLY", "lego-stunt-rally"),
        ];
        for (query, expected) in cases {
            let entry = resolve_title(query).unwrap_or_else(|e| panic!("`{query}` failed: {e:?}"));
            assert_eq!(entry.key, expected, "query `{query}`");
        }
    }

    #[test]
    fn refuses_ambiguous_unknown_and_tool_binaries() {
        assert_eq!(
            resolve_title("").map(|e| e.key),
            Err(TitleError::Unknown(String::new()))
        );
        assert_eq!(
            resolve_title("unknown").map(|e| e.key),
            Err(TitleError::Unknown("unknown".to_owned()))
        );
        assert_eq!(
            resolve_title("lego-ctrl").map(|e| e.key),
            Err(TitleError::Unknown("lego-ctrl".to_owned()))
        );
        assert_eq!(
            resolve_title("lego-mcp").map(|e| e.key),
            Err(TitleError::Unknown("lego-mcp".to_owned()))
        );
        assert_eq!(
            resolve_title("r").map(|e| e.key),
            Err(TitleError::Unknown("r".to_owned()))
        );

        let err = resolve_title("lego").map(|e| e.key).unwrap_err();
        match err {
            TitleError::Ambiguous { query, matches } => {
                assert_eq!(query, "lego");
                assert!(matches.contains(&"lego-racers"));
                assert!(matches.contains(&"lego-chess"));
                assert!(matches.len() >= 5);
            }
            other => panic!("expected Ambiguous, got {other:?}"),
        }
    }

    #[test]
    fn parses_leading_trailing_and_value_taking_flags() {
        assert_eq!(parse_args(&s(&[])), Action::DefaultTv { flags: vec![] });
        assert_eq!(parse_args(&s(&["--help"])), Action::Help);
        assert_eq!(parse_args(&s(&["-h"])), Action::Help);
        assert_eq!(parse_args(&s(&["--audio", "--help"])), Action::Help);
        assert_eq!(parse_args(&s(&["--tui", "--help"])), Action::Help);
        assert_eq!(parse_args(&s(&["--tui"])), Action::Pick { flags: vec![] });
        assert_eq!(parse_args(&s(&["--pick"])), Action::Pick { flags: vec![] });
        assert_eq!(
            parse_args(&s(&["--tui", "--audio", "--record"])),
            Action::Pick {
                flags: s(&["--audio", "--record"])
            }
        );
        assert_eq!(
            parse_args(&s(&["--audio", "--pick", "--record"])),
            Action::Pick {
                flags: s(&["--audio", "--record"])
            }
        );
        assert_eq!(
            parse_args(&s(&["--audio"])),
            Action::DefaultTv {
                flags: s(&["--audio"])
            }
        );
        assert_eq!(
            parse_args(&s(&["--channel", "shuffle"])),
            Action::DefaultTv {
                flags: s(&["--channel", "shuffle"])
            }
        );
        assert_eq!(
            parse_args(&s(&[
                "--bind",
                "127.0.0.1:8888",
                "--routes-dir",
                "routes",
                "--data-dir",
                "data",
                "--title",
                "racers",
                "--linger-secs",
                "3",
                "--max-duration",
                "120",
                "--agent-idle-secs",
                "60",
            ])),
            Action::DefaultTv {
                flags: s(&[
                    "--bind",
                    "127.0.0.1:8888",
                    "--routes-dir",
                    "routes",
                    "--data-dir",
                    "data",
                    "--title",
                    "racers",
                    "--linger-secs",
                    "3",
                    "--max-duration",
                    "120",
                    "--agent-idle-secs",
                    "60",
                ])
            }
        );
        assert_eq!(
            parse_args(&s(&["--audio", "--record"])),
            Action::DefaultTv {
                flags: s(&["--audio", "--record"])
            }
        );
        assert_eq!(
            parse_args(&s(&["--route", "foo.route"])),
            Action::DefaultTv {
                flags: s(&["--route", "foo.route"])
            }
        );
        assert_eq!(
            parse_args(&s(&["--control", "127.0.0.1:8080"])),
            Action::DefaultTv {
                flags: s(&["--control", "127.0.0.1:8080"])
            }
        );
        assert_eq!(
            parse_args(&s(&["--control", "racers"])),
            Action::Launch {
                key: "lego-racers",
                flags: s(&["--control"]),
            }
        );
        assert_eq!(
            parse_args(&s(&["racers", "--audio"])),
            Action::Launch {
                key: "lego-racers",
                flags: s(&["--audio"]),
            }
        );
        assert_eq!(
            parse_args(&s(&["racers", "--help"])),
            Action::Launch {
                key: "lego-racers",
                flags: s(&["--help"]),
            }
        );
        assert_eq!(
            parse_args(&s(&["--audio", "racers", "--record"])),
            Action::Launch {
                key: "lego-racers",
                flags: s(&["--audio", "--record"]),
            }
        );
        assert_eq!(
            parse_args(&s(&["--audio", "--route", "m1.route", "hotwheels"])),
            Action::Launch {
                key: "hotwheels-stunt-track-driver",
                flags: s(&["--audio", "--route", "m1.route"]),
            }
        );
        assert_eq!(
            parse_args(&s(&["--audio", "nope"])),
            Action::Error(TitleError::Unknown("nope".to_owned()))
        );
    }

    #[test]
    fn routes_tv_subcommand_and_forwards_all_trailing_args_unchanged() {
        assert_eq!(parse_args(&s(&["tv"])), Action::Tv { flags: vec![] });
        assert_eq!(
            parse_args(&s(&["tv", "--help"])),
            Action::Tv {
                flags: s(&["--help"]),
            }
        );
        assert_eq!(
            parse_args(&s(&[
                "TV",
                "--open",
                "--bind",
                "127.0.0.1:7777",
                "--channel",
                "shuffle",
                "--title",
                "racers",
            ])),
            Action::Tv {
                flags: s(&[
                    "--open",
                    "--bind",
                    "127.0.0.1:7777",
                    "--channel",
                    "shuffle",
                    "--title",
                    "racers",
                ]),
            }
        );
        assert_eq!(parse_args(&s(&["lego-tv"])), Action::Tv { flags: vec![] });
        assert_eq!(
            parse_args(&s(&["LEGO-TV", "--open", "--channel", "shuffle"])),
            Action::Tv {
                flags: s(&["--open", "--channel", "shuffle"]),
            }
        );
        assert_eq!(
            parse_args(&s(&["--audio", "tv", "--channel", "shuffle"])),
            Action::Tv {
                flags: s(&["--local-audio", "--channel", "shuffle"]),
            }
        );
        assert_eq!(
            parse_args(&s(&["--audio", "tv", "--local-audio"])),
            Action::Tv {
                flags: s(&["--local-audio"]),
            }
        );
        assert_eq!(
            parse_args(&s(&["--bind", "127.0.0.1:8888", "lego-tv", "--open"])),
            Action::Tv {
                flags: s(&["--bind", "127.0.0.1:8888", "--open"]),
            }
        );
        assert_eq!(
            resolve_title("tv").map(|e| e.key),
            Err(TitleError::Unknown("tv".to_owned()))
        );
        assert_eq!(
            resolve_title("lego-tv").map(|e| e.key),
            Err(TitleError::Unknown("lego-tv".to_owned()))
        );
    }

    #[test]
    fn tv_default_flags_adds_open_and_translates_audio() {
        assert_eq!(tv_default_flags(&s(&[])), s(&["--open"]));
        assert_eq!(tv_default_flags(&s(&["--open"])), s(&["--open"]));
        assert_eq!(
            tv_default_flags(&s(&["--audio"])),
            s(&["--local-audio", "--open"])
        );
        assert_eq!(
            tv_default_flags(&s(&["--audio", "--open"])),
            s(&["--local-audio", "--open"])
        );
        assert_eq!(
            tv_default_flags(&s(&["--local-audio", "--audio"])),
            s(&["--local-audio", "--open"])
        );
        assert_eq!(
            tv_default_flags(&s(&["--audio", "--local-audio"])),
            s(&["--local-audio", "--open"])
        );
        assert_eq!(
            tv_default_flags(&s(&[
                "--bind",
                "127.0.0.1:8888",
                "--channel",
                "shuffle",
                "--audio",
                "--include-short",
                "--no-session-registry",
            ])),
            s(&[
                "--bind",
                "127.0.0.1:8888",
                "--channel",
                "shuffle",
                "--local-audio",
                "--include-short",
                "--no-session-registry",
                "--open",
            ])
        );
    }

    #[test]
    fn parse_line_choice_handles_titles_tv_aliases_and_boundaries() {
        assert_eq!(parse_line_choice("0", 9), None);
        assert_eq!(parse_line_choice("1", 9), Some(MenuChoice::Title(0)));
        assert_eq!(parse_line_choice("9", 9), Some(MenuChoice::Title(8)));
        assert_eq!(parse_line_choice("10", 9), Some(MenuChoice::Tv));
        assert_eq!(parse_line_choice("11", 9), None);
        assert_eq!(parse_line_choice("t", 9), Some(MenuChoice::Tv));
        assert_eq!(parse_line_choice("T", 9), Some(MenuChoice::Tv));
        assert_eq!(parse_line_choice("tv", 9), Some(MenuChoice::Tv));
        assert_eq!(parse_line_choice("TV", 9), Some(MenuChoice::Tv));
        assert_eq!(parse_line_choice("  lego-tv\n", 9), Some(MenuChoice::Tv));
        assert_eq!(parse_line_choice("LEGO-TV", 9), Some(MenuChoice::Tv));
        assert_eq!(parse_line_choice("", 9), None);
        assert_eq!(parse_line_choice("nope", 9), None);
        assert_eq!(parse_line_choice("1", 0), Some(MenuChoice::Tv));
        assert_eq!(
            parse_line_choice("1", usize::MAX),
            Some(MenuChoice::Title(0))
        );
    }

    #[test]
    fn probe_tv_status_and_binary_lookup_report_exact_readiness() {
        let ready_statuses = vec![
            TitleStatus {
                title: &lego_legacy_catalog::ROCK_RAIDERS,
                found: Found::Runnable {
                    pressing: "masterpiece-rock-raiders".to_owned(),
                },
                notes: vec![],
            },
            TitleStatus {
                title: &lego_legacy_catalog::LEGO_CHESS,
                found: Found::Absent {
                    looked_at: "game-data/chess/masterpiece-chess/masterpiece-chess.iso".to_owned(),
                },
                notes: vec![],
            },
        ];
        assert_eq!(
            probe_tv_status(&ready_statuses, true),
            TvStatus::Ready {
                ready_titles: 1,
                total_titles: 2,
            }
        );
        assert_eq!(
            probe_tv_status(&ready_statuses, false),
            TvStatus::MissingBinary
        );
        assert_eq!(
            probe_tv_status(&ready_statuses[1..], true),
            TvStatus::NoTitles
        );
        assert_eq!(
            probe_tv_status(&ready_statuses[1..], false),
            TvStatus::NoTitles
        );

        struct TempDirGuard(PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let parent = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf));
        let Some(parent) = parent else {
            panic!("current_exe has no parent directory");
        };
        let base =
            TempDirGuard(parent.join(format!("launcher-tv-bin-test-{}", std::process::id())));
        let exe_dir = base.0.join("exe");
        let path_dir = base.0.join("path");
        let _ = std::fs::remove_dir_all(&base.0);
        let created_exe = std::fs::create_dir_all(&exe_dir);
        let created_path = std::fs::create_dir_all(&path_dir);
        assert!(created_exe.is_ok() && created_path.is_ok());

        let bin_name = format!("{TV_BINARY}{}", std::env::consts::EXE_SUFFIX);
        let path_var = std::env::join_paths([&path_dir]).ok();
        assert!(!binary_available_in(
            TV_BINARY,
            Some(&exe_dir),
            path_var.as_deref()
        ));
        assert!(!binary_available_in(TV_BINARY, None, Some(OsStr::new(""))));

        let wrote_path_bin = std::fs::write(path_dir.join(&bin_name), b"stub");
        assert!(wrote_path_bin.is_ok());
        assert!(binary_available_in(
            TV_BINARY,
            Some(&exe_dir),
            path_var.as_deref()
        ));

        let wrote_exe_bin = std::fs::write(exe_dir.join(&bin_name), b"stub");
        assert!(wrote_exe_bin.is_ok());
        assert!(binary_available_in(TV_BINARY, Some(&exe_dir), None));
    }

    #[test]
    fn interactive_footer_lists_title_range_and_tv_hotkey() {
        let plain = interactive_footer(9, false);
        assert!(!plain.contains('\x1b'));
        assert!(plain.contains("1-9: pick"));
        assert!(plain.contains("t: tv"));
        assert!(plain.contains("enter: play"));
        assert!(plain.contains("q/esc: quit"));

        let colored = interactive_footer(9, true);
        assert_eq!(strip_ansi(&colored), plain);
    }

    #[test]
    fn banner_is_clean_ascii_within_80_columns_with_and_without_color() {
        let plain = render_banner(false);
        let colored = render_banner(true);

        assert!(!plain.contains('\x1b'));
        assert!(colored.contains("\x1b[1;31m"));
        assert!(colored.contains("\x1b[1;33m"));
        assert!(colored.contains("\x1b[1;34m"));
        assert!(colored.contains("\x1b[1;97m"));
        assert_eq!(strip_ansi(&colored), plain);

        for line in plain.lines() {
            assert!(
                line.is_ascii(),
                "banner line must be pure 7-bit ASCII: {line:?}"
            );
            assert!(
                line.len() <= 80,
                "banner line exceeds 80 cols ({}): {line}",
                line.len()
            );
        }
    }

    #[test]
    fn menu_renders_roster_badges_selection_and_notes() {
        let statuses = vec![
            TitleStatus {
                title: &lego_legacy_catalog::ROCK_RAIDERS,
                found: Found::Runnable {
                    pressing: "masterpiece-rock-raiders".to_owned(),
                },
                notes: vec![AudioNote {
                    text: "music: rock-raiders (Red Book)".to_owned(),
                    missing: false,
                }],
            },
            TitleStatus {
                title: &lego_legacy_catalog::LEGO_CHESS,
                found: Found::Absent {
                    looked_at: "game-data/chess/masterpiece-chess/masterpiece-chess.iso".to_owned(),
                },
                notes: vec![AudioNote {
                    text: "music: needs GM16.DLS (no rip)".to_owned(),
                    missing: true,
                }],
            },
        ];

        let tv_ready = TvStatus::Ready {
            ready_titles: 1,
            total_titles: 2,
        };
        let plain = render_menu(&statuses, &tv_ready, Some(0), false);
        assert!(!plain.contains('\x1b'));
        assert!(plain.contains("> 1. LEGO Rock Raiders"));
        assert!(plain.contains("    t. LEGO TV"));
        assert!(plain.contains("[ready]    browser broadcast (1/2 titles · opens browser)"));
        assert!(plain.contains("[ready]"));
        assert!(plain.contains("[missing]"));
        assert!(plain.contains("music: rock-raiders (Red Book)"));
        assert!(plain.contains("music: needs GM16.DLS (no rip)"));

        let title_badge_col = plain
            .lines()
            .find(|l| l.contains("1. LEGO Rock Raiders"))
            .and_then(|l| l.find("[ready]"));
        let tv_badge_col = plain
            .lines()
            .find(|l| l.contains("t. LEGO TV"))
            .and_then(|l| l.find("[ready]"));
        assert_eq!(title_badge_col, tv_badge_col);
        assert!(title_badge_col.is_some());

        let colored = render_menu(&statuses, &tv_ready, Some(0), true);
        assert_eq!(strip_ansi(&colored), plain);

        let tv_selected_plain = render_menu(&statuses, &tv_ready, Some(2), false);
        assert!(tv_selected_plain.contains("  > t. LEGO TV"));
        assert!(tv_selected_plain.contains("    1. LEGO Rock Raiders"));
        let tv_selected_colored = render_menu(&statuses, &tv_ready, Some(2), true);
        assert_eq!(strip_ansi(&tv_selected_colored), tv_selected_plain);

        let tv_no_titles_plain = render_menu(&statuses, &TvStatus::NoTitles, None, false);
        assert!(tv_no_titles_plain.contains("  t. LEGO TV"));
        assert!(tv_no_titles_plain.contains("[missing]  no discs ripped yet"));
        let tv_no_titles_colored = render_menu(&statuses, &TvStatus::NoTitles, None, true);
        assert_eq!(strip_ansi(&tv_no_titles_colored), tv_no_titles_plain);

        let tv_missing_bin_plain = render_menu(&statuses, &TvStatus::MissingBinary, Some(2), false);
        assert!(tv_missing_bin_plain.contains("  > t. LEGO TV"));
        assert!(tv_missing_bin_plain.contains("[missing]  lego-tv binary not found"));
        let tv_missing_bin_colored =
            render_menu(&statuses, &TvStatus::MissingBinary, Some(2), true);
        assert_eq!(strip_ansi(&tv_missing_bin_colored), tv_missing_bin_plain);
    }

    #[test]
    fn visual_rows_accounts_for_ansi_empty_lines_and_wrapping() {
        assert_eq!(visual_rows("12345678\n", 8), 1);
        assert_eq!(visual_rows("123456789\n", 8), 2);
        assert_eq!(visual_rows("a\n\nb\n", 80), 3);
        assert_eq!(visual_rows("\x1b[1;31m12345678\x1b[0m\n", 8), 1);
        assert_eq!(visual_rows("\x1b[1;31m123456789\x1b[0m\n", 8), 2);
        assert_eq!(visual_rows("line one\nline two\n", 80), 2);
    }
}
