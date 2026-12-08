//! Process-level plumbing: DPI awareness, console Ctrl+C / close handling, and
//! the clean-exit handshake that guarantees app bars are removed and the
//! taskbar restored.

use std::sync::{Condvar, Mutex, OnceLock};
use std::time::Duration;

use windows::core::{w, BOOL};
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows::Win32::System::Console::{
    SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_CLOSE_EVENT, CTRL_C_EVENT, CTRL_LOGOFF_EVENT,
    CTRL_SHUTDOWN_EVENT,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

use crate::appbar;

/// Per-monitor-v2 DPI awareness, before any window or monitor query.  gpui's
/// manifest asks for the same, but a dependency's manifest is not linked into
/// our executable, so we set it at runtime.  "Access denied" means a manifest
/// already set it, which is fine.
pub fn make_dpi_aware() {
    if let Err(e) =
        unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }
    {
        tracing::debug!("SetProcessDpiAwarenessContext: {e}");
    }
}

static QUIT: OnceLock<async_channel::Sender<()>> = OnceLock::new();
static DONE: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());

/// Route Ctrl+C, Ctrl+Break, console close, logoff and shutdown to a clean
/// quit: the handler asks the UI thread to quit, then waits for `main` to
/// finish its cleanup (bars removed, taskbar restored) before returning.
/// Windows kills the process shortly after the handler returns for close,
/// logoff and shutdown, so the wait is what makes cleanup happen at all.
pub fn install_ctrl_handler(quit: async_channel::Sender<()>) {
    let _ = QUIT.set(quit);
    if let Err(e) = unsafe { SetConsoleCtrlHandler(Some(ctrl_handler), true) } {
        tracing::warn!("SetConsoleCtrlHandler: {e}");
    }
}

/// Called by `main` once everything is cleaned up.
pub fn signal_done() {
    let (lock, cvar) = &DONE;
    *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
    cvar.notify_all();
}

unsafe extern "system" fn ctrl_handler(ctrl: u32) -> BOOL {
    match ctrl {
        CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT
        | CTRL_SHUTDOWN_EVENT => {}
        _ => return BOOL(0),
    }
    tracing::info!(ctrl, "console control event: quitting");
    if let Some(quit) = QUIT.get() {
        let _ = quit.try_send(());
    }
    // Close gives us ~5 s before the process is killed; logoff/shutdown more.
    // wiri stops a supervised shell with Ctrl+Break and terminates it after
    // 3 s, so the fallback below must run well inside that.
    let (lock, cvar) = &DONE;
    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let (guard, timeout) = cvar
        .wait_timeout_while(guard, Duration::from_millis(2500), |done| !*done)
        .unwrap_or_else(|e| e.into_inner());
    drop(guard);
    if timeout.timed_out() {
        // The UI thread is stuck; do what can be done from here.  The taskbar
        // guard lives on the stuck thread (and `restore_after_crash` is a
        // no-op while it is alive); its state file makes the next start, or
        // `wiri-shell --restore-taskbar`, bring the taskbar back.
        tracing::warn!("clean quit timed out; removing app bars from the handler");
        appbar::remove_all();
    }
    BOOL(1)
}

/// Held for the life of the process: one wiri-shell per session.
pub struct SingleInstance(#[allow(dead_code)] HANDLE);

// The handle is only kept alive (released by the OS at exit), never used.
unsafe impl Send for SingleInstance {}

/// Claim the session-wide `Local\wiri-shell` mutex.  `None` when another
/// wiri-shell already runs in this session: two would fight over the app bars
/// and the taskbar (e.g. one started by wiri and one by `spawn-at-startup`).
pub fn claim_single_instance() -> Option<SingleInstance> {
    let handle = unsafe { CreateMutexW(None, true, w!("Local\\wiri-shell")) }.ok()?;
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return None;
    }
    Some(SingleInstance(handle))
}
