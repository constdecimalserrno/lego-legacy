//! USER32: windows, messages and the pointer.
//!
//! The declared machine has one window, because every title on the roster has
//! one. What a person does reaches it through the host, is delivered at the
//! flip boundary or at one of the title's own input polls between flips
//! (#215), and is read back by the guest as messages.

use super::{cdecl, stdcall, Ctx, Object, Shim};
use crate::cpu::Stop;
use crate::guest::GuestMem;
use std::collections::BTreeMap;

/// A call here that reads what a person did is an input poll, and is named in
/// `machine::POLLS` as well (#215).
pub const SHIMS: &[Shim] = &[
    stdcall("USER32", "RegisterClassA", 1, register_class),
    stdcall("USER32", "RegisterClassExA", 1, register_class_ex),
    stdcall("USER32", "UnregisterClassA", 2, succeed),
    stdcall("USER32", "CreateWindowExA", 12, create_window),
    stdcall("USER32", "DestroyWindow", 1, destroy_window),
    stdcall("USER32", "ShowWindow", 2, succeed),
    stdcall("USER32", "BringWindowToTop", 1, bring_window_to_top),
    stdcall("USER32", "UpdateWindow", 1, update_window),
    stdcall("USER32", "InvalidateRect", 3, invalidate_rect),
    stdcall("USER32", "GetUpdateRect", 3, get_update_rect),
    stdcall("USER32", "FillRect", 3, super::gdi32::fill_rect),
    stdcall("USER32", "BeginPaint", 2, begin_paint),
    stdcall("USER32", "EndPaint", 2, succeed),
    stdcall("USER32", "SetFocus", 1, succeed),
    stdcall("USER32", "TranslateAcceleratorA", 3, translate_accelerator),
    stdcall("USER32", "LoadAcceleratorsA", 2, load_accelerators),
    stdcall("USER32", "FindWindowA", 2, find_window),
    stdcall("USER32", "GetActiveWindow", 0, active_window),
    stdcall("USER32", "GetForegroundWindow", 0, active_window),
    stdcall("USER32", "SetForegroundWindow", 1, succeed),
    stdcall("USER32", "EnumWindows", 2, enum_windows),
    stdcall(
        "USER32",
        "GetWindowThreadProcessId",
        2,
        window_thread_process_id,
    ),
    stdcall("USER32", "EnumDisplaySettingsA", 3, enum_display_settings),
    stdcall(
        "USER32",
        "ChangeDisplaySettingsA",
        2,
        change_display_settings,
    ),
    stdcall("USER32", "WaitMessage", 0, wait_message),
    stdcall(
        "USER32",
        "MsgWaitForMultipleObjects",
        5,
        msg_wait_for_multiple_objects,
    ),
    stdcall("USER32", "PeekMessageA", 5, peek_message),
    stdcall("USER32", "GetMessageA", 4, get_message),
    stdcall("USER32", "TranslateMessage", 1, translate_message),
    stdcall("USER32", "DispatchMessageA", 1, dispatch_message),
    stdcall("USER32", "DefWindowProcA", 4, default_procedure),
    stdcall("USER32", "PostQuitMessage", 1, post_quit),
    stdcall("USER32", "GetSystemMetrics", 1, system_metrics),
    stdcall("USER32", "ShowCursor", 1, show_cursor),
    stdcall("USER32", "SetWindowsHookExA", 4, set_windows_hook),
    stdcall("USER32", "UnhookWindowsHookEx", 1, succeed),
    stdcall("USER32", "CallNextHookEx", 4, succeed_zero),
    stdcall("USER32", "SetCursor", 1, set_cursor),
    stdcall("USER32", "LoadCursorA", 2, load_cursor),
    stdcall("USER32", "LoadIconA", 2, load_resource),
    stdcall("USER32", "GetClientRect", 2, client_rect),
    stdcall("USER32", "GetWindowRect", 2, client_rect),
    // A window's frame is its border, caption and menu, each as wide as
    // `GetSystemMetrics` says, and the declared machine's are all zero: its
    // window is the screen. So the rectangle a client area needs is the
    // client area, whatever the style asks for (#114).
    stdcall("USER32", "AdjustWindowRect", 3, succeed),
    stdcall("USER32", "AdjustWindowRectEx", 4, succeed),
    stdcall("USER32", "SetWindowPos", 7, succeed),
    stdcall("USER32", "SetWindowLongA", 3, set_window_long),
    stdcall("USER32", "GetWindowLongA", 2, window_long),
    stdcall("USER32", "MessageBoxA", 4, message_box),
    stdcall("USER32", "GetDC", 1, succeed_zero),
    stdcall("USER32", "ReleaseDC", 2, succeed),
    stdcall("USER32", "GetCursorPos", 1, cursor_pos),
    stdcall("USER32", "GetAsyncKeyState", 1, async_key_state),
    stdcall("USER32", "GetKeyState", 1, key_state),
    stdcall("USER32", "OffsetRect", 3, offset_rect),
    stdcall("USER32", "SetRect", 5, set_rect),
    stdcall("USER32", "SetRectEmpty", 1, set_rect_empty),
    stdcall("USER32", "IntersectRect", 3, intersect_rect),
    stdcall("USER32", "PtInRect", 3, pt_in_rect),
    stdcall("USER32", "DrawTextA", 5, super::gdi32::draw_text),
    stdcall("USER32", "SetCursorPos", 2, set_cursor_pos),
    stdcall("USER32", "ClipCursor", 1, clip_cursor),
    stdcall("USER32", "GetClipCursor", 1, get_clip_cursor),
    stdcall("USER32", "DialogBoxParamA", 5, dialog_box),
    stdcall("USER32", "CreateDialogParamA", 5, create_dialog_param),
    stdcall("USER32", "LoadStringA", 4, load_string),
    stdcall("USER32", "EndDialog", 2, end_dialog),
    stdcall("USER32", "GetDlgItem", 2, dialog_item),
    stdcall("USER32", "SendMessageA", 4, send_message),
    stdcall("USER32", "GetDesktopWindow", 0, desktop_window),
    stdcall("USER32", "PostMessageA", 4, post_message),
    stdcall("USER32", "SetActiveWindow", 1, succeed_zero),
    stdcall("USER32", "SetTimer", 4, set_timer),
    stdcall("USER32", "KillTimer", 2, kill_timer),
    // The title's window covers the declared screen from its corner, so
    // a point in it is the same point on the screen.
    stdcall("USER32", "ClientToScreen", 2, succeed),
    // Nothing on the declared machine is drawn from where a window is, and
    // the title's own windows cover the screen; the move always succeeds.
    stdcall("USER32", "MoveWindow", 6, succeed),
    stdcall("USER32", "EnableWindow", 2, enable_window),
    stdcall("USER32", "SetWindowTextA", 2, succeed),
    stdcall("USER32", "IsWindow", 1, succeed),
    stdcall("USER32", "SetCapture", 1, succeed_zero),
    stdcall("USER32", "ReleaseCapture", 0, succeed),
    cdecl("USER32", "wsprintfA", 2, wsprintf),
    stdcall("USER32", "SystemParametersInfoA", 4, system_parameters),
    stdcall("USER32", "GetTopWindow", 1, get_top_window),
    stdcall("USER32", "GetWindow", 2, succeed_zero),
    stdcall("USER32", "LoadImageA", 6, load_resource),
];

/// The one window the declared machine has.
///
/// A handle rather than a pointer, and a fixed one: a title that keeps it and
/// compares it later gets the same answer.
pub const WINDOW: u32 = 0x0001_0010;

fn wsprintf(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    // wsprintfA(buffer, format, ...): what follows the format on the stack is
    // what it formats, and Windows writes at most 1024 bytes of it.
    let format = ctx.string(args[1]).map_err(Stop::Fault)?;
    let first = ctx.cpu.r[crate::cpu::ESP] + 12;
    let fault = std::cell::Cell::new(None);
    let taken = std::cell::Cell::new(0);
    let text = {
        let ctx = &*ctx;
        fn or_fault<T>(
            fault: &std::cell::Cell<Option<crate::guest::Fault>>,
            read: Result<T, crate::guest::Fault>,
            empty: T,
        ) -> T {
            read.unwrap_or_else(|f| {
                fault.set(Some(f));
                empty
            })
        }
        printf(
            &format,
            || {
                taken.set(taken.get() + 1);
                or_fault(&fault, ctx.mem.read_u32(first + 4 * (taken.get() - 1)), 0)
            },
            |at| or_fault(&fault, ctx.string(at), String::new()),
        )
    };
    if let Some(f) = fault.get() {
        return Err(Stop::Fault(f));
    }
    let text = text.map_err(|what| Stop::NotWritten {
        what: format!("wsprintfA(\"{format}\"): {what}"),
        caller: 0,
    })?;
    ctx.write_string(args[0], 1024, &text).map_err(Stop::Fault)
}

