# Changelog: lego-legacy-launcher

One heading per version, newest first. What each part of the launcher's version means is in
[ADR-0007](../docs/adr/0007-every-crate-carries-its-own-version.md).

## 1.4.0 — 2026-12-03

Makes `lego-legacy` with no title argument open LEGO TV (`lego-tv --open`) by default — forwarding TV flags (`--bind`, `--routes-dir`, `--data-dir`, `--title`, `--route`, `--channel`, `--include-short`, `--linger-secs`, `--max-duration`, `--agent-idle-secs`, `--local-audio`, `--no-session-registry`, `--open`) and translating `--audio` to `--local-audio` — even before any discs are ripped, and smoothly falling back to the interactive terminal picker with a diagnostic note if the `lego-tv` binary is absent (#499). Moves the interactive/line-mode terminal picker behind `--tui` / `--pick` (consumed without forwarding to child binaries), supports leading flags before `tv` / `lego-tv` (translating leading `--audio` to `--local-audio`), teaches `flag_takes_value` about `lego-tv`'s value-taking flags so invocations like `lego-legacy --channel shuffle` route to LEGO TV instead of treating `shuffle` as a title name, and updates `--help`.

## 1.3.0 — 2026-12-01

Makes LEGO TV (`t. LEGO TV`) a first-class interactive menu item in `lego-legacy` (#493): displays live readiness (`[ready]` with runnable title count and browser broadcast summary, or `[missing]` when no discs are ripped or `lego-tv` is absent), navigates cleanly with Up/Down/`j`/`k`, launches instantly via `t`/`T` in raw mode or `t`/`tv`/`lego-tv`/`10` in line mode with `--open` auto-added and `--audio` translated to `--local-audio`, accepts `lego-legacy lego-tv [flags...]` as a direct alias alongside `lego-legacy tv [flags...]`, and updates the interactive footer hint and `--help` output.

Adds the `lego-legacy tv [flags...]` subcommand (#462), spawning the sibling `lego-tv` binary beside `lego-legacy` (or on `PATH`) and forwarding all trailing flags unchanged (such as `--open`, `--bind`, `--channel`, `--title`, or `--help`).

## 1.2.0 — 2026-10-21

Lists LEGO Stunt Rally as the ninth title via `lego_legacy_catalog::TITLES`, resolving `stunt-rally`, `rally`, `stunt`, and `lego-stunt-rally` to `lego-stunt-rally` when its `stunt-rally` rip is present (#446).

Lists LEGO Island 2 as the eighth title via `lego_legacy_catalog::TITLES`, resolving `island` to `lego-island` and `island-2` / `lego-island-2` to `lego-island-2` when its `original` rip is present (#427).

Reads all supported titles from `lego_legacy_catalog::TITLES` (`&'static Title`) instead of `core::roster::ROSTER` and pins `lego-legacy-core = "=2.0.0"` (#407); CLI behavior and output are unchanged.

Lists LEGOLAND as the seventh title via `core::roster::ROSTER` and starts it as `lego-legacy legoland` when its `masterpiece-legoland` rip is present (#393).

Renders a pure-ASCII LEGO-brick / `LEGO LEGACY` banner (with ANSI brick colors on TTYs when `NO_COLOR` is unset and `TERM` is not `dumb`, plain ASCII otherwise), lists `core::roster::ROSTER` titles with aligned status badges and concise Red Book / MIDI notes, adds a POSIX `termios` interactive picker (`↑`/`↓`, `j`/`k`, `Enter`, `1..N`, `q`/`Esc`, `Ctrl-C`, falling back to line-mode input when stdin or stdout is not a TTY, `TERM=dumb`, or on platforms without POSIX `termios` support), forwards leading/trailing flags with no title (e.g. `lego-legacy --audio`), and resolves unique short/suffix title names (`racers`, `chess`, `island`, `alpha-team`, `rock-raiders`, `hotwheels`) while preserving exact keys and `--help` (#389).

Lists LEGO Racers as the sixth title via `core::roster::ROSTER` and starts it as `lego-legacy lego-racers` when its `masterpiece-racers` rip is present (#369).

Took core 1.2.0: its window changes (#140) change nothing the launcher does, since it uses core
only to find and check the rips and starts each title as a program of its own, and its roster
lists LEGO Chess (#143).

Lists LEGO Chess as the fifth title and starts it, as `lego-legacy lego-chess`, when its rip is
there (#143). It is in progress: it stops at a wall long before it is playable.

Says where LEGO Chess's music comes from (#156), as it says where Rock Raiders' does (ADR-0006):
"music is played with GM16.DLS, from the masterpiece-racers pressing", the first of LEGO Racers' and
Rock Raiders' pressings that holds it; or that the music cannot be played, and why: what a rip that is
there held instead, or that none of the four is ripped. The title starts either way.

## 1.1.0 — 2026-10-21

It lists and starts four titles, the fourth LEGO Island, playable at its 1.0.0, and runs on core
1.1.0, whose Windows and Linux backends are run by machine and not yet played by a person.

Took core 1.1.0, which the Windows (#107) and Linux (#108) backends joined, written but untested on those systems, and finds a title's `<title>.exe` beside itself on Windows.

Lists LEGO Island as the fourth title and starts it, as `lego-legacy lego-island`, when its rip is
there (#113).

## 1.0.0 — 2026-10-18

`lego-legacy`, the one front door. With no arguments it lists the three titles, says for each
whether its rip is here and is the right one, or is wrapped, damaged, the wrong bytes or missing,
and where its music comes from, then starts the one picked. Given a title's name, it starts that
title's own binary with the flags it was given.
