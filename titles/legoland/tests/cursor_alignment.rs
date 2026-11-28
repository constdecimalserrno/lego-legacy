//! Real-disc headless + live loopback `/api/stream` WebSocket v2 cursor
//! alignment proof for LEGOLAND (`SoftwareRelative`, #397).
//!
//! Runs retail Masterpiece `Legoland.exe` unflagged under
//! [`ControlRig::in_process`] with live draining [`SpectatorClient`] serving
//! `/api/meta`, `/api/mode`, `/api/act`, and `/api/stream?fps=60` WebSocket v2
//! (`FRAME_FLAG_HAS_POINTER`), proving across `Player Details`, `Title Screen`,
//! `Tutorial Select`, and active isometric `Tutorial 1` gameplay (Normal,
//! Hover, Build, Erase, and Query sprites) that:
//! - DirectInput exclusive mouse acquisition (`DISCL_EXCLUSIVE | DISCL_FOREGROUND`
//!   acquired lazily on `ScanMouse`'s first `DIERR_NOTACQUIRED`) keeps
//!   `pointer_shown == false` and `cursor_visible == true` across all menus and
//!   active park play.
//! - Every rendered cursor sprite (`rab over icon.lls`, `rab over icon2.lls`,
//!   `yes/no build.lls`, `erase it.lls`, `question it.lls`) has its true
//!   top-left `(min_dx, min_dy)` tip within `<= 2 px` of `status.pointer_pos`,
//!   `--cursor` crosshair PNG, and live WS v2 frame-locked pointer coordinates
//!   (non-circular padded-window extraction + full-screen blind localization).
//! - `/watch` Human Take Over `POST /api/act` (`source: "human"`) moves and
//!   clicks transition `Player Details -> Title Screen -> Tutorial Select ->
//!   Tutorial 1` on the first click with zero coordinate reset and `<= 2 px`
//!   cursor alignment on every screen.
//!
//! Needs the player's own Masterpiece rip under `game-data/`. Without it the
//! test prints a skip line and passes unless `LEGO_LEGACY_REQUIRE_DISC=1`.

use lego_legacy_core::cli::Cli;
use lego_legacy_core::control::observe::{render_frame_png, ObserveOptions};
use lego_legacy_core::control::{Action, Command, ControlBus};
use lego_legacy_core::testkit;
use lego_legacy_core::testkit::spectator::{
    count_diff_pixels, crosshair_center, ControlRig, SpectatorClient,
};
use legoland::LEGOLAND;
use std::time::Duration;

const W: u32 = 640;
const H: u32 = 480;
const MAX_ERR_PX: i32 = 2;
const EXTRACT_PAD: i32 = 16;
const SYNC_TIMEOUT: Duration = Duration::from_secs(60);
const WS_TIMEOUT: Duration = Duration::from_secs(15);
const RUN_BUDGET: u64 = 10_000_000_000;

/// Unflagged boot route skipping `D:\lmi.avi` (`LeftControl+Q`) and
/// `D:\Intro.avi` (`Space`) to reach `Player Details` with zero mouse input so
/// the initial cursor sits at its `(320, 240)` origin.
const BOOT_ROUTE: &str = "\
#lego-legacy-route 1\n\
flip 4 key LeftControl down\n\
flip 5 key Q down\n\
flip 7 key Q up\n\
flip 8 key LeftControl up\n\
flip 37 key Space down\n\
flip 39 key Space up\n";

fn step_flips(bus: &ControlBus, flips: u64) {
    let resp = bus.dispatch_sync(Command::Step { flips }, Some(SYNC_TIMEOUT));
    assert!(
        resp.ok && resp.status.paused && !resp.status.finished,
        "step {flips} did not pause cleanly: ok={} paused={} finished={} err={:?}",
        resp.ok,
        resp.status.paused,
        resp.status.finished,
        resp.error
    );
}

/// Opaque pixel sample `(dx, dy, [b, g, r])` relative to the sprite's true
/// top-left bounding corner `(0, 0)`.
type CursorTemplate = Vec<(i32, i32, [u8; 3])>;

