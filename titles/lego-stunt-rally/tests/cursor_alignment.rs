//! Real-disc headless + live loopback `/api/stream` WebSocket v2 cursor
//! alignment proof for LEGO Stunt Rally (`SoftwareAbsolute`, #451).
//!
//! Runs retail original US pressing `_msr.exe /FROMLAUNCHER` unflagged under
//! [`ControlRig::in_process`] with live draining [`SpectatorClient`] serving
//! `/api/meta`, `/api/controls`, `/api/goals`, `/api/mode`, `/api/act`, and
//! `/api/stream?fps=60` WebSocket v2 (`FRAME_FLAG_HAS_POINTER`), proving across
//! Main Menu, Select Race (Race Menu), Championship Map, Construction Mode
//! (piece select, right-click rotate, left-click place), and Exit Confirmation
//! Dialog that:
//! - `/api/meta` advertises `mouse_mode.kind == "software_absolute"`,
//!   `requires_poll_release == false`, `is_relative == false`,
//!   `click_requires_poll_release == false`, and `pointer_speed == [1.0, 1.0]`.
//! - Pre-move Main Menu (`flip 574`, before the first `WM_MOUSEMOVE`) reports
//!   `pointer_pos == (320, 240)`, `pointer_shown == true`, `cursor_blank ==
//!   false`, `cursor_visible == true`, live WS v2 `pointer_blank == false`,
//!   `--cursor` crosshair centered at exact `(320, 240)`, and guest `.bss`
//!   white LEGO hand at `(0, 0)`.
//! - Every `WM_MOUSEMOVE` (`0x4bec07..0x4becdc`) calls `SetCursor(NULL)`
//!   (`0x4bec09`, never importing `ShowCursor`, with `DISCL_NONEXCLUSIVE`
//!   DirectInput mouse), setting `pointer_shown == true`, `cursor_blank ==
//!   true`, `cursor_visible == false`, WS v2 `pointer_blank == true`, and
//!   suppressing redundant `--cursor` crosshairs (`crosshair_center == None`)
//!   while `_msr.exe` renders its own `44x60` white LEGO hand sprite
//!   (`0x4c1e41..0x4c1f5c`) clamped to `[0..620, 0..460]` in `640x480`.
//! - Blind full-screen localization of the extracted white LEGO hand sprite
//!   aligns within `<= 2 px` of commanded coordinates, `ControlStatus::pointer_pos`,
//!   and live WS v2 frame-locked pointer coordinates across Main Menu (including
//!   multi-quadrant, near-corner, and `[620, 460]` clamp verification), Race
//!   Menu, Championship Map, Construction Mode, and Exit Dialog, both headlessly
//!   and under `/watch` Human Take Over (`POST /api/act` with `source: "human"`).
//!
//! Needs the player's own `stunt-rally` pressing rip under `game-data/`.
//! Without it the test prints a skip line and passes unless
//! `LEGO_LEGACY_REQUIRE_DISC=1`.

use lego_legacy_core::cli::Cli;
use lego_legacy_core::control::observe::{render_frame_png, ObserveOptions};
use lego_legacy_core::control::{Action, Command, ControlBus};
use lego_legacy_core::testkit;
use lego_legacy_core::testkit::spectator::{
    count_diff_pixels, crosshair_center, ControlRig, SpectatorClient,
};
use lego_stunt_rally::LEGO_STUNT_RALLY;
use std::time::Duration;

const W: u32 = 640;
const H: u32 = 480;
const MAX_ERR_PX: i32 = 2;
const EXTRACT_PAD: i32 = 16;
/// `_msr.exe`'s 44x60 white LEGO hand sprite extends `dx = -11..=32`,
/// `dy = 0..=59` relative to its pointing index-finger tip `(0, 0)`.
const HAND_LEFT_DX: i32 = -11;
const HAND_CLAMP_X: i32 = 620;
const HAND_CLAMP_Y: i32 = 460;
const SYNC_TIMEOUT: Duration = Duration::from_secs(120);
const WS_TIMEOUT: Duration = Duration::from_secs(15);
const RUN_BUDGET: u64 = 12_000_000_000;

