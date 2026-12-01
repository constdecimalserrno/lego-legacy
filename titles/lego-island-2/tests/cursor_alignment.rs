//! Real-disc headless + live loopback `/api/stream` WebSocket v2 cursor
//! alignment proof for LEGO Island 2 (`RelativeSteered`, #433).
//!
//! Runs retail `original` pressing `LEGO Island 2.exe` unflagged under
//! [`ControlRig::in_process`] with live draining [`SpectatorClient`] serving
//! `/api/meta`, `/api/controls`, `/api/goals`, `/api/mode`, `/api/act`, and
//! `/api/stream?fps=60` WebSocket v2 (`FRAME_FLAG_HAS_POINTER`), proving across
//! Main Menu, Options, Sound, Quit/Cancel dialog, Start submenu, 7-slot Load
//! Game, in-game Pause menu (`z02LGI`), 7-slot Save screen, and post-game
//! return to Main Menu that:
//! - `/api/meta` advertises `mouse_mode.kind == "relative_steered"`,
//!   `virtual_span == [256, 192]`, `recenter == [200, 100]`,
//!   `start_corner == [200, 100]`, `recenter_every_flip == true`, and
//!   `pointer_speed == [0.4, 0.4]` (inverse of default `2.5x` sensitivity).
//! - DirectInput8 mouse (`DISCL_NONEXCLUSIVE | DISCL_FOREGROUND`) +
//!   `SetCursor(NULL)` + `ShowCursor(FALSE)` keeps `pointer_shown == false`,
//!   `cursor_blank == true`, `cursor_visible == true`, and `hw_pointer_pos ==
//!   (200, 100)` (`SetCursorPos(200, 100)` every flip).
//! - The rendered `40x40` yellow-red arrow sprite (`0x00414e86`) aligns within
//!   `<= 2 px` of `status.pointer_pos`, `--cursor` crosshair PNG, and live WS
//!   v2 frame-locked pointer coordinates (non-circular padded-window extraction
//!   and full-screen blind localization), including near-corner targets inside
//!   `[0..600, 0..440]` and upward recenter-chunked moves exceeding
//!   `recenter.1 = 100` raw px.
//! - `/watch` Human Take Over `POST /api/act` (`source: "human"`) moves and
//!   first clicks transition Main Menu -> Options -> Sound -> Back -> Main Menu
//!   -> Quit -> Cancel -> Start -> Load Game -> Back -> New Game -> 3D Hub ->
//!   Pause -> Save -> Pause -> Quit -> OK -> Main Menu with `<= 2 px` cursor
//!   alignment on every screen.
//!
//! Needs the player's own `original` pressing rip under `game-data/`. Without
//! it the test prints a skip line and passes unless `LEGO_LEGACY_REQUIRE_DISC=1`.

use lego_island_2::LEGO_ISLAND_2;
use lego_legacy_core::cli::Cli;
use lego_legacy_core::control::observe::{render_frame_png, ObserveOptions};
use lego_legacy_core::control::{Action, Command, ControlBus};
use lego_legacy_core::testkit;
use lego_legacy_core::testkit::spectator::{
    count_diff_pixels, crosshair_center, ControlRig, SpectatorClient,
};
use std::time::Duration;

const W: u32 = 640;
const H: u32 = 480;
const MAX_ERR_PX: i32 = 2;
const EXTRACT_PAD: i32 = 16;
const MENU_SETTLE_FLIPS: u64 = 15;
const SYNC_TIMEOUT: Duration = Duration::from_secs(120);
const WS_TIMEOUT: Duration = Duration::from_secs(15);
const RUN_BUDGET: u64 = 25_000_000_000;

/// Unflagged boot route: lets `LegoSoftware.mpg` complete naturally, skips
/// `SDLogo.mpg` via `Space` (flip 580) and `IntroFMV.mpg` via click (flip 600,
/// `click_in_a_movie: Some(0x39)`), with zero mouse moves so the menu cursor
/// remains at its `(200, 100)` origin.
const BOOT_ROUTE: &str = "\
#lego-legacy-route 1\n\
flip 580 key Space down\n\
flip 582 key Space up\n\
flip 600 down left\n\
flip 602 up left\n";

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

fn current_flip(bus: &ControlBus) -> u64 {
    bus.status().flip.expect("active run status.flip")
}

