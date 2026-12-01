//! Registering bar windows as Windows app bars (`SHAppBarMessage`), and the
//! native window traits a bar needs that gpui has no option for.
//!
//! ## Hooking gpui's window procedure
//!
//! gpui owns the window class and its `WNDPROC`, and keeps its per-window state
//! in `GWLP_USERDATA`.  We hook it with comctl32's `SetWindowSubclass` rather
//! than swapping `GWLP_WNDPROC`:
//!
//! - it chains correctly with any other subclass (no "who restores whose
//!   pointer" problem if gpui or a future library also subclasses),
//! - per-window data rides in `dwRefData` instead of competing for
//!   `GWLP_USERDATA`, which gpui already uses,
//! - removal is by id, safe at `WM_NCDESTROY`, and comctl32 keeps the chain
//!   valid even when subclasses are removed out of order.
//!
//! ## Re-entrancy rule
//!
//! gpui's `WM_SIZE`/`WM_MOVE` handlers re-enter the gpui `App` through
//! `try_borrow_mut`; if the app is already borrowed (we are inside a gpui
//! update) the resize is dropped and the view keeps a stale size.  So every
//! Win32 call that synchronously moves a bar happens outside gpui updates:
//! from a foreground task (`attach`, `update_monitor`) or from a message we
//! post to ourselves (`MSG_REPOSITION`, `MSG_FULLSCREEN`), which the message
//! loop dispatches at top level.  Shell notifications are re-posted, never
//! handled inline.
//!
//! ## Lifecycle
//!
//! `attach` → patch styles, subclass, `ABM_NEW`, `ABM_QUERYPOS`/`ABM_SETPOS`,
//! move, show without activating.  The registration is removed (`ABM_REMOVE`)
//! by `detach`, which runs on `WM_DESTROY`, when a bar's monitor disappears,
//! from `on_app_quit`, after the gpui loop returns, and (as a last resort) from
//! the console control handler, via `remove_all`.  Removing twice is harmless.

use std::cell::Cell;
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::UI::Shell::{
    DefSubclassProc, RemoveWindowSubclass, SHAppBarMessage, SetWindowSubclass, ABE_TOP,
    ABM_ACTIVATE, ABM_NEW, ABM_QUERYPOS, ABM_REMOVE, ABM_SETPOS, ABM_WINDOWPOSCHANGED,
    ABN_FULLSCREENAPP, ABN_POSCHANGED, APPBARDATA,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetForegroundWindow, GetShellWindow, GetWindowLongPtrW, GetWindowRect,
    PostMessageW, SetWindowLongPtrW, SetWindowPos, ShowWindow, GWL_EXSTYLE, GWL_STYLE, HTCLIENT,
    HWND_TOPMOST, MA_NOACTIVATE, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SWP_NOZORDER, SW_HIDE, SW_SHOWNOACTIVATE, WINDOW_EX_STYLE, WINDOW_STYLE, WM_ACTIVATE, WM_APP,
    WM_DESTROY, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_MOUSEACTIVATE, WM_NCCALCSIZE, WM_NCDESTROY,
    WM_NCHITTEST, WM_WINDOWPOSCHANGED, WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_EX_APPWINDOW,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use crate::monitors::{self, Rect};

/// A bar's height in logical pixels (DIPs).
pub const BAR_HEIGHT_DIP: i32 = 32;

/// The shell's app bar notifications arrive as this message (`uCallbackMessage`).
const MSG_APPBAR: u32 = WM_APP + 0x57;
/// Re-run `ABM_QUERYPOS`/`ABM_SETPOS` and move the window (posted to ourselves).
const MSG_REPOSITION: u32 = WM_APP + 0x58;
/// A full-screen app opened (`wparam` 1) or closed (0) (posted to ourselves).
const MSG_FULLSCREEN: u32 = WM_APP + 0x59;

const SUBCLASS_ID: usize = 0x5749_5249; // "WIRI"

/// Something the native side wants the gpui side to know about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeEvent {
    /// Monitors were added, removed or changed resolution.
    DisplaysChanged,
}

static EVENTS: OnceLock<async_channel::Sender<NativeEvent>> = OnceLock::new();

/// Every HWND currently registered as an app bar, for removal from any thread.
static REGISTERED: Mutex<Vec<isize>> = Mutex::new(Vec::new());

/// Where native events go.  Call once, before the first `attach`.
pub fn set_event_sink(tx: async_channel::Sender<NativeEvent>) {
    let _ = EVENTS.set(tx);
}