/// Format as `wsprintf` does: `-` and `0` flags, a width, a precision, `l`
/// and `h` sizes, and `d`, `i`, `u`, `x`, `X`, `c`, `s` and `%`. Each argument
/// is a word taken by `word`; a string is the text `text` reads at the word.
///
/// # Errors
/// A conversion with no body here, named.
fn printf(
    format: &str,
    mut word: impl FnMut() -> u32,
    text: impl Fn(u32) -> String,
) -> Result<String, String> {
    let mut out = String::new();
    let mut chars = format.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let (mut left, mut zero) = (false, false);
        while let Some(&flag) = chars.peek().filter(|f| matches!(f, '-' | '0' | '#')) {
            if flag == '#' {
                return Err("the # flag".to_owned());
            }
            left |= flag == '-';
            zero |= flag == '0';
            chars.next();
        }
        let number = |chars: &mut std::iter::Peekable<std::str::Chars<'_>>| {
            let mut n = None;
            while let Some(d) = chars.peek().and_then(|c| c.to_digit(10)) {
                n = Some(n.unwrap_or(0) * 10 + d as usize);
                chars.next();
            }
            n
        };
        let width = number(&mut chars).unwrap_or(0);
        let precision = if chars.peek() == Some(&'.') {
            chars.next();
            number(&mut chars)
        } else {
            None
        };
        // A long is a word already; a short is the word's low half.
        let mut short = false;
        while let Some(&size) = chars.peek().filter(|c| matches!(c, 'l' | 'h')) {
            short = size == 'h';
            chars.next();
        }
        let mut word = || if short { word() & 0xffff } else { word() };
        let (body, numeric) = match chars.next() {
            Some('d' | 'i') if short => ((word() as i16).to_string(), true),
            Some('d' | 'i') => ((word() as i32).to_string(), true),
            Some('u') => (word().to_string(), true),
            Some('x') => (format!("{:x}", word()), true),
            Some('X') => (format!("{:X}", word()), true),
            Some('c') => (char::from(word() as u8).to_string(), false),
            Some('s') => {
                let s = text(word());
                (
                    precision.map_or(s.clone(), |p| s.chars().take(p).collect()),
                    false,
                )
            }
            Some('%') => ("%".to_owned(), false),
            other => return Err(format!("the conversion {other:?}")),
        };
        let pad = width.saturating_sub(body.chars().count());
        if left {
            out.push_str(&body);
            out.extend(std::iter::repeat_n(' ', pad));
        } else if zero && numeric {
            let (sign, digits) = body.split_at(usize::from(body.starts_with('-')));
            out.push_str(sign);
            out.extend(std::iter::repeat_n('0', pad));
            out.push_str(digits);
        } else {
            out.extend(std::iter::repeat_n(' ', pad));
            out.push_str(&body);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod printf_tests {
    #[test]
    fn a_format_takes_its_arguments_in_order() {
        let mut args = [3u32, (-7i32) as u32, 0xbeef, 0x5678, 0x1_ffff].into_iter();
        let text = super::printf(
            "play cdaudio from %i, %03d|%-4X|%s%%|%hd",
            || args.next().unwrap_or(0),
            |at| format!("<{at:x}>"),
        );
        assert_eq!(
            text.as_deref(),
            Ok("play cdaudio from 3, -07|BEEF|<5678>%|-1")
        );
        assert!(super::printf("%f", || 0, |_| String::new()).is_err());
    }
}

fn succeed(_ctx: &mut Ctx<'_>, _args: &[u32]) -> Result<u32, Stop> {
    Ok(1)
}

fn succeed_zero(_ctx: &mut Ctx<'_>, _args: &[u32]) -> Result<u32, Stop> {
    Ok(0)
}

fn register_class(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    // WNDCLASSA: the window procedure is its second field, and the machine
    // keeps it because a message it delivers has to reach the guest's own code.
    let procedure = ctx.mem.read_u32(args[0] + 4).map_err(Stop::Fault)?;
    // CS_DBLCLKS: a class that does not ask for double clicks is sent two
    // clicks instead, which is what Windows does.
    const CS_DBLCLKS: u32 = 0x0008;
    let style = ctx.mem.read_u32(args[0]).map_err(Stop::Fault)?;
    ctx.state.double_clicks = style & CS_DBLCLKS != 0;
    let cb_wnd_extra = (ctx.mem.read_u32(args[0] + 12).map_err(Stop::Fault)? as i32).clamp(0, 4096);
    ctx.state.window_extra = vec![0u8; cb_wnd_extra as usize];
    let name = {
        let at = ctx.mem.read_u32(args[0] + 36).map_err(Stop::Fault)?;
        ctx.string(at).map_err(Stop::Fault)?
    };
    ctx.state.window_procedure = procedure;
    ctx.log
        .line(&format!("window class {name} procedure {procedure:#010x}"));
    // A class atom: distinct, and not an address.
    Ok(0xc000)
}

fn register_class_ex(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    // WNDCLASSEXA prefixes WNDCLASSA with a 4-byte `cbSize` (48 bytes total).
    if args[0] == 0 || ctx.mem.read_u32(args[0]).map_err(Stop::Fault)? != 48 {
        ctx.state.last_error = 87; // ERROR_INVALID_PARAMETER
        return Ok(0);
    }
    register_class(ctx, &[args[0].wrapping_add(4)])
}

fn create_window(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    let title = ctx.string(args[2]).map_err(Stop::Fault)?;
    ctx.log.line(&format!(
        "window {title:?} {}x{} at {},{}",
        args[6] as i32, args[7] as i32, args[4] as i32, args[5] as i32
    ));
    // Only the first window: Windows activates an application once, not once
    // a window, and a title that counts the message would hear one nobody
    // sent.
    let first = !ctx.state.window_made;
    ctx.state.window_made = true;
    ctx.state.window_thread = super::kernel32::running_thread(ctx);
    ctx.state.window_style = args[3];
    ctx.state.window_instance = args[10];
    ctx.state.window_extra.fill(0);
    ctx.state.window_userdata = 0;
    if first {
        let time = u32::try_from(ctx.clock_millis & 0xffff_ffff).unwrap_or(0);
        activate(ctx.state, time);
    }
    Ok(WINDOW)
}

/// Store a 32-bit word in `WNDCLASSA.cbWndExtra` at a non-negative byte offset
/// and return the previous word; kept accessible through `WM_DESTROY` /
/// `WM_NCDESTROY` (#370).
fn set_window_long(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    const GWL_USERDATA: i32 = -21;
    let (window, index, value) = (args[0], args[1] as i32, args[2]);
    if window == WINDOW && index == GWL_USERDATA {
        let prev = ctx.state.window_userdata;
        ctx.state.window_userdata = value;
        return Ok(prev);
    }
    if window == WINDOW && index >= 0 {
        let off = index as usize;
        if let Some(slot) = off
            .checked_add(4)
            .and_then(|end| ctx.state.window_extra.get_mut(off..end))
        {
            let prev = u32::from_le_bytes(slot.try_into().unwrap_or([0; 4]));
            slot.copy_from_slice(&value.to_le_bytes());
            return Ok(prev);
        }
    }
    Ok(0)
}

/// A word of what the window system keeps about a window.
///
/// Its style, which LEGO Island's engine reads to see whether a person could
/// drag its window's edges before it takes the screen (#114), its instance,
/// which the engine reads before it builds its first picture (#118), its
/// `GWL_USERDATA` word (#447), and any extra per-window bytes requested by
/// `WNDCLASSA.cbWndExtra` (#370).
// ponytail: style and instance stay as `CreateWindowExA` was given them (the
// bits Windows adds itself, `WS_VISIBLE` / `WS_CLIPSIBLINGS`, are not added,
// and `SetWindowLongA` only persists `GWL_USERDATA` and non-negative offsets).
fn window_long(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    // GetWindowLongA(window, index).
    const GWL_STYLE: u32 = -16i32 as u32;
    const GWL_HINSTANCE: u32 = -6i32 as u32;
    const GWL_USERDATA: u32 = -21i32 as u32;
    match (args[0], args[1]) {
        (WINDOW, GWL_STYLE) if ctx.state.window_made => Ok(ctx.state.window_style),
        (WINDOW, GWL_HINSTANCE) if ctx.state.window_made => Ok(ctx.state.window_instance),
        (WINDOW, GWL_USERDATA) => Ok(ctx.state.window_userdata),
        (WINDOW, index)
            if (index as i32) >= 0
                && (index as usize)
                    .checked_add(4)
                    .is_some_and(|end| end <= ctx.state.window_extra.len()) =>
        {
            let off = index as usize;
            let bytes: [u8; 4] = ctx.state.window_extra[off..off + 4]
                .try_into()
                .unwrap_or([0; 4]);
            Ok(u32::from_le_bytes(bytes))
        }
        (window, index) => Err(Stop::NotWritten {
            what: format!(
                "USER32.dll!GetWindowLongA: index {} of window {window:#x}",
                index as i32
            ),
            caller: 0,
        }),
    }
}

/// What a window is sent, or posted, when it is asked to close.
const WM_CLOSE: u32 = 0x0010;

/// What a window is sent as it is destroyed: the first while it still has
/// everything it had, the last once nothing else is left of it.
const WM_DESTROY: u32 = 0x0002;
const WM_NCDESTROY: u32 = 0x0082;

/// DestroyWindow(window): the window is gone, and it is told, as Microsoft
/// documents: `WM_DESTROY` and then `WM_NCDESTROY` are sent to its procedure
/// and answered before this returns. The messages waiting for it go with it,
/// and its timers (#138), and what a person does from then on reaches no
/// window (#140).
///
/// The title's window is the only one the machine makes, so another handle,
/// or this one once it is gone, fails as Windows fails it, with
/// `ERROR_INVALID_WINDOW_HANDLE`.
// ponytail: the two messages Microsoft names. Windows sends a window that is
// shown and in front more before them, as it is hidden and loses the front
// (`WM_WINDOWPOSCHANGING`, `WM_WINDOWPOSCHANGED`, `WM_NCACTIVATE`,
// `WM_ACTIVATE`, `WM_ACTIVATEAPP` with 0, `WM_KILLFOCUS`); send them when a
// title is seen to read one as it closes.
fn destroy_window(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    const ERROR_INVALID_WINDOW_HANDLE: u32 = 1400;
    let window = args[0];
    if let Some(pos) = ctx.state.modeless_dialogs.iter().position(|&h| h == window) {
        ctx.state.modeless_dialogs.remove(pos);
        ctx.log
            .line(&format!("modeless dialog {window:#x} destroyed"));
        return Ok(1);
    }
    if window != WINDOW || !ctx.state.window_made {
        ctx.state.last_error = ERROR_INVALID_WINDOW_HANDLE;
        return Ok(0);
    }
    ctx.state.window_made = false;
    ctx.state.messages.retain(|m| m.window != window);
    ctx.state.timers.retain(|t| t.window != window);
    ctx.state.paint_erase = None;
    ctx.log.line("window destroyed");
    let procedure = ctx.state.window_procedure;
    super::call_each(
        ctx,
        procedure,
        &[
            vec![window, WM_DESTROY, 0, 0],
            vec![window, WM_NCDESTROY, 0, 0],
        ],
        false,
    )?;
    Ok(1)
}

/// What a window is sent when the person chooses a command of its window
/// menu, or its close button, and the command that closes it.
const WM_SYSCOMMAND: u32 = 0x0112;
const SC_CLOSE: u32 = 0xf060;

/// DefWindowProcA(window, message, wParam, lParam): what Windows does with a
/// message a title's procedure hands on. `WM_CLOSE` destroys the window, and
/// `WM_SYSCOMMAND` with `SC_CLOSE` sends it `WM_CLOSE` and answers what the
/// window answers, as Microsoft documents and Wine's `defwnd.c` does (#140);
/// `WM_PAINT` empties the window's update region (#147); every other message
/// is answered zero.
fn default_procedure(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    match (args[1], args[2] & 0xfff0) {
        (WM_CLOSE, _) => {
            destroy_window(ctx, &args[..1])?;
        }
        (WM_SYSCOMMAND, SC_CLOSE) => {
            ctx.call_guest = Some((ctx.state.window_procedure, vec![args[0], WM_CLOSE, 0, 0]));
            ctx.answer_is_the_call_s = true;
        }
        // Painting nothing still paints: `DefWindowProc` "validates the
        // update region" (Microsoft's WM_PAINT page), by the `BeginPaint` and
        // `EndPaint` Wine's `defwnd.c`, read as documentation, makes.
        (WM_PAINT, _) => ctx.state.paint_erase = None,
        _ => {}
    }
    Ok(0)
}

/// What Windows tells a title when its own application becomes the active
/// one, then its window, then that its window has the keyboard.
const WM_ACTIVATEAPP: u32 = 0x001c;
const WM_ACTIVATE: u32 = 0x0006;
const WM_SETFOCUS: u32 = 0x0007;
/// `WM_ACTIVATE`'s word for a window activated other than by a click.
const WA_ACTIVE: u32 = 1;

/// Tell the title that its application is the one in front, that its window
/// is the active one, and that its window has the keyboard.
///
/// The declared machine runs one title and nothing else, so the window it
/// makes is the active window from the moment it exists, and Windows says so,
/// in Microsoft's order: `WM_ACTIVATEAPP` as the application is about to be
/// activated, `WM_ACTIVATE` with `WA_ACTIVE` and no window deactivated, and
/// `WM_SETFOCUS` once the window has the focus, which Windows gives an
/// activated window that is not minimized: Microsoft's `WM_ACTIVATE` page says
/// `DefWindowProc` sets the keyboard focus to it, and Wine's
/// `set_active_window` (`win32u/input.c`), read as documentation, sets the
/// focus after it sends `WM_ACTIVATE`. A title that is never told
/// believes it is in the background: Hot Wheels draws a whole race into its
/// own frame buffer and puts none of it on the screen until it has heard the
/// first (#38), and LEGO Chess's framework spins in its message pump until it
/// has heard the last (0x0045C626, #196).
// ponytail: posted at `CreateWindowExA`, where Windows sends them from
// `ShowWindow` or a visible `CreateWindowExA`, and without the `WM_NCACTIVATE`
// it sends between the first two, which no title reads; #203 sends them.
fn activate(state: &mut super::State, time: u32) {
    for (message, wparam) in [
        (WM_ACTIVATEAPP, 1),
        (WM_ACTIVATE, WA_ACTIVE),
        (WM_SETFOCUS, 0),
    ] {
        state.messages.push_back(super::Message {
            window: WINDOW,
            message,
            wparam,
            lparam: 0,
            time,
            point: state.pointer,
        });
    }
}

/// Whether a keystroke is one of a window's own accelerators.
///
/// The declared machine's titles have no accelerator table — nothing on this
/// roster loads one — so no message is ever translated and every keystroke
/// goes on to the title's own window procedure.
fn translate_accelerator(_ctx: &mut Ctx<'_>, _args: &[u32]) -> Result<u32, Stop> {
    Ok(0)
}

/// A module's table of shortcut keys, by name, looked for where Windows looks:
/// in the resources its own headers point to.
///
/// LEGO Island asks its own image for `AppAccel` (#118), and that image's
/// resources are its cursors, its icons and its version, with no table of
/// keys among them. So Windows answers none, and says the kind of resource was
/// not found. An image that does hold one stops the run: nothing reads one yet.
fn load_accelerators(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    // LoadAcceleratorsA(module, name).
    const RT_ACCELERATOR: u32 = 9;
    const ERROR_RESOURCE_TYPE_NOT_FOUND: u32 = 1813;
    let module = args[0];
    let read = |at: u32| ctx.mem.read_u32(at).map_err(Stop::Fault);
    let headers = module.wrapping_add(read(module + 0x3c)?);
    // The resources are the third of the optional header's data directories.
    let resources = read(headers + 24 + 96 + 2 * 8)?;
    if resources != 0 {
        let directory = module.wrapping_add(resources);
        let counts = read(directory + 12)?;
        let (named, numbered) = (counts & 0xffff, counts >> 16);
        for entry in named..named + numbered {
            if read(directory + 16 + 8 * entry)? == RT_ACCELERATOR {
                return Err(Stop::NotWritten {
                    what: "USER32.dll!LoadAcceleratorsA: the module holds a table of keys"
                        .to_owned(),
                    caller: 0,
                });
            }
        }
    }
    ctx.state.last_error = ERROR_RESOURCE_TYPE_NOT_FOUND;
    Ok(0)
}

/// A window belonging to somebody else, by class or by name.
///
/// A title asks this to find out whether a copy of itself is already running.
/// On this machine it is the only thing running, so there is never one.
fn find_window(_ctx: &mut Ctx<'_>, _args: &[u32]) -> Result<u32, Stop> {
    Ok(0)
}

fn active_window(ctx: &mut Ctx<'_>, _args: &[u32]) -> Result<u32, Stop> {
    Ok(if ctx.state.window_made { WINDOW } else { 0 })
}

fn bring_window_to_top(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    const ERROR_INVALID_WINDOW_HANDLE: u32 = 1400;
    if args[0] != WINDOW || !ctx.state.window_made {
        ctx.state.last_error = ERROR_INVALID_WINDOW_HANDLE;
        return Ok(0);
    }
    Ok(1)
}

fn window_thread_process_id(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    // GetWindowThreadProcessId(hWnd, lpdwProcessId).
    const ERROR_INVALID_WINDOW_HANDLE: u32 = 1400;
    let (window, out_pid) = (args[0], args[1]);
    if window != WINDOW || !ctx.state.window_made {
        ctx.state.last_error = ERROR_INVALID_WINDOW_HANDLE;
        return Ok(0);
    }
    if out_pid != 0 {
        ctx.mem
            .write_u32(out_pid, crate::machine::PROCESS_ID)
            .map_err(Stop::Fault)?;
    }
    Ok(ctx.state.window_thread)
}

/// `DEVMODEA` through `dmDisplayFrequency` (Win95 minimum size).
const DEVMODEA_MIN_BYTES: u32 = 124;
const DM_BITSPERPEL: u32 = 0x0004_0000;
const DM_PELSWIDTH: u32 = 0x0008_0000;
const DM_PELSHEIGHT: u32 = 0x0010_0000;
const DM_DISPLAYFREQUENCY: u32 = 0x0040_0000;

fn enum_display_settings(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    // EnumDisplaySettingsA(lpszDeviceName, iModeNum, lpDevMode).
    const ENUM_CURRENT_SETTINGS: u32 = u32::MAX;
    let (mode_num, at) = (args[1], args[2]);
    if at == 0 {
        return Ok(0);
    }
    let (width, height, depth) = if mode_num == ENUM_CURRENT_SETTINGS {
        ctx.state.display_mode
    } else {
        let Some(&mode) = ctx.title.declared.modes.get(mode_num as usize) else {
            return Ok(0);
        };
        mode
    };
    // Only zero recognized DEVMODEA struct sizes (124 Win3.1/NT3.5, 148 Win95/98,
    // 156 Win2000+); uninitialized stack garbage falls back to 124 so we never
    // overwrite caller stack past DEVMODEA.
    let caller_size = ctx.mem.read_u32(at + 0x24).map_err(Stop::Fault)? & 0xffff;
    let size = if matches!(caller_size, 124 | 148 | 156) {
        caller_size
    } else {
        DEVMODEA_MIN_BYTES
    };
    ctx.mem
        .write(at, &vec![0u8; size as usize])
        .map_err(Stop::Fault)?;
    // dmSpecVersion (0x0400) | dmDriverVersion (0x0400 << 16).
    ctx.mem
        .write_u32(at + 0x20, 0x0400_0400)
        .map_err(Stop::Fault)?;
    // dmSize | dmDriverExtra (0).
    ctx.mem.write_u32(at + 0x24, size).map_err(Stop::Fault)?;
    ctx.mem
        .write_u32(
            at + 0x28,
            DM_BITSPERPEL | DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY,
        )
        .map_err(Stop::Fault)?;
    ctx.mem.write_u32(at + 0x68, depth).map_err(Stop::Fault)?;
    ctx.mem.write_u32(at + 0x6c, width).map_err(Stop::Fault)?;
    ctx.mem.write_u32(at + 0x70, height).map_err(Stop::Fault)?;
    ctx.mem.write_u32(at + 0x74, 0).map_err(Stop::Fault)?;
    let hz = u32::try_from(super::ddraw::refresh_hz(ctx)).unwrap_or(60);
    ctx.mem.write_u32(at + 0x78, hz).map_err(Stop::Fault)?;
    Ok(1)
}

fn change_display_settings(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    // ChangeDisplaySettingsA(lpDevMode, dwFlags).
    const DISP_CHANGE_SUCCESSFUL: u32 = 0;
    const DISP_CHANGE_BADMODE: u32 = -2i32 as u32;
    const CDS_TEST: u32 = 0x0000_0002;
    let (at, flags) = (args[0], args[1]);
    let default_mode = ctx
        .title
        .declared
        .modes
        .first()
        .copied()
        .unwrap_or(ctx.state.display_mode);
    let target = if at == 0 {
        default_mode
    } else {
        let fields = ctx.mem.read_u32(at + 0x28).map_err(Stop::Fault)?;
        if fields == 0 {
            default_mode
        } else {
            let (mut width, mut height, mut depth) = ctx.state.display_mode;
            if fields & DM_BITSPERPEL != 0 {
                depth = ctx.mem.read_u32(at + 0x68).map_err(Stop::Fault)?;
            }
            if fields & DM_PELSWIDTH != 0 {
                width = ctx.mem.read_u32(at + 0x6c).map_err(Stop::Fault)?;
            }
            if fields & DM_PELSHEIGHT != 0 {
                height = ctx.mem.read_u32(at + 0x70).map_err(Stop::Fault)?;
            }
            (width, height, depth)
        }
    };
    if target.0 == 0 || target.1 == 0 || target.2 == 0 {
        return Ok(DISP_CHANGE_BADMODE);
    }
    if flags & CDS_TEST == 0 {
        ctx.state.display_mode = target;
        let middle = (target.0 as i32 / 2, target.1 as i32 / 2);
        ctx.state.pointer = middle;
        ctx.state.last_move = middle;
        ctx.log.line(&format!(
            "display mode {}x{}x{} via ChangeDisplaySettingsA",
            target.0, target.1, target.2
        ));
    }
    Ok(DISP_CHANGE_SUCCESSFUL)
}

fn get_update_rect(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    // GetUpdateRect(hWnd, lpRect, bErase): reports whether the update region is
    // non-empty without clearing it.
    let (window, rect_at) = (args[0], args[1]);
    if window != WINDOW || !ctx.state.window_made {
        return Ok(0);
    }
    let dirty = ctx.state.paint_erase.is_some();
    if rect_at != 0 {
        write_rect(ctx, rect_at, if dirty { screen(ctx) } else { [0; 4] })?;
    }
    Ok(u32::from(dirty))
}

/// Where the mouse's own data format keeps what moved: the two axes, and the
/// first button. `c_dfDIMouse`, which is the format a title asks for by name.
const DIMOUSE_X: u32 = 0;
const DIMOUSE_Y: u32 = 4;
const DIMOUSE_BUTTON0: u32 = 12;
const DIMOUSE_BUTTON1: u32 = 13;

/// What a device says about a button or a key that is down.
const DOWN: u32 = 0x80;

const WM_MOUSEMOVE: u32 = 0x0200;
const WM_LBUTTONDOWN: u32 = 0x0201;
const WM_LBUTTONUP: u32 = 0x0202;
const WM_LBUTTONDBLCLK: u32 = 0x0203;
const WM_RBUTTONDOWN: u32 = 0x0204;
const WM_RBUTTONUP: u32 = 0x0205;
const WM_RBUTTONDBLCLK: u32 = 0x0206;
const WM_KEYDOWN: u32 = 0x0100;
const WM_KEYUP: u32 = 0x0101;
const WM_CHAR: u32 = 0x0102;
const WM_SYSKEYDOWN: u32 = 0x0104;
const WM_SYSKEYUP: u32 = 0x0105;
const MK_LBUTTON: u32 = 0x0001;
const MK_RBUTTON: u32 = 0x0002;

/// How long after a click a second one beside it is a double click, and how
/// far beside it is still beside it.
///
/// Declared: Windows' own defaults, `GetDoubleClickTime` and
/// `SM_CXDOUBLECLK`, neither of which this machine lets a person change.
const DOUBLE_CLICK_MILLIS: u32 = 500;
const DOUBLE_CLICK_SLOP: i32 = 4;

/// The virtual key a `DIK_` number stands for, on the keyboard the declared
/// machine has.
///
/// DirectInput numbers a key by where it sits — a PC's set-1 scan codes, with
/// the ones after the grey prefix carrying `0x80`. A title reading its
/// keyboard from its window sees the virtual key instead, and this is the map
/// between them. Every number a host's key table can produce, the Mac's or
/// X's ([`crate::host::x11::direct_input_key`]), is here; anything else
/// reaches the window as nothing (#59).
fn virtual_key(code: u32) -> Option<u32> {
    Some(match code {
        0x01 => 0x1b,                      // Escape
        0x02..=0x0a => 0x30 + code - 0x01, // 1 to 9
        0x0b => 0x30,                      // 0
        0x0c => 0xbd,                      // Minus
        0x0d => 0xbb,                      // Equals
        0x0e => 0x08,                      // Backspace
        0x0f => 0x09,                      // Tab
        0x10 => 0x51,                      // Q
        0x11 => 0x57,                      // W
        0x12 => 0x45,                      // E
        0x13 => 0x52,                      // R
        0x14 => 0x54,                      // T
        0x15 => 0x59,                      // Y
        0x16 => 0x55,                      // U
        0x17 => 0x49,                      // I
        0x18 => 0x4f,                      // O
        0x19 => 0x50,                      // P
        0x1a => 0xdb,                      // Left bracket
        0x1b => 0xdd,                      // Right bracket
        0x1c | 0x9c => 0x0d,               // Return, and the keypad's
        0x1d | 0x9d => 0x11,               // Control, either of them
        0x1e => 0x41,                      // A
        0x1f => 0x53,                      // S
        0x20 => 0x44,                      // D
        0x21 => 0x46,                      // F
        0x22 => 0x47,                      // G
        0x23 => 0x48,                      // H
        0x24 => 0x4a,                      // J
        0x25 => 0x4b,                      // K
        0x26 => 0x4c,                      // L
        0x27 => 0xba,                      // Semicolon
        0x28 => 0xde,                      // Apostrophe
        0x29 => 0xc0,                      // Grave
        0x2a | 0x36 => 0x10,               // Shift, either of them
        0x2b => 0xdc,                      // Backslash
        0x2c => 0x5a,                      // Z
        0x2d => 0x58,                      // X
        0x2e => 0x43,                      // C
        0x2f => 0x56,                      // V
        0x30 => 0x42,                      // B
        0x31 => 0x4e,                      // N
        0x32 => 0x4d,                      // M
        0x33 => 0xbc,                      // Comma
        0x34 => 0xbe,                      // Period
        0x35 => 0xbf,                      // Slash
        0xb5 => 0x6f,                      // Keypad divide
        0x37 => 0x6a,                      // Keypad multiply
        0x38 | 0xb8 => 0x12,               // Alt, either of them
        0x39 => 0x20,                      // Space
        0x3a => 0x14,                      // Caps lock
        0x3b..=0x44 => 0x70 + code - 0x3b, // F1 to F10
        0x45 => 0x90,                      // Num lock
        0x46 => 0x91,                      // Scroll lock
        0x47 => 0x67,                      // Keypad 7
        0x48 => 0x68,                      // Keypad 8
        0x49 => 0x69,                      // Keypad 9
        0x4a => 0x6d,                      // Keypad minus
        0x4b => 0x64,                      // Keypad 4
        0x4c => 0x65,                      // Keypad 5
        0x4d => 0x66,                      // Keypad 6
        0x4e => 0x6b,                      // Keypad plus
        0x4f => 0x61,                      // Keypad 1
        0x50 => 0x62,                      // Keypad 2
        0x51 => 0x63,                      // Keypad 3
        0x52 => 0x60,                      // Keypad 0
        0x53 => 0x6e,                      // Keypad decimal
        0x56 => 0xe2,                      // The extra key on an ISO keyboard
        0x57 => 0x7a,                      // F11
        0x58 => 0x7b,                      // F12
        0x64..=0x66 => 0x7c + code - 0x64, // F13 to F15
        0x8d => 0x92,                      // Keypad equals
        0xc7 => 0x24,                      // Home
        0xc8 => 0x26,                      // Up
        0xc9 => 0x21,                      // Page up
        0xcb => 0x25,                      // Left
        0xcd => 0x27,                      // Right
        0xcf => 0x23,                      // End
        0xd0 => 0x28,                      // Down
        0xd1 => 0x22,                      // Page down
        0xd2 => 0x2d,                      // Insert
        0xd3 => 0x2e,                      // Delete
        _ => return None,
    })
}

/// Where a button's state lives.
fn button_of(state: &mut super::State, button: crate::host::Button) -> &mut bool {
    match button {
        crate::host::Button::Left => &mut state.mouse_down,
        crate::host::Button::Right => &mut state.right_down,
    }
}

/// When a button last went down and where. Each button counts its own clicks.
fn last_click_of(state: &mut super::State, button: crate::host::Button) -> &mut (u32, (i32, i32)) {
    match button {
        crate::host::Button::Left => &mut state.last_click,
        crate::host::Button::Right => &mut state.last_right_click,
    }
}

/// Where the mouse's own data format keeps a button.
fn lane(button: crate::host::Button) -> u32 {
    match button {
        crate::host::Button::Left => DIMOUSE_BUTTON0,
        crate::host::Button::Right => DIMOUSE_BUTTON1,
    }
}

/// A button's virtual key: `VK_LBUTTON` and `VK_RBUTTON`.
fn button_key(button: crate::host::Button) -> u32 {
    match button {
        crate::host::Button::Left => 0x01,
        crate::host::Button::Right => 0x02,
    }
}

/// GetAsyncKeyState(key): whether a virtual key is down now, in the top bit,
/// and whether it went down since the guest last asked about it, in the
/// bottom one, as Windows 95 answers. Windows 95 tells no left key from a
/// right one here, so the keys that have two sides are asked about as one.
///
/// LEGO Island asks about the left and right arrows before it believes
/// DirectInput's word that they are held, and lets go of the one Windows
/// says is up (`LEGO1.DLL` 0x1005c17c, #124).
fn async_key_state(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    Ok(key_state_now(ctx.state, args[0]))
}

fn key_down(state: &super::State, key: u32) -> bool {
    state.keys_down.iter().any(|c| virtual_key(*c) == Some(key))
        || (state.mouse_down && key == button_key(crate::host::Button::Left))
        || (state.right_down && key == button_key(crate::host::Button::Right))
}

/// GetKeyState(nVirtKey): high bit (`0x8000`) set when the virtual key is down;
/// low bit (`0x0001`) is toggle state (always 0 on the declared machine, where
/// Caps Lock / Num Lock start off). Unlike `GetAsyncKeyState`, does not clear
/// the edge-pressed latch.
fn key_state(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    // Return sign-extended SHORT so both 16-bit (`test ax, 0x8000` / `ax < 0`)
    // and 32-bit checks observe the high bit cleanly.
    Ok(if key_down(ctx.state, args[0]) {
        0xffff_8000
    } else {
        0
    })
}

pub(super) fn read_rect(ctx: &Ctx<'_>, at: u32) -> Result<[i32; 4], Stop> {
    Ok([
        ctx.mem.read_u32(at).map_err(Stop::Fault)? as i32,
        ctx.mem.read_u32(at + 4).map_err(Stop::Fault)? as i32,
        ctx.mem.read_u32(at + 8).map_err(Stop::Fault)? as i32,
        ctx.mem.read_u32(at + 12).map_err(Stop::Fault)? as i32,
    ])
}

fn set_rect(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    // SetRect(lprc, xLeft, yTop, xRight, yBottom).
    if args[0] == 0 {
        return Ok(0);
    }
    write_rect(
        ctx,
        args[0],
        [
            args[1] as i32,
            args[2] as i32,
            args[3] as i32,
            args[4] as i32,
        ],
    )?;
    Ok(1)
}

fn set_rect_empty(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    // SetRectEmpty(lprc).
    if args[0] == 0 {
        return Ok(0);
    }
    write_rect(ctx, args[0], [0, 0, 0, 0])?;
    Ok(1)
}

fn offset_rect(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    // OffsetRect(lprc, dx, dy).
    let (at, dx, dy) = (args[0], args[1] as i32, args[2] as i32);
    if at == 0 {
        return Ok(0);
    }
    let [l, t, r, b] = read_rect(ctx, at)?;
    write_rect(
        ctx,
        at,
        [
            l.wrapping_add(dx),
            t.wrapping_add(dy),
            r.wrapping_add(dx),
            b.wrapping_add(dy),
        ],
    )?;
    Ok(1)
}

fn intersect_rect(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    // IntersectRect(lprcDst, lprcSrc1, lprcSrc2).
    let (dst, s1, s2) = (args[0], args[1], args[2]);
    if dst == 0 || s1 == 0 || s2 == 0 {
        return Ok(0);
    }
    let [l1, t1, r1, b1] = read_rect(ctx, s1)?;
    let [l2, t2, r2, b2] = read_rect(ctx, s2)?;
    let (l, t, r, b) = (l1.max(l2), t1.max(t2), r1.min(r2), b1.min(b2));
    if l >= r || t >= b {
        write_rect(ctx, dst, [0, 0, 0, 0])?;
        return Ok(0);
    }
    write_rect(ctx, dst, [l, t, r, b])?;
    Ok(1)
}

fn pt_in_rect(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    // PtInRect(lprc, pt.x, pt.y): POINT is passed by value on x86 stdcall.
    let (at, x, y) = (args[0], args[1] as i32, args[2] as i32);
    if at == 0 {
        return Ok(0);
    }
    let [l, t, r, b] = read_rect(ctx, at)?;
    Ok(u32::from(x >= l && x < r && y >= t && y < b))
}

fn key_state_now(state: &mut super::State, key: u32) -> u32 {
    let down = key_down(state, key);
    let pressed = state.keys_pressed.contains(&key);
    state.keys_pressed.retain(|k| *k != key);
    u32::from(down) << 15 | u32::from(pressed)
}

/// The buttons a mouse message carries as held, in `wParam`.
fn held_buttons(state: &super::State) -> u32 {
    u32::from(state.mouse_down) * MK_LBUTTON + u32::from(state.right_down) * MK_RBUTTON
}

pub fn deliver(state: &mut super::State, event: crate::host::Input, time: u32) {
    use crate::host::{Button, Input};
    match event {
        Input::Move { x, y } => {
            let (dx, dy) = (x - state.last_move.0, y - state.last_move.1);
            state.mouse_delta.0 += dx;
            state.mouse_delta.1 += dy;
            // The buffered lane carries each axis that moved, where the
            // mouse's data format keeps it.
            if dx != 0 {
                state.buffer_input(false, DIMOUSE_X, dx as u32);
            }
            if dy != 0 {
                state.buffer_input(false, DIMOUSE_Y, dy as u32);
            }
            state.last_move = (x, y);
            state.pointer = (x, y);
            post(state, WM_MOUSEMOVE, held_buttons(state), time);
        }
        Input::Down(button) => {
            *button_of(state, button) = true;
            state.buffer_input(false, lane(button), DOWN);
            let key = button_key(button);
            if !state.keys_pressed.contains(&key) {
                state.keys_pressed.push(key);
            }
            // The second of two clicks near each other and soon after each
            // other is a double click, which is a message of its own. Each
            // button counts its own: a right click after a left one is not
            // the second of anything.
            let (when, (was_x, was_y)) = *last_click_of(state, button);
            let (x, y) = state.pointer;
            let quick = time.wrapping_sub(when) < DOUBLE_CLICK_MILLIS;
            let near =
                (x - was_x).abs() <= DOUBLE_CLICK_SLOP && (y - was_y).abs() <= DOUBLE_CLICK_SLOP;
            let again = state.double_clicks && when != 0 && quick && near;
            let message = match (button, again) {
                (Button::Left, false) => WM_LBUTTONDOWN,
                (Button::Left, true) => WM_LBUTTONDBLCLK,
                (Button::Right, false) => WM_RBUTTONDOWN,
                (Button::Right, true) => WM_RBUTTONDBLCLK,
            };
            post(state, message, held_buttons(state), time);
            // A double click does not start a third: the next click is a
            // first one again, as Windows counts them.
            *last_click_of(state, button) = if again { (0, (x, y)) } else { (time, (x, y)) };
        }
        Input::Up(button) => {
            *button_of(state, button) = false;
            state.buffer_input(false, lane(button), 0);
            let message = match button {
                Button::Left => WM_LBUTTONUP,
                Button::Right => WM_RBUTTONUP,
            };
            post(state, message, held_buttons(state), time);
        }
        Input::Key { code, down } => {
            // Keys reach a title through DirectInput's keyboard, numbered as
            // that device numbers them, and a key's own number is where it
            // sits in that device's data format.
            state.keys_down.retain(|k| *k != code);
            if down {
                state.keys_down.push(code);
            }
            state.buffer_input(true, code, if down { DOWN } else { 0 });
            // And through the window, for a title that reads its keyboard
            // from its message queue rather than from DirectInput: Alpha
            // Team's `DDKeyboard::processKey` is handed a virtual key and the
            // parameter Windows sent with it (#59).
            if let Some(key) = virtual_key(code) {
                if down && !state.keys_pressed.contains(&key) {
                    state.keys_pressed.push(key);
                }
                let repeat_and_scan = 1 | ((code & 0x7f) << 16) | ((code & 0x80) << 17);
                let (message, transition) = if down {
                    (WM_KEYDOWN, 0)
                } else {
                    (WM_KEYUP, 0xc000_0000)
                };
                queue(state, message, key, repeat_and_scan | transition, time);
            }
        }
        // The person closed the window. Windows tells the title as Alt-F4
        // does, posting its window `WM_SYSCOMMAND` with `SC_CLOSE` (Wine's
        // `defwnd.c`); the close button sends the same from `DefWindowProc`,
        // inside the title's own dispatch of the click (#140).
        Input::Close => queue(state, WM_SYSCOMMAND, SC_CLOSE, 0, time),
    }
}

/// Queue a message for the title's window with a parameter of its own, rather
/// than the pointer's position.
fn queue(state: &mut super::State, message: u32, wparam: u32, lparam: u32, time: u32) {
    if !state.window_made {
        return;
    }
    state.messages.push_back(super::Message {
        window: WINDOW,
        message,
        wparam,
        lparam,
        time,
        point: state.pointer,
    });
}

/// Queue a mouse message for the title's window, where the pointer is.
///
/// Before the title has a window there is nothing to send one to, as there is
/// on Windows. A move that finds the last message still waiting a move takes
/// its place, as Windows keeps only the latest.
fn post(state: &mut super::State, message: u32, wparam: u32, time: u32) {
    if !state.window_made {
        return;
    }
    let (x, y) = state.pointer;
    let queued = super::Message {
        window: WINDOW,
        message,
        wparam,
        lparam: (u32::from(y as u16) << 16) | u32::from(x as u16),
        time,
        point: state.pointer,
    };
    match state.messages.back_mut() {
        Some(last) if message == WM_MOUSEMOVE && last.message == WM_MOUSEMOVE => *last = queued,
        _ => state.messages.push_back(queued),
    }
}

/// PostMessageA(window, message, wParam, lParam): the message waits in the
/// queue of the thread that made the window, stamped with the time and the
/// pointer as it is posted, and the title's own loop takes it.
///
/// LEGO Island posts itself its pointer's shape this way (#139), and
/// `WM_CLOSE` when its credits are over (#140); LEGO Alpha Team posts
/// `WM_DESTROY` when the player confirms Exit Game (#299). A title's own
/// messages, from `WM_USER` up, are posted here, and of the system's below it
/// `WM_CLOSE` and `WM_DESTROY`, neither of which carries a pointer, so Windows
/// posts them as it posts any other. Which other system messages carry one,
/// and so cannot be posted, is not written, and neither is a message to any
/// window but the title's own.
fn post_message(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    const WM_USER: u32 = 0x0400;
    const ERROR_INVALID_WINDOW_HANDLE: u32 = 1400;
    let (window, message, wparam, lparam) = (args[0], args[1], args[2], args[3]);
    if let Some(pos) = ctx.state.modeless_dialogs.iter().position(|&h| h == window) {
        if message == WM_CLOSE {
            ctx.state.modeless_dialogs.remove(pos);
            ctx.log
                .line(&format!("modeless dialog {window:#x} closed via WM_CLOSE"));
            return Ok(1);
        }
    }
    if window != WINDOW || (message < WM_USER && !matches!(message, WM_CLOSE | WM_DESTROY)) {
        return Err(Stop::NotWritten {
            what: format!("USER32.dll!PostMessageA: message {message:#06x} to window {window:#x}"),
            caller: 0,
        });
    }
    if !ctx.state.window_made {
        ctx.state.last_error = ERROR_INVALID_WINDOW_HANDLE;
        return Ok(0);
    }
    let posted = super::Message {
        window,
        message,
        wparam,
        lparam,
        time: u32::try_from(ctx.clock_millis & 0xffff_ffff).unwrap_or(0),
        point: ctx.state.pointer,
    };
    post_behind_the_posted(ctx.state, posted);
    Ok(1)
}

/// Queue a posted message where `PeekMessage` takes it: after whatever was
/// posted before it, and ahead of every key and mouse message waiting, which
/// Windows takes after the posted ones whenever they were made.
fn post_behind_the_posted(state: &mut super::State, posted: super::Message) {
    let at = state
        .messages
        .iter()
        .position(input)
        .unwrap_or(state.messages.len());
    state.messages.insert(at, posted);
}

/// Whether a message is a raw key or mouse event, which Windows takes after
/// everything posted (not `WM_CHAR`, which `TranslateMessage` posts).
fn input(m: &super::Message) -> bool {
    matches!(
        m.message,
        WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP | 0x0200..=0x020d
    )
}

/// Whether a filter's range of messages, where zero to zero is all of them,
/// takes this one.
fn in_range(first: u32, last: u32, message: u32) -> bool {
    (first == 0 && last == 0) || (first..=last).contains(&message)
}

/// The first waiting message a filter takes: a window, and a range of
/// messages where zero to zero is all of them. Every message waiting is the
/// window's, so only the thread that made it takes any (#139).
fn waiting(ctx: &Ctx<'_>, window: u32, first: u32, last: u32) -> Option<usize> {
    if super::kernel32::running_thread(ctx) != ctx.state.window_thread {
        return None;
    }
    ctx.state
        .messages
        .iter()
        .position(|m| (window == 0 || m.window == window) && in_range(first, last, m.message))
}

/// Write a `MSG`: window, message, the two parameters, the time, the point.
fn write_message(ctx: &mut Ctx<'_>, at: u32, m: &super::Message) -> Result<(), Stop> {
    for (offset, value) in [
        (0, m.window),
        (4, m.message),
        (8, m.wparam),
        (12, m.lparam),
        (16, m.time),
        (20, m.point.0 as u32),
        (24, m.point.1 as u32),
    ] {
        ctx.mem.write_u32(at + offset, value).map_err(Stop::Fault)?;
    }
    Ok(())
}

/// Find the first message the filter `(msg, window, first, last)` takes, write
/// it to `msg` unless that is null, and take it off the queue if `remove`.
/// Whether there was one.
fn take_message(ctx: &mut Ctx<'_>, filter: &[u32], remove: bool) -> Result<bool, Stop> {
    let msg = filter[0];
    let found = waiting(ctx, filter[1], filter[2], filter[3]);
    // A thread that asked to quit is handed `WM_QUIT` after whatever was
    // posted to it and before what a person did, whatever it filters for, as
    // Wine's message server hands it out (`server/queue.c`, read as
    // documentation).
    let thread = super::kernel32::running_thread(ctx);
    if let Some((_, code)) = ctx.state.quit.filter(|(t, _)| *t == thread) {
        if found.is_none_or(|i| input(&ctx.state.messages[i])) {
            if remove {
                ctx.state.quit = None;
            }
            if msg != 0 {
                let quit = super::Message {
                    window: 0,
                    message: WM_QUIT,
                    wparam: code,
                    lparam: 0,
                    time: u32::try_from(ctx.clock_millis & 0xffff_ffff).unwrap_or(0),
                    point: ctx.state.pointer,
                };
                write_message(ctx, msg, &quit)?;
            }
            return Ok(true);
        }
    }
    let Some(index) = found else {
        return Ok(false);
    };
    let message = ctx.state.messages[index];
    if remove {
        ctx.state.messages.remove(index);
        read_key(ctx.state, &message);
    }
    if msg != 0 {
        write_message(ctx, msg, &message)?;
    }
    Ok(true)
}

/// A key message the title takes off its queue changes the key state it has
/// read, which is what `TranslateMessage` translates with (#157). Windows keeps
/// that state for a thread, and it "changes as a thread reads key messages
/// from its message queue" (Microsoft's `GetKeyState` page); Wine changes it
/// as each one is removed (`release_hardware_message`, `server/queue.c`, read
/// as documentation). The key is the one the message's `lParam` names, by its
/// scan code and extended bit, so the two Shifts are two keys.
fn read_key(state: &mut super::State, m: &super::Message) {
    let code = ((m.lparam >> 16) & 0x7f) | ((m.lparam >> 17) & 0x80);
    match m.message {
        WM_KEYDOWN if !state.keys_read.contains(&code) => state.keys_read.push(code),
        WM_KEYUP => state.keys_read.retain(|k| *k != code),
        _ => {}
    }
}

fn peek_message(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    // PeekMessageA(msg, window, first, last, remove). What a person did is
    // posted at the flip boundary, or before a poll like this one between
    // flips (#215); a title that finds nothing here gets on with drawing.
    const PM_REMOVE: u32 = 0x0001;
    let remove = args[4] & PM_REMOVE != 0;
    if take_next(ctx, args, remove)? {
        return Ok(1);
    }
    if super::dshow::advance_notify_graphs(ctx, args[1], args[2], args[3])? {
        return Ok(u32::from(take_next(ctx, args, remove)?));
    }
    Ok(0)
}

/// The next message a filter takes, in the order `GetMessage` documents:
/// what was sent and posted, input, then `WM_PAINT`, then `WM_TIMER`.
fn take_next(ctx: &mut Ctx<'_>, filter: &[u32], remove: bool) -> Result<bool, Stop> {
    Ok(take_message(ctx, filter, remove)?
        || take_paint(ctx, filter)?
        || take_timer(ctx, filter, remove)?)
}

/// GetMessageA(msg, window, first, last): `PeekMessageA` that takes what it
/// finds, answering zero for `WM_QUIT` and nonzero for anything else, as
/// Microsoft documents. LEGO Chess's pump takes a message this way once
/// `PeekMessageA` has said one is waiting (the call that returns to
/// 0x0045C4EF, #147). With nothing waiting Windows would wait for a timer's
/// hour or another thread's post, and such a wait is not written yet, so it
/// is a wall that names it.
fn get_message(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    // Nowhere to put what it takes is the error Microsoft documents, -1.
    if args[0] == 0 {
        return Ok(u32::MAX);
    }
    if !take_next(ctx, &args[..4], true)? {
        return Err(Stop::NotWritten {
            what: "USER32.dll!GetMessageA: a wait for a timer's hour or another thread's post"
                .to_owned(),
            caller: 0,
        });
    }
    let message = ctx.mem.read_u32(args[0] + 4).map_err(Stop::Fault)?;
    Ok(u32::from(message != WM_QUIT))
}

/// What a window is sent, or handed from its queue, to draw itself.
const WM_PAINT: u32 = 0x000f;

/// What a thread that asked to quit is handed last.
const WM_QUIT: u32 = 0x0012;

/// The `WM_PAINT` of the title's window, when it has an update region and the
/// filter takes it: Windows makes one when nothing else is waiting, after the
/// posted messages and input and before the timers, as `GetMessage`'s page
/// orders them, and keeps making it until `BeginPaint` empties the region
/// (#147).
// ponytail: only once something invalidates the window. Windows also paints
// a window as it is first shown, which no title here waits for; #203 is to
// paint it then.
fn take_paint(ctx: &mut Ctx<'_>, filter: &[u32]) -> Result<bool, Stop> {
    let (window, first, last) = (filter[1], filter[2], filter[3]);
    if ctx.state.paint_erase.is_none()
        || !ctx.state.window_made
        || super::kernel32::running_thread(ctx) != ctx.state.window_thread
        || (window != 0 && window != WINDOW)
        || !in_range(first, last, WM_PAINT)
    {
        return Ok(false);
    }
    if filter[0] != 0 {
        let paint = super::Message {
            window: WINDOW,
            message: WM_PAINT,
            wparam: 0,
            lparam: 0,
            time: u32::try_from(ctx.clock_millis & 0xffff_ffff).unwrap_or(0),
            point: ctx.state.pointer,
        };
        write_message(ctx, filter[0], &paint)?;
    }
    Ok(true)
}

/// InvalidateRect(window, rect, erase): the window has something to draw,
/// and is handed `WM_PAINT` for it. With no window, Microsoft documents every
/// window as invalidated and erased, which on this machine is the title's
/// alone, and Wine's `NtUserInvalidateRect` forces the erase then. LEGO Chess
/// asks so with no window after it sets a display mode (the call that returns
/// to 0x0044C209, #147). A rectangle of its own is a wall: the whole client
/// area is the only region kept.
// ponytail: without the `WM_NCPAINT` and `WM_ERASEBKGND` Windows sends a
// window invalidated with none named; no title draws a frame or a background
// through GDI here.
fn invalidate_rect(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    if !matches!(args[0], 0 | WINDOW) || !ctx.state.window_made || args[1] != 0 {
        return Err(Stop::NotWritten {
            what: format!(
                "USER32.dll!InvalidateRect: window {:#x}, rectangle {:#x}",
                args[0], args[1]
            ),
            caller: 0,
        });
    }
    // An erase asked for, or forced, stays asked for until the window is
    // painted.
    let erase = ctx.state.paint_erase.unwrap_or(false) || args[2] != 0 || args[0] == 0;
    ctx.state.paint_erase = Some(erase);
    Ok(1)
}

/// UpdateWindow(window): a window with something to draw is sent `WM_PAINT`
/// at once, as Microsoft documents; one with nothing is not. No window, or
/// one the machine never made, fails, leaving the last error alone, as Wine's
/// `msg.c` conformance tests record Windows 9x doing. The machine's windows
/// are the title's, the desktop, and a dialog and its controls.
// ponytail: the desktop is answered and never painted, and a window is not
// painted as it is first shown; #203 is to do both.
fn update_window(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    let window = args[0];
    let title_s = window == WINDOW && ctx.state.window_made;
    let known = title_s
        || window == DESKTOP
        || ctx
            .state
            .dialog
            .as_ref()
            .is_some_and(|d| d.window == window)
        || control_id(window).is_some();
    if !known {
        return Ok(0);
    }
    if title_s && ctx.state.paint_erase.is_some() {
        let procedure = own_procedure(ctx, "UpdateWindow")?;
        ctx.call_guest = Some((procedure, vec![WINDOW, WM_PAINT, 0, 0]));
    }
    Ok(1)
}

/// The title's window procedure, for a message sent to its window by the
/// thread that made it. A send from another thread waits, on Windows, for the
/// window's own thread to take it, which this machine does not do, and a
/// window with no procedure here has nothing to send to: both are walls.
fn own_procedure(ctx: &Ctx<'_>, call: &str) -> Result<u32, Stop> {
    let procedure = ctx.state.window_procedure;
    if procedure == 0 || super::kernel32::running_thread(ctx) != ctx.state.window_thread {
        return Err(Stop::NotWritten {
            what: format!(
                "USER32.dll!{call}: a message for the title's window from another thread, or \
                 to a window with no procedure here"
            ),
            caller: 0,
        });
    }
    Ok(procedure)
}

/// The device context `BeginPaint` hands out for the title's window: a handle
/// the title only ever passes back.
const WINDOW_DC: u32 = 0x0001_0040;

/// BeginPaint(window, paint): the window's update region is emptied, so no
/// more `WM_PAINT` comes for it, and `PAINTSTRUCT` says what to draw: its
/// device context, whether its background is still to be erased, which an
/// erase asked for is, and the whole client area, which is the region
/// `InvalidateRect` marks, or nothing when nothing was due (#147).
// ponytail: a class's background brush is ignored and no `WM_ERASEBKGND` is
// sent, so an erase due is handed back as still to do; the way past is to
// send it from here when an erase is due and answer fErase from its result.
fn begin_paint(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    if args[0] != WINDOW || !ctx.state.window_made {
        return Err(Stop::NotWritten {
            what: format!("USER32.dll!BeginPaint: window {:#x}", args[0]),
            caller: 0,
        });
    }
    let due = ctx.state.paint_erase.take();
    let paint = args[1];
    ctx.mem.write(paint, &[0; 64]).map_err(Stop::Fault)?;
    ctx.mem.write_u32(paint, WINDOW_DC).map_err(Stop::Fault)?;
    ctx.mem
        .write_u32(paint + 4, u32::from(due == Some(true)))
        .map_err(Stop::Fault)?;
    if due.is_some() {
        client_rect(ctx, &[WINDOW, paint + 8])?;
    }
    Ok(WINDOW_DC)
}

const WM_TIMER: u32 = 0x0113;

/// A timer a title set, which is not a message waiting but a time one comes
/// due (#138).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timer {
    pub window: u32,
    pub id: u32,
    /// How often it comes due, in declared milliseconds.
    pub period: u64,
    /// When it next does, on the declared clock.
    pub due: u64,
    /// What `DispatchMessageA` calls for it instead of the window procedure,
    /// or zero for the window procedure.
    pub callback: u32,
}