/// Unflagged boot route: lets unskippable `legospin.avi` (`20..299`) and the
/// LEGO Media splash (`300..507`) finish naturally, then skips `intro.avi`
/// natively via `Space` at flip `550` with zero mouse input so the pre-move
/// Main Menu state stays intact at flip `574`.
const BOOT_ROUTE: &str = "\
#lego-legacy-route 1\n\
flip 550 key Space down\n\
flip 552 key Space up\n";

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

fn current_flip(bus: &ControlBus) -> Result<u64, String> {
    bus.status()
        .flip
        .ok_or_else(|| "active run status.flip missing".to_owned())
}

/// Opaque pixel sample `(dx, dy, [b, g, r])` relative to the white LEGO hand's
/// pointing index-finger hotspot `(0, 0)`.
type HandTemplate = Vec<(i32, i32, [u8; 3])>;

fn px_bgr(buf: &[u8], x: i32, y: i32) -> [u8; 3] {
    let i = ((y as u32 * W + x as u32) * 4) as usize;
    [buf[i], buf[i + 1], buf[i + 2]]
}

fn l1_bgr(a: [u8; 3], b: [u8; 3]) -> u16 {
    u16::from(a[0].abs_diff(b[0])) + u16::from(a[1].abs_diff(b[1])) + u16::from(a[2].abs_diff(b[2]))
}

/// Non-circularly extract the largest 8-connected opaque white LEGO hand
/// cluster from a padded `[HAND_LEFT_DX - EXTRACT_PAD .. 33 + EXTRACT_PAD,
/// -EXTRACT_PAD .. 60 + EXTRACT_PAD]` window across >= 3 separated samples,
/// verifying `(min_dx, min_dy)` sits within `<= MAX_ERR_PX` of
/// `(HAND_LEFT_DX, 0)`.
fn extract_hand_template(samples: &[(&[u8], (i32, i32))]) -> HandTemplate {
    assert!(samples.len() >= 3, "need >= 3 cursor samples");
    let min_x = HAND_LEFT_DX - EXTRACT_PAD;
    let max_x = 33 + EXTRACT_PAD;
    let min_y = -EXTRACT_PAD;
    let max_y = 60 + EXTRACT_PAD;
    let grid_w = (max_x - min_x + 1) as usize;
    let grid_h = (max_y - min_y + 1) as usize;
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
                        if c[0].abs_diff(r[0]) <= 8
                            && c[1].abs_diff(r[1]) <= 8
                            && c[2].abs_diff(r[2]) <= 8 => {}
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
        best.len() >= 1_000,
        "expected >= 1000 opaque white LEGO hand pixels, got {}",
        best.len()
    );
    let min_dx = best.iter().map(|&(dx, _, _)| dx).min().unwrap_or(0);
    let min_dy = best.iter().map(|&(_, dy, _)| dy).min().unwrap_or(0);
    let err_x = min_dx - HAND_LEFT_DX;
    let err_y = min_dy;
    assert!(
        err_x.abs() <= MAX_ERR_PX && err_y.abs() <= MAX_ERR_PX,
        "extracted hand bbox offset ({min_dx}, {min_dy}) diverged from ({HAND_LEFT_DX}, 0) by ({err_x}, {err_y})px"
    );
    eprintln!(
        "[#451 template] extracted {} opaque hand pixels, min_dx={min_dx} (expected {HAND_LEFT_DX}), min_dy={min_dy} (expected 0)",
        best.len()
    );
    best.into_iter()
        .map(|(dx, dy, c)| (dx - err_x, dy - err_y, c))
        .collect()
}

