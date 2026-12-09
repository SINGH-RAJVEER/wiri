//! Invoke Start through the taskbar without injecting a Windows key tap.
//!
//! While wiri-shell claims `launcher` (`shell_keys`), the shell's launcher opens instead: every
//! caller (the `toggle-start-menu` bind, IPC, the four-finger swipe down) comes through here.
use windows::core::w;
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, PostMessageW, SC_TASKLIST, WM_SYSCOMMAND,
};

pub(super) fn toggle() -> Result<(), String> {
    use super::shell_keys::{claimed, emit, Claim, ShellKey};
    if claimed(Claim::Launcher) {
        emit(ShellKey::Launcher);
        return Ok(());
    }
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
