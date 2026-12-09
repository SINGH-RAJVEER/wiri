//! Native plumbing for the windows that are not bars: panels (flyouts), the
//! OSD and the notification pop-ups. gpui creates them as `WindowKind::PopUp` (a tool window); this patches
//! what gpui has no option for, like `appbar` does for bars.
//!
//! - All: `WS_POPUP` with no frame (the subclass answers `WM_NCCALCSIZE`),
//!   `WS_EX_TOOLWINDOW` (no taskbar button, not in Alt+Tab) and topmost.
//! - A panel is activated when shown, so it gets the keyboard and learns when
//!   the user clicks elsewhere (it deactivates).
//! - The OSD never activates (`WS_EX_NOACTIVATE`, `MA_NOACTIVATE`) and is
//!   click-through: `WS_EX_LAYERED | WS_EX_TRANSPARENT` (fully opaque layer)
//!   for other processes' windows, `HTTRANSPARENT` for our own.
//! - Notification pop-ups never activate either, but take clicks.
//!
//! These styles also keep window managers away. wiri skips tool windows,
//! topmost windows and no-activate windows whatever process they belong to
//! (`src/window/mod.rs`, `classify_skip`), so even a wiri that does not know
//! to ignore `wiri-shell.exe` leaves panels and the OSD alone.
//!
//! Re-entrancy (see `appbar`): every call here that moves, shows or activates
//! a window must run outside gpui updates, from a foreground task.
//!
//! Idle cost: nothing; these windows exist only while shown.

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::core::{w, HSTRING};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::Com::{
    CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
};
use windows::Win32::UI::Shell::{
    DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowLongPtrW, GetWindowRect, SetForegroundWindow,
    SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos, ShowWindow, GWL_EXSTYLE,
    GWL_STYLE, HTCLIENT, HTTRANSPARENT, HWND_TOPMOST, LWA_ALPHA, MA_NOACTIVATE, SWP_FRAMECHANGED,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNORMAL,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_MOUSEACTIVATE, WM_NCCALCSIZE, WM_NCDESTROY, WM_NCHITTEST,
    WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_EX_APPWINDOW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
};

use crate::monitors::Rect;

const SUBCLASS_ID: usize = 0x5749_5250; // "WIRP"

/// What a popup window is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Takes the keyboard while open; clickable.
    Panel,
    /// Never activated; clicks go through it.
    Osd,
    /// Never activated, but clickable (notification pop-ups).
    Toast,
}

impl Role {
    fn refdata(self) -> usize {
        match self {
            Role::Panel => 1,
            Role::Osd => 2,
            Role::Toast => 3,
        }
    }

    fn from_refdata(refdata: usize) -> Option<Self> {
        match refdata {
            1 => Some(Role::Panel),
            2 => Some(Role::Osd),
            3 => Some(Role::Toast),
            _ => None,
        }
    }
}

/// A gpui window's Win32 handle.
pub fn hwnd_of(window: &gpui::Window) -> Option<HWND> {
    match HasWindowHandle::window_handle(window).ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(HWND(h.hwnd.get() as *mut _)),
        _ => None,
    }
}

/// A window's rect in physical screen pixels.
pub fn window_rect(hwnd: HWND) -> Option<Rect> {
    let mut rc = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut rc) }.ok()?;
    Some(rc.into())
}