/// Opaque pixel sample `(dx, dy, [b, g, r])` relative to the `40x40` arrow's
/// top-left bounding corner `(0, 0)`.
type ArrowTemplate = Vec<(i32, i32, [u8; 3])>;

fn px_bgr(buf: &[u8], x: i32, y: i32) -> [u8; 3] {
    let i = ((y as u32 * W + x as u32) * 4) as usize;
    [buf[i], buf[i + 1], buf[i + 2]]
}

fn l1_bgr(a: [u8; 3], b: [u8; 3]) -> u16 {
    u16::from(a[0].abs_diff(b[0])) + u16::from(a[1].abs_diff(b[1])) + u16::from(a[2].abs_diff(b[2]))
}

/// Non-circularly extract the largest 8-connected opaque yellow-red arrow
/// cluster from a padded `[-EXTRACT_PAD .. 44 + EXTRACT_PAD]` window across
/// well-separated samples, asserting `(min_dx, min_dy)` sits within
/// `<= MAX_ERR_PX` of `(0, 0)`.
fn extract_arrow_template(samples: &[(&[u8], (i32, i32))]) -> ArrowTemplate {
    assert!(samples.len() >= 3, "need >= 3 cursor samples");
    let min_x = -EXTRACT_PAD;
    let min_y = -EXTRACT_PAD;
    let grid_w = (44 + 2 * EXTRACT_PAD) as usize;
    let grid_h = (44 + 2 * EXTRACT_PAD) as usize;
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
        best.len() >= 800,
        "expected >= 800 opaque arrow pixels, got {}",
        best.len()
    );
    let min_dx = best.iter().map(|&(dx, _, _)| dx).min().unwrap_or(0);
    let min_dy = best.iter().map(|&(_, dy, _)| dy).min().unwrap_or(0);
    assert!(
        min_dx.abs() <= MAX_ERR_PX && min_dy.abs() <= MAX_ERR_PX,
        "extracted arrow top-left offset ({min_dx}, {min_dy}) exceeds {MAX_ERR_PX}px"
    );
    best.into_iter()
        .map(|(dx, dy, c)| (dx - min_dx, dy - min_dy, c))
        .collect()
}

