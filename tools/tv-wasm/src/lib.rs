//! Zero-crate Rust-to-WASM media & coordinate engine for LEGO TV (`/tv`, #462, #487).
//!
//! Pure-Rust modules (`inflate`, `png`, `video`, `audio`, `cursor`) are tested
//! natively with `cargo test -p lego-tv-wasm`, while thin
//! `#[no_mangle] pub extern "C"` functions expose linear-memory buffers
//! directly to browser JS with zero per-frame allocations.

pub mod audio;
pub mod cursor;
pub mod inflate;
pub mod png;
pub mod video;

use audio::AudioDecoder;
use cursor::{cursor_overlay_visible, should_hide_os_cursor, stage_coords};
use std::sync::Mutex;
use video::VideoDecoder;

struct Engine {
    video: VideoDecoder,
    audio: AudioDecoder,
    mapped_x: i32,
    mapped_y: i32,
}

impl Engine {
    const fn new() -> Self {
        Self {
            video: VideoDecoder::new(),
            audio: AudioDecoder::new(),
            mapped_x: 0,
            mapped_y: 0,
        }
    }
}

static ENGINE: Mutex<Engine> = Mutex::new(Engine::new());

fn with_engine<R>(f: impl FnOnce(&mut Engine) -> R) -> R {
    let mut guard = match ENGINE.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    f(&mut guard)
}

// ---------------------------------------------------------------------------
// Video WASM ABI
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn video_input_reserve(len: usize) -> *mut u8 {
    with_engine(|e| e.video.reserve_input(len))
}

#[no_mangle]
pub extern "C" fn video_process_frame(input_len: usize, now_ms: f64) -> i32 {
    with_engine(|e| match e.video.process_input(input_len, now_ms) {
        Ok(outcome) => outcome.as_code(),
        Err(err) => err.as_code(),
    })
}

/// Decode a standalone PNG file placed in the first `len` bytes of the video
/// input buffer directly into the linear-memory `RGBA8888` framebuffer.
///
/// Returns `0` on success (updating `video_frame_width`, `video_frame_height`,
/// and `video_framebuffer_*`) or a negative [`video::VideoError`] code on
/// failure (clearing `has_keyframe` without mutating the framebuffer).
#[no_mangle]
pub extern "C" fn video_decode_png_raw(len: u32) -> i32 {
    let Ok(input_len) = usize::try_from(len) else {
        return video::VideoError::MalformedPng.as_code();
    };
    with_engine(|e| match e.video.decode_png_raw_input(input_len) {
        Ok(_) => 0,
        Err(err) => err.as_code(),
    })
}

#[no_mangle]
pub extern "C" fn video_payload_ptr() -> *const u8 {
    with_engine(|e| e.video.payload_ptr())
}

#[no_mangle]
pub extern "C" fn video_payload_len() -> usize {
    with_engine(|e| e.video.payload_len())
}

#[no_mangle]
pub extern "C" fn video_pending_width() -> u32 {
    with_engine(|e| e.video.pending_width())
}

#[no_mangle]
pub extern "C" fn video_pending_height() -> u32 {
    with_engine(|e| e.video.pending_height())
}

#[no_mangle]
pub extern "C" fn video_framebuffer_reserve(width: u32, height: u32) -> *mut u8 {
    with_engine(|e| {
        e.video
            .reserve_framebuffer(width, height)
            .unwrap_or(core::ptr::null_mut())
    })
}

#[no_mangle]
pub extern "C" fn video_commit_keyframe(width: u32, height: u32) -> i32 {
    with_engine(|e| match e.video.commit_keyframe(width, height) {
        Ok(()) => 0,
        Err(err) => err.as_code(),
    })
}

#[no_mangle]
pub extern "C" fn video_framebuffer_ptr() -> *const u8 {
    with_engine(|e| e.video.framebuffer_ptr())
}

#[no_mangle]
pub extern "C" fn video_framebuffer_len() -> usize {
    with_engine(|e| e.video.framebuffer_len())
}

#[no_mangle]
pub extern "C" fn video_frame_width() -> u32 {
    with_engine(|e| e.video.width())
}

#[no_mangle]
pub extern "C" fn video_frame_height() -> u32 {
    with_engine(|e| e.video.height())
}

#[no_mangle]
pub extern "C" fn video_reset() {
    with_engine(|e| e.video.reset());
}

#[no_mangle]
pub extern "C" fn video_last_flip() -> u32 {
    with_engine(|e| e.video.last_flip())
}