/// Locate the white LEGO hand's pointing hotspot `(x, y)` blindly across the
/// entire `640x480` framebuffer (coarse 2 px sweep over subsampled template +
/// 1 px refinement over full template).
fn locate_hand_hotspot(bgra: &[u8], tpl: &HandTemplate, min_visible: usize) -> (i32, i32, f64) {
    let stride = W as usize;
    let scan = |x0: i32,
                x1: i32,
                y0: i32,
                y1: i32,
                step: usize,
                tpl_step: usize,
                min_vis: usize|
     -> (i32, i32, usize, usize) {
        let mut best = (0i32, 0i32, 0usize, 1usize);
        let y_start = y0.max(0);
        let y_end = y1.min(H as i32 - 1);
        let x_start = x0.max(0);
        let x_end = x1.min(W as i32 - 1);
        for y in (y_start..=y_end).step_by(step) {
            for x in (x_start..=x_end).step_by(step) {
                let mut hits = 0usize;
                let mut total = 0usize;
                for &(dx, dy, [tb, tg, tr]) in tpl.iter().step_by(tpl_step) {
                    let px = x + dx;
                    let py = y + dy;
                    if (0..W as i32).contains(&px) && (0..H as i32).contains(&py) {
                        total += 1;
                        let i = (py as usize * stride + px as usize) * 4;
                        if bgra[i].abs_diff(tb) <= 12
                            && bgra[i + 1].abs_diff(tg) <= 12
                            && bgra[i + 2].abs_diff(tr) <= 12
                        {
                            hits += 1;
                        }
                    }
                }
                if total >= min_vis && hits * best.3 > best.2 * total {
                    best = (x, y, hits, total);
                }
            }
        }
        best
    };

    let coarse = scan(
        0,
        W as i32 - 1,
        0,
        H as i32 - 1,
        2,
        2,
        (min_visible / 2).max(60),
    );
    let fine = scan(
        coarse.0 - 2,
        coarse.0 + 2,
        coarse.1 - 2,
        coarse.1 + 2,
        1,
        1,
        min_visible,
    );
    (fine.0, fine.1, fine.2 as f64 / fine.3.max(1) as f64)
}

fn sync_ws_and_crosshair(
    bus: &ControlBus,
    ws: &SpectatorClient,
    phase: &str,
    expected: (i32, i32),
    expect_blank: bool,
    min_flip: u64,
) -> Result<Vec<u8>, String> {
    let st = bus.status();
    let snap = bus
        .latest_frame()
        .ok_or_else(|| format!("{phase}: latest_frame missing"))?;
    assert_eq!(st.pointer_pos, expected, "{phase}: status.pointer_pos");
    assert_eq!(snap.pointer_pos, expected, "{phase}: snap.pointer_pos");
    assert_eq!(
        st.hw_pointer_pos, expected,
        "{phase}: status.hw_pointer_pos"
    );
    assert!(
        st.pointer_shown && snap.pointer_shown,
        "{phase}: pointer_shown must stay true (_msr.exe never imports ShowCursor and uses DISCL_NONEXCLUSIVE)"
    );
    assert_eq!(
        st.cursor_blank, expect_blank,
        "{phase}: status.cursor_blank"
    );
    assert_eq!(
        snap.cursor_blank, expect_blank,
        "{phase}: snap.cursor_blank"
    );
    assert_eq!(
        st.cursor_visible, !expect_blank,
        "{phase}: status.cursor_visible"
    );
    assert_eq!(
        snap.cursor_visible, !expect_blank,
        "{phase}: snap.cursor_visible"
    );

    let ws_frame = ws
        .wait_for_matching_frame(&snap.bgra, expected, true, min_flip, snap.flip, WS_TIMEOUT)
        .map_err(|e| format!("{phase}: WS sync failed: {e}"))?;
    assert_eq!((ws_frame.width, ws_frame.height), (W, H));
    assert_eq!(ws_frame.bgra, *snap.bgra, "{phase}: WS BGRA bit-exact");
    assert_eq!(
        ws_frame.pointer_blank, expect_blank,
        "{phase}: WS v2 pointer_blank byte"
    );

    let crosshair_png = render_frame_png(
        &snap,
        ObserveOptions {
            cursor: true,
            ..ObserveOptions::default()
        },
        snap.pointer_pos,
    )
    .map_err(|e| format!("{phase}: render --cursor PNG: {e}"))?;
    let cross = crosshair_center(&snap.bgra, &crosshair_png)
        .map_err(|e| format!("{phase}: decode crosshair: {e}"))?;
    if expect_blank {
        assert_eq!(
            cross, None,
            "{phase}: --cursor crosshair must stay suppressed after SetCursor(NULL)"
        );
    } else {
        assert_eq!(
            cross,
            Some(expected),
            "{phase}: --cursor crosshair center must match {expected:?}"
        );
    }

    Ok(ws_frame.bgra)
}