fn px_bgr(buf: &[u8], x: i32, y: i32) -> [u8; 3] {
    let i = ((y as u32 * W + x as u32) * 4) as usize;
    [buf[i], buf[i + 1], buf[i + 2]]
}

fn l1_bgr(a: [u8; 3], b: [u8; 3]) -> u16 {
    u16::from(a[0].abs_diff(b[0])) + u16::from(a[1].abs_diff(b[1])) + u16::from(a[2].abs_diff(b[2]))
}

/// Extract the largest 8-connected cursor sprite cluster from a padded
/// `[-EXTRACT_PAD .. box_w + EXTRACT_PAD, -EXTRACT_PAD .. box_h + EXTRACT_PAD]`
/// window across `samples` (non-circular: any constant offset shows up directly
/// in `(min_dx, min_dy)`), verify `(min_dx, min_dy)` sits within `<= MAX_ERR_PX`
/// of `(0, 0)`, and return the normalized template anchored at `(0, 0)`.
fn extract_cursor_template(
    label: &str,
    samples: &[(&[u8], (i32, i32))],
    box_w: i32,
    box_h: i32,
    min_pixels: usize,
) -> CursorTemplate {
    assert!(samples.len() >= 2, "{label}: need >= 2 cursor samples");
    let min_x = -EXTRACT_PAD;
    let min_y = -EXTRACT_PAD;
    let grid_w = (box_w + 2 * EXTRACT_PAD) as usize;
    let grid_h = (box_h + 2 * EXTRACT_PAD) as usize;
    let mut colors: Vec<Option<[u8; 3]>> = vec![None; grid_w * grid_h];

    for gy in 0..grid_h {
        let dy = min_y + gy as i32;
        for gx in 0..grid_w {
            let dx = min_x + gx as i32;
            let mut ref_c: Option<[u8; 3]> = None;
            let mut ok = true;
            for (idx, &(fg, p)) in samples.iter().enumerate() {
                let (x, y) = (p.0 + dx, p.1 + dy);
                if !(0..W as i32).contains(&x) || !(0..H as i32).contains(&y) {
                    ok = false;
                    break;
                }
                let bg = samples[(idx + 1) % samples.len()].0;
                let c = px_bgr(fg, x, y);
                if l1_bgr(c, px_bgr(bg, x, y)) <= 24 {
                    ok = false;
                    break;
                }
                match ref_c {
                    None => ref_c = Some(c),
                    Some(r)
                        if c[0].abs_diff(r[0]) <= 4
                            && c[1].abs_diff(r[1]) <= 4
                            && c[2].abs_diff(r[2]) <= 4 => {}
                    Some(_) => {
                        ok = false;
                        break;
                    }
                }
            }
            if ok {
                colors[gy * grid_w + gx] = ref_c;
            }
        }
    }

    finalize_template(label, &colors, grid_w, grid_h, min_x, min_y, min_pixels)
}

/// Extract a cursor sprite from a single frame `fg` at `pos` diffed against a
/// cursor-free background frame `bg` (used when the hoverable target is smaller
/// than a sprite width, avoiding overlapping extraction boxes).
fn extract_cursor_against_bg(
    label: &str,
    fg: &[u8],
    bg: &[u8],
    pos: (i32, i32),
    box_w: i32,
    box_h: i32,
    min_pixels: usize,
) -> CursorTemplate {
    let min_x = -EXTRACT_PAD;
    let min_y = -EXTRACT_PAD;
    let grid_w = (box_w + 2 * EXTRACT_PAD) as usize;
    let grid_h = (box_h + 2 * EXTRACT_PAD) as usize;
    let mut colors: Vec<Option<[u8; 3]>> = vec![None; grid_w * grid_h];

    for gy in 0..grid_h {
        let dy = min_y + gy as i32;
        for gx in 0..grid_w {
            let dx = min_x + gx as i32;
            let (x, y) = (pos.0 + dx, pos.1 + dy);
            if !(0..W as i32).contains(&x) || !(0..H as i32).contains(&y) {
                continue;
            }
            let c = px_bgr(fg, x, y);
            if l1_bgr(c, px_bgr(bg, x, y)) > 24 {
                colors[gy * grid_w + gx] = Some(c);
            }
        }
    }

    finalize_template(label, &colors, grid_w, grid_h, min_x, min_y, min_pixels)
}