/// Locate the yellow-red arrow's `(0, 0)` top-left origin blindly across the
/// entire `640x480` framebuffer (coarse 2 px sweep + 1 px refinement).
fn locate_arrow_origin(bgra: &[u8], tpl: &ArrowTemplate) -> (i32, i32, f64) {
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
                        if bgra[i].abs_diff(tb) <= 12
                            && bgra[i + 1].abs_diff(tg) <= 12
                            && bgra[i + 2].abs_diff(tr) <= 12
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
    commanded: (i32, i32),
    min_flip: u64,
) -> ((i32, i32), Vec<u8>) {
    let st = bus.status();
    let snap = bus.latest_frame().expect("target snap");
    // Quantization on `pointer_speed = 0.4` (2.5 px raw quantum) keeps
    // `status.pointer_pos` within <= 1 px of the commanded target.
    assert!(
        (st.pointer_pos.0 - commanded.0).abs() <= MAX_ERR_PX
            && (st.pointer_pos.1 - commanded.1).abs() <= MAX_ERR_PX,
        "{phase}: status.pointer_pos {:?} diverged from commanded {commanded:?}",
        st.pointer_pos
    );
    assert_eq!(
        snap.pointer_pos, st.pointer_pos,
        "{phase}: snap.pointer_pos"
    );
    assert_eq!(
        st.hw_pointer_pos,
        (200, 100),
        "{phase}: guest SetCursorPos(200, 100) anchor must stay at (200, 100)"
    );
    assert!(
        !st.pointer_shown && !snap.pointer_shown,
        "{phase}: pointer_shown must be false (ShowCursor < 0)"
    );
    assert!(
        st.cursor_blank && snap.cursor_blank,
        "{phase}: cursor_blank must be true (SetCursor(NULL))"
    );
    assert!(
        st.cursor_visible && snap.cursor_visible,
        "{phase}: cursor_visible must be true while !pointer_shown"
    );

    // `wait_for_matching_frame` checks all RGB channels bit-exact via
    // `bgra_rgb_eq` (ignoring the unused 32bpp XRGB8888 padding byte).
    let ws_frame = ws
        .wait_for_matching_frame(
            &snap.bgra,
            st.pointer_pos,
            false,
            min_flip,
            snap.flip,
            WS_TIMEOUT,
        )
        .unwrap_or_else(|e| panic!("{phase}: WS sync failed: {e}"));
    assert_eq!((ws_frame.width, ws_frame.height), (W, H));
    assert!(
        !ws_frame.pointer_blank,
        "{phase}: WS v2 pointer_blank byte must stay clear while !pointer_shown"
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
    assert_eq!(
        cross,
        Some(st.pointer_pos),
        "{phase}: --cursor crosshair center"
    );

    (st.pointer_pos, ws_frame.bgra)
}

fn assert_arrow_aligned(
    phase: &str,
    tpl: &ArrowTemplate,
    commanded: (i32, i32),
    tracked: (i32, i32),
    bgra: &[u8],
) {
    let (ax, ay, ratio) = locate_arrow_origin(bgra, tpl);
    let err_tracked_x = (ax - tracked.0).abs();
    let err_tracked_y = (ay - tracked.1).abs();
    let err_cmd_x = (ax - commanded.0).abs();
    let err_cmd_y = (ay - commanded.1).abs();
    eprintln!(
        "[#433 {phase}] cmd={commanded:?} tracked={tracked:?} arrow=({ax},{ay}) \
         err_tracked=({err_tracked_x},{err_tracked_y})px err_cmd=({err_cmd_x},{err_cmd_y})px match={ratio:.3}"
    );
    assert!(
        ratio >= 0.80,
        "{phase}: arrow template match ratio {ratio:.3} < 0.80 at ({ax}, {ay})"
    );
    assert!(
        err_tracked_x <= MAX_ERR_PX
            && err_tracked_y <= MAX_ERR_PX
            && err_cmd_x <= MAX_ERR_PX
            && err_cmd_y <= MAX_ERR_PX,
        "{phase}: arrow ({ax}, {ay}) diverged from tracked={tracked:?} / cmd={commanded:?} by \
         tracked=({err_tracked_x},{err_tracked_y})px cmd=({err_cmd_x},{err_cmd_y})px"
    );
}

#[test]
fn real_disc_relative_steered_cursor_aligns_headlessly_and_over_ws_across_menus_and_pause() {
    std::env::set_var("LEGO_LEGACY_RUNS", env!("CARGO_TARGET_TMPDIR"));
    if !testkit::rips(&LEGO_ISLAND_2.image) {
        return;
    }

    let rig = ControlRig::in_process(&LEGO_ISLAND_2, Cli::default(), RUN_BUDGET)
        .expect("start LEGO Island 2 control rig");
    let bus = rig.bus().expect("in-process ControlBus");
    let http = rig.http().with_timeout(SYNC_TIMEOUT);

    // 1. Verify /api/meta, /api/controls, /api/goals over HTTP.
    let meta = http.meta().expect("GET /api/meta");
    let meta_obj = meta.as_object().unwrap();
    let speed = meta_obj["pointer_speed"].as_array().unwrap();
    assert!((speed[0].as_f64().unwrap() - 0.4).abs() < 1e-9);
    assert!((speed[1].as_f64().unwrap() - 0.4).abs() < 1e-9);
    let mm = meta_obj["guide"].as_object().unwrap()["mouse_mode"]
        .as_object()
        .unwrap();
    let xy = |k: &str| {
        let a = mm[k].as_array().unwrap();
        (a[0].as_i64(), a[1].as_i64())
    };
    assert_eq!(mm["kind"].as_str(), Some("relative_steered"));
    assert_eq!(mm["recenter_every_flip"].as_bool(), Some(true));
    assert_eq!(mm["is_relative"].as_bool(), Some(true));
    assert_eq!(xy("virtual_span"), (Some(256), Some(192)));
    assert_eq!(xy("recenter"), (Some(200), Some(100)));
    assert_eq!(xy("start_corner"), (Some(200), Some(100)));

    let ctrl_json = http.get_json("/api/controls").expect("GET /api/controls");
    assert_eq!(
        ctrl_json.as_object().unwrap()["escape_quits"].as_bool(),
        Some(false)
    );
    assert_eq!(
        ctrl_json.as_object().unwrap()["click_in_a_movie"].as_u64(),
        Some(0x39)
    );
    let goals_json = http.get_json("/api/goals").expect("GET /api/goals");
    assert_eq!(
        goals_json.as_object().unwrap()["goals"]
            .as_array()
            .unwrap()
            .len(),
        5
    );

    // 2. Pre-boot flip 0 state (`ShowCursor(FALSE)` has not run yet at flip 0;
    //    `pointer_pos` and `hw_pointer_pos` both initialize to `(200, 100)`).
    let init_st = bus.wait_until_paused(Some(SYNC_TIMEOUT));
    assert!(init_st.paused && init_st.flip == Some(0) && !init_st.finished);
    assert_eq!(init_st.pointer_pos, (200, 100));
    assert_eq!(init_st.hw_pointer_pos, (200, 100));
    assert!(init_st.pointer_shown);

    // 3. Unflagged boot to Main Menu.
    http.pipe(BOOT_ROUTE, false, false)
        .expect("pipe boot route");
    step_flips(bus, 2_105);

    let ws = rig
        .connect()
        .expect("connect SpectatorClient")
        .with_http_timeout(SYNC_TIMEOUT);
    let mm_flip = bus.latest_frame().expect("Main Menu init frame").flip;
    let (init_pos, ws_f0) = sync_ws_and_crosshair(bus, &ws, "main-menu-init", (200, 100), mm_flip);

    let move_and_sync = |label: &str, tx: i32, ty: i32, human: bool| -> ((i32, i32), Vec<u8>) {
        let min_flip = current_flip(bus) + 1;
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

    let watch_click = |label: &str, tx: i32, ty: i32, min_diff: usize| -> u64 {
        let before = bus.latest_frame().expect("before click frame");
        let min_flip = before.flip + 1;
        let body = format!(
            r#"{{"action":"click","x":{tx},"y":{ty},"button":"left","hold_flips":2,"source":"human","wait":true,"auto_step":true}}"#
        );
        ws.act_json(&body)
            .unwrap_or_else(|e| panic!("{label}: {e}"));
        step_flips(bus, MENU_SETTLE_FLIPS);
        let after = bus.latest_frame().expect("after click frame");
        let diff = count_diff_pixels(&before.bgra, &after.bgra);
        assert!(
            diff > min_diff,
            "first /watch click {label} ({tx}, {ty}) expected > {min_diff}px transition diff, got {diff}px"
        );
        min_flip
    };

    // 4. Non-circular 3-sample extraction across separated Main Menu quadrants.
    let (p1, f1) = move_and_sync("mm-tpl-1", 80, 100, false);
    let (p2, f2) = move_and_sync("mm-tpl-2", 520, 320, false);
    let (p3, f3) = move_and_sync("mm-tpl-3", 120, 360, false);
    let tpl = extract_arrow_template(&[(&f1, p1), (&f2, p2), (&f3, p3)]);

    // Verify initial `(200, 100)`, all 3 extraction points, an upward
    // recenter-chunked move (`dy=-300`, `raw_dy=-120` > `recenter.1=100`), and
    // near-corner targets inside the `[0..600, 0..440]` guest clamp bounds.
    assert_arrow_aligned("main-menu-init", &tpl, (200, 100), init_pos, &ws_f0);
    assert_arrow_aligned("mm-tpl-1", &tpl, (80, 100), p1, &f1);
    assert_arrow_aligned("mm-tpl-2", &tpl, (520, 320), p2, &f2);
    assert_arrow_aligned("mm-tpl-3", &tpl, (120, 360), p3, &f3);
    for (label, (tx, ty)) in [
        ("mm-recenter-chunk-up", (480, 60)),
        ("mm-near-tl", (24, 24)),
        ("mm-near-br", (576, 416)),
    ] {
        let (p, f) = move_and_sync(label, tx, ty, false);
        assert_arrow_aligned(label, &tpl, (tx, ty), p, &f);
    }

    // 5. Switch to /watch Human Take Over (`owner: "shared"`, `source: "human"`).
    let mode_resp = ws
        .post_json("/api/mode", r#"{"owner":"shared"}"#)
        .expect("POST /api/mode shared");
    assert_eq!(
        mode_resp.as_object().unwrap()["ok"].as_bool(),
        Some(true),
        "POST /api/mode shared must return ok=true: {mode_resp:?}"
    );

    // Main Menu -> OPTIONS `(320, 228)` -> SOUND `(320, 252)` -> BACK `(320, 324)` -> BACK `(320, 348)`.
    let opt_min = watch_click("watch-click-options", 320, 228, 20_000);
    let (p_opt, f_opt) = sync_ws_and_crosshair(bus, &ws, "options-arrival", (320, 228), opt_min);
    assert_arrow_aligned("options-arrival", &tpl, (320, 228), p_opt, &f_opt);

    let snd_min = watch_click("watch-click-sound", 320, 252, 20_000);
    let (p_snd, f_snd) = sync_ws_and_crosshair(bus, &ws, "sound-arrival", (320, 252), snd_min);
    assert_arrow_aligned("sound-arrival", &tpl, (320, 252), p_snd, &f_snd);

    let _ = watch_click("watch-click-sound-back", 320, 324, 20_000);
    let _ = watch_click("watch-click-options-back", 320, 348, 20_000);

    // Main Menu -> QUIT `(320, 324)` -> CANCEL `(320, 228)`.
    let quit_min = watch_click("watch-click-quit", 320, 324, 20_000);
    let (p_quit, f_quit) = sync_ws_and_crosshair(bus, &ws, "quit-dialog", (320, 324), quit_min);
    assert_arrow_aligned("quit-dialog", &tpl, (320, 324), p_quit, &f_quit);
    let _ = watch_click("watch-click-cancel", 320, 228, 20_000);

    // Main Menu -> START `(320, 180)` -> LOAD GAME `(320, 228)` -> BACK `(320, 420)`.
    let start_min = watch_click("watch-click-start", 320, 180, 20_000);
    let (p_start, f_start) =
        sync_ws_and_crosshair(bus, &ws, "start-submenu", (320, 180), start_min);
    assert_arrow_aligned("start-submenu", &tpl, (320, 180), p_start, &f_start);

    let load_min = watch_click("watch-click-load-game", 320, 228, 20_000);
    let (p_load, f_load) = sync_ws_and_crosshair(bus, &ws, "load-game-slots", (320, 228), load_min);
    assert_arrow_aligned("load-game-slots", &tpl, (320, 228), p_load, &f_load);

    let _ = watch_click("watch-click-load-back", 320, 420, 20_000);

    // 6. Start -> NEW GAME `(340, 180)` -> 3D hub (`z02LGI`) -> PAUSE -> SAVE -> PAUSE -> QUIT -> OK -> Main Menu.
    let _ = watch_click("watch-click-new-game", 340, 180, 20_000);
    step_flips(bus, 6_500);
    let pause_min = current_flip(bus) + 1;
    ws.act(&Action::KeyHold {
        key: "Escape".to_owned(),
        hold_flips: 2,
        hold_ms: None,
    })
    .expect("open in-game PAUSE");
    step_flips(bus, MENU_SETTLE_FLIPS);
    let (p_pause, f_pause) =
        sync_ws_and_crosshair(bus, &ws, "ingame-pause-arrival", (340, 180), pause_min);
    assert_arrow_aligned("ingame-pause-arrival", &tpl, (340, 180), p_pause, &f_pause);

    let save_min = watch_click("watch-click-pause-save", 320, 228, 15_000);
    let (p_save, f_save) =
        sync_ws_and_crosshair(bus, &ws, "ingame-save-slots", (320, 228), save_min);
    assert_arrow_aligned("ingame-save-slots", &tpl, (320, 228), p_save, &f_save);

    ws.act(&Action::KeyHold {
        key: "Escape".to_owned(),
        hold_flips: 2,
        hold_ms: None,
    })
    .expect("back from SAVE to PAUSE");
    step_flips(bus, MENU_SETTLE_FLIPS);
    let _ = watch_click("watch-click-pause-quit", 320, 372, 15_000);
    let ret_min = watch_click("watch-click-pause-quit-ok", 320, 276, 15_000);
    step_flips(bus, 1_750);

    let (p_ret, f_ret) =
        sync_ws_and_crosshair(bus, &ws, "post-game-main-menu-arrival", (320, 276), ret_min);
    assert_arrow_aligned(
        "post-game-main-menu-arrival",
        &tpl,
        (320, 276),
        p_ret,
        &f_ret,
    );

    let (p_post, f_post) = move_and_sync("post-game-move", 140, 260, true);
    assert_arrow_aligned("post-game-move", &tpl, (140, 260), p_post, &f_post);

    let (keyframes, deltas) = ws.counts();
    eprintln!("[#433] WS v2 stream stats: keyframes={keyframes} deltas={deltas}");
    assert!(keyframes >= 1, "expected >= 1 WS v2 PNG keyframe");
    assert!(deltas >= 5, "expected >= 5 WS v2 XOR+RLE delta frames");
}