fn assert_hand_aligned(
    phase: &str,
    tpl: &HandTemplate,
    expected_hand: (i32, i32),
    min_visible: usize,
    min_ratio: f64,
    bgra: &[u8],
) {
    let (hx, hy, ratio) = locate_hand_hotspot(bgra, tpl, min_visible);
    let err_x = (hx - expected_hand.0).abs();
    let err_y = (hy - expected_hand.1).abs();
    eprintln!(
        "[#451 {phase}] expected={expected_hand:?} hand=({hx},{hy}) err=({err_x},{err_y})px match={ratio:.3}"
    );
    assert!(
        ratio >= min_ratio,
        "{phase}: white LEGO hand match ratio {ratio:.3} < {min_ratio:.2} at ({hx}, {hy})"
    );
    assert!(
        err_x <= MAX_ERR_PX && err_y <= MAX_ERR_PX,
        "{phase}: white LEGO hand ({hx}, {hy}) diverged from {expected_hand:?} by ({err_x},{err_y})px"
    );
}

#[test]
fn real_disc_software_absolute_cursor_aligns_headlessly_and_over_ws_across_menus_and_construction(
) -> Result<(), String> {
    std::env::set_var("LEGO_LEGACY_RUNS", env!("CARGO_TARGET_TMPDIR"));
    if !testkit::rips(&LEGO_STUNT_RALLY.image) {
        return Ok(());
    }

    let rig = ControlRig::in_process(&LEGO_STUNT_RALLY, Cli::default(), RUN_BUDGET)
        .map_err(|e| format!("start LEGO Stunt Rally control rig: {e}"))?;
    let bus = rig
        .bus()
        .ok_or_else(|| "in-process ControlBus missing".to_owned())?;
    let http = rig.http().with_timeout(SYNC_TIMEOUT);

    // 1. Verify /api/meta, /api/controls, /api/goals over HTTP.
    let meta = http.meta().map_err(|e| format!("GET /api/meta: {e}"))?;
    let meta_obj = meta
        .as_object()
        .ok_or_else(|| "GET /api/meta: expected JSON object".to_owned())?;
    let speed = meta_obj
        .get("pointer_speed")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "GET /api/meta: missing pointer_speed array".to_owned())?;
    let speed_x = speed
        .first()
        .and_then(|v| v.as_f64())
        .ok_or_else(|| "GET /api/meta: missing pointer_speed[0] f64".to_owned())?;
    let speed_y = speed
        .get(1)
        .and_then(|v| v.as_f64())
        .ok_or_else(|| "GET /api/meta: missing pointer_speed[1] f64".to_owned())?;
    assert!((speed_x - 1.0).abs() < 1e-9);
    assert!((speed_y - 1.0).abs() < 1e-9);
    let mm = meta_obj
        .get("guide")
        .and_then(|v| v.as_object())
        .and_then(|g| g.get("mouse_mode"))
        .and_then(|v| v.as_object())
        .ok_or_else(|| "GET /api/meta: missing guide.mouse_mode object".to_owned())?;
    assert_eq!(
        mm.get("kind").and_then(|v| v.as_str()),
        Some("software_absolute")
    );
    assert_eq!(
        mm.get("requires_poll_release").and_then(|v| v.as_bool()),
        Some(false)
    );
    assert_eq!(mm.get("is_relative").and_then(|v| v.as_bool()), Some(false));
    assert_eq!(
        mm.get("click_requires_poll_release")
            .and_then(|v| v.as_bool()),
        Some(false)
    );

    let ctrl_json = http
        .get_json("/api/controls")
        .map_err(|e| format!("GET /api/controls: {e}"))?;
    assert_eq!(
        ctrl_json
            .as_object()
            .and_then(|o| o.get("escape_quits"))
            .and_then(|v| v.as_bool()),
        Some(false)
    );
    let goals_json = http
        .get_json("/api/goals")
        .map_err(|e| format!("GET /api/goals: {e}"))?;
    let goals_len = goals_json
        .as_object()
        .and_then(|o| o.get("goals"))
        .and_then(|v| v.as_array())
        .ok_or_else(|| "GET /api/goals: missing goals array".to_owned())?
        .len();
    assert_eq!(goals_len, 4);

    // 2. Pre-boot flip 0 state (`SetCursor(NULL)` has not run yet at flip 0).
    let init_st = bus.wait_until_paused(Some(SYNC_TIMEOUT));
    assert!(init_st.paused && init_st.flip == Some(0) && !init_st.finished);
    assert_eq!(init_st.pointer_pos, (320, 240));
    assert_eq!(init_st.hw_pointer_pos, (320, 240));
    assert!(init_st.pointer_shown);
    assert!(!init_st.cursor_blank);
    assert!(init_st.cursor_visible);

    // 3. Unflagged boot to Main Menu (flip 574, zero mouse moves yet).
    http.pipe(BOOT_ROUTE, false, false)
        .map_err(|e| format!("pipe boot route: {e}"))?;
    step_flips(bus, 574);

    let ws = rig
        .connect()
        .map_err(|e| format!("connect SpectatorClient: {e}"))?
        .with_http_timeout(SYNC_TIMEOUT);
    let mm_flip = bus
        .latest_frame()
        .ok_or_else(|| "Main Menu init frame missing".to_owned())?
        .flip;
    let ws_pre_move = sync_ws_and_crosshair(
        bus,
        &ws,
        "main-menu-pre-move-crosshair",
        (320, 240),
        false,
        mm_flip,
    )?;

    let move_and_sync = |label: &str, tx: i32, ty: i32, human: bool| -> Result<Vec<u8>, String> {
        let min_flip = current_flip(bus)? + 1;
        if human {
            let body = format!(
                r#"{{"action":"move","x":{tx},"y":{ty},"glide_flips":1,"source":"human","wait":true,"auto_step":true}}"#
            );
            ws.act_json(&body).map_err(|e| format!("{label}: {e}"))?;
        } else {
            ws.act(&Action::Move {
                x: tx,
                y: ty,
                glide_flips: 1,
            })
            .map_err(|e| format!("{label}: {e}"))?;
        }
        step_flips(bus, 2);
        sync_ws_and_crosshair(bus, &ws, label, (tx, ty), true, min_flip)
    };

    let watch_click = |label: &str,
                       tx: i32,
                       ty: i32,
                       button: &str,
                       settle_flips: u64,
                       min_diff: usize|
     -> Result<u64, String> {
        let before = bus
            .latest_frame()
            .ok_or_else(|| format!("{label}: before click frame missing"))?;
        let min_flip = before.flip + 1;
        let body = format!(
            r#"{{"action":"click","x":{tx},"y":{ty},"button":"{button}","hold_flips":2,"source":"human","wait":true,"auto_step":true}}"#
        );
        ws.act_json(&body).map_err(|e| format!("{label}: {e}"))?;
        step_flips(bus, settle_flips);
        let after = bus
            .latest_frame()
            .ok_or_else(|| format!("{label}: after click frame missing"))?;
        let diff = count_diff_pixels(&before.bgra, &after.bgra);
        assert!(
            diff > min_diff,
            "first /watch click {label} ({tx}, {ty}) expected > {min_diff}px diff, got {diff}px"
        );
        Ok(min_flip)
    };

    // 4. Non-circular 3-sample white LEGO hand extraction across contrasting
    //    Main Menu backgrounds (slate-blue, bright red LEGO logo, dark/yellow
    //    car) so only truly opaque sprite pixels (excluding alpha drop shadow)
    //    enter the template.
    let f1 = move_and_sync("mm-tpl-1", 150, 150, false)?;
    let f2 = move_and_sync("mm-tpl-2", 240, 110, false)?;
    let f3 = move_and_sync("mm-tpl-3", 450, 250, false)?;
    let tpl = extract_hand_template(&[(&f1, (150, 150)), (&f2, (240, 110)), (&f3, (450, 250))]);
    let full_min_vis = tpl.len() / 2;

    // Pre-move Main Menu guest `.bss` hand sits at `(0, 0)` (left 11px clipped
    // + 3D perspective/idle-bobbing tilt near top-left corner, still locating
    // `(0, 0)` blindly at 0 px error).
    assert_hand_aligned(
        "main-menu-pre-move-bss",
        &tpl,
        (0, 0),
        full_min_vis,
        0.40,
        &ws_pre_move,
    );
    assert_hand_aligned("mm-tpl-1", &tpl, (150, 150), full_min_vis, 0.85, &f1);
    assert_hand_aligned("mm-tpl-2", &tpl, (240, 110), full_min_vis, 0.85, &f2);
    assert_hand_aligned("mm-tpl-3", &tpl, (450, 250), full_min_vis, 0.85, &f3);

    // Near-corner targets inside `[0..620, 0..460]` + exact clamp edge `(620, 460)`
    // + past-clamp `(630, 470)` proving `_msr.exe`'s `[0..620, 0..460]` clamp.
    for (label, (tx, ty)) in [("mm-near-tl", (24, 24)), ("mm-near-br", (580, 420))] {
        let f = move_and_sync(label, tx, ty, false)?;
        assert_hand_aligned(label, &tpl, (tx, ty), full_min_vis, 0.85, &f);
    }
    let f_clamp_edge = move_and_sync("mm-clamp-edge", HAND_CLAMP_X, HAND_CLAMP_Y, false)?;
    assert_hand_aligned(
        "mm-clamp-edge",
        &tpl,
        (HAND_CLAMP_X, HAND_CLAMP_Y),
        200,
        0.80,
        &f_clamp_edge,
    );
    let f_past_clamp = move_and_sync("mm-past-clamp", 630, 470, false)?;
    assert_hand_aligned(
        "mm-past-clamp",
        &tpl,
        (HAND_CLAMP_X, HAND_CLAMP_Y),
        200,
        0.80,
        &f_past_clamp,
    );

    // 5. Switch to `/watch` Human Take Over (`owner: "shared"`, `source: "human"`).
    let mode_resp = ws
        .post_json("/api/mode", r#"{"owner":"shared"}"#)
        .map_err(|e| format!("POST /api/mode shared: {e}"))?;
    assert_eq!(
        mode_resp
            .as_object()
            .and_then(|o| o.get("ok"))
            .and_then(|v| v.as_bool()),
        Some(true),
        "POST /api/mode shared must return ok=true: {mode_resp:?}"
    );

    // Main Menu -> RACING `(168, 412)` -> Select Race (Race Menu).
    let race_min = watch_click("watch-click-racing", 168, 412, "left", 25, 40_000)?;
    let f_race_arr =
        sync_ws_and_crosshair(bus, &ws, "race-menu-arrival", (168, 412), true, race_min)?;
    assert_hand_aligned(
        "race-menu-arrival",
        &tpl,
        (168, 412),
        full_min_vis,
        0.80,
        &f_race_arr,
    );
    let f_race_mid = move_and_sync("race-menu-probe", 320, 200, true)?;
    assert_hand_aligned(
        "race-menu-probe",
        &tpl,
        (320, 200),
        full_min_vis,
        0.80,
        &f_race_mid,
    );

    // Select Race -> CHAMPIONSHIP `(112, 220)` -> Championship Map.
    let champ_min = watch_click("watch-click-championship", 112, 220, "left", 35, 40_000)?;
    let f_champ_arr =
        sync_ws_and_crosshair(bus, &ws, "champ-map-arrival", (112, 220), true, champ_min)?;
    assert_hand_aligned(
        "champ-map-arrival",
        &tpl,
        (112, 220),
        full_min_vis,
        0.80,
        &f_champ_arr,
    );
    for (label, (tx, ty)) in [
        ("champ-map-center", (320, 240)),
        ("champ-map-city1", (161, 404)),
    ] {
        let f = move_and_sync(label, tx, ty, true)?;
        assert_hand_aligned(label, &tpl, (tx, ty), full_min_vis, 0.80, &f);
    }

    // Back `(36, 36)` x2 -> Main Menu -> CONSTRUCTION `(390, 412)` -> Construction Mode.
    let _ = watch_click("watch-click-champ-back", 36, 36, "left", 30, 40_000)?;
    let _ = watch_click("watch-click-race-back", 36, 36, "left", 30, 40_000)?;
    let _ = watch_click("watch-click-construction", 390, 412, "left", 45, 40_000)?;

    for (label, (tx, ty)) in [
        ("construction-probe-1", (260, 200)),
        ("construction-probe-2", (380, 300)),
    ] {
        let f = move_and_sync(label, tx, ty, true)?;
        assert_hand_aligned(label, &tpl, (tx, ty), full_min_vis, 0.80, &f);
    }

    // Pick straight track piece `(534, 92)`, move to canvas `(340, 220)`,
    // right-click rotate, left-click place.
    let _ = watch_click("watch-click-straight-piece", 534, 92, "left", 8, 500)?;
    let f_place_hover = move_and_sync("construction-place-hover", 340, 220, true)?;
    assert_hand_aligned(
        "construction-place-hover",
        &tpl,
        (340, 220),
        full_min_vis,
        0.80,
        &f_place_hover,
    );
    let _ = watch_click("watch-right-click-rotate", 340, 220, "right", 6, 500)?;
    let _ = watch_click("watch-left-click-place", 340, 220, "left", 10, 500)?;

    // Back `(36, 36)` on an unsaved Construction Mode edit opens `TRACK NOT
    // SAVED!` -> confirm green checkmark `(360, 335)` to discard and return to
    // Main Menu -> Exit `(36, 36)` -> Exit Confirmation Dialog.
    let _ = watch_click("watch-click-construction-back", 36, 36, "left", 25, 40_000)?;
    let _ = watch_click("watch-click-discard-track", 360, 335, "left", 50, 40_000)?;
    let _ = watch_click("watch-click-exit-dialog", 36, 36, "left", 25, 40_000)?;
    let f_exit_hover = move_and_sync("exit-dialog-confirm-hover", 360, 335, true)?;
    assert_hand_aligned(
        "exit-dialog-confirm-hover",
        &tpl,
        (360, 335),
        full_min_vis,
        0.80,
        &f_exit_hover,
    );

    let (keyframes, deltas) = ws.counts();
    eprintln!("[#451] WS v2 stream stats: keyframes={keyframes} deltas={deltas}");
    assert!(keyframes >= 1, "expected >= 1 WS v2 PNG keyframe");
    assert!(deltas >= 5, "expected >= 5 WS v2 XOR+RLE delta frames");
    assert!(
        !ws.is_closed(),
        "draining SpectatorClient must stay open across full run"
    );
    Ok(())
}
