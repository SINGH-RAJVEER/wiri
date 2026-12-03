//! Invoke Start through the taskbar without injecting a Windows key tap.
use windows::core::w;
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, PostMessageW, SC_TASKLIST, WM_SYSCOMMAND,
};

pub(super) fn toggle() -> Result<(), String> {
    let taskbar = unsafe { FindWindowW(w!("Shell_TrayWnd"), None) }
        .map_err(|error| format!("Could not find the Windows taskbar: {error}"))?;
    unsafe {
        PostMessageW(
            taskbar,
            WM_SYSCOMMAND,
            WPARAM(SC_TASKLIST as usize),
            LPARAM(0),
        )
    }
    .map_err(|error| format!("Could not toggle the Start menu: {error}"))
}