// ---------------------------------------------------------------------------
// Pure geometry
// ---------------------------------------------------------------------------

/// A logical length in physical pixels at `dpi`, rounded to nearest (MulDiv).
pub fn scale(dip: i32, dpi: u32) -> i32 {
    let dpi = dpi.max(1) as i64;
    ((dip as i64 * dpi + 48) / 96) as i32
}

/// The bar's height in physical pixels on a monitor with this DPI.
pub fn bar_height_px(dpi: u32) -> i32 {
    scale(BAR_HEIGHT_DIP, dpi)
}

/// What we ask the shell for: the top strip of the monitor, full width.
pub fn requested_rect(monitor: Rect, height: i32) -> Rect {
    Rect {
        left: monitor.left,
        top: monitor.top,
        right: monitor.right,
        bottom: monitor.top + height,
    }
}

/// After `ABM_QUERYPOS` the shell may have moved the top edge down (another
/// top app bar, e.g. a top taskbar) or trimmed the sides; for `ABE_TOP` the
/// height is ours to keep, so the bottom follows the granted top.
pub fn granted_rect(queried: Rect, height: i32) -> Rect {
    Rect {
        bottom: queried.top + height,
        ..queried
    }
}

// ---------------------------------------------------------------------------
// Per-window state
// ---------------------------------------------------------------------------

/// Native state of one bar window.  Only touched on the UI thread (the
/// subclass procedure and the gpui foreground executor both run there); it
/// is `Cell`-based so that re-entrant window messages never hit a borrow.
struct BarNative {
    device: String,
    monitor: Cell<Rect>,
    dpi: Cell<u32>,
    hidden_for_fullscreen: Cell<bool>,
}

fn native<'a>(refdata: usize) -> Option<&'a BarNative> {
    // SAFETY: refdata is the `Box<BarNative>` leaked in `attach`; it lives until
    // `WM_NCDESTROY`, after which comctl32 no longer calls us for this window.
    (refdata != 0).then(|| unsafe { &*(refdata as *const BarNative) })
}

fn appbar_data(hwnd: HWND) -> APPBARDATA {
    APPBARDATA {
        cbSize: std::mem::size_of::<APPBARDATA>() as u32,
        hWnd: hwnd,
        ..Default::default()
    }
}

/// Make a gpui window a bar: styles, subclass, app bar registration, position,
/// show.  Must run on the UI thread, outside any gpui update.
pub fn attach(hwnd: HWND, device: String, monitor: Rect, dpi: u32) -> anyhow::Result<()> {
    apply_styles(hwnd);

    let state = Box::new(BarNative {
        device,
        monitor: Cell::new(monitor),
        dpi: Cell::new(dpi),
        hidden_for_fullscreen: Cell::new(false),
    });
    let refdata = Box::into_raw(state) as usize;
    if !unsafe { SetWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID, refdata) }.as_bool() {
        drop(unsafe { Box::from_raw(refdata as *mut BarNative) });
        anyhow::bail!("SetWindowSubclass failed for {hwnd:?}");
    }
    let state = native(refdata).expect("just set");

    // Recompute the frame now that the subclass answers WM_NCCALCSIZE.
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }

    let mut abd = appbar_data(hwnd);
    abd.uCallbackMessage = MSG_APPBAR;
    if unsafe { SHAppBarMessage(ABM_NEW, &mut abd) } == 0 {
        tracing::warn!(?hwnd, "ABM_NEW failed (already registered?)");
    } else {
        REGISTERED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(hwnd.0 as isize);
    }

    reposition(hwnd, state);
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    }
    tracing::info!(device = %state.device, ?monitor, dpi, "bar attached");
    Ok(())
}

/// A bar's monitor changed geometry or DPI.  UI thread, outside gpui updates.
pub fn update_monitor(hwnd: HWND, monitor: Rect, dpi: u32) {
    let refdata = refdata_of(hwnd);
    if let Some(state) = native(refdata) {
        state.monitor.set(monitor);
        state.dpi.set(dpi);
        reposition(hwnd, state);
    }
}

/// Unregister a bar (`ABM_REMOVE`).  Safe to call more than once.
pub fn detach(hwnd: HWND) {
    remove_registration(hwnd.0 as isize);
}

/// Whether a bar is still registered.  `REGISTERED` is the single source of
/// truth, so after `remove_all` (app quit) no late shell notification can
/// re-reserve space for a bar that is going away.
fn is_registered(hwnd: HWND) -> bool {
    REGISTERED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&(hwnd.0 as isize))
}