/// Patch styles and hook the window procedure. The window stays hidden.
/// UI thread, outside gpui updates.
pub fn attach(hwnd: HWND, role: Role) -> anyhow::Result<()> {
    unsafe {
        let ex = WINDOW_EX_STYLE(GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32);
        let mut ex = (ex & !WS_EX_APPWINDOW) | WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
        match role {
            Role::Panel => {}
            Role::Osd => ex |= WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT,
            Role::Toast => ex |= WS_EX_NOACTIVATE,
        }
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex.0 as isize);
        if role == Role::Osd {
            // A layered window draws nothing until it has attributes; fully
            // opaque, so the layer only adds click-through.
            SetLayeredWindowAttributes(hwnd, Default::default(), 255, LWA_ALPHA)?;
        }

        let style = WINDOW_STYLE(GetWindowLongPtrW(hwnd, GWL_STYLE) as u32);
        let style = WS_POPUP | WS_CLIPSIBLINGS | WS_CLIPCHILDREN | (style & WS_VISIBLE);
        SetWindowLongPtrW(hwnd, GWL_STYLE, style.0 as isize);

        if !SetWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID, role.refdata()).as_bool() {
            anyhow::bail!("SetWindowSubclass failed for {hwnd:?}");
        }
        // Recompute the frame now that the subclass answers WM_NCCALCSIZE.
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
    Ok(())
}

/// Move a popup to `rect` (physical pixels), topmost, and show it. A panel is
/// then brought to the foreground; returns whether it got there. Windows lets
/// a process take the foreground when it received the last input, which is
/// the case right after a click on a bar. UI thread, outside gpui updates.
pub fn show_at(hwnd: HWND, rect: Rect, role: Role) -> bool {
    unsafe {
        if let Err(e) = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            rect.left,
            rect.top,
            rect.width(),
            rect.height(),
            SWP_SHOWWINDOW | SWP_NOACTIVATE,
        ) {
            tracing::warn!(%e, ?role, "showing a popup failed");
        }
        if role != Role::Panel {
            return false;
        }
        let _ = SetForegroundWindow(hwnd);
        GetForegroundWindow() == hwnd
    }
}

/// Whether `hwnd` (a raw `HWND`) is the foreground window.
pub fn is_foreground(hwnd: isize) -> bool {
    hwnd != 0 && unsafe { GetForegroundWindow() }.0 as isize == hwnd
}

/// Move and resize a shown popup without activating it. UI thread, outside
/// gpui updates.
pub fn move_to(hwnd: HWND, rect: Rect) {
    unsafe {
        if let Err(e) = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            rect.left,
            rect.top,
            rect.width(),
            rect.height(),
            SWP_NOACTIVATE,
        ) {
            tracing::warn!(%e, "moving a popup failed");
        }
    }
}

/// Hide a popup (before it is destroyed). UI thread, outside gpui updates.
pub fn hide(hwnd: HWND) {
    unsafe {
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
}

/// Open a URI (an `ms-settings:` page) with its handler, on a short-lived
/// thread: `ShellExecuteW` may pump messages, which must not happen inside a
/// gpui update, and it wants an apartment-threaded COM thread.
pub fn open_uri(uri: &'static str) {
    let spawned = std::thread::Builder::new()
        .name("open-uri".into())
        .spawn(move || unsafe {
            let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
            let result = ShellExecuteW(
                None,
                w!("open"),
                &HSTRING::from(uri),
                None,
                None,
                SW_SHOWNORMAL,
            );
            // Values above 32 mean success.
            if result.0 as isize <= 32 {
                tracing::warn!(uri, code = result.0 as isize, "ShellExecuteW failed");
            } else {
                tracing::debug!(uri, "opened");
            }
            if com.is_ok() {
                CoUninitialize();
            }
        });
    if let Err(e) = spawned {
        tracing::warn!(uri, "could not start a thread to open it: {e}");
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
    let Some(role) = Role::from_refdata(refdata) else {
        return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    };
    match msg {
        // No non-client area: the client rect is the window rect.
        WM_NCCALCSIZE if wparam.0 != 0 => return LRESULT(0),
        WM_NCHITTEST => {
            let hit = match role {
                Role::Panel | Role::Toast => HTCLIENT as isize,
                Role::Osd => HTTRANSPARENT as isize,
            };
            return LRESULT(hit);
        }
        WM_MOUSEACTIVATE if role != Role::Panel => return LRESULT(MA_NOACTIVATE as isize),
        WM_NCDESTROY => {
            let result = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
            unsafe {
                let _ = RemoveWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID);
            }
            return result;
        }
        _ => {}
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}