impl crate::snap::Snap for Timer {
    fn snap(&mut self, v: &mut dyn crate::snap::Visitor) {
        let Self {
            window,
            id,
            period,
            due,
            callback,
        } = self;
        v.u32(window);
        v.u32(id);
        v.u64(period);
        v.u64(due);
        v.u32(callback);
    }
}

fn set_timer(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    // SetTimer(window, id, elapse, callback). Windows keeps the period
    // between USER_TIMER_MINIMUM and USER_TIMER_MAXIMUM, and a window's timer
    // set again with its number is replaced, so comes due a whole period from
    // now. Hot Wheels sets one as it starts (0x004152bb), and LEGO Island at a
    // press of the button with nothing under the pointer to take it, to start
    // a drag if the button is still held a second later (`LEGO1.DLL`
    // 0x1005cfca).
    let (window, id, elapse, callback) = (args[0], args[1], args[2], args[3]);
    let assigned_id = if window == 0 {
        let timers = &ctx.state.timers;
        if id != 0 && timers.iter().any(|t| t.window == 0 && t.id == id) {
            id
        } else {
            (1u32..)
                .find(|&cand| !timers.iter().any(|t| t.window == 0 && t.id == cand))
                .unwrap_or(1)
        }
    } else if window == WINDOW && ctx.state.window_made {
        id
    } else {
        return Err(Stop::NotWritten {
            what: format!("USER32.dll!SetTimer: timer {id} of window {window:#x}"),
            caller: 0,
        });
    };
    let period = u64::from(elapse.clamp(0x0a, 0x7fff_ffff));
    let timers = &mut ctx.state.timers;
    timers.retain(|t| (t.window, t.id) != (window, assigned_id));
    timers.push(Timer {
        window,
        id: assigned_id,
        period,
        due: ctx.clock_millis + period,
        callback,
    });
    Ok(assigned_id.max(1))
}

