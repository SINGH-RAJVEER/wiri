//! Cloaks the overview holds on the windows it previews.
//!
//! The overview draws live DWM thumbnails, and a thumbnail only moves while its
//! source keeps producing frames. Applications stop doing that when they believe
//! they are not on screen: Chromium (and so Electron, WebView2 and every browser
//! built on it) stops animating a window that is off every monitor, and an
//! `SW_HIDE`n window loses its redirection surface, so a paused game shows nothing
//! at all. While the overview is open its sources are therefore *staged*: cloaked,
//! shown, raised above the windows that could cover them, and brought onto their
//! monitor under the opaque overview host. A shell
//! cloak keeps the window visible to the system and to its application (it keeps
//! rendering), DWM does not draw it, it covers nothing, and DWM thumbnails of it
//! stay live (the part-time compositor relies on the same thing).
//!
//! The layout keeps calling [`BackendHandle::show_window`](super::BackendHandle::show_window)
//! while a source is held. Those calls record what the layout wants instead of
//! dropping the cloak, the same way the compositor preserves its temporary cloaks;
//! the engine releases a hold once the window has landed where the layout put it,
//! so a staged window never appears for a frame in its staging place. A plain hide
//! releases its hold at once instead: the shell can only uncloak a window it still
//! has a view of, and an `SW_HIDE`n window has none.
//!
//! Every hold is written to the crash-recovery record first, so a wiri that dies
//! with the overview open leaves nothing cloaked behind.

use parking_lot::Mutex;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{
    IsWindowVisible, SetWindowPos, HWND_TOP, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE,
};
use std::collections::HashMap;
use std::sync::LazyLock;

/// Held windows and whether the layout last asked for each to be shown.
static HELD: LazyLock<Mutex<HashMap<isize, bool>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// Cloak `hwnd` and hold the cloak across layout show/hide calls. False when the
/// window cannot be cloaked (or is not shown yet): the caller then leaves it as it is.
pub fn hold(hwnd: isize) -> bool {
    if HELD.lock().contains_key(&hwnd) {
        return true;
    }
    // Unit tests drive the engine with made-up handles; never reach the shell for them.
    if cfg!(test) || !super::cloak::available() {
        return false;
    }
    let native = HWND(hwnd as *mut std::ffi::c_void);
    // The shell has no view of an `SW_HIDE`n window to cloak (TYPE_E_ELEMENTNOTFOUND),
    // and the record below would replace the plain hide's own recovery record.
    if !unsafe { IsWindowVisible(native) }.as_bool() {
        return false;
    }
    // Record before cloaking: a wiri that dies in between still uncloaks on restart.
    super::hidden::note_hidden(hwnd, true, true);
    if !super::cloak::cloak(hwnd) {
        super::hidden::forget_cloak(hwnd);
        return false;
    }
    HELD.lock().insert(hwnd, true);
    unsafe {
        // Chromium stops drawing a window that other opaque, uncloaked windows cover
        // completely, as the focused window on the same monitor may. Above them (still
        // under the topmost overview host) nothing covers it: cloaked, it covers nothing.
        let _ = SetWindowPos(
            native,
            HWND_TOP,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_ASYNCWINDOWPOS,
        );
    }
    true
}

/// Called for every layout show/hide: true when `hwnd` is held, after noting the
/// visibility the layout wants for it.
pub fn preserve(hwnd: isize, show: bool) -> bool {
    match HELD.lock().get_mut(&hwnd) {
        Some(wanted) => {
            *wanted = show;
            true
        }
        None => false,
    }
}

/// The visibility the layout last asked for, while `hwnd` is held.
pub fn wanted(hwnd: isize) -> Option<bool> {
    HELD.lock().get(&hwnd).copied()
}

/// Stop holding `hwnd`. With `uncloak` the cloak goes too; without it the cloak is
/// handed to the hide method (`hide-method "cloak"` hiding the window anyway).
pub fn release(hwnd: isize, uncloak: bool) {
    if HELD.lock().remove(&hwnd).is_none() {
        return;
    }
    if uncloak {
        super::cloak::uncloak(hwnd);
        super::hidden::forget_cloak(hwnd);
    }
}
