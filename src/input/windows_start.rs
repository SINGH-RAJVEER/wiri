//! Invoke Start through the taskbar without injecting a Windows key tap.
use windows::core::w;
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, IsWindowVisible, PostMessageW, SC_TASKLIST, WM_SYSCOMMAND,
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

pub(super) fn open() -> Result<(), String> {
    // The Search window can hold foreground focus even while Start is open.
    // Check Start's own window and its DWM visibility instead.
    if let Ok(start) = unsafe { FindWindowW(w!("Windows.UI.Core.CoreWindow"), w!("Start")) } {
        let mut cloaked = 0u32;
        let visible = unsafe {
            IsWindowVisible(start).as_bool()
                && DwmGetWindowAttribute(
                    start,
                    DWMWA_CLOAKED,
                    (&mut cloaked as *mut u32).cast(),
                    size_of::<u32>() as u32,
                )
                .is_ok()
                && cloaked == 0
        };
        if visible {
            return Ok(());
        }
    }
    toggle()
}