fn kill_timer(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    // KillTimer(window, id). A timer that has come due goes with its message:
    // the message is only made when it is taken, so a killed timer leaves
    // none to take, as Wine's `kill_win_timer` has it. A timer that is not
    // there is refused, as Wine refuses it.
    const ERROR_INVALID_PARAMETER: u32 = 87;
    let timers = &mut ctx.state.timers;
    let before = timers.len();
    timers.retain(|t| (t.window, t.id) != (args[0], args[1]));
    if timers.len() == before {
        ctx.state.last_error = ERROR_INVALID_PARAMETER;
        return Ok(0);
    }
    Ok(1)
}

/// The `WM_TIMER` the filter `(msg, window, first, last)` takes, if a timer
/// has one, written to `msg` as `take_message` writes a message. Whether
/// there was one.
fn take_timer(ctx: &mut Ctx<'_>, filter: &[u32], remove: bool) -> Result<bool, Stop> {
    // A window's timers are its thread's, as its messages are (#139).
    if super::kernel32::running_thread(ctx) != ctx.state.window_thread {
        return Ok(false);
    }
    let Some(message) = timer_due(ctx.state, ctx.clock_millis, filter, remove) else {
        return Ok(false);
    };
    if filter[0] != 0 {
        write_message(ctx, filter[0], &message)?;
    }
    Ok(true)
}

/// The `WM_TIMER` of the timer that came due first of those the filter takes,
/// at `now`.
///
/// Windows makes it when nothing else is waiting: after posted messages,
/// `WM_QUIT` (#140), input and `WM_PAINT`, so it is asked for last, once
/// `take_message` has found none of those. A timer has one at most, its
/// time the tick count when it is taken. Taken, it comes due again at the
/// first whole period after it last did that is still to come, so a title
/// that was late hears it once, not once for every period it missed (Wine's
/// `restart_timer`).
fn timer_due(
    state: &mut super::State,
    now: u64,
    filter: &[u32],
    remove: bool,
) -> Option<super::Message> {
    let (window, first, last) = (filter[1], filter[2], filter[3]);
    if !in_range(first, last, WM_TIMER) {
        return None;
    }
    let point = state.pointer;
    let timer = state
        .timers
        .iter_mut()
        .filter(|t| t.due <= now && (window == 0 || t.window == window))
        .min_by_key(|t| t.due)?;
    if remove {
        timer.due += ((now - timer.due) / timer.period + 1) * timer.period;
    }
    Some(super::Message {
        window: timer.window,
        message: WM_TIMER,
        wparam: timer.id,
        lparam: timer.callback,
        time: u32::try_from(now & 0xffff_ffff).unwrap_or(0),
        point,
    })
}

/// TranslateMessage(msg): a key going down that types a character has the
/// character posted, `WM_CHAR`, with the key-down's `lParam`, where the
/// title's loop takes it next, ahead of the input still waiting (Microsoft's
/// `TranslateMessage` page and its "Keyboard Input Overview", #157). LEGO
/// Chess's New Player form takes a name this way (0x0045C746). The character
/// is the declared keyboard's, with the modifiers as the title has read its
/// keys, and it is posted to the title's window while there is one, behind
/// what was posted and ahead of waiting input. The answer is nonzero for
/// every key message, whether it typed anything or not, and zero for any
/// other, as Microsoft documents. No title on the roster reads it.
// ponytail: this machine makes `WM_KEYDOWN` for a key typed with Alt, where
// Windows makes `WM_SYSKEYDOWN` and translates it into `WM_SYSCHAR`, which no
// title on the roster reads; so such a key types nothing here, as it types no
// `WM_CHAR` there. Upgrade path, when a title reads one: deliver a key with
// Alt as a system keystroke and translate it here.
fn translate_message(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    const VK_SHIFT: u32 = 0x10;
    const VK_CONTROL: u32 = 0x11;
    const VK_MENU: u32 = 0x12;
    let at = args[0];
    let read = |o: u32| ctx.mem.read_u32(at + o).map_err(Stop::Fault);
    let (window, message, wparam, lparam) = (read(0)?, read(4)?, read(8)?, read(12)?);
    match message {
        WM_KEYDOWN => {
            let held = |key| {
                ctx.state
                    .keys_read
                    .iter()
                    .any(|c| virtual_key(*c) == Some(key))
            };
            let typed = character(wparam, held(VK_SHIFT), held(VK_CONTROL), held(VK_MENU));
            if let (Some(typed), WINDOW, true) = (typed, window, ctx.state.window_made) {
                let posted = super::Message {
                    window,
                    message: WM_CHAR,
                    wparam: u32::from(typed),
                    lparam,
                    time: u32::try_from(ctx.clock_millis & 0xffff_ffff).unwrap_or(0),
                    point: ctx.state.pointer,
                };
                post_behind_the_posted(ctx.state, posted);
            }
            Ok(1)
        }
        WM_KEYUP | WM_SYSKEYUP => Ok(1),
        WM_SYSKEYDOWN => Err(Stop::NotWritten {
            what: "USER32.dll!TranslateMessage: a system keystroke, which this machine never \
                   makes, and whose WM_SYSCHAR is not written"
                .to_owned(),
            caller: 0,
        }),
        _ => Ok(0),
    }
}

/// What a virtual key types on the declared machine's keyboard, a US one, as
/// the ANSI character an `A` window class is handed, with Shift, Ctrl and Alt
/// held or not (#157).
///
/// Each key types what the US layout Microsoft publishes with its driver
/// samples gives it (`input/layout/kbdus/kbdus.c`, read as documentation):
/// alone, with Shift, with Ctrl, and with both. Ctrl with a letter, which the
/// layout leaves to Windows itself, types the letter's place in the alphabet,
/// as Wine's `test_ToUnicode` table finds on Windows. With Alt, none: a key
/// typed with Alt alone is a system keystroke, which Windows translates into
/// `WM_SYSCHAR` (Microsoft's "Keyboard Input Overview"), and the layout gives
/// no key a character with Ctrl and Alt.
// ponytail: Caps Lock is off, since no host sends it, and Num Lock is on, as
// `virtual_key` numbers the keypad whatever Num Lock does: a Mac's Clear key,
// which reaches the machine as Num Lock, does not make the keypad a cursor
// pad. Upgrade path, when a host sends either: keep its light as Windows does
// and number the keypad by it.
fn character(key: u32, shift: bool, control: bool, alt: bool) -> Option<u8> {
    if alt {
        return None;
    }
    if control {
        return match (key, shift) {
            (0x41..=0x5a, _) => Some(key as u8 - 0x40), // A to Z
            (0x32, true) => Some(0x00),                 // @
            (0x36, true) => Some(0x1e),                 // ^
            (0xbd, true) => Some(0x1f),                 // _
            (0xdb, false) => Some(0x1b),                // [
            (0xdd, false) => Some(0x1d),                // ]
            (0xdc | 0xe2, false) => Some(0x1c),         // \ and the ISO keyboard's key beside Shift
            (0x08, false) => Some(0x7f),                // Backspace: DEL
            (0x1b, false) => Some(0x1b),                // Escape
            (0x0d, false) => Some(b'\n'),               // Return: a line feed
            (0x20, false) => Some(b' '),                // Space
            _ => None,
        };
    }
    let (alone, shifted) = match key {
        0x41..=0x5a => (key as u8 + 0x20, key as u8),
        0x30..=0x39 => (key as u8, b")!@#$%^&*("[key as usize - 0x30]),
        // Backspace, Tab, Return, Escape and Space type themselves.
        0x08 | 0x09 | 0x0d | 0x1b | 0x20 => (key as u8, key as u8),
        0xba => (b';', b':'),
        0xbb => (b'=', b'+'),
        0xbc => (b',', b'<'),
        0xbd => (b'-', b'_'),
        0xbe => (b'.', b'>'),
        0xbf => (b'/', b'?'),
        0xc0 => (b'`', b'~'),
        0xdb => (b'[', b'{'),
        0xdc | 0xe2 => (b'\\', b'|'),
        0xdd => (b']', b'}'),
        0xde => (b'\'', b'"'),
        // The keypad's digits type only alone; its point and signs with Shift
        // too.
        0x60..=0x69 if !shift => return Some(key as u8 - 0x30),
        0x6a => (b'*', b'*'),
        0x6b => (b'+', b'+'),
        0x6d => (b'-', b'-'),
        0x6e => (b'.', b'.'),
        0x6f => (b'/', b'/'),
        _ => return None,
    };
    Some(if shift { shifted } else { alone })
}

fn dispatch_message(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    // DispatchMessageA(msg): the title's own window procedure is called with
    // it. What the procedure answers is not handed back; no title on the
    // roster has been measured reading it.
    let at = args[0];
    let read = |o: u32| ctx.mem.read_u32(at + o).map_err(Stop::Fault);
    let (window, message, wparam, lparam) = (read(0)?, read(4)?, read(8)?, read(12)?);
    // A timer's message with a callback in it has the callback called
    // instead, with the tick count, as Windows calls a `TimerProc` (#138).
    if message == WM_TIMER && lparam != 0 {
        let tick = u32::try_from(ctx.clock_millis & 0xffff_ffff).unwrap_or(0);
        ctx.call_guest = Some((lparam, vec![window, message, wparam, tick]));
        return Ok(0);
    }
    // Thread messages (hwnd == NULL, such as `WM_QUIT` from `PostQuitMessage`)
    // have no window procedure; `DispatchMessageA` is a no-op returning 0 (#447).
    const WM_QUIT: u32 = 0x0012;
    if window == 0 && message == WM_QUIT {
        return Ok(0);
    }
    let procedure = ctx.state.window_procedure;
    if window != WINDOW || procedure == 0 {
        return Err(Stop::NotWritten {
            what: format!(
                "USER32.dll!DispatchMessageA: message {message:#06x} to window {window:#x}, \
                 which has no procedure here"
            ),
            caller: 0,
        });
    }
    ctx.log
        .line(&format!("window procedure given message {message:#06x}"));
    ctx.call_guest = Some((procedure, vec![window, message, wparam, lparam]));
    Ok(0)
}

