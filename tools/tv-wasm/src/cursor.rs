//! Aspect-preserving stage coordinate mapping and `CursorModel`-parity overlay
//! visibility logic for the LEGO TV WASM client (#462).

/// Single-source parity with `lego_legacy_core::control::cursor::CursorModel::overlay_visible`:
/// returns `false` only when the OS cursor is shown (`ShowCursor >= 0`) with a
/// blank cursor shape (`SetCursor(NULL)` / transparent cursor).
#[must_use]
pub const fn cursor_overlay_visible(pointer_shown: bool, cursor_blank: bool) -> bool {
    !(pointer_shown && cursor_blank)
}

/// Parity with `/watch` (`watch.html`): hide the browser's native OS cursor over
/// the stage while Human Takeover is active whenever the guest hides its OS
/// cursor or uses a blank cursor shape.
#[must_use]
pub const fn should_hide_os_cursor(
    takeover_active: bool,
    pointer_shown: bool,
    cursor_visible: bool,
) -> bool {
    takeover_active && (!pointer_shown || !cursor_visible)
}

/// Map browser client pointer coordinates `(client_x, client_y)` inside an
/// element bounding rect `(rect_left, rect_top, rect_width, rect_height)` onto
/// guest framebuffer pixel coordinates `(x, y)` clamped to `[0..frame_width-1,
/// 0..frame_height-1]`.
///
/// Accounts for aspect-preserving letterboxing inside the element rectangle so
/// both exact-aspect canvases and full-bleed letterboxed containers map with
/// `<= 1 px` accuracy.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn stage_coords(
    client_x: f64,
    client_y: f64,
    rect_left: f64,
    rect_top: f64,
    rect_width: f64,
    rect_height: f64,
    frame_width: u32,
    frame_height: u32,
) -> Option<(i32, i32)> {
    if frame_width == 0
        || frame_height == 0
        || !client_x.is_finite()
        || !client_y.is_finite()
        || !rect_left.is_finite()
        || !rect_top.is_finite()
        || !rect_width.is_finite()
        || !rect_height.is_finite()
        || rect_width <= 0.0
        || rect_height <= 0.0
    {
        return None;
    }

    let fw = f64::from(frame_width);
    let fh = f64::from(frame_height);
    let scale = (rect_width / fw).min(rect_height / fh);
    if !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let disp_w = fw * scale;
    let disp_h = fh * scale;
    let offset_x = rect_left + (rect_width - disp_w) * 0.5;
    let offset_y = rect_top + (rect_height - disp_h) * 0.5;

    let max_x = i32::try_from(frame_width.saturating_sub(1)).unwrap_or(i32::MAX);
    let max_y = i32::try_from(frame_height.saturating_sub(1)).unwrap_or(i32::MAX);

    let norm_x = ((client_x - offset_x) * fw / disp_w).floor();
    let norm_y = ((client_y - offset_y) * fh / disp_h).floor();
    let gx = (norm_x.clamp(0.0, f64::from(max_x))) as i32;
    let gy = (norm_y.clamp(0.0, f64::from(max_y))) as i32;
    Some((gx, gy))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_aspect_mapping_matches_watch_stage_coords() {
        // 640x480 stage rendered 1:1 at (100, 50)
        assert_eq!(
            stage_coords(100.0, 50.0, 100.0, 50.0, 640.0, 480.0, 640, 480),
            Some((0, 0))
        );
        assert_eq!(
            stage_coords(420.0, 290.0, 100.0, 50.0, 640.0, 480.0, 640, 480),
            Some((320, 240))
        );
        assert_eq!(
            stage_coords(739.9, 529.9, 100.0, 50.0, 640.0, 480.0, 640, 480),
            Some((639, 479))
        );
        // Out-of-bounds clicks clamp cleanly to [0..w-1, 0..h-1]
        assert_eq!(
            stage_coords(-50.0, 9999.0, 100.0, 50.0, 640.0, 480.0, 640, 480),
            Some((0, 479))
        );
    }

    #[test]
    fn letterboxed_widescreen_and_pillarboxed_containers_map_within_one_pixel() {
        // 1920x1080 container showing 640x480 (4:3): scale = 1080/480 = 2.25
        // disp_w = 1440, disp_h = 1080, offset_x = 240, offset_y = 0
        assert_eq!(
            stage_coords(240.0, 0.0, 0.0, 0.0, 1920.0, 1080.0, 640, 480),
            Some((0, 0))
        );
        assert_eq!(
            stage_coords(960.0, 540.0, 0.0, 0.0, 1920.0, 1080.0, 640, 480),
            Some((320, 240))
        );
        // Click inside left black pillarbox clamps to x=0
        assert_eq!(
            stage_coords(50.0, 540.0, 0.0, 0.0, 1920.0, 1080.0, 640, 480),
            Some((0, 240))
        );
        // Click inside right black pillarbox clamps to x=639
        assert_eq!(
            stage_coords(1900.0, 540.0, 0.0, 0.0, 1920.0, 1080.0, 640, 480),
            Some((639, 240))
        );

        // Tall portrait container (640x1000) showing 640x480: disp_w=640, disp_h=480, offset_y=260
        assert_eq!(
            stage_coords(320.0, 260.0, 0.0, 0.0, 640.0, 1000.0, 640, 480),
            Some((320, 0))
        );
        assert_eq!(
            stage_coords(320.0, 500.0, 0.0, 0.0, 640.0, 1000.0, 640, 480),
            Some((320, 240))
        );
    }

    #[test]
    fn rejects_invalid_geometry_and_matches_cursor_model_visibility() {
        assert_eq!(
            stage_coords(10.0, 10.0, 0.0, 0.0, 0.0, 480.0, 640, 480),
            None
        );
        assert_eq!(
            stage_coords(10.0, 10.0, 0.0, 0.0, 640.0, 480.0, 0, 480),
            None
        );
        assert_eq!(
            stage_coords(f64::NAN, 10.0, 0.0, 0.0, 640.0, 480.0, 640, 480),
            None
        );

        assert!(cursor_overlay_visible(true, false));
        assert!(!cursor_overlay_visible(true, true));
        assert!(cursor_overlay_visible(false, false));
        assert!(cursor_overlay_visible(false, true));

        assert!(!should_hide_os_cursor(false, false, false));
        assert!(!should_hide_os_cursor(true, true, true));
        assert!(should_hide_os_cursor(true, false, true));
        assert!(should_hide_os_cursor(true, true, false));
    }
}
