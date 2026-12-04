//! Integration tests for the `lego-legacy` launcher binary (#389).

use std::path::PathBuf;
use std::process::{Command, Stdio};

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_lego-legacy"))
}

fn empty_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("launcher-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[cfg(unix)]
fn install_stub_dir(name: &str, keys: &[&str]) -> (PathBuf, PathBuf) {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;

    let dir = empty_dir(name);
    let launcher_copy = dir.join("lego-legacy");
    std::fs::copy(bin(), &launcher_copy).expect("copy launcher binary");

    for key in keys {
        let stub = dir.join(key);
        let script = format!("#!/bin/sh\nprintf 'BIN=%s ARGS=%s\\n' '{key}' \"$*\"\n");
        std::fs::write(&stub, script).expect("write stub");
        std::fs::set_permissions(&stub, Permissions::from_mode(0o755)).expect("chmod stub");
    }
    (dir, launcher_copy)
}

#[test]
fn help_exits_zero_and_documents_usage() {
    for flag in ["--help", "-h"] {
        let out = Command::new(bin())
            .arg(flag)
            .output()
            .expect("run launcher --help");
        assert!(out.status.success(), "{flag} failed: {:?}", out.status);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("usage: lego-legacy"), "stdout:\n{stdout}");
        assert!(
            stdout.contains("short") || stdout.contains("racers"),
            "help should mention short title names:\n{stdout}"
        );
        assert!(
            stdout.contains("LEGO TV") && stdout.contains("tv, lego-tv"),
            "help should mention LEGO TV and tv subcommands:\n{stdout}"
        );
        assert!(
            stdout.contains("--tui") && stdout.contains("--pick"),
            "help should document --tui / --pick for the terminal picker:\n{stdout}"
        );
        assert!(
            stdout.contains("default") && stdout.contains("lego-tv --open"),
            "help should document LEGO TV as the default:\n{stdout}"
        );
    }
}