fn show_cursor(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    // A count, not a flag, as Windows keeps it: the pointer is drawn while it
    // is zero or more. A title that draws its own pointer takes it below zero,
    // and the host stops drawing the one a person is really moving, so that
    // there is one pointer on the screen rather than two.
    ctx.state.cursor_shown += if args[0] == 0 { -1 } else { 1 };
    let count = ctx.state.cursor_shown;
    ctx.log
        .at(crate::cli::Trace::Shims, || format!("cursor count {count}"));
    Ok(count as u32)
}

fn set_windows_hook(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    // SetWindowsHookExA(which, procedure, module, thread).
    //
    // A hook watches what the window system does on the way to a window. On
    // the declared machine the window system is this machine: one window, made
    // once, in front from the moment it exists, and every message delivered
    // straight to the procedure the title registered. There is nothing on the
    // way for a hook to sit in, so the handle answered here is one that is
    // never called. A3D asks for a `WH_CBT` hook of its own thread to hear
    // about windows being activated, which on this machine happens once,
    // before A3D is loaded (#60).
    let (which, procedure) = (args[0], args[1]);
    ctx.log.line(&format!(
        "hook {which} at {procedure:#010x}, which nothing on this machine calls"
    ));
    Ok(ctx.state.give(Object::Hook(which)))
}

fn set_cursor_pos(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    // The title puts the pointer somewhere, and that is where it is until a
    // person moves it. The host is told at the flip, so that the person's own
    // pointer is where the title measures their next move from (#59).
    let (x, y) = (args[0] as i32, args[1] as i32);
    ctx.state.pointer = (x, y);
    ctx.state.pointer_put = Some((x, y));
    Ok(1)
}

/// The pointer starts again from where the title put it, for the machine as
/// well as for the host.
///
/// Only the two together are right. The host, once it is told, reports the
/// person's next move as so far past **where the title put the pointer**; the
/// machine reads a move as so far past **where it last was told the pointer
/// was**. A title that puts the pointer back every frame and steers by how far
/// the mouse went since — which is what Alpha Team does, and Hot Wheels — makes
/// those two different numbers, and the difference is the whole of the
/// person's movement: at a steady speed every report is the same number, and
/// the machine reads each one as no movement at all (#40, #64).
pub fn set_pointer_back(state: &mut super::State, (x, y): (i32, i32)) {
    state.pointer = (x, y);
    state.last_move = (x, y);
}

fn wait_message(_ctx: &mut Ctx<'_>, _args: &[u32]) -> Result<u32, Stop> {
    // Waiting here could wait for ever: a title inside a call is not
    // flipping, and between flips what a person did comes only before an
    // input poll, which this call is, once a frame has stood
    // `ASK_BETWEEN_FLIPS_MILLIS` (#215). It comes back at once and the title
    // looks at its queue, which is what it would have done anyway.
    Ok(1)
}

fn has_wake_message(ctx: &Ctx<'_>, mask: u32) -> bool {
    const QS_KEY: u32 = 0x0001;
    const QS_MOUSEMOVE: u32 = 0x0002;
    const QS_MOUSEBUTTON: u32 = 0x0004;
    const QS_POSTMESSAGE: u32 = 0x0008;
    const QS_TIMER: u32 = 0x0010;
    const QS_PAINT: u32 = 0x0020;
    if mask == 0 {
        return false;
    }
    let me = super::kernel32::running_thread(ctx);
    if mask & QS_POSTMESSAGE != 0 && ctx.state.quit.is_some_and(|(t, _)| t == me) {
        return true;
    }
    if me != ctx.state.window_thread {
        return false;
    }
    for m in &ctx.state.messages {
        let bit = match m.message {
            WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP | WM_CHAR => QS_KEY,
            WM_MOUSEMOVE => QS_MOUSEMOVE,
            0x0201..=0x020d => QS_MOUSEBUTTON,
            _ => QS_POSTMESSAGE,
        };
        if mask & bit != 0 {
            return true;
        }
    }
    if mask & QS_PAINT != 0 && ctx.state.window_made && ctx.state.paint_erase.is_some() {
        return true;
    }
    if mask & QS_TIMER != 0 && ctx.state.timers.iter().any(|t| t.due <= ctx.clock_millis) {
        return true;
    }
    false
}

/// `MsgWaitForMultipleObjects(nCount, pHandles, fWaitAll, dwMilliseconds, dwWakeMask)` (#372).
fn msg_wait_for_multiple_objects(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    const MAXIMUM_WAIT_OBJECTS: usize = 64;
    const WAIT_TIMEOUT: u32 = 0x0000_0102;
    const WAIT_FAILED: u32 = 0xffff_ffff;
    const INFINITE: u32 = 0xffff_ffff;
    const ERROR_INVALID_HANDLE: u32 = 6;
    const ERROR_INVALID_PARAMETER: u32 = 87;

    let count = args[0] as usize;
    let handles_ptr = args[1];
    let wait_all = args[2] != 0;
    let timeout = args[3];
    let wake_mask = args[4];

    if count >= MAXIMUM_WAIT_OBJECTS || (count > 0 && handles_ptr == 0) {
        ctx.state.last_error = ERROR_INVALID_PARAMETER;
        super::kernel32::unpark(ctx);
        return Ok(WAIT_FAILED);
    }
    let mut handle_buf = [0u32; MAXIMUM_WAIT_OBJECTS];
    for (i, slot) in handle_buf.iter_mut().take(count).enumerate() {
        let Some(addr) = handles_ptr.checked_add((i as u32) * 4) else {
            ctx.state.last_error = ERROR_INVALID_PARAMETER;
            super::kernel32::unpark(ctx);
            return Ok(WAIT_FAILED);
        };
        *slot = ctx.mem.read_u32(addr).map_err(Stop::Fault)?;
    }
    let handles = &handle_buf[..count];
    if handles.iter().any(|h| ctx.state.object(*h).is_none()) {
        ctx.state.last_error = ERROR_INVALID_HANDLE;
        super::kernel32::unpark(ctx);
        return Ok(WAIT_FAILED);
    }
    if wait_all && (1..count).any(|i| handles[..i].contains(&handles[i])) {
        ctx.state.last_error = ERROR_INVALID_PARAMETER;
        super::kernel32::unpark(ctx);
        return Ok(WAIT_FAILED);
    }

    if wait_all {
        if handles.iter().all(|h| super::kernel32::ready(ctx, *h))
            && (wake_mask == 0 || has_wake_message(ctx, wake_mask))
        {
            for &h in handles {
                super::kernel32::claim(ctx, h);
            }
            super::kernel32::unpark(ctx);
            return Ok(0);
        }
    } else {
        if let Some(i) = handles.iter().position(|h| super::kernel32::claim(ctx, *h)) {
            super::kernel32::unpark(ctx);
            return Ok(u32::try_from(i).unwrap_or(0));
        }
        if has_wake_message(ctx, wake_mask) {
            super::kernel32::unpark(ctx);
            return Ok(u32::try_from(count).unwrap_or(0));
        }
        if let Some(step) = super::dshow::advance_for_wait(ctx, handles, timeout)? {
            super::kernel32::unpark(ctx);
            return Ok(match step {
                super::dshow::WaitStep::FrameStaged if wake_mask != 0 => {
                    u32::try_from(count).unwrap_or(0)
                }
                super::dshow::WaitStep::FrameStaged | super::dshow::WaitStep::TimedOut => {
                    WAIT_TIMEOUT
                }
                super::dshow::WaitStep::Completed(idx) => u32::try_from(idx).unwrap_or(0),
            });
        }
    }

    if timeout == 0 {
        super::kernel32::unpark(ctx);
        return Ok(WAIT_TIMEOUT);
    }
    if wake_mask == 0 && ctx.state.threads.len() >= 2 && !handles.is_empty() {
        return super::kernel32::wait_blocked(ctx, handles, timeout);
    }
    if timeout != INFINITE {
        ctx.state.waited_millis += u64::from(timeout);
        return Ok(WAIT_TIMEOUT);
    }
    Ok(u32::try_from(count).unwrap_or(0))
}

/// PostQuitMessage(code): the thread that asks is handed `WM_QUIT` with the
/// code, once nothing posted to it is left waiting (#140).
fn post_quit(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    ctx.log
        .line(&format!("guest asked to quit with {}", args[0]));
    ctx.state.quit = Some((super::kernel32::running_thread(ctx), args[0]));
    Ok(0)
}

fn system_metrics(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    // The declared machine's screen in the mode it is in, as DirectDraw's
    // `GetDisplayMode` and GDI's `GetDeviceCaps` say, and nothing measured
    // from the host's.
    let (width, height, _) = ctx.state.display_mode;
    Ok(match args[0] {
        0 => width,
        1 => height,
        // Everything else is a border or a caption this machine does not have.
        _ => 0,
    })
}

/// A system-wide setting, set or read.
///
/// Only what a title has been seen to ask is answered; any other action is a
/// wall that names it, rather than a success the title would believe.
fn system_parameters(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    // SystemParametersInfoA(action, uiParam, pvParam, fWinIni).
    const SPI_GETMOUSE: u32 = 0x0003;
    const SPI_GETSCREENSAVEACTIVE: u32 = 0x0010;
    const SPI_SETMOUSETRAILS: u32 = 0x005d;
    const SPI_SETSCREENSAVERRUNNING: u32 = 0x0061;
    match (args[0], args[1]) {
        // Mouse threshold/acceleration parameters (`int[3]`): `[0, 0, 0]` means
        // acceleration disabled so relative mouse deltas stay strictly 1:1
        // linear across the declared machine (#394).
        (SPI_GETMOUSE, 0) if args[2] == 0 => Ok(0),
        (SPI_GETMOUSE, 0) => {
            ctx.mem.write(args[2], &[0u8; 12]).map_err(Stop::Fault)?;
            Ok(1)
        }
        // Mouse trails off, which Windows spells as a trail of 0 or of 1. This
        // machine draws no trail, so there is nothing to turn off. LEGO Island
        // turns them off before it makes its window (#114).
        (SPI_SETMOUSETRAILS, 0 | 1) => Ok(1),
        // Whether screen saving is enabled, as a BOOL written where pvParam
        // points: the declared machine has no screen saver, so it is not.
        // LEGO Chess asks so it can turn one off for as long as it runs,
        // and, told there is none, never does (the call that returns to
        // 0x004087F9, #147). Nowhere to write it is a failure, as Wine's
        // `get_bool_entry` answers it.
        (SPI_GETSCREENSAVEACTIVE, 0) if args[3] == 0 && args[2] == 0 => Ok(0),
        (SPI_GETSCREENSAVEACTIVE, 0) if args[3] == 0 => {
            ctx.mem.write_u32(args[2], 0).map_err(Stop::Fault)?;
            Ok(1)
        }
        // That a screen saver is running, or no longer is, which Windows 9x
        // keeps. It is how a program of the time switched off Ctrl+Alt+Del
        // and Alt+Tab, telling Windows 95, 98 or Me a screen saver was
        // running (Microsoft's Q161133, "HOWTO: Block CTRL+ALT+DEL & ALT+TAB
        // in Windows 95 or Windows 98"); this machine has neither key, so the
        // state is all there is. [inferred] pvParam is handed back the state
        // it replaces: Q161133 passes one and never reads it. LEGO Chess sets
        // it as it takes the screen (the call that returns to 0x0044C45B) and
        // clears it as it lets go (0x0044BD2D, #147), and reads neither back.
        (SPI_SETSCREENSAVERRUNNING, running @ (0 | 1)) if args[3] == 0 && args[2] != 0 => {
            let was = std::mem::replace(&mut ctx.state.screen_saver_running, running != 0);
            ctx.mem
                .write_u32(args[2], u32::from(was))
                .map_err(Stop::Fault)?;
            Ok(1)
        }
        (action, param) => Err(Stop::NotWritten {
            what: format!(
                "USER32.dll!SystemParametersInfoA: action {action:#06x}, uiParam {param}, pvParam \
                 {:#x}, fWinIni {:#x}",
                args[2], args[3]
            ),
            caller: 0,
        }),
    }
}

fn load_resource(_ctx: &mut Ctx<'_>, _args: &[u32]) -> Result<u32, Stop> {
    // An icon: a handle the guest only ever passes back to us.
    Ok(0x0001_0020)
}

/// Windows' own arrow, `LoadCursorA(NULL, IDC_ARROW)`, which the host draws
/// as its own pointer. The handle every title on the roster was answered
/// before the cursors were (#139).
pub const ARROW: u32 = 0x0001_0020;

/// Windows' own wait/hourglass cursor, `LoadCursorA(NULL, IDC_WAIT)` (#372).
pub const WAIT_CURSOR: u32 = 0x0001_0021;

/// Where the handles of the cursors a title loads out of its own modules
/// start, one after another as they are loaded.
const CURSORS: u32 = 0x0003_0000;

/// LoadCursorA(module, name): a cursor out of a module's resources, or
/// Windows' own arrow.
///
/// A module's cursor is found where Windows finds it: its `RT_GROUP_CURSOR`
/// of that name, and the `RT_CURSOR` the group names. It is loaded once, as
/// `LoadCursor` shares what it loads, so asking again is the same handle.
/// LEGO Island loads its arrow, its no-entry sign and its hourglass out of
/// `ISLE.EXE` (#139).
fn load_cursor(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    const IDC_ARROW: u32 = 32512;
    const IDC_WAIT: u32 = 32514;
    const RT_CURSOR: u32 = 1;
    const RT_GROUP_CURSOR: u32 = 12;
    let (module, name) = (args[0], args[1]);
    let wall = |what: String| Stop::NotWritten {
        what: format!("USER32.dll!LoadCursorA: {what}"),
        caller: 0,
    };
    if module == 0 && name == IDC_ARROW {
        return Ok(ARROW);
    }
    if module == 0 && name == IDC_WAIT {
        return Ok(WAIT_CURSOR);
    }
    if module == 0 || name > 0xffff {
        return Err(wall(format!("cursor {name:#x} of module {module:#x}")));
    }
    if let Some(i) = ctx
        .state
        .cursors
        .iter()
        .position(|c| (c.0, c.1) == (module, name))
    {
        return Ok(CURSORS + u32::try_from(i).unwrap_or(0));
    }
    let group = match resource(ctx, module, RT_GROUP_CURSOR, name)? {
        Ok((group, _)) => group,
        Err(error) => {
            ctx.state.last_error = error;
            return Ok(0);
        }
    };
    // A group is a count after two words, then fourteen bytes a cursor, the
    // last two of which are its `RT_CURSOR`'s number. Windows picks from
    // several by size and colours; every group on the roster has one.
    let word = |at: u32| {
        ctx.mem
            .read_u32(at)
            .map(|v| v & 0xffff)
            .map_err(Stop::Fault)
    };
    let count = word(group + 4)?;
    if count != 1 {
        return Err(wall(format!("group {name:#x} holds {count} cursors")));
    }
    let (at, size) = match resource(ctx, module, RT_CURSOR, word(group + 6 + 12)?)? {
        Ok(found) => found,
        Err(error) => {
            ctx.state.last_error = error;
            return Ok(0);
        }
    };
    let bytes = ctx.mem.slice(at, size as usize).map_err(Stop::Fault)?;
    let cursor = cursor_image(bytes).map_err(|why| wall(format!("cursor {name:#x}: {why}")))?;
    ctx.state.cursors.push((module, name, cursor));
    Ok(CURSORS + u32::try_from(ctx.state.cursors.len() - 1).unwrap_or(0))
}

/// The data of a module's resource, by its type and number: where it is and
/// how long, in the first language it is written in. Or the error
/// `FindResource` says when there is none: no resources at all, none of that
/// type, none of that number, or none in any language.
fn resource(
    ctx: &Ctx<'_>,
    module: u32,
    kind: u32,
    name: u32,
) -> Result<Result<(u32, u32), u32>, Stop> {
    let read = |at: u32| ctx.mem.read_u32(at).map_err(Stop::Fault);
    let headers = module.wrapping_add(read(module + 0x3c)?);
    // The resources are the third of the optional header's data directories.
    let root = read(headers + 24 + 96 + 2 * 8)?;
    if root == 0 {
        return Ok(Err(1812));
    }
    let root = module.wrapping_add(root);
    // A directory is sixteen bytes, its last four the count of its named
    // entries and then of its numbered ones; each entry is a number and where
    // what it names is, with the top bit set where that is a directory.
    let mut at = root;
    for (number, missing) in [(Some(kind), 1813), (Some(name), 1814), (None, 1815)] {
        let counts = read(at + 12)?;
        let (named, numbered) = (counts & 0xffff, counts >> 16);
        let mut found = None;
        for entry in named..named + numbered {
            let entry = at + 16 + 8 * entry;
            let id = read(entry)?;
            if number.is_none_or(|n| n == id) {
                found = Some(read(entry + 4)?);
                break;
            }
        }
        let Some(next) = found else {
            return Ok(Err(missing));
        };
        at = root + (next & 0x7fff_ffff);
    }
    // The language's entry: where the bytes are, from the module, and how
    // many.
    Ok(Ok((module.wrapping_add(read(at)?), read(at + 4)?)))
}

/// A cursor resource, as the host draws it: two words of hot spot, then a
/// bitmap of colours and the mask over it, each bottom row first, which is
/// twice as tall as the cursor because it holds both.
///
/// A pixel the mask leaves out is not drawn, unless its colour is not black,
/// which is the screen under it turned over: no host pointer can draw that,
/// so it is drawn black. Paletted colour only, as every cursor on the roster
/// is; anything else is said.
///
/// # Errors
/// What it holds that is not read here, or that it is cut short.
fn cursor_image(bytes: &[u8]) -> Result<crate::host::Cursor, String> {
    let short = || "the resource is cut short".to_owned();
    let u16_at = |at: usize| -> Result<u32, String> {
        let b = bytes.get(at..at + 2).ok_or_else(short)?;
        Ok(u32::from(u16::from_le_bytes([b[0], b[1]])))
    };
    let u32_at = |at: usize| -> Result<u32, String> { Ok(u16_at(at)? | u16_at(at + 2)? << 16) };
    let hot = (u16_at(0)?, u16_at(2)?);
    // The bitmap's own header, as `BITMAPINFOHEADER` lays it out.
    let size = u32_at(4)? as usize;
    let (width, height) = (u32_at(8)?, u32_at(12)? / 2);
    let (bits, compression, used) = (u16_at(18)?, u32_at(20)?, u32_at(36)?);
    if !matches!(bits, 1 | 4 | 8) || compression != 0 || width > 256 || height > 256 {
        return Err(format!(
            "{width}x{height}, {bits} bits a pixel, compression {compression}"
        ));
    }
    let palette = 4 + size;
    let colour_rows = palette + 4 * (if used == 0 { 1 << bits } else { used }) as usize;
    let stride = |bits: u32| (width * bits).div_ceil(32) as usize * 4;
    let mask_rows = colour_rows + stride(bits) * height as usize;
    let mut pixels = Vec::with_capacity((width * height * 4) as usize);
    for y in (0..height as usize).rev() {
        for x in 0..width {
            // The `bits` of pixel x, in the row y of the bitmap from `start`.
            let pixel = |start: usize, bits: u32| -> Result<usize, String> {
                let at = start + stride(bits) * y + (x * bits / 8) as usize;
                let byte = *bytes.get(at).ok_or_else(short)?;
                Ok(usize::from(byte >> (8 - bits - x * bits % 8)) & ((1 << bits) - 1))
            };
            let at = palette + 4 * pixel(colour_rows, bits)?;
            let &[b, g, r] = bytes.get(at..at + 3).ok_or_else(short)? else {
                unreachable!("three bytes");
            };
            pixels.extend(match (pixel(mask_rows, 1)? == 1, [r, g, b]) {
                (true, [0, 0, 0]) => [0, 0, 0, 0],
                (true, _) => [0, 0, 0, 255],
                (false, [r, g, b]) => [r, g, b, 255],
            });
        }
    }
    Ok(crate::host::Cursor {
        width,
        height,
        hot,
        pixels,
    })
}