fn finalize_template(
    label: &str,
    colors: &[Option<[u8; 3]>],
    grid_w: usize,
    grid_h: usize,
    min_x: i32,
    min_y: i32,
    min_pixels: usize,
) -> CursorTemplate {
    let mut visited = vec![false; colors.len()];
    let mut best: Vec<(i32, i32, [u8; 3])> = Vec::new();
    let mut stack = Vec::new();

    for sy in 0..grid_h {
        for sx in 0..grid_w {
            let start = sy * grid_w + sx;
            if colors[start].is_none() || visited[start] {
                continue;
            }
            visited[start] = true;
            stack.push((sx, sy));
            let mut comp = Vec::new();
            while let Some((cx, cy)) = stack.pop() {
                if let Some(c) = colors[cy * grid_w + cx] {
                    comp.push((min_x + cx as i32, min_y + cy as i32, c));
                }
                for dy in -1isize..=1 {
                    for dx in -1isize..=1 {
                        if dx == 0 && dy == 0 {
                            continue;
                        }
                        let nx = cx as isize + dx;
                        let ny = cy as isize + dy;
                        if nx >= 0 && nx < grid_w as isize && ny >= 0 && ny < grid_h as isize {
                            let ni = ny as usize * grid_w + nx as usize;
                            if colors[ni].is_some() && !visited[ni] {
                                visited[ni] = true;
                                stack.push((nx as usize, ny as usize));
                            }
                        }
                    }
                }
            }
            if comp.len() > best.len() {
                best = comp;
            }
        }
    }

    assert!(
        best.len() >= min_pixels,
        "{label}: expected >= {min_pixels} opaque cursor pixels, got {}",
        best.len()
    );
    let min_dx = best.iter().map(|&(dx, _, _)| dx).min().unwrap_or(0);
    let min_dy = best.iter().map(|&(_, dy, _)| dy).min().unwrap_or(0);
    assert!(
        min_dx.abs() <= MAX_ERR_PX && min_dy.abs() <= MAX_ERR_PX,
        "{label}: extracted sprite top-left offset ({min_dx}, {min_dy}) exceeds {MAX_ERR_PX}px"
    );
    best.into_iter()
        .map(|(dx, dy, c)| (dx - min_dx, dy - min_dy, c))
        .collect()
}

/// Locate a cursor sprite's `(0, 0)` tip blindly across the entire 640x480
/// framebuffer (coarse 2 px sweep + 1 px refinement).
fn locate_cursor_tip(bgra: &[u8], tpl: &CursorTemplate) -> (i32, i32, f64) {
    let stride = W as usize;
    let scan = |x0: i32, x1: i32, y0: i32, y1: i32, step: usize| -> (i32, i32, usize, usize) {
        let mut best = (0i32, 0i32, 0usize, 1usize);
        let y_start = y0.max(0);
        let y_end = y1.min(H as i32 - 1);
        let x_start = x0.max(0);
        let x_end = x1.min(W as i32 - 1);
        for y in (y_start..=y_end).step_by(step) {
            for x in (x_start..=x_end).step_by(step) {
                let mut hits = 0usize;
                let mut total = 0usize;
                for &(dx, dy, [tb, tg, tr]) in tpl {
                    let px = x + dx;
                    let py = y + dy;
                    if (0..W as i32).contains(&px) && (0..H as i32).contains(&py) {
                        total += 1;
                        let i = (py as usize * stride + px as usize) * 4;
                        if bgra[i].abs_diff(tb) <= 8
                            && bgra[i + 1].abs_diff(tg) <= 8
                            && bgra[i + 2].abs_diff(tr) <= 8
                        {
                            hits += 1;
                        }
                    }
                }
                if total >= tpl.len() / 2 && hits * best.3 > best.2 * total {
                    best = (x, y, hits, total);
                }
            }
        }
        best
    };

    let coarse = scan(0, W as i32 - 1, 0, H as i32 - 1, 2);
    let fine = scan(coarse.0 - 2, coarse.0 + 2, coarse.1 - 2, coarse.1 + 2, 1);
    (fine.0, fine.1, fine.2 as f64 / fine.3.max(1) as f64)
}

