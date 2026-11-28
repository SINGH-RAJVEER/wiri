//! Open or dismiss the Windows taskbar Search panel.
use crate::backend::BackendHandle;
use windows::core::w;
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowThreadProcessId, PostMessageW, SW_SHOWNORMAL, WM_KEYDOWN,
    WM_KEYUP,
};

pub(super) fn open() -> Result<(), String> {
    let result = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            w!("ms-search://search?query="),
            None,
            None,
            SW_SHOWNORMAL,
        )
    };
    let code = result.0 as isize;
    if code <= 32 {
        Err(format!(
            "Could not open Windows Search (ShellExecute {code})"
        ))
    } else {
        Ok(())
    }
}

pub(super) fn toggle(backend: &BackendHandle) -> Result<(), String> {
    let hwnd = unsafe { GetForegroundWindow() };
    let mut pid = 0;
    if !hwnd.0.is_null() {
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    }
    let is_search = backend.process_name_for_pid(pid).is_some_and(|name| {
        ["SearchHost.exe", "SearchApp.exe", "SearchUI.exe"]
            .iter()
            .any(|search| name.eq_ignore_ascii_case(search))
    });
    if !is_search {
        return open();
    }

    // Target Search itself so the dismissal never sends a global Escape or
    // triggers Wiri's own Escape handling while the Win key is still held.
    let key = WPARAM(VK_ESCAPE.0 as usize);
    let down = LPARAM(0x0001_0001); // scan code 1, repeat count 1
    let up = LPARAM(0xc001_0001u32 as i32 as isize); // released, previously down
    unsafe { PostMessageW(hwnd, WM_KEYDOWN, key, down) }
        .and_then(|_| unsafe { PostMessageW(hwnd, WM_KEYUP, key, up) })
        .map_err(|error| format!("Could not dismiss Windows Search: {error}"))
}