/// SetCursor(cursor): the pointer's shape from now on, over the title's
/// picture, and the one it had before, or none the first time. No cursor is
/// no pointer at all. The host is told at the flip (#139).
fn set_cursor(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    let cursor = args[0];
    let loaded = cursor
        .checked_sub(CURSORS)
        .is_some_and(|i| (i as usize) < ctx.state.cursors.len());
    if !(cursor == 0 || cursor == ARROW || cursor == WAIT_CURSOR || loaded) {
        return Err(Stop::NotWritten {
            what: format!("USER32.dll!SetCursor: {cursor:#x}, which is not a cursor"),
            caller: 0,
        });
    }
    Ok(ctx.state.cursor.replace(cursor).unwrap_or(0))
}

/// The shape a cursor handle is drawn as: none for Windows' own arrow, which
/// is the host's own pointer.
#[must_use]
pub fn shape(state: &super::State, cursor: u32) -> Option<crate::host::Cursor> {
    match cursor {
        0 => Some(crate::host::Cursor::none()),
        ARROW | WAIT_CURSOR => None,
        _ => state
            .cursors
            .get(cursor.wrapping_sub(CURSORS) as usize)
            .map(|c| c.2.clone()),
    }
}

fn client_rect(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    // The one window covers the whole screen, as `GetRegionData` says.
    write_rect(ctx, args[1], screen(ctx))?;
    Ok(1)
}

/// The declared screen in the mode it is in, as a rectangle.
fn screen(ctx: &Ctx<'_>) -> [i32; 4] {
    let (width, height, _) = ctx.state.display_mode;
    [0, 0, width as i32, height as i32]
}

fn write_rect(ctx: &mut Ctx<'_>, at: u32, rect: [i32; 4]) -> Result<(), Stop> {
    for (i, value) in rect.into_iter().enumerate() {
        ctx.mem
            .write_u32(at + 4 * i as u32, value as u32)
            .map_err(Stop::Fault)?;
    }
    Ok(())
}

/// ClipCursor(rect): the pointer is confined to the rectangle, cut to the
/// screen, or freed with none, as Microsoft documents. The machine keeps it
/// for `GetClipCursor` to answer (#147).
// ponytail: kept, not enforced: the host's pointer is the person's, and no
// title has been seen to move it out of a rectangle it confined it to; make
// the host honour it when one does.
fn clip_cursor(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    if args[0] == 0 {
        ctx.state.clip = None;
        return Ok(1);
    }
    let mut rect = [0; 4];
    for (i, word) in rect.iter_mut().enumerate() {
        *word = ctx
            .mem
            .read_u32(args[0] + 4 * i as u32)
            .map_err(Stop::Fault)? as i32;
    }
    let [_, _, width, height] = screen(ctx);
    ctx.state.clip = Some([
        rect[0].clamp(0, width),
        rect[1].clamp(0, height),
        rect[2].clamp(0, width),
        rect[3].clamp(0, height),
    ]);
    Ok(1)
}

/// GetClipCursor(rect): where the pointer is confined, which is the
/// rectangle `ClipCursor` was last given, or the screen when it is confined
/// nowhere, as Microsoft documents; with nowhere to write it, a failure.
/// LEGO Chess's framework reads it as it starts (the call that returns to
/// 0x0045AC3C) and hands it back to `ClipCursor` as it leaves (#147).
fn get_clip_cursor(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    if args[0] == 0 {
        return Ok(0);
    }
    let rect = ctx.state.clip.unwrap_or_else(|| screen(ctx));
    write_rect(ctx, args[0], rect)?;
    Ok(1)
}

fn cursor_pos(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    let (x, y) = ctx.state.pointer;
    ctx.mem.write_u32(args[0], x as u32).map_err(Stop::Fault)?;
    ctx.mem
        .write_u32(args[0] + 4, y as u32)
        .map_err(Stop::Fault)?;
    Ok(1)
}

fn message_box(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    // Whatever a title wanted to tell a person goes in the run log, which is
    // where a person running headless will actually see it.
    let text = ctx.string(args[1]).map_err(Stop::Fault)?;
    let caption = ctx.string(args[2]).map_err(Stop::Fault)?;
    ctx.log.line(&format!("message box {caption:?}: {text:?}"));
    // IDOK.
    Ok(1)
}

/// A modal dialog a title has up: its procedure, and what its controls hold.
///
/// Nothing is drawn. The title's own procedure is run, so it fills its
/// controls and makes its own default choices, and then the default button is
/// pressed, which is what a person pressing Enter does (#9).
pub struct Dialog {
    pub window: u32,
    pub procedure: u32,
    /// How many of the procedure's messages have come back.
    pub turns: u32,
    /// Whether the machine has parked the call that brought the dialog up.
    pub parked: bool,
    /// What the procedure ended the dialog with, once it has.
    pub ended: Option<u32>,
    lists: BTreeMap<u32, List>,
    checks: BTreeMap<u32, u32>,
    /// Controls the procedure has disabled, which nobody can press.
    pub disabled: std::collections::BTreeSet<u32>,
}

/// A list box's strings and which one is selected.
#[derive(Default)]
struct List {
    items: Vec<String>,
    selected: Option<usize>,
}

impl Dialog {
    pub(crate) fn empty_for_snap() -> Self {
        Self {
            window: 0,
            procedure: 0,
            turns: 0,
            parked: false,
            ended: None,
            lists: BTreeMap::new(),
            checks: BTreeMap::new(),
            disabled: std::collections::BTreeSet::new(),
        }
    }
}

impl crate::snap::Snap for List {
    fn snap(&mut self, v: &mut dyn crate::snap::Visitor) {
        let Self { items, selected } = self;
        crate::snap::snap_vec(v, items, |s, v| v.string(s));
        crate::snap::snap_option(v, selected, |s, v| v.usize(s));
    }
}

impl crate::snap::Snap for Dialog {
    fn snap(&mut self, v: &mut dyn crate::snap::Visitor) {
        let Self {
            window,
            procedure,
            turns,
            parked,
            ended,
            lists,
            checks,
            disabled,
        } = self;
        v.u32(window);
        v.u32(procedure);
        v.u32(turns);
        v.bool(parked);
        crate::snap::snap_option(v, ended, |e, v| v.u32(e));
        crate::snap::snap_btree_map(v, lists, |k, v| v.u32(k), |l, v| l.snap(v));
        crate::snap::snap_btree_map(v, checks, |k, v| v.u32(k), |c, v| v.u32(c));
        crate::snap::snap_btree_set(v, disabled, |k, v| v.u32(k));
    }
}

/// The dialog's own window handle.
pub const DIALOG: u32 = 0x0001_0020;

/// First handle assigned to a modeless dialog (`CreateDialogParamA`, #447).
pub const MODELESS_DIALOG_BASE: u32 = 0x0001_0030;

/// `EnumWindows(lpEnumFunc, lParam)`: invoke the callback with the machine's
/// top-level window when created (#447).
fn enum_windows(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    let (callback, lparam) = (args[0], args[1]);
    if callback == 0 {
        ctx.state.last_error = 87; // ERROR_INVALID_PARAMETER
        return Ok(0);
    }
    if ctx.state.window_made {
        ctx.call_guest = Some((callback, vec![WINDOW, lparam]));
    }
    Ok(1)
}

/// `LoadStringA(hInstance, uID, lpBuffer, cchBufferMax)`: read a string table
/// entry from a PE module's `RT_STRING` (`6`) resource directory (#447).
fn load_string(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    const RT_STRING: u32 = 6;
    let (hinstance, uid, buf, max_chars) = (args[0], args[1], args[2], args[3]);
    if buf == 0 || (max_chars as i32) <= 0 {
        return Ok(0);
    }
    // A shim-supplied module handle has base 0 and no PE resources.
    if let Some(Object::Module { base: 0, .. }) = ctx.state.object(hinstance) {
        ctx.mem.write(buf, &[0]).map_err(Stop::Fault)?;
        return Ok(0);
    }
    let module = if hinstance == 0 {
        ctx.mem
            .read_u32(crate::machine::PEB + 0x08)
            .ok()
            .filter(|&b| b != 0)
            .unwrap_or(crate::pe::IMAGE_BASE_DEFAULT)
    } else {
        hinstance
    };
    let block_id = (uid >> 4) + 1;
    let index = (uid & 0xf) as usize;
    let (at, size) = match resource(ctx, module, RT_STRING, block_id)? {
        Ok(found) => found,
        Err(error) => {
            ctx.state.last_error = error;
            ctx.mem.write(buf, &[0]).map_err(Stop::Fault)?;
            return Ok(0);
        }
    };
    let raw = ctx.mem.slice(at, size as usize).map_err(Stop::Fault)?;
    let mut pos = 0usize;
    let mut target_units: Option<&[u8]> = None;
    for i in 0..=index {
        let Some(len_bytes) = raw.get(pos..pos + 2) else {
            break;
        };
        let len = usize::from(u16::from_le_bytes([len_bytes[0], len_bytes[1]]));
        pos += 2;
        let byte_len = len.saturating_mul(2);
        let Some(slice) = raw.get(pos..pos + byte_len) else {
            break;
        };
        if i == index {
            target_units = Some(slice);
            break;
        }
        pos += byte_len;
    }
    let Some(units) = target_units else {
        ctx.mem.write(buf, &[0]).map_err(Stop::Fault)?;
        return Ok(0);
    };
    let mut text = Vec::with_capacity(units.len() / 2);
    for chunk in units.as_chunks::<2>().0 {
        let u = u16::from_le_bytes(*chunk);
        text.push(if u <= 0xff { u as u8 } else { b'?' });
    }
    let copy_len = text.len().min((max_chars - 1) as usize);
    let mut out = Vec::with_capacity(copy_len + 1);
    out.extend_from_slice(&text[..copy_len]);
    out.push(0);
    ctx.mem.write(buf, &out).map_err(Stop::Fault)?;
    Ok(u32::try_from(copy_len).unwrap_or(0))
}

/// `CreateDialogParamA(hInstance, lpTemplateName, hWndParent, lpDialogFunc, dwInitParam)`:
/// create a modeless dialog handle distinct from `WINDOW` so `DestroyWindow`
/// closes it without tearing down the main game window (#447).
fn create_dialog_param(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    let (template, procedure, init_param) = (args[1], args[3], args[4]);
    let handle = ctx.state.next_modeless_dialog;
    ctx.state.next_modeless_dialog = handle.wrapping_add(4);
    ctx.state.modeless_dialogs.push(handle);
    ctx.log.line(&format!(
        "modeless dialog {handle:#x} template {template:#x} procedure {procedure:#010x}"
    ));
    if procedure != 0 {
        ctx.call_guest = Some((procedure, vec![handle, 0x0110, 0, init_param]));
    }
    Ok(handle)
}

/// The handle a dialog's control with this identifier has.
#[must_use]
pub const fn control(id: u32) -> u32 {
    0x0002_0000 | (id & 0xffff)
}

/// The identifier of a dialog control a handle names, if it names one.
const fn control_id(window: u32) -> Option<u32> {
    if window >> 16 == 2 {
        Some(window & 0xffff)
    } else {
        None
    }
}

fn dialog_box(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    // DialogBoxParamA(instance, template, parent, procedure, parameter).
    if ctx.state.dialog.is_some() {
        return Err(Stop::NotWritten {
            what: "USER32.dll!DialogBoxParamA: a dialog on top of a dialog".to_owned(),
            caller: 0,
        });
    }
    ctx.log.line(&format!(
        "dialog {:#x} up, procedure {:#010x}",
        args[1], args[3]
    ));
    ctx.state.dialog = Some(Dialog {
        window: DIALOG,
        procedure: args[3],
        turns: 0,
        parked: false,
        ended: None,
        lists: BTreeMap::new(),
        checks: BTreeMap::new(),
        disabled: std::collections::BTreeSet::new(),
    });
    // WM_INITDIALOG, with the parameter the title passed.
    ctx.call_guest = Some((args[3], vec![DIALOG, 0x0110, 0, args[4]]));
    Ok(0)
}

fn enable_window(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    // Answers whether the window was disabled before.
    let (Some(dialog), Some(id)) = (ctx.state.dialog.as_mut(), control_id(args[0])) else {
        return Ok(0);
    };
    let was = if args[1] == 0 {
        !dialog.disabled.insert(id)
    } else {
        dialog.disabled.remove(&id)
    };
    Ok(u32::from(was))
}

fn end_dialog(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    match ctx.state.dialog.as_mut() {
        Some(dialog) if args[0] == dialog.window => {
            dialog.ended = Some(args[1]);
            Ok(1)
        }
        _ => Ok(0),
    }
}

fn get_top_window(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    if args[0] == 0 && ctx.state.window_made {
        Ok(WINDOW)
    } else {
        Ok(0)
    }
}

fn dialog_item(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    Ok(match &ctx.state.dialog {
        Some(dialog) if args[0] == dialog.window => control(args[1]),
        _ => 0,
    })
}

/// A message sent to a window and answered before the call returns.
///
/// The title's own window is handed it by its procedure, whose answer is the
/// call's, as Microsoft documents `SendMessage` for a window of the calling
/// thread: LEGO Chess tells its window its size as it takes the screen
/// (0x0044C5EF, #147). A dialog's controls are answered here, as the control
/// classes would: list boxes keep their strings and selection, buttons their
/// check. Any other window is a wall rather than a zero it would believe.
fn send_message(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    let (window, message, wparam, lparam) = (args[0], args[1], args[2], args[3]);
    if window == WINDOW && ctx.state.window_made {
        ctx.call_guest = Some((own_procedure(ctx, "SendMessageA")?, args[..4].to_vec()));
        ctx.answer_is_the_call_s = true;
        return Ok(0);
    }
    let text = if matches!(message, 0x000c | 0x0180) && lparam != 0 {
        ctx.string(lparam).map_err(Stop::Fault)?
    } else {
        String::new()
    };
    let (Some(dialog), Some(id)) = (ctx.state.dialog.as_mut(), control_id(window)) else {
        return Err(Stop::NotWritten {
            what: format!("USER32.dll!SendMessageA: message {message:#06x} to window {window:#x}"),
            caller: 0,
        });
    };
    const LB_ERR: u32 = 0xffff_ffff;
    let list = dialog.lists.entry(id).or_default();
    let answer = match message {
        // WM_SETTEXT.
        0x000c => 1,
        // BM_SETCHECK, BM_GETCHECK.
        0x00f1 => {
            dialog.checks.insert(id, wparam);
            0
        }
        0x00f0 => dialog.checks.get(&id).copied().unwrap_or(0),
        // LB_ADDSTRING: appended, because no list on the boot path is sorted.
        0x0180 => {
            list.items.push(text);
            u32::try_from(list.items.len() - 1).unwrap_or(LB_ERR)
        }
        // LB_DELETESTRING: what is left, or an error when there was nothing.
        0x0182 => {
            let index = wparam as usize;
            if index < list.items.len() {
                list.items.remove(index);
                list.selected = list.selected.filter(|s| *s < list.items.len());
                u32::try_from(list.items.len()).unwrap_or(LB_ERR)
            } else {
                LB_ERR
            }
        }
        // LB_SETCURSEL.
        0x0186 => {
            if (wparam as usize) < list.items.len() {
                list.selected = Some(wparam as usize);
                wparam
            } else {
                list.selected = None;
                LB_ERR
            }
        }
        // LB_GETCURSEL.
        0x0188 => list
            .selected
            .and_then(|s| u32::try_from(s).ok())
            .unwrap_or(LB_ERR),
        // LB_GETTEXT.
        0x0189 => match list.items.get(wparam as usize).cloned() {
            Some(item) => {
                let len = u32::try_from(item.len()).unwrap_or(0);
                ctx.write_string(lparam, len + 1, &item)
                    .map_err(Stop::Fault)?;
                len
            }
            None => LB_ERR,
        },
        // LB_GETCOUNT.
        0x018b => u32::try_from(list.items.len()).unwrap_or(LB_ERR),
        _ => {
            return Err(Stop::NotWritten {
                what: format!(
                    "USER32.dll!SendMessageA: message {message:#06x} to dialog control {id}"
                ),
                caller: 0,
            })
        }
    };
    Ok(answer)
}

/// The declared machine's screen, as a window handle. Distinct from the
/// title's own so that a guest comparing them can tell them apart.
const DESKTOP: u32 = 0x0001_0001;

fn desktop_window(_ctx: &mut Ctx<'_>, _args: &[u32]) -> Result<u32, Stop> {
    Ok(DESKTOP)
}

#[cfg(test)]
mod tests {
    use super::WM_ACTIVATEAPP;
    use super::{
        activate, deliver, key_state_now, timer_due, virtual_key, Timer, DIMOUSE_BUTTON0,
        DIMOUSE_X, DIMOUSE_Y, DOWN, WINDOW, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN,
        WM_TIMER,
    };
    use crate::host::{Button, Input};
    use crate::win32::State;

    #[test]
    fn a_window_made_here_is_the_active_application_and_has_the_keyboard() {
        let mut state = State::new();
        state.window_made = true;
        activate(&mut state, 7);
        let told: Vec<(u32, u32, u32, u32, u32)> = state
            .messages
            .iter()
            .map(|m| (m.window, m.message, m.wparam, m.lparam, m.time))
            .collect();
        assert_eq!(
            told,
            [
                // Its application is the active one,
                (WINDOW, WM_ACTIVATEAPP, 1, 0, 7),
                // then its window, by no click, with none deactivated,
                (WINDOW, super::WM_ACTIVATE, super::WA_ACTIVE, 0, 7),
                // then it has the keyboard, which no window lost.
                (WINDOW, super::WM_SETFOCUS, 0, 0, 7),
            ]
        );
    }