/// `ABM_REMOVE` every registered bar.  Callable from any thread (the console
/// control handler) and idempotent.
pub fn remove_all() {
    let list = std::mem::take(&mut *REGISTERED.lock().unwrap_or_else(|e| e.into_inner()));
    for raw in list {
        let mut abd = appbar_data(HWND(raw as *mut _));
        unsafe { SHAppBarMessage(ABM_REMOVE, &mut abd) };
        tracing::info!(hwnd = raw, "app bar removed");
    }
}

fn remove_registration(raw: isize) {
    let mut list = REGISTERED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(pos) = list.iter().position(|&h| h == raw) {
        list.remove(pos);
        drop(list);
        let mut abd = appbar_data(HWND(raw as *mut _));
        unsafe { SHAppBarMessage(ABM_REMOVE, &mut abd) };
        tracing::info!(hwnd = raw, "app bar removed");
    }
}

/// The subclass's ref data for a window, found by asking our own subclass.
fn refdata_of(hwnd: HWND) -> usize {
    use windows::Win32::UI::Shell::GetWindowSubclass;
    let mut refdata = 0usize;
    let ok =
        unsafe { GetWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID, Some(&mut refdata)) };
    if ok.as_bool() {
        refdata
    } else {
        0
    }
}

/// No taskbar button, never activated by clicks, topmost, no frame.
fn apply_styles(hwnd: HWND) {
    unsafe {
        let ex = WINDOW_EX_STYLE(GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32);
        let ex = (ex & !WS_EX_APPWINDOW) | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST;
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex.0 as isize);

        let style = WINDOW_STYLE(GetWindowLongPtrW(hwnd, GWL_STYLE) as u32);
        let visible = style & windows::Win32::UI::WindowsAndMessaging::WS_VISIBLE;
        let style = WS_POPUP | WS_CLIPSIBLINGS | WS_CLIPCHILDREN | visible;
        SetWindowLongPtrW(hwnd, GWL_STYLE, style.0 as isize);
    }
}

/// `ABM_QUERYPOS` + `ABM_SETPOS` for the top edge of the bar's monitor, then
/// move the window to the granted rect.
fn reposition(hwnd: HWND, state: &BarNative) {
    let height = bar_height_px(state.dpi.get());
    let wanted = requested_rect(state.monitor.get(), height);
    let mut granted = wanted;
    if is_registered(hwnd) {
        let mut abd = appbar_data(hwnd);
        abd.uEdge = ABE_TOP;
        abd.rc = wanted.into();
        unsafe { SHAppBarMessage(ABM_QUERYPOS, &mut abd) };
        abd.rc = RECT::from(granted_rect(abd.rc.into(), height));
        unsafe { SHAppBarMessage(ABM_SETPOS, &mut abd) };
        granted = abd.rc.into();
    }
    tracing::debug!(device = %state.device, ?wanted, ?granted, "bar position");
    unsafe {
        if let Err(e) = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            granted.left,
            granted.top,
            granted.width(),
            granted.height(),
            SWP_NOACTIVATE,
        ) {
            tracing::warn!(%e, "SetWindowPos for bar failed");
        }
    }
}

/// Whether the foreground window is a full-screen app on this bar's monitor.
fn fullscreen_app_on(state: &BarNative) -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_invalid() || fg == GetShellWindow() {
            return false;
        }
        let mut class = [0u16; 64];
        let len = GetClassNameW(fg, &mut class).max(0) as usize;
        let class = String::from_utf16_lossy(&class[..len]);
        if class == "WorkerW" || class == "Progman" {
            return false;
        }
        let mut rc = RECT::default();
        if GetWindowRect(fg, &mut rc).is_err() {
            return false;
        }
        monitors::device_of_window(fg).as_deref() == Some(state.device.as_str())
            && Rect::from(rc).contains(&state.monitor.get())
    }
}

fn on_fullscreen(hwnd: HWND, state: &BarNative, opening: bool) {
    let covered = fullscreen_app_on(state);
    if opening && covered && !state.hidden_for_fullscreen.get() {
        state.hidden_for_fullscreen.set(true);
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        tracing::info!(device = %state.device, "full-screen app: bar hidden");
    } else if !opening && !covered && state.hidden_for_fullscreen.get() {
        state.hidden_for_fullscreen.set(false);
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        reposition(hwnd, state);
        tracing::info!(device = %state.device, "full-screen app gone: bar shown");
    }
}

fn post(hwnd: HWND, msg: u32, wparam: usize) {
    unsafe {
        let _ = PostMessageW(Some(hwnd), msg, WPARAM(wparam), LPARAM(0));
    }
}