#[test]
fn tui_and_pick_flags_render_plain_ascii_banner_and_roster_when_piped() {
    let empty = empty_dir("tui-flag");
    for flag in ["--tui", "--pick"] {
        let out = Command::new(bin())
            .arg(flag)
            .env("LEGO_LEGACY_GAME_DATA", &empty)
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .output()
            .expect("run launcher with picker flag");

        assert!(
            !out.status.success(),
            "{flag} with no discs should exit failure"
        );
        let stdout = String::from_utf8_lossy(&out.stdout);

        assert!(
            !stdout.contains('\x1b'),
            "piped/NO_COLOR output must not contain ANSI escapes:\n{stdout}"
        );
        assert!(
            stdout.contains(".===.") && stdout.contains("+------------------------------+"),
            "expected LEGO brick ASCII art banner:\n{stdout}"
        );
        for expected in [
            "LEGO Rock Raiders",
            "Hot Wheels Stunt Track Driver",
            "LEGO Alpha Team",
            "LEGO Island",
            "LEGO Chess",
            "LEGO Racers",
            "LEGOLAND",
            "LEGO Island 2",
            "LEGO Stunt Rally",
            "t. LEGO TV",
            "no discs ripped yet",
        ] {
            assert!(
                stdout.contains(expected),
                "roster title `{expected}` missing from output:\n{stdout}"
            );
        }
        for forbidden in ["lego-ctrl", "lego-mcp"] {
            assert!(
                !stdout.contains(forbidden),
                "tool binary `{forbidden}` must never appear:\n{stdout}"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn default_no_args_launches_lego_tv_with_open_even_without_discs() {
    let empty = empty_dir("default-tv-empty-data");
    let (_dir, launcher) = install_stub_dir("default-tv", &["lego-tv"]);

    let cases: &[(&[&str], &str)] = &[
        (&[], "BIN=lego-tv ARGS=--open"),
        (
            &["--channel", "shuffle"],
            "BIN=lego-tv ARGS=--channel shuffle --open",
        ),
        (&["--audio"], "BIN=lego-tv ARGS=--local-audio --open"),
        (
            &["--bind", "127.0.0.1:8888", "--audio", "--title", "racers"],
            "BIN=lego-tv ARGS=--bind 127.0.0.1:8888 --local-audio --title racers --open",
        ),
        (&["--open"], "BIN=lego-tv ARGS=--open"),
    ];

    for (args, expected) in cases {
        let out = Command::new(&launcher)
            .args(*args)
            .env("LEGO_LEGACY_GAME_DATA", &empty)
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .output()
            .unwrap_or_else(|e| panic!("run default tv {args:?}: {e}"));

        assert!(
            out.status.success(),
            "args {args:?} failed: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(stdout.trim(), *expected, "mismatch for args {args:?}");
    }
}

#[cfg(unix)]
#[test]
fn default_no_args_falls_back_to_terminal_picker_when_lego_tv_binary_absent() {
    let empty = empty_dir("fallback-picker-empty-data");
    let (_dir, launcher) = install_stub_dir("fallback-picker", &[]);

    let out = Command::new(&launcher)
        .env("LEGO_LEGACY_GAME_DATA", &empty)
        .env("PATH", "")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .output()
        .expect("run launcher without lego-tv binary");

    assert!(
        !out.status.success(),
        "no discs in fallback picker should exit failure"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("lego-tv") && stderr.contains("--tui"),
        "fallback should explain missing lego-tv on stderr:\n{stderr}"
    );
    assert!(
        stdout.contains(".===.") && stdout.contains("LEGO Racers") && stdout.contains("t. LEGO TV"),
        "fallback should render terminal picker banner and roster:\n{stdout}"
    );

    let with_tv_flag = Command::new(&launcher)
        .args(["--channel", "shuffle"])
        .env("LEGO_LEGACY_GAME_DATA", &empty)
        .env("PATH", "")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .output()
        .expect("run launcher --channel shuffle without lego-tv binary");
    let flag_stdout = String::from_utf8_lossy(&with_tv_flag.stdout);
    let flag_stderr = String::from_utf8_lossy(&with_tv_flag.stderr);
    assert!(
        !flag_stderr.contains("no supported title"),
        "--channel shuffle must not mistake `shuffle` for a title:\n{flag_stderr}"
    );
    assert!(
        flag_stdout.contains("--channel shuffle") && flag_stdout.contains("LEGO Racers"),
        "fallback should enter picker with forwarded flags:\n{flag_stdout}"
    );
}

#[test]
fn leading_flags_with_tui_enter_picker_instead_of_unknown_title() {
    let empty = empty_dir("leading-flags");
    for picker_flag in ["--tui", "--pick"] {
        let out = Command::new(bin())
            .args([picker_flag, "--audio", "--record"])
            .env("LEGO_LEGACY_GAME_DATA", &empty)
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .output()
            .expect("run launcher picker with flags");

        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !stderr.contains("no supported title"),
            "--audio must not be rejected as an unknown title; stderr:\n{stderr}"
        );
        assert!(
            stdout.contains(".===.") && stdout.contains("LEGO Racers"),
            "should render picker banner and roster; stdout:\n{stdout}"
        );
        assert!(
            stdout.contains("--audio --record"),
            "picker should indicate forwarded flags; stdout:\n{stdout}"
        );
        assert!(
            !stdout.contains(picker_flag),
            "picker flag `{picker_flag}` must not appear in forwarded flags; stdout:\n{stdout}"
        );
    }
}

#[test]
fn unknown_and_ambiguous_titles_fail_cleanly() {
    let empty = empty_dir("bad-titles");

    for bad in ["nonexistent", "lego-ctrl", "lego-mcp"] {
        let out = Command::new(bin())
            .arg(bad)
            .env("LEGO_LEGACY_GAME_DATA", &empty)
            .env("NO_COLOR", "1")
            .output()
            .expect("run launcher with unknown title");
        assert!(!out.status.success(), "`{bad}` should fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(bad),
            "stderr should name `{bad}`:\n{stderr}"
        );
    }

    let amb = Command::new(bin())
        .arg("lego")
        .env("LEGO_LEGACY_GAME_DATA", &empty)
        .env("NO_COLOR", "1")
        .output()
        .expect("run launcher with ambiguous title");
    assert!(!amb.status.success(), "`lego` should fail as ambiguous");
    let stderr = String::from_utf8_lossy(&amb.stderr);
    assert!(
        stderr.contains("ambiguous") && stderr.contains("lego-racers"),
        "ambiguous stderr should list matching keys:\n{stderr}"
    );
}

#[cfg(unix)]
#[test]
fn short_names_and_leading_or_trailing_flags_forward_to_matching_binary() {
    let (_dir, launcher) = install_stub_dir(
        "short-names",
        &[
            "lego-rock-raiders",
            "hotwheels-stunt-track-driver",
            "lego-alpha-team",
            "lego-island",
            "lego-chess",
            "lego-racers",
            "legoland",
            "lego-island-2",
            "lego-stunt-rally",
            "lego-tv",
        ],
    );

    let cases: &[(&[&str], &str, &str)] = &[
        (&["racers", "--audio"], "lego-racers", "--audio"),
        (&["legoland", "--audio"], "legoland", "--audio"),
        (
            &["--audio", "racers", "--record"],
            "lego-racers",
            "--audio --record",
        ),
        (&["chess", "--headless"], "lego-chess", "--headless"),
        (&["island"], "lego-island", ""),
        (&["island-2", "--headless"], "lego-island-2", "--headless"),
        (
            &["lego-island-2", "--headless"],
            "lego-island-2",
            "--headless",
        ),
        (
            &["stunt-rally", "--headless"],
            "lego-stunt-rally",
            "--headless",
        ),
        (&["rally", "--headless"], "lego-stunt-rally", "--headless"),
        (&["stunt", "--headless"], "lego-stunt-rally", "--headless"),
        (
            &["lego-stunt-rally", "--headless"],
            "lego-stunt-rally",
            "--headless",
        ),
        (&["alpha-team", "--audio"], "lego-alpha-team", "--audio"),
        (
            &["rock-raiders", "--route", "m1.route"],
            "lego-rock-raiders",
            "--route m1.route",
        ),
        (
            &["hotwheels", "--audio"],
            "hotwheels-stunt-track-driver",
            "--audio",
        ),
        (&["lego-racers", "--help"], "lego-racers", "--help"),
        (
            &["--audio", "--route", "foo.route", "racers"],
            "lego-racers",
            "--audio --route foo.route",
        ),
        (
            &["tv", "--open", "--channel", "shuffle"],
            "lego-tv",
            "--open --channel shuffle",
        ),
        (
            &["lego-tv", "--bind", "127.0.0.1:7777"],
            "lego-tv",
            "--bind 127.0.0.1:7777",
        ),
        (
            &["--audio", "tv", "--channel", "shuffle"],
            "lego-tv",
            "--local-audio --channel shuffle",
        ),
        (
            &["--bind", "127.0.0.1:8888", "lego-tv", "--open"],
            "lego-tv",
            "--bind 127.0.0.1:8888 --open",
        ),
    ];

    for (args, expected_bin, expected_args) in cases {
        let out = Command::new(&launcher)
            .args(*args)
            .output()
            .unwrap_or_else(|e| panic!("run {args:?}: {e}"));
        assert!(
            out.status.success(),
            "args {args:?} failed: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let expected_line = format!("BIN={expected_bin} ARGS={expected_args}");
        assert_eq!(stdout.trim(), expected_line, "mismatch for args {args:?}");
    }
}

#[cfg(unix)]
fn run_piped_picker(
    name: &str,
    stub_key: &str,
    iso_rel: &str,
    flags: &[&str],
    choice: &str,
) -> Option<String> {
    use std::io::Write;
    use std::path::Path;

    let repo_game_data = std::env::var_os("LEGO_LEGACY_GAME_DATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("..")
                .join("game-data")
        });
    let iso = repo_game_data.join(iso_rel);
    if !iso.is_file() {
        let required = std::env::var("LEGO_LEGACY_REQUIRE_DISC").is_ok_and(|v| v != "0");
        assert!(
            !required,
            "LEGO_LEGACY_REQUIRE_DISC is set but {} is absent",
            iso.display()
        );
        eprintln!("skipping: no {} (rip your own discs there)", iso.display());
        return None;
    }

    let (_dir, launcher) = install_stub_dir(name, &[stub_key]);
    let mut child = Command::new(&launcher)
        .arg("--tui")
        .args(flags)
        .env("LEGO_LEGACY_GAME_DATA", &repo_game_data)
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn launcher");
    {
        let stdin = child.stdin.as_mut().expect("stdin");
        stdin.write_all(choice.as_bytes()).expect("write choice");
    }
    let out = child.wait_with_output().expect("wait launcher");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr:\n{stderr}\nstdout:\n{stdout}");
    Some(stdout)
}

#[cfg(unix)]
#[test]
fn piped_picker_forwards_leading_flags_when_disc_is_ready() {
    let Some(stdout) = run_piped_picker(
        "piped-picker",
        "lego-rock-raiders",
        "rock-raiders/masterpiece-rock-raiders/masterpiece-rock-raiders.iso",
        &["--audio", "--record"],
        "1\n",
    ) else {
        return;
    };
    assert!(
        stdout.contains("BIN=lego-rock-raiders ARGS=--audio --record"),
        "expected piped picker to forward flags to chosen title:\n{stdout}"
    );
}

#[cfg(unix)]
#[test]
fn piped_picker_lists_legoland_seventh_and_ready_when_disc_is_present() {
    let Some(stdout) = run_piped_picker(
        "piped-picker-legoland",
        "legoland",
        "legoland/masterpiece-legoland/masterpiece-legoland.iso",
        &["--headless"],
        "7\n",
    ) else {
        return;
    };
    assert!(
        stdout.lines().any(|l| {
            l.contains("7. LEGOLAND") && l.contains("[ready]") && l.contains("masterpiece-legoland")
        }),
        "expected `7. LEGOLAND` ready from masterpiece-legoland:\n{stdout}"
    );
    assert!(
        stdout.contains("BIN=legoland ARGS=--headless"),
        "expected piped picker choice 7 to launch legoland:\n{stdout}"
    );
}

#[cfg(unix)]
#[test]
fn piped_picker_lists_lego_island_2_eighth_and_ready_when_disc_is_present() {
    let Some(stdout) = run_piped_picker(
        "piped-picker-lego-island-2",
        "lego-island-2",
        "lego-island-2/original/original.iso",
        &["--headless"],
        "8\n",
    ) else {
        return;
    };
    assert!(
        stdout.lines().any(|l| {
            l.contains("8. LEGO Island 2") && l.contains("[ready]") && l.contains("original")
        }),
        "expected `8. LEGO Island 2` ready from original:\n{stdout}"
    );
    assert!(
        stdout.contains("BIN=lego-island-2 ARGS=--headless"),
        "expected piped picker choice 8 to launch lego-island-2:\n{stdout}"
    );
}

#[cfg(unix)]
#[test]
fn piped_picker_lists_lego_stunt_rally_ninth_and_ready_when_disc_is_present() {
    let Some(stdout) = run_piped_picker(
        "piped-picker-lego-stunt-rally",
        "lego-stunt-rally",
        "stunt-rally/stunt-rally/stunt-rally.iso",
        &["--headless"],
        "9\n",
    ) else {
        return;
    };
    assert!(
        stdout.lines().any(|l| {
            l.contains("9. LEGO Stunt Rally") && l.contains("[ready]") && l.contains("stunt-rally")
        }),
        "expected `9. LEGO Stunt Rally` ready from stunt-rally:\n{stdout}"
    );
    assert!(
        stdout.contains("BIN=lego-stunt-rally ARGS=--headless"),
        "expected piped picker choice 9 to launch lego-stunt-rally:\n{stdout}"
    );
}

#[cfg(unix)]
#[test]
fn piped_picker_launches_lego_tv_with_open_and_translated_audio() {
    let Some(stdout_t) = run_piped_picker(
        "piped-picker-lego-tv-hotkey",
        "lego-tv",
        "rock-raiders/masterpiece-rock-raiders/masterpiece-rock-raiders.iso",
        &["--audio"],
        "t\n",
    ) else {
        return;
    };
    assert!(
        stdout_t.lines().any(|l| {
            l.contains("t. LEGO TV")
                && l.contains("[ready]")
                && l.contains("browser broadcast")
                && l.contains("opens browser")
        }),
        "expected `t. LEGO TV` ready in picker:\n{stdout_t}"
    );
    assert!(
        stdout_t.contains("BIN=lego-tv ARGS=--local-audio --open"),
        "expected piped picker `t` with `--audio` to launch lego-tv with `--local-audio --open`:\n{stdout_t}"
    );

    let Some(stdout_10) = run_piped_picker(
        "piped-picker-lego-tv-num",
        "lego-tv",
        "rock-raiders/masterpiece-rock-raiders/masterpiece-rock-raiders.iso",
        &[],
        "10\n",
    ) else {
        return;
    };
    assert!(
        stdout_10.contains("BIN=lego-tv ARGS=--open"),
        "expected piped picker `10` to launch lego-tv with `--open`:\n{stdout_10}"
    );
}

#[cfg(unix)]
#[test]
fn piped_picker_reports_missing_lego_tv_binary_when_chosen() -> Result<(), String> {
    use std::io::Write;
    use std::path::Path;

    let repo_game_data = std::env::var_os("LEGO_LEGACY_GAME_DATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("..")
                .join("game-data")
        });
    let iso =
        repo_game_data.join("rock-raiders/masterpiece-rock-raiders/masterpiece-rock-raiders.iso");
    if !iso.is_file() {
        let required = std::env::var("LEGO_LEGACY_REQUIRE_DISC").is_ok_and(|v| v != "0");
        assert!(
            !required,
            "LEGO_LEGACY_REQUIRE_DISC is set but {} is absent",
            iso.display()
        );
        eprintln!("skipping: no {} (rip your own discs there)", iso.display());
        return Ok(());
    }

    let (_dir, launcher) = install_stub_dir("piped-picker-missing-lego-tv", &[]);
    let mut child = Command::new(&launcher)
        .arg("--tui")
        .env("LEGO_LEGACY_GAME_DATA", &repo_game_data)
        .env("PATH", "")
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn launcher: {e}"))?;
    {
        let Some(stdin) = child.stdin.as_mut() else {
            return Err("missing piped stdin".to_owned());
        };
        stdin
            .write_all(b"t\n")
            .map_err(|e| format!("write choice: {e}"))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("wait launcher: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "missing lego-tv binary should fail; stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.lines().any(|l| {
            l.contains("t. LEGO TV")
                && l.contains("[missing]")
                && l.contains("lego-tv binary not found")
        }),
        "expected missing lego-tv badge on stdout:\n{stdout}"
    );
    assert!(
        stderr.contains("LEGO TV cannot be started: lego-tv binary not found"),
        "expected missing lego-tv error on stderr:\n{stderr}"
    );
    Ok(())
}