    /// A timer comes due on the declared clock with one message at most,
    /// which looking at leaves where it is and taking starts again on the
    /// timer's own beat, however late it was taken (#138).
    #[test]
    fn a_timer_comes_due_once_a_period_on_its_own_beat() {
        let mut state = State::new();
        state.timers.push(Timer {
            window: WINDOW,
            id: 1,
            period: 1000,
            due: 1500,
            callback: 0,
        });
        let all = [0, 0, 0, 0];
        assert_eq!(timer_due(&mut state, 1499, &all, true), None, "not yet");
        // Keys only, which a timer's message is not.
        let keys = [0, 0, WM_KEYDOWN, WM_KEYUP];
        assert_eq!(timer_due(&mut state, 1500, &keys, true), None);
        let looked = timer_due(&mut state, 1500, &all, false).expect("due");
        assert_eq!(
            (
                looked.window,
                looked.message,
                looked.wparam,
                looked.lparam,
                looked.time
            ),
            (WINDOW, WM_TIMER, 1, 0, 1500)
        );
        // Looking left it; taking it, late, takes the one, and the next is
        // due on the beat after it, not a period from when it was taken.
        let taken = timer_due(&mut state, 3700, &all, true).expect("still due");
        assert_eq!(taken.time, 3700);
        assert_eq!(timer_due(&mut state, 3700, &all, true), None, "once");
        assert_eq!(state.timers[0].due, 4500);
    }

    /// A title that reads its keyboard from its window, as Alpha Team's
    /// `DDKeyboard` does, is sent the virtual key and the parameter Windows
    /// sends with it: the repeat count, the key's own number where the
    /// keyboard reported it, and the bits that say it is being let go (#59).
    #[test]
    fn a_key_reaches_the_window_as_windows_would_send_it() {
        let mut state = State::new();
        state.window_made = true;
        // Space, and then Left, which the keyboard reports after its prefix.
        deliver(
            &mut state,
            Input::Key {
                code: 0x39,
                down: true,
            },
            3,
        );
        deliver(
            &mut state,
            Input::Key {
                code: 0xcb,
                down: false,
            },
            4,
        );

        let sent: Vec<(u32, u32, u32)> = state
            .messages
            .iter()
            .map(|m| (m.message, m.wparam, m.lparam))
            .collect();
        assert_eq!(
            sent,
            [
                (WM_KEYDOWN, 0x20, 0x0039_0001),
                (WM_KEYUP, 0x25, 0xc14b_0001),
            ]
        );
        // And DirectInput's own lane still has both, by the key's number.
        assert_eq!(
            state.keyboard_data.iter().copied().collect::<Vec<_>>(),
            [(0x39, DOWN), (0xcb, 0)]
        );
    }

    /// GetAsyncKeyState says whether a key is down now, in the top bit, and
    /// whether it went down since the last time it was asked, in the bottom
    /// one, which asking clears (#124). LEGO Island lets go of an arrow
    /// DirectInput says is held when this says it is up.
    #[test]
    fn asking_whether_a_key_is_down_says_now_and_since() {
        let mut state = State::new();
        let left_arrow = (0xcb, 0x25);
        let key = |code, down| Input::Key { code, down };
        assert_eq!(key_state_now(&mut state, left_arrow.1), 0, "never pressed");
        deliver(&mut state, key(left_arrow.0, true), 1);
        assert_eq!(key_state_now(&mut state, left_arrow.1), 0x8001);
        assert_eq!(key_state_now(&mut state, left_arrow.1), 0x8000, "asked");
        // Pressed and let go between two askings: up, but pressed since.
        deliver(&mut state, key(left_arrow.0, false), 2);
        deliver(&mut state, key(left_arrow.0, true), 3);
        deliver(&mut state, key(left_arrow.0, false), 4);
        assert_eq!(key_state_now(&mut state, left_arrow.1), 0x0001);
        assert_eq!(key_state_now(&mut state, left_arrow.1), 0);
        // Either Shift is Shift, as Windows 95 asks after it; and a button is
        // a key too.
        deliver(&mut state, key(0x36, true), 5);
        assert_eq!(key_state_now(&mut state, 0x10), 0x8001);
        deliver(&mut state, Input::Down(Button::Left), 6);
        assert_eq!(key_state_now(&mut state, 0x01), 0x8001);
    }

    /// Every key a host can produce has a virtual key to be sent as, and
    /// nothing else does (#59): every Mac key, every key message Windows can
    /// send (#107), and every X keycode (#108).
    #[test]
    fn every_key_the_host_can_send_has_a_virtual_key() {
        #[cfg(target_os = "macos")]
        for code in 0..=0xffu64 {
            if let Some(key) = crate::host::mac::direct_input_key(code) {
                assert!(
                    virtual_key(key).is_some(),
                    "key {key:#04x}, which mac key {code:#04x} is, has no virtual key"
                );
            }
        }
        // Except the Windows keys, which reach DirectInput and not the
        // window, as they do from macOS, where they are Command and come as
        // a modifier (`direct_input_modifier`), which this does not ask.
        for scan in 0..=0x1ffu32 {
            let lparam = ((scan & 0xff) << 16) | ((scan >> 8) << 24);
            let key = crate::host::windows_input::direct_input_key(lparam);
            if let Some(key) = key.filter(|k| !matches!(k, 0xdb | 0xdc)) {
                assert!(
                    virtual_key(key).is_some(),
                    "key {key:#04x}, which Windows scan code {scan:#05x} is, has no virtual key"
                );
            }
        }
        // X's table is reached on every host (#108). Its modifiers are keys
        // like any other, and the Windows keys among them reach DirectInput
        // alone, as the Mac's Command keys do.
        for code in 0..=0xff {
            let key = crate::host::x11::direct_input_key(code);
            if let Some(key) = key.filter(|key| !matches!(key, 0xdb | 0xdc)) {
                assert!(
                    virtual_key(key).is_some(),
                    "key {key:#04x}, which X keycode {code} is, has no virtual key"
                );
            }
        }
        assert_eq!(virtual_key(0x00), None, "and nothing is not a key");
    }

    /// A second click beside the first and soon after it is one double click,
    /// for a window whose class asked for them (#59).
    #[test]
    fn two_quick_clicks_in_the_same_place_are_a_double_click() {
        let click = |state: &mut State, at: u32| {
            deliver(state, Input::Down(Button::Left), at);
            deliver(state, Input::Up(Button::Left), at);
        };
        let messages =
            |state: &State| -> Vec<u32> { state.messages.iter().map(|m| m.message).collect() };

        let mut wants = State::new();
        wants.window_made = true;
        wants.double_clicks = true;
        click(&mut wants, 1_000);
        click(&mut wants, 1_100);
        // A third click is a first one again, not a triple.
        click(&mut wants, 1_200);
        assert_eq!(
            messages(&wants)[0..5],
            [
                WM_LBUTTONDOWN,
                super::WM_LBUTTONUP,
                WM_LBUTTONDBLCLK,
                super::WM_LBUTTONUP,
                WM_LBUTTONDOWN,
            ]
        );

        // Too slow, and it is two clicks.
        let mut slow = State::new();
        slow.window_made = true;
        slow.double_clicks = true;
        click(&mut slow, 1_000);
        click(&mut slow, 1_600);
        assert_eq!(messages(&slow)[2], WM_LBUTTONDOWN);

        // Too far, and it is two clicks.
        let mut apart = State::new();
        apart.window_made = true;
        apart.double_clicks = true;
        click(&mut apart, 1_000);
        deliver(&mut apart, Input::Move { x: 400, y: 240 }, 1_050);
        click(&mut apart, 1_100);
        assert_eq!(
            *messages(&apart).last().expect("a click was sent"),
            super::WM_LBUTTONUP
        );
        assert!(
            !messages(&apart).contains(&WM_LBUTTONDBLCLK),
            "a click somewhere else is not a double click"
        );

        // A class that did not ask for double clicks is sent two clicks.
        let mut plain = State::new();
        plain.window_made = true;
        click(&mut plain, 1_000);
        click(&mut plain, 1_100);
        assert!(!messages(&plain).contains(&WM_LBUTTONDBLCLK));

        // Each button counts its own clicks: a right click after a left one
        // is a first click, and it is the right button's messages that go
        // out. Alpha Team registers a double-click route for each (#61).
        let mut both = State::new();
        both.window_made = true;
        both.double_clicks = true;
        click(&mut both, 1_000);
        deliver(&mut both, Input::Down(Button::Right), 1_050);
        deliver(&mut both, Input::Up(Button::Right), 1_050);
        deliver(&mut both, Input::Down(Button::Right), 1_100);
        assert_eq!(
            messages(&both),
            [
                WM_LBUTTONDOWN,
                super::WM_LBUTTONUP,
                super::WM_RBUTTONDOWN,
                super::WM_RBUTTONUP,
                super::WM_RBUTTONDBLCLK,
            ]
        );
        // And what a message says is held is what is held: the right button
        // is down, the left one is not.
        assert_eq!(
            both.messages.back().expect("a click was sent").wparam,
            super::MK_RBUTTON
        );
    }

    #[test]
    fn the_mouses_first_move_is_measured_from_the_middle_of_the_screen() {
        // Where Windows leaves the pointer after a mode is set, and so where
        // a title that draws its own pointer starts it (#48).
        let mut state = State::new();
        deliver(&mut state, Input::Move { x: 320, y: 240 }, 0);
        assert!(
            state.mouse_data.is_empty(),
            "to the middle is no move at all"
        );
        deliver(&mut state, Input::Move { x: 325, y: 233 }, 0);
        let moved: Vec<(u32, u32)> = state.mouse_data.iter().copied().collect();
        assert_eq!(moved, [(DIMOUSE_X, 5), (DIMOUSE_Y, (-7i32) as u32)]);

        // A new mode puts the pointer in the middle of that one.
        state.display_mode = (800, 600, 16);
        state.pointer = (400, 300);
        state.last_move = (400, 300);
        state.mouse_data.clear();
        deliver(&mut state, Input::Move { x: 401, y: 300 }, 0);
        let moved: Vec<(u32, u32)> = state.mouse_data.iter().copied().collect();
        assert_eq!(moved, [(DIMOUSE_X, 1)]);
    }

    /// A title that puts the pointer back every frame and steers by how far
    /// the mouse went since (#40, #64).
    ///
    /// The host restarts its own reporting at wherever the title put the
    /// pointer, so the machine has to restart with it, or a hand moving at a
    /// steady speed reads as a hand standing still.
    #[test]
    fn a_hand_moving_the_same_amount_every_frame_keeps_moving_the_pointer() {
        let mut state = State::new();
        state.window_made = true;
        state.pointer = (320, 240);
        state.last_move = (320, 240);
        let moved = |state: &mut State| -> i32 {
            // The title puts the pointer back in the middle, and the machine
            // tells the host, which restarts there.
            super::set_pointer_back(state, (320, 240));
            // Then the hand goes three pixels right, which the host reports
            // as three past where it was put.
            deliver(state, Input::Move { x: 323, y: 240 }, 0);
            let dx = state.mouse_delta.0;
            state.mouse_delta = (0, 0);
            dx
        };
        assert_eq!(moved(&mut state), 3, "the first frame");
        assert_eq!(moved(&mut state), 3, "and every frame after it");
        assert_eq!(moved(&mut state), 3, "for as long as the hand moves");
    }

    /// A posted message is taken after what was sent or posted before it,
    /// and before every key and mouse message, however long those have been
    /// waiting (#139): `PeekMessage` takes sent messages, then posted ones,
    /// then input.
    #[test]
    fn a_posted_message_is_taken_before_what_a_person_did() {
        let mut state = State::new();
        state.window_made = true;
        activate(&mut state, 1);
        deliver(&mut state, Input::Move { x: 10, y: 20 }, 2);
        deliver(&mut state, Input::Down(Button::Left), 3);
        let posted = |wparam| crate::win32::Message {
            window: WINDOW,
            message: 0x5400,
            wparam,
            lparam: 0,
            time: 4,
            point: (10, 20),
        };
        super::post_behind_the_posted(&mut state, posted(1));
        super::post_behind_the_posted(&mut state, posted(2));
        deliver(&mut state, Input::Up(Button::Left), 5);
        let order: Vec<(u32, u32)> = state
            .messages
            .iter()
            .map(|m| (m.message, m.wparam))
            .collect();
        assert_eq!(
            order,
            [
                (WM_ACTIVATEAPP, 1),
                (super::WM_ACTIVATE, super::WA_ACTIVE),
                (super::WM_SETFOCUS, 0),
                (0x5400, 1),
                (0x5400, 2),
                (0x0200, 0),
                (WM_LBUTTONDOWN, 1),
                (super::WM_LBUTTONUP, 0),
            ]
        );
    }

    /// A cursor resource is read as Windows draws it (#139): its hot spot, its
    /// rows top first, the mask's pixels left out, and a pixel the mask
    /// leaves out with a colour, which turns the screen over, drawn black.
    #[test]
    fn a_cursor_resource_is_its_shape_and_its_hot_spot() {
        // Eight pixels by two, a bit a pixel, after its hot spot of 3,1.
        let mut bytes = vec![3, 0, 1, 0];
        for value in [40u32, 8, 4, 0x0001_0001, 0, 0, 0, 0, 0, 0] {
            bytes.extend(value.to_le_bytes());
        }
        // Black and white; then the colours, bottom row first, and the mask.
        bytes.extend([0, 0, 0, 0, 0xff, 0xff, 0xff, 0]);
        bytes.extend([0xff, 0, 0, 0, 0x30, 0, 0, 0]);
        bytes.extend([0x00, 0, 0, 0, 0x9f, 0, 0, 0]);

        let cursor = super::cursor_image(&bytes).expect("it reads");
        assert_eq!((cursor.width, cursor.height, cursor.hot), (8, 2, (3, 1)));
        let pixel = |x: usize, y: usize| &cursor.pixels[(y * 8 + x) * 4..][..4];
        assert_eq!(pixel(0, 0), [0, 0, 0, 0], "left out");
        assert_eq!(pixel(1, 0), [0, 0, 0, 255], "black");
        assert_eq!(pixel(2, 0), [255, 255, 255, 255], "white");
        assert_eq!(pixel(3, 0), [0, 0, 0, 255], "the screen turned over");
        assert_eq!(pixel(7, 0), [0, 0, 0, 0]);
        assert!((0..8).all(|x| pixel(x, 1) == [255, 255, 255, 255]));

        assert!(super::cursor_image(&bytes[..60]).is_err(), "cut short");
    }

    #[test]
    fn a_persons_mouse_reaches_the_window_as_windows_would_send_it() {
        let mut state = State::new();
        // No window yet, so nowhere to send anything.
        deliver(&mut state, Input::Move { x: 5, y: 6 }, 1);
        assert!(state.messages.is_empty());

        state.window_made = true;
        deliver(&mut state, Input::Move { x: 10, y: 20 }, 2);
        deliver(&mut state, Input::Move { x: 320, y: 222 }, 3);
        // Moves still waiting are one move, to where the pointer ended up.
        assert_eq!(state.messages.len(), 1);
        let moved = state.messages[0];
        assert_eq!((moved.window, moved.message), (WINDOW, 0x0200));
        assert_eq!(moved.lparam, (222 << 16) | 320);
        assert_eq!((moved.time, moved.point), (3, (320, 222)));

        deliver(&mut state, Input::Down(Button::Left), 4);
        deliver(&mut state, Input::Move { x: 321, y: 222 }, 5);
        deliver(&mut state, Input::Up(Button::Left), 6);
        let kinds: Vec<(u32, u32)> = state
            .messages
            .iter()
            .map(|m| (m.message, m.wparam))
            .collect();
        assert_eq!(
            kinds,
            [(0x0200, 0), (0x0201, 1), (0x0200, 1), (0x0202, 0)],
            "a move with the button held says so"
        );
    }

    #[test]
    fn directinput_reads_how_far_the_mouse_moved_since_it_last_looked() {
        let mut state = State::new();
        // Ten right and twenty down from the middle, where the mouse starts.
        deliver(&mut state, Input::Move { x: 330, y: 260 }, 0);
        deliver(&mut state, Input::Down(Button::Left), 0);
        let first = state.take_mouse_state();
        assert_eq!(first[..8], [10, 0, 0, 0, 20, 0, 0, 0]);
        assert_eq!(first[12], 0x80, "a button held reads as its top bit");

        // The title putting the pointer somewhere is not the mouse moving.
        state.pointer = (300, 300);
        deliver(&mut state, Input::Move { x: 332, y: 259 }, 0);
        let second = state.take_mouse_state();
        assert_eq!(second[..8], [2, 0, 0, 0, 0xff, 0xff, 0xff, 0xff]);
        assert_eq!(state.take_mouse_state()[..8], [0; 8], "looking took it");
    }

    #[test]
    fn directinput_buffers_what_a_person_did_for_a_title_that_reads_a_queue() {
        let mut state = State::new();
        deliver(&mut state, Input::Move { x: 330, y: 260 }, 0);
        deliver(&mut state, Input::Down(Button::Left), 0);
        deliver(&mut state, Input::Move { x: 330, y: 258 }, 0);
        deliver(&mut state, Input::Up(Button::Left), 0);
        deliver(
            &mut state,
            Input::Key {
                code: 0x39,
                down: true,
            },
            0,
        );
        deliver(
            &mut state,
            Input::Key {
                code: 0x39,
                down: false,
            },
            0,
        );

        // The mouse's lane: each axis that moved, where its data format keeps
        // it, and the button as it went down and came back up. An axis that
        // did not move is not an event.
        let mouse: Vec<(u32, u32)> = state.mouse_data.iter().copied().collect();
        assert_eq!(
            mouse,
            [
                (DIMOUSE_X, 10),
                (DIMOUSE_Y, 20),
                (DIMOUSE_BUTTON0, DOWN),
                (DIMOUSE_Y, (-2i32) as u32),
                (DIMOUSE_BUTTON0, 0),
            ]
        );
        // The keyboard's: a key is its own offset.
        let keys: Vec<(u32, u32)> = state.keyboard_data.iter().copied().collect();
        assert_eq!(keys, [(0x39, DOWN), (0x39, 0)]);
    }