#[no_mangle]
pub extern "C" fn video_has_pointer() -> u32 {
    with_engine(|e| u32::from(e.video.has_pointer()))
}

#[no_mangle]
pub extern "C" fn video_pointer_x() -> i32 {
    with_engine(|e| e.video.pointer_x())
}

#[no_mangle]
pub extern "C" fn video_pointer_y() -> i32 {
    with_engine(|e| e.video.pointer_y())
}

#[no_mangle]
pub extern "C" fn video_pointer_flags() -> u32 {
    with_engine(|e| u32::from(e.video.pointer_flags()))
}

#[no_mangle]
pub extern "C" fn video_pointer_shown() -> u32 {
    with_engine(|e| u32::from(e.video.pointer_shown()))
}

#[no_mangle]
pub extern "C" fn video_cursor_blank() -> u32 {
    with_engine(|e| u32::from(e.video.cursor_blank()))
}

#[no_mangle]
pub extern "C" fn video_cursor_visible() -> u32 {
    with_engine(|e| u32::from(e.video.cursor_visible()))
}

#[no_mangle]
pub extern "C" fn video_fps_x10() -> u32 {
    with_engine(|e| e.video.fps_x10())
}

#[no_mangle]
pub extern "C" fn video_kbps() -> u32 {
    with_engine(|e| e.video.kbps())
}

#[no_mangle]
pub extern "C" fn video_total_frames() -> u32 {
    with_engine(|e| e.video.total_frames() as u32)
}

// ---------------------------------------------------------------------------
// Audio WASM ABI
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn audio_input_reserve(len: usize) -> *mut u8 {
    with_engine(|e| e.audio.reserve_input(len))
}

#[no_mangle]
pub extern "C" fn audio_process_frame(input_len: usize) -> i32 {
    with_engine(|e| match e.audio.process_input(input_len) {
        Ok(decoded) => i32::try_from(decoded.frames).unwrap_or(i32::MAX),
        Err(err) => err.as_code(),
    })
}

#[no_mangle]
pub extern "C" fn audio_left_ptr() -> *const f32 {
    with_engine(|e| e.audio.left_ptr())
}

#[no_mangle]
pub extern "C" fn audio_right_ptr() -> *const f32 {
    with_engine(|e| e.audio.right_ptr())
}

#[no_mangle]
pub extern "C" fn audio_last_frames() -> u32 {
    with_engine(|e| u32::try_from(e.audio.last_frames()).unwrap_or(u32::MAX))
}

#[no_mangle]
pub extern "C" fn audio_sample_rate() -> u32 {
    with_engine(|e| e.audio.sample_rate_hz())
}

#[no_mangle]
pub extern "C" fn audio_last_seq() -> u32 {
    with_engine(|e| e.audio.last_seq())
}

#[no_mangle]
pub extern "C" fn audio_discontinuity() -> u32 {
    with_engine(|e| u32::from(e.audio.discontinuity()))
}

#[no_mangle]
pub extern "C" fn audio_reset() {
    with_engine(|e| e.audio.reset());
}

// ---------------------------------------------------------------------------
// Stage Coordinate & Cursor Reticle WASM ABI
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn stage_map_point(
    client_x: f64,
    client_y: f64,
    rect_left: f64,
    rect_top: f64,
    rect_width: f64,
    rect_height: f64,
    frame_width: u32,
    frame_height: u32,
) -> u32 {
    match stage_coords(
        client_x,
        client_y,
        rect_left,
        rect_top,
        rect_width,
        rect_height,
        frame_width,
        frame_height,
    ) {
        Some((x, y)) => {
            with_engine(|e| {
                e.mapped_x = x;
                e.mapped_y = y;
            });
            1
        }
        None => 0,
    }
}

#[no_mangle]
pub extern "C" fn stage_mapped_x() -> i32 {
    with_engine(|e| e.mapped_x)
}

#[no_mangle]
pub extern "C" fn stage_mapped_y() -> i32 {
    with_engine(|e| e.mapped_y)
}

#[no_mangle]
pub extern "C" fn cursor_is_overlay_visible(pointer_shown: u32, cursor_blank: u32) -> u32 {
    u32::from(cursor_overlay_visible(
        pointer_shown != 0,
        cursor_blank != 0,
    ))
}

#[no_mangle]
pub extern "C" fn cursor_should_hide_native(
    takeover_active: u32,
    pointer_shown: u32,
    cursor_visible: u32,
) -> u32 {
    u32::from(should_hide_os_cursor(
        takeover_active != 0,
        pointer_shown != 0,
        cursor_visible != 0,
    ))
}