fn sync_ws_and_crosshair(
    bus: &ControlBus,
    ws: &SpectatorClient,
    phase: &str,
    expected: (i32, i32),
    min_flip: u64,
) -> Vec<u8> {
    let st = bus.status();
    let snap = bus.latest_frame().expect("target snap");
    assert_eq!(st.pointer_pos, expected, "{phase}: status.pointer_pos");
    assert_eq!(snap.pointer_pos, expected, "{phase}: snap.pointer_pos");
    assert!(
        !st.pointer_shown && !snap.pointer_shown,
        "{phase}: pointer_shown must be false (DISCL_EXCLUSIVE GUID_SysMouse)"
    );
    assert!(
        st.cursor_visible && snap.cursor_visible,
        "{phase}: cursor_visible must be true while !pointer_shown"
    );

    let ws_frame = ws
        .wait_for_matching_frame(&snap.bgra, expected, false, min_flip, snap.flip, WS_TIMEOUT)
        .unwrap_or_else(|e| panic!("{phase}: WS sync failed: {e}"));
    assert_eq!((ws_frame.width, ws_frame.height), (W, H));
    assert_eq!(ws_frame.bgra, *snap.bgra, "{phase}: WS BGRA bit-exact");
    assert!(
        !ws_frame.pointer_blank,
        "{phase}: WS v2 pointer_blank byte must be clear when !pointer_shown"
    );

    let crosshair_png = render_frame_png(
        &snap,
        ObserveOptions {
            cursor: true,
            ..ObserveOptions::default()
        },
        snap.pointer_pos,
    )
    .expect("render --cursor PNG");
    let cross = crosshair_center(&snap.bgra, &crosshair_png).expect("decode crosshair");
    assert_eq!(cross, Some(expected), "{phase}: --cursor crosshair center");

    ws_frame.bgra
}

fn assert_sprite_aligned(
    phase: &str,
    sprite_name: &str,
    sprite: &CursorTemplate,
    min_ratio: f64,
    expected: (i32, i32),
    bgra: &[u8],
) {
    let (tip_x, tip_y, ratio) = locate_cursor_tip(bgra, sprite);
    let dx = (tip_x - expected.0).abs();
    let dy = (tip_y - expected.1).abs();
    eprintln!(
        "[#397 {phase}] sprite={sprite_name} expected={expected:?} tip=({tip_x},{tip_y}) err=({dx},{dy})px match={ratio:.3}"
    );
    assert!(
        ratio >= min_ratio,
        "{phase}: {sprite_name} match ratio {ratio:.3} < {min_ratio:.2} at ({tip_x}, {tip_y})"
    );
    assert!(
        dx <= MAX_ERR_PX && dy <= MAX_ERR_PX,
        "{phase}: {sprite_name} tip ({tip_x}, {tip_y}) diverged from {expected:?} by ({dx},{dy})px"
    );
}