unsafe extern "system" fn subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    refdata: usize,
) -> LRESULT {
    let Some(state) = native(refdata) else {
        return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    };
    match msg {
        // Clicks reach gpui, but never activate the bar or steal focus.
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        // No non-client area at all: the client rect is the window rect.
        WM_NCCALCSIZE if wparam.0 != 0 => return LRESULT(0),
        WM_NCHITTEST => return LRESULT(HTCLIENT as isize),
        MSG_APPBAR => {
            match wparam.0 as u32 {
                ABN_POSCHANGED => post(hwnd, MSG_REPOSITION, 0),
                ABN_FULLSCREENAPP => post(hwnd, MSG_FULLSCREEN, (lparam.0 != 0) as usize),
                _ => {}
            }
            return LRESULT(0);
        }
        MSG_REPOSITION => {
            if !state.hidden_for_fullscreen.get() {
                reposition(hwnd, state);
            }
            return LRESULT(0);
        }
        MSG_FULLSCREEN => {
            on_fullscreen(hwnd, state, wparam.0 != 0);
            return LRESULT(0);
        }
        WM_ACTIVATE if is_registered(hwnd) => {
            let mut abd = appbar_data(hwnd);
            unsafe { SHAppBarMessage(ABM_ACTIVATE, &mut abd) };
        }
        WM_WINDOWPOSCHANGED if is_registered(hwnd) => {
            let mut abd = appbar_data(hwnd);
            unsafe { SHAppBarMessage(ABM_WINDOWPOSCHANGED, &mut abd) };
        }
        WM_DPICHANGED => {
            // gpui moves/resizes to the suggested rect and rescales; then we
            // re-apply our own (DPI-dependent) height.
            let result = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
            state.dpi.set((wparam.0 & 0xffff) as u32);
            post(hwnd, MSG_REPOSITION, 0);
            return result;
        }
        WM_DISPLAYCHANGE => {
            if let Some(tx) = EVENTS.get() {
                let _ = tx.try_send(NativeEvent::DisplaysChanged);
            }
        }
        WM_DESTROY => {
            remove_registration(hwnd.0 as isize);
        }
        WM_NCDESTROY => {
            let result = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
            unsafe {
                let _ = RemoveWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID);
                drop(Box::from_raw(refdata as *mut BarNative));
            }
            return result;
        }
        _ => {}
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn height_scales_with_dpi() {
        assert_eq!(bar_height_px(96), 32);
        assert_eq!(bar_height_px(120), 40);
        assert_eq!(bar_height_px(144), 48);
        assert_eq!(bar_height_px(168), 56);
        assert_eq!(bar_height_px(192), 64);
        // 110 % rounds to nearest: 32 * 1.0833 = 34.67
        assert_eq!(bar_height_px(104), 35);
    }

    #[test]
    fn scale_rounds_to_nearest() {
        assert_eq!(scale(1, 144), 2); // 1.5 rounds up
        assert_eq!(scale(10, 120), 13); // 12.5 rounds up
        assert_eq!(scale(0, 144), 0);
        assert_eq!(scale(32, 0), 0); // a bogus 0 DPI is clamped, not a panic
    }

    #[test]
    fn requested_rect_is_top_strip_of_monitor() {
        let primary = Rect {
            left: 0,
            top: 0,
            right: 2560,
            bottom: 1600,
        };
        assert_eq!(
            requested_rect(primary, 48),
            Rect {
                left: 0,
                top: 0,
                right: 2560,
                bottom: 48
            }
        );
        // A monitor left of and above the primary has negative coordinates.
        let secondary = Rect {
            left: -1920,
            top: -300,
            right: 0,
            bottom: 780,
        };
        assert_eq!(
            requested_rect(secondary, 32),
            Rect {
                left: -1920,
                top: -300,
                right: 0,
                bottom: -268
            }
        );
    }

    #[test]
    fn granted_rect_keeps_height_below_moved_top() {
        // Another top app bar (e.g. a top taskbar) took the first 40 px.
        let queried = Rect {
            left: 0,
            top: 40,
            right: 2560,
            bottom: 48,
        };
        assert_eq!(
            granted_rect(queried, 48),
            Rect {
                left: 0,
                top: 40,
                right: 2560,
                bottom: 88
            }
        );
        // Sides trimmed by side bars are kept.
        let queried = Rect {
            left: 60,
            top: 0,
            right: 2500,
            bottom: 48,
        };
        assert_eq!(granted_rect(queried, 48), queried);
    }
}