    #[test]
    fn window_focus_display_and_paint_shims_match_win32() {
        use super::{
            bring_window_to_top, change_display_settings, enum_display_settings, get_update_rect,
            invalidate_rect, window_thread_process_id, DEVMODEA_MIN_BYTES, DM_BITSPERPEL,
            DM_PELSHEIGHT, DM_PELSWIDTH, WINDOW,
        };
        use crate::guest::GuestMem;
        use crate::win32::gdi32::fill_rect;
        use crate::win32::tests::with_test_ctx;

        with_test_ctx(crate::guest::heap::HEAP_BASE as usize + 0x10_0000, |ctx| {
            // Before CreateWindowExA: invalid window handles fail.
            assert_eq!(super::active_window(ctx, &[]).unwrap(), 0);
            assert_eq!(bring_window_to_top(ctx, &[WINDOW]).unwrap(), 0);
            assert_eq!(window_thread_process_id(ctx, &[WINDOW, 0]).unwrap(), 0);
            assert_eq!(ctx.state.last_error, 1400);
            assert_eq!(get_update_rect(ctx, &[WINDOW, 0, 0]).unwrap(), 0);

            // RegisterClassA (negative cbWndExtra clamps to 0; positive allocates bytes).
            let wc = 0x1400u32;
            let cls_name = 0x1480u32;
            ctx.mem.write(cls_name, b"TestWnd\0").unwrap();
            ctx.mem.write(wc, &[0u8; 40]).unwrap();
            ctx.mem.write_u32(wc + 4, 0x0040_1234).unwrap();
            ctx.mem.write_u32(wc + 12, (-4i32) as u32).unwrap();
            ctx.mem.write_u32(wc + 36, cls_name).unwrap();
            assert_eq!(super::register_class(ctx, &[wc]).unwrap(), 0xc000);
            assert!(ctx.state.window_extra.is_empty());

            ctx.mem.write_u32(wc + 12, 8).unwrap();
            assert_eq!(super::register_class(ctx, &[wc]).unwrap(), 0xc000);
            assert_eq!(ctx.state.window_extra.len(), 8);

            assert_eq!(
                super::create_window(
                    ctx,
                    &[
                        0,
                        cls_name,
                        cls_name,
                        0,
                        0,
                        0,
                        640,
                        480,
                        0,
                        0,
                        0x0040_0000,
                        0
                    ]
                )
                .unwrap(),
                WINDOW
            );
            assert_eq!(super::active_window(ctx, &[]).unwrap(), WINDOW);
            assert_eq!(bring_window_to_top(ctx, &[WINDOW]).unwrap(), 1);
            assert_eq!(bring_window_to_top(ctx, &[0xdead]).unwrap(), 0);

            let pid_at = 0x1000u32;
            let tid = window_thread_process_id(ctx, &[WINDOW, pid_at]).unwrap();
            assert_eq!(tid, ctx.state.window_thread);
            assert_eq!(
                ctx.mem.read_u32(pid_at).unwrap(),
                crate::machine::PROCESS_ID
            );

            // EnumDisplaySettingsA: uninitialized stack garbage dmSize falls back to 124
            // without overwriting sentinel bytes past 124.
            let dm = 0x1100u32;
            ctx.mem.write_u32(dm + 0x24, 0xcccc).unwrap();
            ctx.mem.write_u32(dm + 124, 0xdead_beef).unwrap();
            assert_eq!(enum_display_settings(ctx, &[0, u32::MAX, dm]).unwrap(), 1);
            assert_eq!(ctx.mem.read_u32(dm + 0x24).unwrap(), DEVMODEA_MIN_BYTES);
            assert_eq!(ctx.mem.read_u32(dm + 124).unwrap(), 0xdead_beef);
            assert_eq!(ctx.mem.read_u32(dm + 0x68).unwrap(), 16);
            assert_eq!(ctx.mem.read_u32(dm + 0x6c).unwrap(), 640);
            assert_eq!(ctx.mem.read_u32(dm + 0x70).unwrap(), 480);
            assert_eq!(enum_display_settings(ctx, &[0, 99, dm]).unwrap(), 0);

            // ChangeDisplaySettingsA: CDS_TEST leaves mode alone; commit updates mode;
            // zero dimension returns DISP_CHANGE_BADMODE; dmFields == 0 or NULL restores default.
            ctx.mem
                .write_u32(dm + 0x28, DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL)
                .unwrap();
            ctx.mem.write_u32(dm + 0x68, 32).unwrap();
            ctx.mem.write_u32(dm + 0x6c, 800).unwrap();
            ctx.mem.write_u32(dm + 0x70, 600).unwrap();
            assert_eq!(change_display_settings(ctx, &[dm, 2]).unwrap(), 0);
            assert_eq!(ctx.state.display_mode, (640, 480, 16));
            assert_eq!(change_display_settings(ctx, &[dm, 4]).unwrap(), 0);
            assert_eq!(ctx.state.display_mode, (800, 600, 32));
            assert_eq!(ctx.state.pointer, (400, 300));
            ctx.mem.write_u32(dm + 0x6c, 0).unwrap();
            assert_eq!(
                change_display_settings(ctx, &[dm, 4]).unwrap(),
                (-2i32) as u32
            );
            ctx.mem.write_u32(dm + 0x28, 0).unwrap();
            assert_eq!(change_display_settings(ctx, &[dm, 0]).unwrap(), 0);
            assert_eq!(ctx.state.display_mode, (640, 480, 16));

            // GetUpdateRect + FillRect.
            let rect_at = 0x1300u32;
            assert_eq!(get_update_rect(ctx, &[WINDOW, rect_at, 0]).unwrap(), 0);
            assert_eq!(invalidate_rect(ctx, &[WINDOW, 0, 1]).unwrap(), 1);
            assert_eq!(get_update_rect(ctx, &[WINDOW, rect_at, 0]).unwrap(), 1);
            assert_eq!(ctx.mem.read_u32(rect_at + 8).unwrap(), 640);
            assert_eq!(ctx.mem.read_u32(rect_at + 12).unwrap(), 480);
            // GetUpdateRect does not clear paint_erase.
            assert!(ctx.state.paint_erase.is_some());
            assert_eq!(fill_rect(ctx, &[0x10040, rect_at, 0x0100_0000]).unwrap(), 1);
            assert_eq!(fill_rect(ctx, &[0x10040, 0, 0x0100_0000]).unwrap(), 0);
            assert_eq!(fill_rect(ctx, &[0x10040, rect_at, 0]).unwrap(), 0);

            // cbWndExtra SetWindowLongA / GetWindowLongA round-trip, surviving DestroyWindow.
            assert_eq!(super::window_long(ctx, &[WINDOW, 0]).unwrap(), 0);
            assert_eq!(
                super::set_window_long(ctx, &[WINDOW, 0, 0x004e_f444]).unwrap(),
                0
            );
            assert_eq!(super::window_long(ctx, &[WINDOW, 0]).unwrap(), 0x004e_f444);
            assert_eq!(
                super::set_window_long(ctx, &[WINDOW, 0, 0x1234_5678]).unwrap(),
                0x004e_f444
            );
            assert_eq!(super::window_long(ctx, &[WINDOW, 0]).unwrap(), 0x1234_5678);
            assert!(super::window_long(ctx, &[WINDOW, 8]).is_err());
            assert_eq!(super::destroy_window(ctx, &[WINDOW]).unwrap(), 1);
            assert_eq!(super::window_long(ctx, &[WINDOW, 0]).unwrap(), 0x1234_5678);
        });
    }

    #[test]
    fn msg_wait_for_multiple_objects_and_idc_wait_cursor_match_win32() {
        use super::{
            deliver, load_cursor, msg_wait_for_multiple_objects, set_cursor, shape, ARROW,
            WAIT_CURSOR,
        };
        use crate::guest::GuestMem;
        use crate::host::Input;
        use crate::win32::tests::with_test_ctx;
        use crate::win32::Object;

        with_test_ctx(crate::guest::heap::HEAP_BASE as usize + 0x10_0000, |ctx| {
            // IDC_WAIT returns a distinct system cursor accepted by SetCursor.
            let h_wait = load_cursor(ctx, &[0, 32514]).unwrap();
            assert_eq!(h_wait, WAIT_CURSOR);
            assert_ne!(h_wait, ARROW);
            assert_eq!(set_cursor(ctx, &[h_wait]).unwrap(), 0);
            assert!(shape(ctx.state, h_wait).is_none());

            ctx.state.window_made = true;
            let ev_at = 0x1200u32;
            let h_ev = ctx.state.give(Object::Named {
                kind: "event",
                name: String::new(),
                signalled: false,
                manual: true,
                held: None,
                refs: 1,
            });
            ctx.mem.write_u32(ev_at, h_ev).unwrap();

            // Zero timeout with unsignalled event and empty queue returns WAIT_TIMEOUT (0x102).
            assert_eq!(
                msg_wait_for_multiple_objects(ctx, &[1, ev_at, 0, 0, 0xff]).unwrap(),
                0x102
            );
            // Finite timeout advances waited_millis and returns WAIT_TIMEOUT.
            assert_eq!(
                msg_wait_for_multiple_objects(ctx, &[1, ev_at, 0, 25, 0xff]).unwrap(),
                0x102
            );
            assert_eq!(ctx.state.waited_millis, 25);
            ctx.state.waited_millis = 0;

            // Queued key message wakes with WAIT_OBJECT_0 + nCount when QS_KEY is in mask.
            deliver(
                ctx.state,
                Input::Key {
                    code: 0x39,
                    down: false,
                },
                10,
            );
            assert_eq!(
                msg_wait_for_multiple_objects(ctx, &[1, ev_at, 0, 0, 0x0002]).unwrap(),
                0x102,
                "QS_MOUSEMOVE alone does not wake for WM_KEYUP"
            );
            assert_eq!(
                msg_wait_for_multiple_objects(ctx, &[1, ev_at, 0, 0, 0x0001]).unwrap(),
                1,
                "QS_KEY wakes with WAIT_OBJECT_0 + nCount"
            );

            // Signalled event takes precedence and returns WAIT_OBJECT_0 (0).
            if let Some(Object::Named { signalled, .. }) = ctx.state.object_mut(h_ev) {
                *signalled = true;
            }
            assert_eq!(
                msg_wait_for_multiple_objects(ctx, &[1, ev_at, 0, 0, 0xff]).unwrap(),
                0
            );

            // Invalid handle returns WAIT_FAILED (0xffff_ffff) and ERROR_INVALID_HANDLE (6).
            ctx.mem.write_u32(ev_at, 0xdead).unwrap();
            assert_eq!(
                msg_wait_for_multiple_objects(ctx, &[1, ev_at, 0, 0, 0xff]).unwrap(),
                u32::MAX
            );
            assert_eq!(ctx.state.last_error, 6);

            // Invalid count >= 64 returns WAIT_FAILED and ERROR_INVALID_PARAMETER (87).
            assert_eq!(
                msg_wait_for_multiple_objects(ctx, &[64, ev_at, 0, 0, 0xff]).unwrap(),
                u32::MAX
            );
            assert_eq!(ctx.state.last_error, 87);
        });
    }

    #[test]
    fn spi_getmouse_register_class_ex_rects_and_key_state_match_win32() {
        use super::{
            intersect_rect, key_state, offset_rect, pt_in_rect, register_class_ex,
            system_parameters,
        };
        use crate::guest::GuestMem;
        use crate::win32::tests::with_test_ctx;

        with_test_ctx(crate::guest::heap::HEAP_BASE as usize + 0x10_0000, |ctx| {
            // SPI_GETMOUSE writes [0, 0, 0] (zero acceleration) and returns 1.
            let mouse_params = ctx.state.heap.alloc(12);
            ctx.mem.write(mouse_params, &[0xff; 12]).unwrap();
            assert_eq!(system_parameters(ctx, &[0x0003, 0, 0, 0]).unwrap(), 0);
            assert_eq!(
                system_parameters(ctx, &[0x0003, 0, mouse_params, 0]).unwrap(),
                1
            );
            assert_eq!(ctx.mem.slice(mouse_params, 12).unwrap(), &[0u8; 12]);

            // RegisterClassExA reads WNDCLASSEXA offsets (+4 style, +8 wndproc, +16 cbWndExtra, +40 className).
            let wc = ctx.state.heap.alloc(48);
            ctx.mem.write(wc, &[0u8; 48]).unwrap();
            let cname = ctx.intern("TestExClass").unwrap();
            ctx.mem.write_u32(wc, 48).unwrap();
            ctx.mem.write_u32(wc + 4, 0x0008).unwrap(); // CS_DBLCLKS
            ctx.mem.write_u32(wc + 8, 0x0045_1234).unwrap();
            ctx.mem.write_u32(wc + 16, 8).unwrap();
            ctx.mem.write_u32(wc + 40, cname).unwrap();
            assert_eq!(register_class_ex(ctx, &[wc]).unwrap(), 0xc000);
            assert_eq!(ctx.state.window_procedure, 0x0045_1234);
            assert!(ctx.state.double_clicks);
            assert_eq!(ctx.state.window_extra.len(), 8);

            // OffsetRect / IntersectRect / PtInRect.
            let r1 = ctx.state.heap.alloc(16);
            let r2 = ctx.state.heap.alloc(16);
            let dst = ctx.state.heap.alloc(16);
            for (i, v) in [10i32, 20, 50, 60].iter().enumerate() {
                ctx.mem.write_u32(r1 + (i as u32) * 4, *v as u32).unwrap();
            }
            assert_eq!(offset_rect(ctx, &[r1, 5, (-10i32) as u32]).unwrap(), 1);
            assert_eq!(ctx.mem.read_u32(r1).unwrap() as i32, 15);
            assert_eq!(ctx.mem.read_u32(r1 + 4).unwrap() as i32, 10);
            assert_eq!(ctx.mem.read_u32(r1 + 8).unwrap() as i32, 55);
            assert_eq!(ctx.mem.read_u32(r1 + 12).unwrap() as i32, 50);

            assert_eq!(pt_in_rect(ctx, &[r1, 15, 10]).unwrap(), 1);
            assert_eq!(pt_in_rect(ctx, &[r1, 55, 10]).unwrap(), 0); // half-open right edge
            assert_eq!(pt_in_rect(ctx, &[r1, 15, 50]).unwrap(), 0); // half-open bottom edge

            for (i, v) in [40i32, 30, 80, 70].iter().enumerate() {
                ctx.mem.write_u32(r2 + (i as u32) * 4, *v as u32).unwrap();
            }
            assert_eq!(intersect_rect(ctx, &[dst, r1, r2]).unwrap(), 1);
            assert_eq!(ctx.mem.read_u32(dst).unwrap() as i32, 40);
            assert_eq!(ctx.mem.read_u32(dst + 4).unwrap() as i32, 30);
            assert_eq!(ctx.mem.read_u32(dst + 8).unwrap() as i32, 55);
            assert_eq!(ctx.mem.read_u32(dst + 12).unwrap() as i32, 50);

            // Disjoint intersection zeroes dst and returns 0.
            for (i, v) in [100i32, 100, 120, 120].iter().enumerate() {
                ctx.mem.write_u32(r2 + (i as u32) * 4, *v as u32).unwrap();
            }
            assert_eq!(intersect_rect(ctx, &[dst, r1, r2]).unwrap(), 0);
            assert_eq!(ctx.mem.slice(dst, 16).unwrap(), &[0u8; 16]);

            // GetKeyState reports high bit for held keys without clearing keys_pressed.
            ctx.state.keys_down.push(0x2a); // LeftShift -> VK_SHIFT (0x10)
            ctx.state.keys_pressed.push(0x10);
            assert_eq!(key_state(ctx, &[0x10]).unwrap() & 0x8000, 0x8000);
            assert!(ctx.state.keys_pressed.contains(&0x10));
            assert_eq!(key_state(ctx, &[0x41]).unwrap(), 0);

            // Windowless SetTimer(NULL, ...) auto-assigns a non-zero timer id and KillTimer removes it.
            let tid1 = super::set_timer(ctx, &[0, 0, 50, 0x4001_0000]).unwrap();
            let tid2 = super::set_timer(ctx, &[0, 0, 50, 0x4001_0000]).unwrap();
            assert_ne!(tid1, 0);
            assert_ne!(tid1, tid2);
            assert_eq!(super::kill_timer(ctx, &[0, tid1]).unwrap(), 1);
            assert_eq!(super::kill_timer(ctx, &[0, tid2]).unwrap(), 1);
            assert_eq!(super::kill_timer(ctx, &[0, tid1]).unwrap(), 0);

            // GetTopWindow returns WINDOW when the window exists and 0 for other parents.
            assert_eq!(super::get_top_window(ctx, &[0]).unwrap(), 0);
            ctx.state.window_made = true;
            assert_eq!(super::get_top_window(ctx, &[0]).unwrap(), super::WINDOW);
            assert_eq!(super::get_top_window(ctx, &[super::WINDOW]).unwrap(), 0);

            // SetRect / SetRectEmpty.
            let rc = ctx.state.heap.alloc(16);
            assert_eq!(super::set_rect(ctx, &[rc, 10, 20, 300, 400]).unwrap(), 1);
            assert_eq!(super::read_rect(ctx, rc).unwrap(), [10, 20, 300, 400]);
            assert_eq!(super::set_rect_empty(ctx, &[rc]).unwrap(), 1);
            assert_eq!(super::read_rect(ctx, rc).unwrap(), [0, 0, 0, 0]);

            // CreateDialogParamA allocates a distinct handle that closes without touching WINDOW.
            let dlg = super::create_dialog_param(ctx, &[0, 106, 0, 0, 0]).unwrap();
            assert_ne!(dlg, super::WINDOW);
            assert_eq!(
                super::post_message(ctx, &[dlg, super::WM_CLOSE, 0, 0]).unwrap(),
                1
            );
            assert!(ctx.state.window_made);

            // GWL_USERDATA (-21) persists even after window_made = false (during WM_DESTROY).
            const GWL_USERDATA: u32 = -21i32 as u32;
            assert_eq!(
                super::set_window_long(ctx, &[super::WINDOW, GWL_USERDATA, 0x1234_5678]).unwrap(),
                0
            );
            assert_eq!(
                super::window_long(ctx, &[super::WINDOW, GWL_USERDATA]).unwrap(),
                0x1234_5678
            );
            ctx.state.window_made = false;
            assert_eq!(
                super::window_long(ctx, &[super::WINDOW, GWL_USERDATA]).unwrap(),
                0x1234_5678
            );

            // DispatchMessageA on WM_QUIT (hwnd == 0) is a clean no-op returning 0.
            let msg = ctx.state.heap.alloc(28);
            ctx.mem.write(msg, &[0u8; 28]).unwrap();
            ctx.mem.write_u32(msg + 4, 0x0012).unwrap();
            assert_eq!(super::dispatch_message(ctx, &[msg]).unwrap(), 0);
        });
    }
}