#[test]
fn real_disc_software_relative_cursor_aligns_headlessly_and_over_ws_across_menus_and_park() {
    std::env::set_var("LEGO_LEGACY_RUNS", env!("CARGO_TARGET_TMPDIR"));
    if !testkit::rips(&LEGOLAND.image) {
        return;
    }

    let rig = ControlRig::in_process(&LEGOLAND, Cli::default(), RUN_BUDGET)
        .expect("start LEGOLAND control rig");
    let bus = rig.bus().expect("in-process ControlBus");
    let http = rig.http();

    let meta = http.meta().expect("GET /api/meta");
    assert_eq!(
        meta.as_object().unwrap()["guide"].as_object().unwrap()["mouse_mode"]
            .as_object()
            .unwrap()["kind"]
            .as_str(),
        Some("software_relative")
    );

    let init_st = bus.wait_until_paused(Some(SYNC_TIMEOUT));
    assert!(init_st.paused && init_st.flip == Some(0) && !init_st.finished);
    assert_eq!(init_st.pointer_pos, (320, 240));
    assert!(!init_st.pointer_shown);

    http.pipe(BOOT_ROUTE, false, false)
        .expect("pipe boot route");
    step_flips(bus, 55);

    let ws = rig.connect().expect("connect SpectatorClient");
    let pd_init_flip = bus.latest_frame().expect("Player Details init frame").flip;
    let ws_f0 = sync_ws_and_crosshair(bus, &ws, "player-details-init", (320, 240), pd_init_flip);

    let move_and_sync = |label: &str, tx: i32, ty: i32, human: bool| -> Vec<u8> {
        let min_flip = bus.status().flip.unwrap_or(0) + 1;
        if human {
            let body = format!(
                r#"{{"action":"move","x":{tx},"y":{ty},"glide_flips":1,"source":"human","wait":true,"auto_step":true}}"#
            );
            ws.act_json(&body)
                .unwrap_or_else(|e| panic!("{label}: {e}"));
        } else {
            ws.act(&Action::Move {
                x: tx,
                y: ty,
                glide_flips: 1,
            })
            .unwrap_or_else(|e| panic!("{label}: {e}"));
        }
        step_flips(bus, 2);
        sync_ws_and_crosshair(bus, &ws, label, (tx, ty), min_flip)
    };

    let watch_click = |label: &str, tx: i32, ty: i32, button: &str, settle_after: u64| -> usize {
        let before = bus.latest_frame().expect("before click frame");
        let body = format!(
            r#"{{"action":"click","x":{tx},"y":{ty},"button":"{button}","hold_flips":2,"source":"human","wait":true,"auto_step":true}}"#
        );
        ws.act_json(&body)
            .unwrap_or_else(|e| panic!("{label}: {e}"));
        step_flips(bus, settle_after);
        let after = bus.latest_frame().expect("after click frame");
        count_diff_pixels(&before.bgra, &after.bgra)
    };

    // Extract `rab over icon.lls` (Normal) from two non-button background spots
    // and `rab over icon2.lls` (Hover) from two well-separated spots on Slot 1.
    let f1 = move_and_sync("player-details-tpl-1", 160, 100, false);
    let f2 = move_and_sync("player-details-tpl-2", 460, 100, false);
    let tpl = extract_cursor_template(
        "rab over icon.lls",
        &[(&f1, (160, 100)), (&f2, (460, 100))],
        32,
        32,
        180,
    );

    let h1 = move_and_sync("player-details-hover-tpl-1", 220, 187, false);
    let h2 = move_and_sync("player-details-hover-tpl-2", 300, 187, false);
    let tpl_hover = extract_cursor_template(
        "rab over icon2.lls",
        &[(&h1, (220, 187)), (&h2, (300, 187))],
        32,
        32,
        180,
    );

    // Initial `(320, 240)` on Player Details sits over an enabled Profile Slot,
    // rendering `rab over icon2.lls` before any mouse move has occurred.
    assert_sprite_aligned(
        "player-details-init",
        "rab over icon2.lls",
        &tpl_hover,
        0.80,
        (320, 240),
        &ws_f0,
    );

    for (label, (tx, ty)) in [
        ("player-details-1", (440, 140)),
        ("player-details-2", (80, 340)),
    ] {
        let bgra = move_and_sync(label, tx, ty, false);
        assert_sprite_aligned(label, "rab over icon.lls", &tpl, 0.80, (tx, ty), &bgra);
    }

    ws.post_json("/api/mode", r#"{"owner":"shared"}"#)
        .expect("POST /api/mode shared");

    let hover_bgra = move_and_sync("player-details-hover", 260, 187, true);
    assert_sprite_aligned(
        "player-details-hover",
        "rab over icon2.lls",
        &tpl_hover,
        0.80,
        (260, 187),
        &hover_bgra,
    );

    let _ = watch_click("watch-click-slot1", 260, 187, "left", 4);
    ws.act(&Action::TypeText {
        text: "ada".to_owned(),
        flip_gap: 1,
    })
    .expect("type lowercase profile name");
    step_flips(bus, 4);
    ws.act(&Action::KeyHold {
        key: "Return".to_owned(),
        hold_flips: 2,
        hold_ms: None,
    })
    .expect("confirm profile name");
    step_flips(bus, 8);

    let title_min = bus.status().flip.unwrap_or(0) + 1;
    let diff_title = watch_click("watch-click-accept-profile", 562, 402, "left", 16);
    assert!(
        diff_title > 40_000,
        "first /watch click on Accept (562, 402) must open Title Screen (diff={diff_title}px)"
    );
    let title_bgra = sync_ws_and_crosshair(bus, &ws, "title-screen-arrival", (562, 402), title_min);
    assert_sprite_aligned(
        "title-screen-arrival",
        "rab over icon.lls",
        &tpl,
        0.80,
        (562, 402),
        &title_bgra,
    );

    let movie_hover = move_and_sync("title-screen-hover-movie", 320, 240, true);
    assert_sprite_aligned(
        "title-screen-hover-movie",
        "rab over icon2.lls",
        &tpl_hover,
        0.80,
        (320, 240),
        &movie_hover,
    );
    for (label, (tx, ty)) in [
        ("title-screen-interior", (420, 260)),
        ("title-screen-near-tl", (24, 24)),
        ("title-screen-near-br", (600, 440)),
    ] {
        let bgra = move_and_sync(label, tx, ty, true);
        assert_sprite_aligned(label, "rab over icon.lls", &tpl, 0.80, (tx, ty), &bgra);
    }

    let tut_min = bus.status().flip.unwrap_or(0) + 1;
    let diff_tut = watch_click("watch-click-start-game", 275, 385, "left", 18);
    assert!(
        diff_tut > 40_000,
        "first /watch click on Start Game (275, 385) must open Tutorial Select (diff={diff_tut}px)"
    );
    let tut_bgra = sync_ws_and_crosshair(bus, &ws, "tutorial-select-arrival", (275, 385), tut_min);
    assert_sprite_aligned(
        "tutorial-select-arrival",
        "rab over icon.lls",
        &tpl,
        0.80,
        (275, 385),
        &tut_bgra,
    );
    for (label, (tx, ty)) in [
        ("tutorial-select-1", (320, 200)),
        ("tutorial-select-2", (440, 320)),
    ] {
        let bgra = move_and_sync(label, tx, ty, true);
        assert_sprite_aligned(label, "rab over icon.lls", &tpl, 0.80, (tx, ty), &bgra);
    }

    let diff_brief = watch_click("watch-click-tut1-enter", 577, 419, "left", 40);
    assert!(diff_brief > 40_000, "Tutorial Accept diff={diff_brief}px");
    let diff_park = watch_click("watch-click-tut1-briefing", 577, 419, "left", 30);
    assert!(diff_park > 40_000, "Briefing Accept diff={diff_park}px");
    let _ = watch_click("watch-click-close-popup-1", 558, 245, "left", 10);

    // Active isometric park loads its own 8-bit palette (~62.6% exact match vs
    // front-end `rab over icon.lls`, still locating `(0, 0)` tip blindly at 0 px).
    for (label, (tx, ty)) in [
        ("tut1-park-normal-1", (320, 180)),
        ("tut1-park-normal-2", (200, 140)),
    ] {
        let bgra = move_and_sync(label, tx, ty, true);
        assert_sprite_aligned(label, "rab over icon.lls", &tpl, 0.55, (tx, ty), &bgra);
    }

    let _ = watch_click("watch-click-legoland-tab", 52, 395, "left", 14);
    let _ = watch_click("watch-click-close-popup-2", 558, 245, "left", 10);
    let _ = watch_click("watch-click-space-tower", 60, 155, "left", 8);
    let b1 = move_and_sync("tut1-park-build-tpl1", 180, 100, true);
    let b2 = move_and_sync("tut1-park-build-tpl2", 265, 110, true);
    let tpl_build = extract_cursor_template(
        "yes/no build.lls",
        &[(&b1, (180, 100)), (&b2, (265, 110))],
        32,
        32,
        150,
    );
    let b3 = move_and_sync("tut1-park-build", 310, 115, true);
    assert_sprite_aligned(
        "tut1-park-build",
        "yes/no build.lls",
        &tpl_build,
        0.80,
        (310, 115),
        &b3,
    );
    assert!(locate_cursor_tip(&b3, &tpl).2 < 0.50);

    let _ = watch_click("watch-right-click-cancel-build", 310, 115, "right", 6);
    let norm_bg = move_and_sync("tut1-park-normal-after-build-cancel", 260, 160, true);
    assert_sprite_aligned(
        "tut1-park-normal-after-build-cancel",
        "rab over icon.lls",
        &tpl,
        0.55,
        (260, 160),
        &norm_bg,
    );

    // Sample 5 tile phases across grass so the world-locked red tile highlight
    // shifts out of the intersection, leaving `erase it.lls`.
    let _ = watch_click("watch-click-erase-tool", 199, 445, "left", 8);
    let e1 = move_and_sync("tut1-park-erase-tpl1", 150, 90, true);
    let e2 = move_and_sync("tut1-park-erase-tpl2", 206, 98, true);
    let e3 = move_and_sync("tut1-park-erase-tpl3", 252, 116, true);
    let e4 = move_and_sync("tut1-park-erase-tpl4", 310, 102, true);
    let e5 = move_and_sync("tut1-park-erase-tpl5", 150, 145, true);
    let tpl_erase = extract_cursor_template(
        "erase it.lls",
        &[
            (&e1, (150, 90)),
            (&e2, (206, 98)),
            (&e3, (252, 116)),
            (&e4, (310, 102)),
            (&e5, (150, 145)),
        ],
        36,
        32,
        150,
    );
    let e6 = move_and_sync("tut1-park-erase", 220, 105, true);
    assert_sprite_aligned(
        "tut1-park-erase",
        "erase it.lls",
        &tpl_erase,
        0.80,
        (220, 105),
        &e6,
    );
    assert!(locate_cursor_tip(&e6, &tpl).2 < 0.50);

    // Extract `question it.lls` against cursor-free `e1` (cursor far away at
    // `(150, 90)`) so hoverable target overlap cannot clip the sprite.
    let _ = watch_click("watch-click-query-tool", 119, 445, "left", 8);
    let q1 = move_and_sync("tut1-park-query-tpl", 442, 214, true);
    let tpl_query = extract_cursor_against_bg("question it.lls", &q1, &e1, (442, 214), 40, 42, 150);
    let q2 = move_and_sync("tut1-park-query", 460, 224, true);
    assert_sprite_aligned(
        "tut1-park-query",
        "question it.lls",
        &tpl_query,
        0.80,
        (460, 224),
        &q2,
    );
    assert!(locate_cursor_tip(&q2, &tpl).2 < 0.50);

    let _ = watch_click("watch-right-click-cancel", 460, 224, "right", 6);
    let after_cancel = move_and_sync("tut1-park-normal-after-cancel", 260, 160, true);
    assert_sprite_aligned(
        "tut1-park-normal-after-cancel",
        "rab over icon.lls",
        &tpl,
        0.55,
        (260, 160),
        &after_cancel,
    );

    let (keyframes, deltas) = ws.counts();
    eprintln!("[#397] WS v2 stream stats: keyframes={keyframes} deltas={deltas}");
    assert!(keyframes >= 1, "expected >= 1 WS v2 PNG keyframe");
    assert!(deltas >= 5, "expected >= 5 WS v2 XOR+RLE delta frames");
}
