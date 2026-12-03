pub mod accent;
pub mod aumid;
pub mod cbt_hook;
pub mod cloak;
pub mod hidden;
pub mod hooks;
pub mod hotkey_conflicts;
pub mod message_loop;
pub mod osversion;
pub mod overview_hold;
// Lane D: on-demand output identity/config and event-driven monitor refresh.
pub mod output_runtime;
pub mod outputs;
pub mod reconcile;
pub mod taskbar;

use anyhow::{Context, Result};
use parking_lot::RwLock;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

/// How long a self-applied entry is considered "recent" (suppresses the hook).
const SELF_APPLIED_RECENT_MS: u128 = 250;
/// Stale entries are pruned when older than this (prevents unbounded growth).
const SELF_APPLIED_PRUNE_MS: u128 = 1000;
/// Allow Windows to finish repositioning applications and the taskbar after a display change.
const DISPLAY_CHANGE_QUIET_PERIOD: Duration = Duration::from_millis(500);
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, MonitorFromWindow, HDC, MONITORINFO, MONITORINFOEXW,
    MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::Graphics::Gdi::{RedrawWindow, RDW_ALLCHILDREN, RDW_INVALIDATE};
#[cfg_attr(test, allow(unused_imports))]
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetForegroundWindow, GetWindowRect, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, MoveWindow, PostMessageW,
    SetForegroundWindow, SetWindowPos, ShowWindow, ShowWindowAsync, SwitchToThisWindow, HWND_TOP,
    SET_WINDOW_POS_FLAGS, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOCOPYBITS, SWP_NOMOVE,
    SWP_NOSIZE, SWP_NOZORDER, SW_HIDE, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, SW_SHOWNA, WM_CLOSE,
};

/// Identifies wiri's activation nudge so it cannot count as application input.
pub(crate) const ACTIVATION_INPUT_TAG: usize = 0x5749_5249;

// Keep native activation attempts separate from their completion boundary so
// the event ordering can be exercised without activating a real HWND.
fn activation_with_completion(hwnd: isize, attempt: impl FnOnce() -> Result<()>) -> Result<()> {
    attempt()?;
    crate::input::focus::activation_completed(hwnd);
    Ok(())
}

#[cfg(test)]
pub(crate) mod activation_attempt_test_support {
    use std::cell::RefCell;

    thread_local! {
        static ATTEMPTS: RefCell<Option<Vec<isize>>> = const { RefCell::new(None) };
        static NATIVE: RefCell<Option<NativeSim>> = const { RefCell::new(None) };
    }

    /// What a simulated native foreground does with an activation request that is not
    /// already satisfied (a request for the window that already is foreground never
    /// reaches this: the real `activate_window_native` returns at its first check).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Activation {
        /// Windows refuses (the foreground lock): the foreground does not change.
        Refuse,
        /// Windows accepts and the foreground changes, but never raises
        /// EVENT_SYSTEM_FOREGROUND (the aa6c884 h15 evidence).
        SwitchWithoutNotice,
        /// Windows accepts the request but the foreground has not changed yet.
        AcceptDeferred,
    }

    struct NativeSim {
        foreground: isize,
        activation: Activation,
        attempts: Vec<isize>,
    }

    /// Run `run` against a simulated native foreground window. Returns the activation
    /// attempts the backend made (never one for the window that already was foreground).
    pub(crate) fn with_native_foreground<T>(
        foreground: isize,
        activation: Activation,
        run: impl FnOnce() -> T,
    ) -> (T, Vec<isize>) {
        struct Restore(Option<NativeSim>);
        impl Drop for Restore {
            fn drop(&mut self) {
                NATIVE.with(|sim| *sim.borrow_mut() = self.0.take());
            }
        }

        let _restore = Restore(NATIVE.with(|sim| {
            sim.replace(Some(NativeSim {
                foreground,
                activation,
                attempts: Vec::new(),
            }))
        }));
        let result = run();
        let attempts = NATIVE.with(|sim| {
            sim.borrow_mut()
                .as_mut()
                .map(|sim| std::mem::take(&mut sim.attempts))
                .unwrap_or_default()
        });
        (result, attempts)
    }

    /// The simulated foreground window, when a simulation is installed.
    pub(super) fn native_foreground() -> Option<isize> {
        NATIVE.with(|sim| sim.borrow().as_ref().map(|sim| sim.foreground))
    }

    /// The simulation's answer to an activation request, or None without a simulation.
    pub(super) fn native_activation(hwnd: isize) -> Option<bool> {
        NATIVE.with(|sim| {
            let mut sim = sim.borrow_mut();
            let sim = sim.as_mut()?;
            if sim.foreground == hwnd {
                return Some(true);
            }
            sim.attempts.push(hwnd);
            match sim.activation {
                Activation::Refuse => Some(false),
                Activation::SwitchWithoutNotice => {
                    sim.foreground = hwnd;
                    Some(true)
                }
                Activation::AcceptDeferred => Some(true),
            }
        })
    }

    /// Observe real backend activation dispatch without activating fabricated HWNDs.
    /// Refusals also ensure callers cannot rely on a successful foreground event.
    pub(crate) fn with_refused_activation_attempts<T>(run: impl FnOnce() -> T) -> (T, Vec<isize>) {
        struct Restore(Option<Vec<isize>>);
        impl Drop for Restore {
            fn drop(&mut self) {
                ATTEMPTS.with(|attempts| *attempts.borrow_mut() = self.0.take());
            }
        }

        let _restore = Restore(ATTEMPTS.with(|attempts| attempts.replace(Some(Vec::new()))));
        let result = run();
        let attempts = ATTEMPTS.with(|attempts| attempts.borrow_mut().take().unwrap());
        (result, attempts)
    }

    pub(super) fn record_refusal(hwnd: isize) -> bool {
        ATTEMPTS.with(|attempts| {
            let mut attempts = attempts.borrow_mut();
            let Some(attempts) = attempts.as_mut() else {
                return false;
            };
            attempts.push(hwnd);
            true
        })
    }
}

#[cfg(test)]
mod activation_completion_tests {
    use super::*;
    use crate::input::focus::activation_test_support::{
        after_early_foreground, fail_next_post_after_delivery_with_foreground,
        fail_next_post_with_foreground, foreground_wake_pending,
    };

    #[test]
    fn activation_success_rechecks_pending_warp_without_another_native_event() {
        let (result, wakes) =
            after_early_foreground(20, || activation_with_completion(20, || Ok(())));
        assert!(result.is_ok());
        assert_eq!(
            wakes,
            vec![20],
            "successful activation must wake pending warp revalidation"
        );
    }

    #[test]
    fn failed_activation_does_not_publish_a_warp_completion() {
        let (result, wakes) = after_early_foreground(20, || {
            activation_with_completion(20, || Err(anyhow::anyhow!("activation refused")))
        });
        assert!(result.is_err());
        assert!(wakes.is_empty());
    }

    #[test]
    fn activation_completion_does_not_replace_a_newer_foreground_request() {
        let (result, wakes) =
            after_early_foreground(30, || activation_with_completion(20, || Ok(())));
        assert!(result.is_ok());
        assert!(wakes.is_empty());
    }

    #[test]
    fn activation_completion_coalesces_duplicate_successes() {
        let (result, wakes) = after_early_foreground(20, || {
            activation_with_completion(20, || Ok(()))?;
            activation_with_completion(20, || Ok(()))
        });
        assert!(result.is_ok());
        assert_eq!(wakes, vec![20]);
    }

    #[test]
    fn activation_post_failure_preserves_an_interleaved_new_foreground_wake() {
        let (result, wakes) = after_early_foreground(20, || {
            // While this completion's post is in flight, the live owner thread
            // receives a newer foreground event and coalesces its notification.
            fail_next_post_with_foreground(30);
            activation_with_completion(20, || Ok(()))
        });
        assert!(result.is_ok());
        assert_eq!(
            wakes,
            vec![30],
            "a failed older post must not lose the newer foreground wake"
        );
    }

    #[test]
    fn activation_post_failure_allows_a_later_completion_to_publish() {
        let (result, wakes) = after_early_foreground(20, || {
            fail_next_post_with_foreground(0);
            activation_with_completion(20, || Ok(()))?;
            activation_with_completion(20, || Ok(()))
        });
        assert!(result.is_ok());
        assert_eq!(wakes, vec![20]);
    }

    #[test]
    fn activation_post_failure_does_not_clear_a_newer_successfully_queued_wake() {
        let ((result, pending), wakes) = after_early_foreground(20, || {
            fail_next_post_after_delivery_with_foreground(30);
            let result = activation_with_completion(20, || Ok(()));
            (result, foreground_wake_pending())
        });
        assert!(result.is_ok());
        assert_eq!(wakes, vec![30]);
        assert!(
            pending,
            "the newer queued notification must remain consumable"
        );
    }
}

/// Application tracking bounds in visible physical pixels; zero is unconstrained.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NativeBounds {
    pub min_width: u32,
    pub min_height: u32,
    pub max_width: u32,
    pub max_height: u32,
}

/// The native identity and conversion inputs sampled without an engine lock.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NativeBoundsContext {
    pub dpi: u32,
    pub style: isize,
    pub ex_style: isize,
    pub monitor: isize,
    pub process_id: u32,
    pub thread_id: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeBoundsSample {
    pub bounds: NativeBounds,
    pub context: NativeBoundsContext,
}

/// Inject a harmless key press (F24, which no keyboard has and nothing binds).
///
/// Windows grants the right to call `SetForegroundWindow` to the process that
/// injected the most recent input, so a synthetic key event lifts the
/// foreground lock for the activation request that follows.  F24 is used
/// instead of the classic Alt tap because a lone Alt press activates the menu
/// bar of the window that receives it (and would trip the double-Alt detector).
fn nudge_foreground_lock() {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        keybd_event, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP,
    };
    const VK_F24: u8 = 0x87;
    unsafe {
        keybd_event(VK_F24, 0, KEYBD_EVENT_FLAGS(0), ACTIVATION_INPUT_TAG);
        keybd_event(VK_F24, 0, KEYEVENTF_KEYUP, ACTIVATION_INPUT_TAG);
    }
}

/// How long `SwitchToThisWindow`, the last activation step, gets to take effect before the
/// request counts as refused (the former fixed sleep).
const SWITCH_SETTLE_DEADLINE: std::time::Duration = std::time::Duration::from_millis(40);
/// How often the foreground window is read again while that step settles.
const SWITCH_SETTLE_POLL: std::time::Duration = std::time::Duration::from_millis(1);

/// Wait until `is_foreground` reports the requested switch, for at most `deadline` by
/// `elapsed`, reading it every `poll`. The first read is immediate and one more always
/// follows the deadline, so a refused switch is judged exactly when the old fixed sleep
/// judged it, while an accepted one returns as soon as it is visible: the caller holds the
/// engine lock for this whole wait.
fn await_foreground_switch(
    deadline: std::time::Duration,
    poll: std::time::Duration,
    mut is_foreground: impl FnMut() -> bool,
    mut elapsed: impl FnMut() -> std::time::Duration,
    mut sleep: impl FnMut(std::time::Duration),
) -> bool {
    loop {
        if is_foreground() {
            return true;
        }
        let spent = elapsed();
        if spent >= deadline {
            return false;
        }
        sleep(poll.min(deadline - spent));
    }
}

#[cfg(test)]
mod switch_settle_tests {
    use super::await_foreground_switch;
    use std::cell::Cell;
    use std::time::Duration;

    /// Runs the wait against a fake clock; returns (observed, reads, time slept).
    fn run(deadline_ms: u64, poll_ms: u64, switch_at_ms: Option<u64>) -> (bool, u32, Duration) {
        let now = Cell::new(Duration::ZERO);
        let reads = Cell::new(0);
        let observed = await_foreground_switch(
            Duration::from_millis(deadline_ms),
            Duration::from_millis(poll_ms),
            || {
                reads.set(reads.get() + 1);
                switch_at_ms.is_some_and(|at| now.get() >= Duration::from_millis(at))
            },
            || now.get(),
            |step| now.set(now.get() + step),
        );
        (observed, reads.get(), now.get())
    }

    #[test]
    fn an_immediate_switch_does_not_wait() {
        assert_eq!(run(40, 1, Some(0)), (true, 1, Duration::ZERO));
    }

    #[test]
    fn an_accepted_switch_returns_at_the_first_read_that_sees_it() {
        let (observed, reads, slept) = run(40, 1, Some(7));
        assert!(observed);
        assert_eq!(slept, Duration::from_millis(7));
        assert_eq!(reads, 8);
    }

    #[test]
    fn a_refused_switch_waits_exactly_the_deadline_and_reads_once_after_it() {
        let (observed, reads, slept) = run(40, 1, None);
        assert!(!observed);
        assert_eq!(
            slept,
            Duration::from_millis(40),
            "never sleeps past the deadline"
        );
        assert_eq!(
            reads, 41,
            "the last read happens at the deadline, like the old sleep"
        );
    }

    #[test]
    fn a_switch_that_lands_at_the_deadline_still_counts() {
        assert_eq!(run(40, 1, Some(40)), (true, 41, Duration::from_millis(40)));
    }

    #[test]
    fn a_coarse_poll_is_clipped_to_the_deadline() {
        let (observed, _, slept) = run(40, 15, None);
        assert!(!observed);
        assert_eq!(slept, Duration::from_millis(40));
    }
}

/// Ask a window to repaint after a tile move. Fixes apps (Cascadia/Windows
/// Terminal, Edge, some Electron) that show a black client area after
/// SetWindowPos because they don't process WM_SIZE eagerly.
///
/// Only *invalidates*: `RDW_UPDATENOW` would send WM_PAINT synchronously to the
/// other process, and a slow or hung application then froze wiri while it held
/// the engine lock - which is also what froze the IPC server for minutes.
fn request_redraw(hwnd: HWND) {
    unsafe {
        let _ = RedrawWindow(hwnd, None, None, RDW_INVALIDATE | RDW_ALLCHILDREN);
    }
}

use crate::utils::{OutputId, Rect};
pub use hooks::WinEventHook;
pub use message_loop::MessageLoop;

/// Spec-aligned alias for the concrete Win32 backend.
/// New code should prefer this name; existing call-sites continue to use
/// `Backend` for now.
pub type WindowsBackend = Backend;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WindowState {
    Normal,
    Minimized,
    Maximized,
    Fullscreen,
}

/// Native occurrence time of a foreground WinEvent, not its eventual handling time.
/// `sequence` orders distinct notifications within the same millisecond. Only the
/// existing foreground hook produces these stamps; action requests are not observations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForegroundStamp {
    pub uptime_ms: u64,
    pub sequence: u64,
}

impl ForegroundStamp {
    /// Extend WinEvent's wrapping 32-bit tick count using uptime at capture. A
    /// notification must be less than one complete tick-count rollover old
    /// (about 49.7 days); the native API cannot disambiguate older notifications.
    pub(crate) fn from_win_event(timestamp: u32, captured_uptime_ms: u64, sequence: u64) -> Self {
        let age_ms = (captured_uptime_ms as u32).wrapping_sub(timestamp);
        Self {
            uptime_ms: captured_uptime_ms.saturating_sub(u64::from(age_ms)),
            sequence,
        }
    }
}

#[derive(Debug, Clone)]
pub enum BackendEvent {
    /// Hardware switch transition, dispatched to configured actions by the parent.
    /// Initial samples and duplicate states are suppressed by the switch reducer.
    SwitchEvent(crate::hooks::switch_events::SwitchEvent),
    WindowCreated {
        hwnd: isize,
    },
    WindowDestroyed {
        hwnd: isize,
    },
    WindowMoved {
        hwnd: isize,
        rect: Rect,
    },
    WindowResized {
        hwnd: isize,
        rect: Rect,
    },
    /// A Wiri-issued resize needs a follow-up once the asynchronous placement settles.
    WindowPlacementPending,
    WindowShown {
        hwnd: isize,
    },
    /// A visible window grew large enough to be considered for admission.
    WindowSizeReady {
        hwnd: isize,
    },
    WindowHidden {
        hwnd: isize,
    },
    DisplaysChanged,
    ForegroundChanged {
        hwnd: isize,
        stamp: ForegroundStamp,
    },
    /// Actual native z-order changed (often reported on the desktop client).
    ZOrderChanged,
    WindowTitleChanged {
        hwnd: isize,
    },
    /// A window the engine tracks became (or stopped being) natively maximized, or as big
    /// as its monitor, on its own (not through wiri): an application going fullscreen (a
    /// video player, F11 in a browser) or its title bar's maximize button.
    WindowSizeClassChanged {
        hwnd: isize,
        zoomed: bool,
        covers_monitor: bool,
    },
    // CBT Hook events (fire BEFORE window operations)
    CbtCreateWindow {
        hwnd: isize,
    },
    CbtDestroyWindow {
        hwnd: isize,
    },
    CbtActivate {
        hwnd: isize,
    },
    CbtMoveSize {
        hwnd: isize,
    },
    CbtSetFocus {
        hwnd: isize,
    },
    /// Fires when the user starts a manual move/resize via window chrome.
    WindowMoveResizeStart {
        hwnd: isize,
    },
    /// Fires when the user finishes a manual move/resize via window chrome.
    WindowMoveResizeEnd {
        hwnd: isize,
    },
    /// Fires when a window enters the urgent / attention-demanding state.
    /// Sourced from EVENT_SYSTEM_ALERT (FlashWindow / FlashWindowEx) and
    /// EVENT_OBJECT_STATECHANGE (accessibility alert state).  `urgent: true`
    /// means "now flashing"; callers should highlight the window in the
    /// taskbar / border.  `urgent: false` is emitted when the engine focuses
    /// the window (i.e. the user has acknowledged it).
    WindowUrgent {
        hwnd: isize,
        urgent: bool,
    },
    /// Fired on EVENT_SYSTEM_FOREGROUND for a window that was previously
    /// in the urgent set — signals that the urgent state was implicitly
    /// cleared by the user switching to that window.
    WindowUrgentCleared {
        hwnd: isize,
    },
    /// EVENT_SYSTEM_MINIMIZESTART: the window is about to be minimized.
    WindowMinimized {
        hwnd: isize,
    },
    /// EVENT_SYSTEM_MINIMIZEEND: the window is about to be restored.
    WindowRestored {
        hwnd: isize,
    },
}

#[derive(Debug, Clone)]
pub struct WindowInfo {
    pub hwnd: isize,
    pub title: String,
    pub class_name: String,
    pub process_id: u32,
    pub bounds: Rect,
    pub state: WindowState,
    pub is_visible: bool,
}

impl WindowInfo {
    pub fn new(hwnd: HWND) -> Self {
        let mut title = [0u16; 512];
        let mut class_name = [0u16; 256];
        let title_len = unsafe { GetWindowTextW(hwnd, &mut title) };
        let class_len = unsafe { GetClassNameW(hwnd, &mut class_name) };
        let mut process_id = 0u32;
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut process_id));
        }
        let bounds = crate::window::get_window_bounds(hwnd).unwrap_or_default();
        Self {
            hwnd: hwnd.0 as isize,
            title: String::from_utf16_lossy(&title[..title_len as usize]),
            class_name: String::from_utf16_lossy(&class_name[..class_len as usize]),
            process_id,
            bounds,
            state: WindowState::Normal,
            is_visible: unsafe { IsWindowVisible(hwnd).as_bool() },
        }
    }

    /// Titles and shell classes considered by both admission and placement preview.
    pub fn has_tileable_identity(&self) -> bool {
        if self.title.trim().is_empty() {
            return false;
        }
        // Skip known shell/system window classes.
        //
        // ApplicationFrameWindow is deliberately NOT in this list — in Win 11
        // most modern apps (including File Explorer itself) run inside that
        // wrapper, and skipping it makes wiri unable to tile any of them.  The
        // inner Windows.UI.Core.CoreWindow is still skipped below (correct
        // granularity — ApplicationFrameWindow is the OUTER top-level we want).
        const SKIP_CLASSES: &[&str] = &[
            "Shell_TrayWnd",                               // Taskbar
            "Shell_SecondaryTrayWnd",                      // Secondary taskbar
            "Progman",                                     // Desktop
            "WorkerW",                                     // Desktop worker
            "Windows.UI.Core.CoreWindow", // UWP shell (inner child of ApplicationFrameWindow)
            "DV2ControlHost",             // Start menu
            "NotifyIconOverflowWindow",   // Tray overflow
            "ToolbarWindow32",            // Toolbars
            "TaskManagerWindow",          // Task manager
            "SysListView32",              // List views (desktop icons)
            "DesktopUserPicture",         // Lock screen
            "InputIndicator",             // Input indicator
            "Microsoft.UI.Content.DesktopChildSiteBridge", // WinUI
            "WireGuard UI - Manage Tunnels", // WireGuard (stubborn, refuses SetWindowPos)
        ];
        !SKIP_CLASSES
            .iter()
            .any(|class| self.class_name.contains(class))
    }

    pub fn hwnd(&self) -> HWND {
        HWND(self.hwnd as *mut std::ffi::c_void)
    }

    pub fn refresh_bounds(&mut self) {
        self.bounds = live_window_bounds(self.hwnd());
    }

    pub fn get_dwm_bounds(&self) -> Option<Rect> {
        get_dwm_window_bounds(self.hwnd())
    }
}

/// The window's visible bounds now: DWM's extended frame, else `GetWindowRect` (an empty
/// rectangle when both fail). The native rectangle is read only when DWM has no answer.
pub(crate) fn live_window_bounds(hwnd: HWND) -> Rect {
    get_dwm_window_bounds(hwnd)
        .or_else(|| crate::window::get_window_bounds(hwnd))
        .unwrap_or_default()
}

pub(crate) fn get_dwm_window_bounds(hwnd: HWND) -> Option<Rect> {
    let mut rect = RECT::default();
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut rect as *mut RECT).cast(),
            std::mem::size_of::<RECT>() as u32,
        )
    }
    .ok()?;
    Some(Rect::new(
        rect.left,
        rect.top,
        (rect.right - rect.left) as u32,
        (rect.bottom - rect.top) as u32,
    ))
}

/// `String::from_utf16_lossy(device) == name`, decoded in place instead of allocated.
fn device_name_is(name: &str, device: &[u16]) -> bool {
    char::decode_utf16(device.iter().copied())
        .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
        .eq(name.chars())
}

fn should_cache_window_info(info: &WindowInfo) -> bool {
    !info.class_name.is_empty()
        && !info.class_name.starts_with("Shell_")
        && info.class_name != "Progman"
        && info.class_name != "WorkerW"
}

#[derive(Debug, Clone)]
pub struct MonitorInfo {
    pub id: OutputId,
    pub name: String,
    pub bounds: Rect,
    pub work_area: Rect,
    pub is_primary: bool,
    /// DPI scaling factor (1.0 = 96 DPI, 1.5 = 144 DPI, 2.0 = 192 DPI)
    pub scale_factor: f64,
}

impl MonitorInfo {
    pub fn from_hmonitor(hmonitor: windows::Win32::Graphics::Gdi::HMONITOR) -> Option<Self> {
        unsafe {
            let mut info: MONITORINFOEXW = std::mem::zeroed();
            info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;

            // GetMonitorInfoW takes MONITORINFO but MONITORINFOEXW is binary-compatible
            let info_ptr = &mut info as *mut MONITORINFOEXW as *mut MONITORINFO;
            if GetMonitorInfoW(hmonitor, info_ptr).as_bool() {
                let device_name = String::from_utf16_lossy(
                    &info.szDevice[..info
                        .szDevice
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(info.szDevice.len())],
                );
                let id = OutputId::from_name(&device_name);
                let bounds = Rect::new(
                    info.monitorInfo.rcMonitor.left,
                    info.monitorInfo.rcMonitor.top,
                    (info.monitorInfo.rcMonitor.right - info.monitorInfo.rcMonitor.left) as u32,
                    (info.monitorInfo.rcMonitor.bottom - info.monitorInfo.rcMonitor.top) as u32,
                );
                let work_area = Rect::new(
                    info.monitorInfo.rcWork.left,
                    info.monitorInfo.rcWork.top,
                    (info.monitorInfo.rcWork.right - info.monitorInfo.rcWork.left) as u32,
                    (info.monitorInfo.rcWork.bottom - info.monitorInfo.rcWork.top) as u32,
                );
                // MONITORINFOF_PRIMARY = 1
                let is_primary = (info.monitorInfo.dwFlags & 1) != 0;

                // Get DPI scaling for this monitor
                let scale_factor = {
                    let mut dpi_x: u32 = 96;
                    let mut dpi_y: u32 = 96;
                    let hr = windows::Win32::UI::HiDpi::GetDpiForMonitor(
                        hmonitor,
                        windows::Win32::UI::HiDpi::MDT_EFFECTIVE_DPI,
                        &mut dpi_x,
                        &mut dpi_y,
                    );
                    if hr.is_ok() {
                        dpi_x as f64 / 96.0
                    } else {
                        1.0
                    }
                };

                Some(Self {
                    id,
                    name: device_name,
                    bounds,
                    work_area,
                    is_primary,
                    scale_factor,
                })
            } else {
                None
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderResult {
    Submitted,
    NoDamage,
    Skipped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WindowPlacement {
    visible: Rect,
    frame: Rect,
}

#[derive(Debug)]
pub struct Backend {
    windows: Arc<RwLock<HashMap<isize, WindowInfo>>>,
    monitors: Arc<RwLock<HashMap<OutputId, MonitorInfo>>>,
    event_tx: mpsc::UnboundedSender<BackendEvent>,
    event_rx: RwLock<Option<mpsc::UnboundedReceiver<BackendEvent>>>,
    running: Arc<parking_lot::Mutex<bool>>,
    display_change_deadline: Arc<parking_lot::Mutex<Option<Instant>>>,
    #[allow(dead_code)]
    winevent_hook: Option<WinEventHook>,
    #[allow(dead_code)]
    cbt_hook: Option<cbt_hook::CbtHook>,
    /// Tracks HWNDs whose position we just set ourselves so that the
    /// EVENT_OBJECT_LOCATIONCHANGE hook can skip the self-triggered event.
    self_applied: Arc<RwLock<HashMap<isize, std::time::Instant>>>,
    placements: Arc<RwLock<HashMap<isize, WindowPlacement>>>,
}

impl Backend {
    pub fn new() -> Result<Self> {
        let (event_tx, event_rx) = mpsc::unbounded_channel();

        let backend = Self {
            windows: Arc::new(RwLock::new(HashMap::new())),
            monitors: Arc::new(RwLock::new(HashMap::new())),
            event_tx: event_tx.clone(),
            event_rx: RwLock::new(Some(event_rx)),
            running: Arc::new(parking_lot::Mutex::new(false)),
            display_change_deadline: Arc::new(parking_lot::Mutex::new(None)),
            winevent_hook: None,
            cbt_hook: None,
            self_applied: Arc::new(RwLock::new(HashMap::new())),
            placements: Arc::new(RwLock::new(HashMap::new())),
        };

        // Enumerate existing monitors
        let monitors_clone = backend.monitors.clone();
        backend.enumerate_monitors(monitors_clone)?;

        // Enumerate existing windows
        let windows_clone = backend.windows.clone();
        backend.enumerate_windows(windows_clone)?;

        let handle = backend.handle();
        hooks::set_backend(handle.clone());

        // Setup WinEventHook for AFTER events
        let hook = WinEventHook::new(handle.clone())?;
        hook.run();

        // Setup CBT hook for BEFORE events (optional - don't fail if it doesn't work)
        let cbt = match cbt_hook::CbtHook::new(handle.clone()) {
            Ok(cbt_hook) => {
                if cbt_hook.is_active() {
                    info!("CBT hook active - can intercept window creation before display");
                } else {
                    info!("CBT hook not available - using WinEventHook only");
                }
                Some(cbt_hook)
            }
            Err(e) => {
                info!("CBT hook not available: {} - using WinEventHook only", e);
                None
            }
        };

        let mut result = backend;
        result.winevent_hook = Some(hook);
        result.cbt_hook = cbt;

        Ok(result)
    }

    fn enumerate_monitors(
        &self,
        monitors: Arc<RwLock<HashMap<OutputId, MonitorInfo>>>,
    ) -> Result<()> {
        unsafe {
            let ok = EnumDisplayMonitors(
                HDC::default(),
                None,
                Some(Self::monitor_enum_callback),
                LPARAM(&*monitors as *const _ as isize),
            );
            if !ok.as_bool() {
                warn!("EnumDisplayMonitors failed");
            }
        }
        info!("Enumerated {} monitors", monitors.read().len());
        Ok(())
    }

    unsafe extern "system" fn monitor_enum_callback(
        hmonitor: windows::Win32::Graphics::Gdi::HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        let monitors = &*(lparam.0 as *const RwLock<HashMap<OutputId, MonitorInfo>>);

        if let Some(info) = MonitorInfo::from_hmonitor(hmonitor) {
            monitors.write().insert(info.id, info);
        }

        BOOL(1) // Continue enumeration
    }

    fn enumerate_windows(&self, windows: Arc<RwLock<HashMap<isize, WindowInfo>>>) -> Result<()> {
        unsafe {
            EnumWindows(
                Some(Self::window_enum_callback),
                LPARAM(&*windows as *const _ as isize),
            )
            .context("EnumWindows failed")?;
        }
        info!("Enumerated {} windows", windows.read().len());
        Ok(())
    }

    unsafe extern "system" fn window_enum_callback(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let windows = &*(lparam.0 as *const RwLock<HashMap<isize, WindowInfo>>);

        // Only include visible windows
        if IsWindowVisible(hwnd).as_bool() {
            let info = WindowInfo::new(hwnd);
            // Skip tool windows and other special windows
            if should_cache_window_info(&info) {
                windows.write().insert(info.hwnd, info);
            }
        }

        BOOL(1) // Continue enumeration
    }

    pub fn handle(&self) -> BackendHandle {
        BackendHandle {
            event_tx: self.event_tx.clone(),
            windows: self.windows.clone(),
            monitors: self.monitors.clone(),
            running: self.running.clone(),
            display_change_deadline: self.display_change_deadline.clone(),
            self_applied: self.self_applied.clone(),
            placements: self.placements.clone(),
        }
    }

    pub fn take_event_rx(&mut self) -> tokio::sync::mpsc::UnboundedReceiver<BackendEvent> {
        self.event_rx
            .write()
            .take()
            .expect("event_rx already taken")
    }

    /// Run the backend message loop. This blocks until the message loop exits.
    /// Event processing is done externally via take_event_rx().
    pub async fn run(&mut self) -> Result<()> {
        {
            let mut running = self.running.lock();
            *running = true;
        }
        info!("Backend message loop started");
        MessageLoop::new()?.run().await
    }
}

#[derive(Debug, Clone)]
pub struct BackendHandle {
    event_tx: mpsc::UnboundedSender<BackendEvent>,
    windows: Arc<RwLock<HashMap<isize, WindowInfo>>>,
    monitors: Arc<RwLock<HashMap<OutputId, MonitorInfo>>>,
    running: Arc<parking_lot::Mutex<bool>>,
    display_change_deadline: Arc<parking_lot::Mutex<Option<Instant>>>,
    /// Self-applied position tracker: hwnd → time of last wiri-issued SetWindowPos.
    /// Shared with the WinEvent hook thread to suppress spurious LOCATIONCHANGE events.
    self_applied: Arc<RwLock<HashMap<isize, std::time::Instant>>>,
    placements: Arc<RwLock<HashMap<isize, WindowPlacement>>>,
}

impl BackendHandle {
    pub fn is_running(&self) -> bool {
        *self.running.lock()
    }

    /// Create a no-op BackendHandle for testing purposes
    #[cfg(test)]
    pub fn default_for_test() -> Self {
        let (event_tx, _) = tokio::sync::mpsc::unbounded_channel();
        Self {
            event_tx,
            windows: Arc::new(RwLock::new(HashMap::new())),
            monitors: Arc::new(RwLock::new(HashMap::new())),
            running: Arc::new(parking_lot::Mutex::new(false)),
            display_change_deadline: Arc::new(parking_lot::Mutex::new(None)),
            self_applied: Arc::new(RwLock::new(HashMap::new())),
            placements: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub fn get_windows(&self) -> Vec<WindowInfo> {
        self.windows.read().values().cloned().collect()
    }

    pub fn get_window(&self, hwnd: isize) -> Option<WindowInfo> {
        self.windows.read().get(&hwnd).cloned()
    }

    /// Whether `hwnd` is in the window cache. Unlike [`Self::get_window`] this copies
    /// nothing (no title or class string), so per-event hook filters can afford it.
    pub fn has_window(&self, hwnd: isize) -> bool {
        self.windows.read().contains_key(&hwnd)
    }

    /// The cached bounds of `hwnd`, without copying the rest of its cached information.
    pub fn window_bounds(&self, hwnd: isize) -> Option<Rect> {
        self.windows.read().get(&hwnd).map(|info| info.bounds)
    }

    /// Update the cached bounds of `hwnd` in place. False when it is not cached: a window
    /// that left the cache is not put back by a late location notice.
    pub(crate) fn set_window_bounds(&self, hwnd: isize, bounds: Rect) -> bool {
        match self.windows.write().get_mut(&hwnd) {
            Some(info) => {
                info.bounds = bounds;
                true
            }
            None => false,
        }
    }

    /// Update the cached visibility of `hwnd` in place. False when it is not cached.
    pub(crate) fn set_window_visible(&self, hwnd: isize, visible: bool) -> bool {
        match self.windows.write().get_mut(&hwnd) {
            Some(info) => {
                info.is_visible = visible;
                true
            }
            None => false,
        }
    }

    /// Refresh the backend cache from currently visible top-level windows and
    /// return the visible snapshot. Hidden valid HWNDs remain cached so wiri can
    /// keep tracking windows it hid on inactive workspaces.
    pub fn refresh_visible_windows(&self) -> Vec<WindowInfo> {
        // EnumWindows runs the callback synchronously on this thread: a plain vector is
        // enough, and the snapshot is returned as collected instead of copied once more.
        let mut visible_windows = Vec::<WindowInfo>::new();
        let result = unsafe {
            EnumWindows(
                Some(Self::visible_window_enum_callback),
                LPARAM(&mut visible_windows as *mut Vec<WindowInfo> as isize),
            )
        };
        if let Err(e) = result {
            warn!("EnumWindows refresh failed: {:?}", e);
        }

        let mut cached = self.windows.write();
        cached.retain(|hwnd, _| {
            let hwnd_win = HWND(*hwnd as *mut std::ffi::c_void);
            unsafe { IsWindow(hwnd_win).as_bool() }
        });
        for info in &visible_windows {
            cached.insert(info.hwnd, info.clone());
        }

        visible_windows
    }

    unsafe extern "system" fn visible_window_enum_callback(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `refresh_visible_windows` passes a live, exclusively borrowed vector and
        // EnumWindows calls back synchronously before it returns.
        let visible = &mut *(lparam.0 as *mut Vec<WindowInfo>);

        if IsWindowVisible(hwnd).as_bool() {
            let info = WindowInfo::new(hwnd);
            if should_cache_window_info(&info) {
                visible.push(info);
            }
        }

        BOOL(1)
    }

    pub fn get_monitors(&self) -> Vec<MonitorInfo> {
        self.monitors.read().values().cloned().collect()
    }

    pub fn get_monitor(&self, id: OutputId) -> Option<MonitorInfo> {
        self.monitors.read().get(&id).cloned()
    }

    pub fn get_primary_monitor(&self) -> Option<MonitorInfo> {
        self.monitors
            .read()
            .values()
            .find(|m| m.is_primary)
            .cloned()
    }

    pub fn set_window_position(
        &self,
        hwnd: isize,
        rect: Rect,
        flags: SET_WINDOW_POS_FLAGS,
    ) -> Result<()> {
        self.set_window_position_with_move_preference(hwnd, rect, flags, false)
    }

    fn set_window_position_with_move_preference(
        &self,
        hwnd: isize,
        rect: Rect,
        flags: SET_WINDOW_POS_FLAGS,
        prefer_move_only: bool,
    ) -> Result<()> {
        let hwnd_win = HWND(hwnd as *mut std::ffi::c_void);
        // Compensate for the invisible DWM shadow margin so the *visible*
        // window edges land at `rect`, not the frame edges (which include the
        // ~11 px shadow on Windows 10/11).  Without this, configured inner
        // gaps between tiles get eaten by overlapping shadows.
        let frame = expand_for_shadow_margin(hwnd_win, rect);
        self.place_window_frame(hwnd, frame, flags, prefer_move_only)?;
        let previous = self.placements.write().insert(
            hwnd,
            WindowPlacement {
                visible: rect,
                frame,
            },
        );
        if previous.map(|p| p.frame.size) != Some(frame.size) {
            self.send_event(BackendEvent::WindowPlacementPending);
        }
        Ok(())
    }

    /// Refresh compensation after an async placement. A correction is warranted
    /// only when the app accepted the exact native frame Wiri submitted.
    pub(crate) fn placement_needs_frame_correction(&self, hwnd: isize, target: Rect) -> bool {
        if self.is_self_applied_recent(hwnd) {
            return false;
        }
        self.refresh_placement_frame(hwnd, target, || {
            fresh_window_frame(HWND(hwnd as *mut std::ffi::c_void))
        })
    }

    fn refresh_placement_frame(
        &self,
        hwnd: isize,
        target: Rect,
        measure: impl FnOnce() -> Option<(Rect, [i32; 4])>,
    ) -> bool {
        let Some(placement) = self.placements.read().get(&hwnd).copied() else {
            return false;
        };
        if placement.visible != target {
            return false;
        }
        let Some((frame, margins)) = measure() else {
            return false;
        };
        let placements = self.placements.read();
        if placements.get(&hwnd) != Some(&placement) || frame != placement.frame {
            return false;
        }
        SHADOW_MARGINS.lock().insert(hwnd, margins);
        apply_shadow_margins(target, margins) != frame
    }

    /// Put the window's frame exactly on `rect`: no shadow-margin compensation.  For a
    /// window that has no frame (fullscreen: caption and sizing border are stripped), where
    /// the frame *is* the visible window - compensating with the margins measured while it
    /// still had a frame made a fullscreen window 7 px larger than the monitor.
    pub fn set_window_position_exact(
        &self,
        hwnd: isize,
        rect: Rect,
        flags: SET_WINDOW_POS_FLAGS,
    ) -> Result<()> {
        self.place_window_frame(hwnd, rect, flags, false)?;
        self.placements.write().remove(&hwnd);
        Ok(())
    }

    pub(crate) fn scroll_window_frame(&self, hwnd: isize, visible: Rect) -> Rect {
        expand_for_shadow_margin(HWND(hwnd as *mut std::ffi::c_void), visible)
    }

    /// Queue one guarded frame. The viewport driver observes the native rectangle
    /// before sending another frame, so report submission without a sync fallback.
    pub(crate) fn submit_scroll_window_frame(
        &self,
        hwnd: isize,
        frame: Rect,
        resize: bool,
    ) -> Result<()> {
        self.mark_self_applied(hwnd);
        let hwnd = HWND(hwnd as *mut std::ffi::c_void);
        let size_flags = if resize { SWP_NOCOPYBITS } else { SWP_NOSIZE };
        unsafe {
            SetWindowPos(
                hwnd,
                HWND_TOP,
                frame.loc.x,
                frame.loc.y,
                frame.size.w as i32,
                frame.size.h as i32,
                SWP_NOACTIVATE | SWP_NOZORDER | SWP_ASYNCWINDOWPOS | size_flags,
            )?;
        }
        if resize {
            request_redraw(hwnd);
        }
        Ok(())
    }

    /// `SetWindowPos` for the frame rectangle `rect`, with the fallbacks for stubborn windows.
    fn place_window_frame(
        &self,
        hwnd: isize,
        rect: Rect,
        flags: SET_WINDOW_POS_FLAGS,
        prefer_move_only: bool,
    ) -> Result<()> {
        let hwnd_win = HWND(hwnd as *mut std::ffi::c_void);

        // Mark the move as wiri's own before making it: the location-change echo can arrive
        // before SetWindowPos returns (on a slow machine, while the success line is logged), and
        // an unmarked echo of a fullscreen window moved with its slot reads as the application
        // leaving fullscreen.
        self.mark_self_applied(hwnd);
        // What wiri asked for tells its own echo apart from an application that changes its
        // size class in the same moment (see `hooks::detect_size_class_change`).
        let no_move_or_size = windows::Win32::UI::WindowsAndMessaging::SWP_NOMOVE.0
            | windows::Win32::UI::WindowsAndMessaging::SWP_NOSIZE.0;
        if flags.0 & no_move_or_size == 0 {
            hooks::note_own_frame(hwnd, rect);
        }

        if prefer_move_only {
            // The preceding resize may still be pending or may have been rejected.
            // Only use the move-only path when the current native frame agrees.
            let mut observed = RECT::default();
            let moved = unsafe {
                GetWindowRect(hwnd_win, &mut observed).is_ok()
                    && observed.right - observed.left == rect.size.w as i32
                    && observed.bottom - observed.top == rect.size.h as i32
                    && SetWindowPos(
                        hwnd_win,
                        HWND_TOP,
                        rect.loc.x,
                        rect.loc.y,
                        0,
                        0,
                        flags | SWP_NOSIZE | SWP_ASYNCWINDOWPOS,
                    )
                    .is_ok()
            };
            if moved {
                return Ok(());
            }
        }

        // SWP_NOCOPYBITS forces a full repaint of the client area instead of
        // bit-blitting old content — fixes black-content rendering on
        // Windows Terminal / Edge / Electron after a tile move.
        let base_flags = flags | SWP_NOCOPYBITS;
        // Try SetWindowPos with SWP_ASYNCWINDOWPOS
        let async_flags = base_flags | SWP_ASYNCWINDOWPOS;
        let result = unsafe {
            SetWindowPos(
                hwnd_win,
                HWND_TOP,
                rect.loc.x,
                rect.loc.y,
                rect.size.w as i32,
                rect.size.h as i32,
                async_flags,
            )
        };
        if result.is_ok() {
            debug!(
                "SetWindowPos SUCCESS: hwnd={} rect=({},{}) {}x{}",
                hwnd, rect.loc.x, rect.loc.y, rect.size.w, rect.size.h
            );
            request_redraw(hwnd_win);
            return Ok(());
        }
        // Fallback 1: MoveWindow (works on some stubborn windows)
        let move_result = unsafe {
            MoveWindow(
                hwnd_win,
                rect.loc.x,
                rect.loc.y,
                rect.size.w as i32,
                rect.size.h as i32,
                windows::Win32::Foundation::BOOL(1),
            )
        };
        if move_result.is_ok() {
            debug!(
                "MoveWindow SUCCESS: hwnd={} rect=({},{}) {}x{}",
                hwnd, rect.loc.x, rect.loc.y, rect.size.w, rect.size.h
            );
            request_redraw(hwnd_win);
            return Ok(());
        }
        // Fallback 2: Try without SWP_ASYNCWINDOWPOS
        let sync_result = unsafe {
            SetWindowPos(
                hwnd_win,
                HWND_TOP,
                rect.loc.x,
                rect.loc.y,
                rect.size.w as i32,
                rect.size.h as i32,
                base_flags,
            )
        };
        if sync_result.is_ok() {
            debug!("SetWindowPos sync SUCCESS: hwnd={}", hwnd);
            request_redraw(hwnd_win);
            return Ok(());
        }
        debug!(
            "All position methods FAILED: hwnd={} rect=({},{}) {}x{}",
            hwnd, rect.loc.x, rect.loc.y, rect.size.w, rect.size.h
        );
        Err(anyhow::anyhow!("Failed to position window {}", hwnd))
    }

    /// Submit a group of window placements and return the number accepted.
    pub fn set_window_positions_batched(
        &self,
        positions: &[(isize, Rect, SET_WINDOW_POS_FLAGS)],
    ) -> usize {
        self.set_window_positions_batched_with_results(positions)
            .len()
    }

    /// Submit window placements and return the HWNDs whose requests were accepted.
    pub fn set_window_positions_batched_with_results(
        &self,
        positions: &[(isize, Rect, SET_WINDOW_POS_FLAGS)],
    ) -> HashSet<isize> {
        self.submit_window_positions(
            positions
                .iter()
                .map(|&(hwnd, rect, flags)| (hwnd, rect, flags, false)),
        )
    }

    /// The last item requests a move without resize or forced redraw when the
    /// window is already the requested size.
    pub(crate) fn submit_window_positions(
        &self,
        positions: impl Iterator<Item = (isize, Rect, SET_WINDOW_POS_FLAGS, bool)>,
    ) -> HashSet<isize> {
        #[cfg(test)]
        {
            // Unit tests use fabricated HWNDs with BackendHandle::default_for_test().
            // Treat batch attempts as successful there so engine state-machine tests
            // are not coupled to live Win32 windows.
            positions.map(|(hwnd, _, _, _)| hwnd).collect()
        }

        #[cfg(not(test))]
        {
            // One asynchronous SetWindowPos per window (see `set_window_position`).
            // This used to be a BeginDeferWindowPos/EndDeferWindowPos batch, which
            // moves every window synchronously inside one call: a single slow or
            // hung application then stalled the whole layout pass while the engine
            // lock was held.  SWP_ASYNCWINDOWPOS (valid for SetWindowPos only -
            // DeferWindowPos rejects it) posts each move to the window's own thread.
            let mut applied = HashSet::new();
            for (hwnd, rect, flags, prefer_move_only) in positions {
                match self.set_window_position_with_move_preference(
                    hwnd,
                    rect,
                    flags,
                    prefer_move_only,
                ) {
                    Ok(()) => {
                        applied.insert(hwnd);
                    }
                    Err(e) => debug!("SetWindowPos failed for hwnd={}: {}", hwnd, e),
                }
            }
            applied
        }
    }

    /// Show or hide a window without ever blocking on it and without stealing
    /// the focus.
    ///
    /// Showing uses `SW_SHOWNA` ("show in its current state, do not activate")
    /// rather than `SW_SHOWNORMAL`, which activates the window and restores a
    /// maximised or minimised one - each of those made wiri grab the focus away
    /// from whatever the user was typing into.  The request goes through
    /// `ShowWindowAsync`, which posts to the window's own thread: a hung
    /// application can no longer freeze wiri (and, through the engine lock, its
    /// IPC server) inside a synchronous `ShowWindow`.
    ///
    /// Hiding is `SW_HIDE`, or - with `hide-method "cloak"` - shell cloaking, which keeps
    /// the window in the taskbar and in Alt+Tab (see `cloak`); a window that cannot be
    /// cloaked is hidden the plain way.  Showing undoes whichever was done.
    pub fn show_window(&self, hwnd: isize, show: bool) -> Result<()> {
        let hwnd_win = HWND(hwnd as *mut std::ffi::c_void);
        let visible = unsafe { IsWindowVisible(hwnd_win).as_bool() };
        let staged = overview_hold::preserve(hwnd, show);
        // Leave a window's own hide in place, even if layout runs before the
        // WinEvent arrives. This also keeps it out of crash recovery. A window the
        // overview holds was hidden by wiri, whose show may still be queued.
        if !visible && !staged && !hidden::owns_native_hide(hwnd) {
            return Ok(());
        }
        // Both temporary cloaks note the wanted visibility, so neither short-circuits.
        let composited = crate::overlay::compositor::preserve_cloak(hwnd, show) || staged;
        if show {
            let needs_native_show = hidden::request_show(hwnd, composited);
            if !composited {
                // A no-op unless this run cloaked the window.
                cloak::uncloak(hwnd);
            }
            if needs_native_show {
                unsafe {
                    let _ = ShowWindowAsync(hwnd_win, SW_SHOWNA);
                }
            }
            return Ok(());
        }
        // Record the hide first: if wiri dies right after the call, the next
        // start still knows this window must be shown again (and uncloaked).
        if visible && cloak::wanted() {
            hidden::note_hidden(hwnd, true, true);
            if cloak::cloak(hwnd) {
                return Ok(());
            }
        }
        hidden::note_hidden(hwnd, true, false);
        // The method may have been changed while the window was cloaked. The shell can
        // only uncloak a window it still has a view of, so this must come before the
        // hide lands. A window the overview held is hidden by its exit layout, under
        // the opaque host, so it never shows in its staging place.
        if staged {
            overview_hold::release(hwnd, true);
        } else {
            cloak::uncloak(hwnd);
        }
        unsafe {
            let _ = ShowWindowAsync(hwnd_win, SW_HIDE);
        }
        Ok(())
    }

    pub(crate) fn is_window_hidden_by_app(&self, hwnd: isize) -> bool {
        let native = HWND(hwnd as *mut std::ffi::c_void);
        (unsafe { !IsWindowVisible(native).as_bool() && IsWindow(native).as_bool() })
            && !hidden::owns_native_hide(hwnd)
    }

    pub(crate) fn is_window_shown(&self, hwnd: isize) -> bool {
        let native = HWND(hwnd as *mut std::ffi::c_void);
        unsafe { IsWindowVisible(native).as_bool() && !IsIconic(native).as_bool() }
    }

    pub fn send_event(&self, event: BackendEvent) {
        if matches!(event, BackendEvent::DisplaysChanged) {
            *self.display_change_deadline.lock() =
                Some(Instant::now() + DISPLAY_CHANGE_QUIET_PERIOD);
        }
        if let Err(_) = self.event_tx.send(event) {
            debug!("send_event: channel closed (receiver dropped)");
        }
    }

    /// Native geometry remains provisional until the display-change layout has been applied.
    pub fn display_change_deadline(&self) -> Option<Instant> {
        *self.display_change_deadline.lock()
    }

    pub fn finish_display_change(&self, applied_deadline: Instant) {
        let mut deadline = self.display_change_deadline.lock();
        // A notification that arrived during the layout pass still needs its own refresh.
        if *deadline == Some(applied_deadline) {
            *deadline = None;
        }
    }

    pub fn add_window(&self, hwnd: isize, info: WindowInfo) {
        self.windows.write().insert(hwnd, info);
    }

    pub fn remove_window(&self, hwnd: isize) {
        self.windows.write().remove(&hwnd);
        self.placements.write().remove(&hwnd);
        SHADOW_MARGINS.lock().remove(&hwnd);
    }

    pub fn update_window(&self, hwnd: isize, info: WindowInfo) {
        self.windows.write().insert(hwnd, info);
    }

    /// Bring `hwnd` to the foreground, defeating the foreground lock.
    ///
    /// Windows only lets a process set the foreground window when it owns the
    /// "foreground lock" (it received the last input event, for example).  wiri
    /// usually does not - it acts on IPC requests, timers and WinEvents - so a
    /// plain `SetForegroundWindow` is routinely refused.  The escalation, from
    /// cheapest to most invasive:
    ///   1. nothing to do when the window already is the foreground window;
    ///   2. plain `SetForegroundWindow`;
    ///   3. inject a harmless key event (F24): the process that injected the
    ///      last input is the "input provider" and is allowed to switch;
    ///   4. `AttachThreadInput` to the thread that owns the foreground;
    ///   5. `SwitchToThisWindow`, the call Alt+Tab itself uses.
    /// Returns an error only when every step failed; callers log that once and
    /// do not retry (see `TilingEngine::activate_now`).
    pub fn activate_window(&self, hwnd: isize) -> Result<()> {
        activation_with_completion(hwnd, || self.activate_window_native(hwnd))
    }

    /// The native foreground window right now (0 for none): a fresh `GetForegroundWindow`
    /// query, never a remembered notice. Tests see the simulated foreground, or none.
    #[cfg(not(test))]
    pub fn foreground_window(&self) -> isize {
        // SAFETY: GetForegroundWindow takes no arguments; the handle is only compared.
        unsafe { GetForegroundWindow().0 as isize }
    }

    #[cfg(test)]
    pub fn foreground_window(&self) -> isize {
        activation_attempt_test_support::native_foreground().unwrap_or(0)
    }

    fn activate_window_native(&self, hwnd: isize) -> Result<()> {
        #[cfg(test)]
        if let Some(accepted) = activation_attempt_test_support::native_activation(hwnd) {
            return if accepted {
                Ok(())
            } else {
                Err(anyhow::anyhow!(
                    "injected foreground refusal for hwnd={}",
                    hwnd
                ))
            };
        }
        #[cfg(test)]
        if activation_attempt_test_support::record_refusal(hwnd) {
            return Err(anyhow::anyhow!(
                "injected foreground refusal for hwnd={}",
                hwnd
            ));
        }
        let hwnd_win = HWND(hwnd as *mut std::ffi::c_void);
        unsafe {
            if !IsWindow(hwnd_win).as_bool() {
                return Err(anyhow::anyhow!("activate_window: invalid HWND {}", hwnd));
            }
            if GetForegroundWindow() == hwnd_win {
                return Ok(());
            }
            if IsIconic(hwnd_win).as_bool() {
                let _ = ShowWindowAsync(hwnd_win, SW_RESTORE);
            }

            // 2. Plain request.
            if SetForegroundWindow(hwnd_win).as_bool() {
                debug!("activate_window: SetForegroundWindow OK hwnd={}", hwnd);
                return Ok(());
            }

            // 3. Injected input lifts the foreground lock for this process.
            nudge_foreground_lock();
            if SetForegroundWindow(hwnd_win).as_bool() {
                debug!(
                    "activate_window: input nudge + SetForegroundWindow OK hwnd={}",
                    hwnd
                );
                return Ok(());
            }

            // 4. Share the input queue of the thread that owns the foreground.
            let current_thread = windows::Win32::System::Threading::GetCurrentThreadId();
            let fg_hwnd = GetForegroundWindow();
            if !fg_hwnd.0.is_null() {
                let fg_thread = GetWindowThreadProcessId(fg_hwnd, None);
                if fg_thread != 0 && fg_thread != current_thread {
                    let _ = windows::Win32::System::Threading::AttachThreadInput(
                        current_thread,
                        fg_thread,
                        true,
                    );
                    let ok = SetForegroundWindow(hwnd_win).as_bool();
                    let _ = windows::Win32::System::Threading::AttachThreadInput(
                        current_thread,
                        fg_thread,
                        false,
                    );
                    if ok {
                        debug!(
                            "activate_window: AttachThreadInput+SetForegroundWindow OK hwnd={}",
                            hwnd
                        );
                        return Ok(());
                    }
                }
            }

            // 5. Alt+Tab's own entry point.
            SwitchToThisWindow(hwnd_win, windows::Win32::Foundation::BOOL(1));
            // It takes effect asynchronously; give it at most a moment before judging, but
            // stop waiting (and release the engine lock the caller holds) as soon as the
            // switch is visible instead of always sleeping the whole moment.
            let started = std::time::Instant::now();
            if await_foreground_switch(
                SWITCH_SETTLE_DEADLINE,
                SWITCH_SETTLE_POLL,
                || GetForegroundWindow() == hwnd_win,
                || started.elapsed(),
                std::thread::sleep,
            ) {
                debug!(
                    "activate_window: SwitchToThisWindow OK hwnd={} after {:?}",
                    hwnd,
                    started.elapsed()
                );
                return Ok(());
            }
        }
        Err(anyhow::anyhow!(
            "Windows refused to bring hwnd={} to the foreground (foreground lock)",
            hwnd
        ))
    }

    /// Look up the process executable name for a PID via QueryFullProcessImageNameW.
    /// Returns the file name (e.g. "firefox.exe" for "C:\Program Files\Mozilla Firefox\firefox.exe");
    /// window rules match it with and without the extension.
    /// Returns None on failure or for PID 0.
    pub fn process_name_for_pid(&self, pid: u32) -> Option<String> {
        if pid == 0 {
            return None;
        }
        unsafe {
            use windows::Win32::System::Threading::{
                OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT,
                PROCESS_QUERY_LIMITED_INFORMATION,
            };
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let mut buf = [0u16; 260];
            let mut size = buf.len() as u32;
            let result = QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_FORMAT(0),
                windows::core::PWSTR(buf.as_mut_ptr()),
                &mut size,
            );
            let _ = windows::Win32::Foundation::CloseHandle(handle);
            if result.is_err() {
                return None;
            }
            let path = String::from_utf16_lossy(&buf[..size as usize]);
            std::path::Path::new(&path)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
        }
    }

    /// The AppUserModelID of the window (`Microsoft.WindowsTerminal_8wekyb3d8bbwe!App`),
    /// when it has one: what `app-id` in a window rule can match besides the process's
    /// name.  One call to the shell per window; ask once, when the window opens.
    pub fn aumid_for_window(&self, hwnd: isize) -> Option<String> {
        aumid::of_window(hwnd)
    }

    /// The narrowest `hwnd` can be made, as a *visible* width in pixels (what the layout
    /// works in), or `None` when it does not say.
    ///
    /// The window is asked with `WM_GETMINMAXINFO`, the question the system itself puts to
    /// it before every resize (the system marshals the answer across processes; the call is
    /// bounded by a timeout and gives up at once on a hung or higher-integrity window).  The
    /// answer is a *window* width, so the invisible border is taken off.  A Windows Terminal
    /// window answers about 476 px (462 visible); without knowing that, three terminals on a
    /// 1366 px screen are asked for 440 px each, refuse, and lie on top of one another.
    ///
    /// Call it once per window (and again, at most twice, if it did not answer), outside the
    /// engine lock: the window answers on its own thread.
    pub fn min_track_width(&self, hwnd: isize) -> Option<u32> {
        let hwnd_win = HWND(hwnd as *mut std::ffi::c_void);
        let outer = query_min_track_width(hwnd_win)?;
        let border = measured_shadow_margins(hwnd_win).map_or(0, |m| m[0] + m[2]);
        visible_min_width(outer, border)
    }

    /// Cheap context validation; no application message is sent.
    pub fn native_bounds_context(&self, hwnd: isize) -> Option<NativeBoundsContext> {
        use windows::Win32::UI::HiDpi::GetDpiForWindow;
        use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, GWL_EXSTYLE, GWL_STYLE};
        let hwnd = HWND(hwnd as *mut std::ffi::c_void);
        unsafe {
            if !IsWindow(hwnd).as_bool() {
                return None;
            }
            let mut process_id = 0;
            let thread_id = GetWindowThreadProcessId(hwnd, Some(&mut process_id));
            if process_id == 0 || thread_id == 0 {
                return None;
            }
            Some(NativeBoundsContext {
                dpi: GetDpiForWindow(hwnd),
                style: GetWindowLongPtrW(hwnd, GWL_STYLE),
                ex_style: GetWindowLongPtrW(hwnd, GWL_EXSTYLE),
                monitor: MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST).0 as isize,
                process_id,
                thread_id,
            })
        }
    }

    /// A bounded coherent answer. `None` means failed/stale, while `Some` may
    /// contain four zeros and must replace an older constrained answer.
    /// Call outside engine locks: WM_GETMINMAXINFO runs on the app's UI thread.
    pub fn native_bounds(&self, hwnd: isize) -> Option<NativeBoundsSample> {
        self.native_bounds_with_timeout(hwnd, MIN_TRACK_QUERY_TIMEOUT_MS)
    }

    pub(crate) fn preview_native_bounds(&self, hwnd: isize) -> Option<NativeBoundsSample> {
        self.native_bounds_with_timeout(hwnd, 12)
    }

    fn native_bounds_with_timeout(
        &self,
        hwnd: isize,
        timeout_ms: u32,
    ) -> Option<NativeBoundsSample> {
        let context = self.native_bounds_context(hwnd)?;
        let hwnd_win = HWND(hwnd as *mut std::ffi::c_void);
        let raw = query_track_bounds(hwnd_win, timeout_ms)?;
        refresh_native_bounds_sample(
            hwnd,
            [
                raw.ptMinTrackSize.x,
                raw.ptMinTrackSize.y,
                raw.ptMaxTrackSize.x,
                raw.ptMaxTrackSize.y,
            ],
            context,
            || fresh_shadow_margins(hwnd_win),
            || self.native_bounds_context(hwnd),
        )
    }

    /// Put a window back exactly where it was before wiri tiled it.  `rect` is
    /// the plain `GetWindowRect` rectangle recorded at that time, so unlike
    /// [`Self::set_window_position`] no shadow-margin compensation is applied.
    pub fn restore_window_rect(&self, hwnd: isize, rect: Rect) -> Result<()> {
        let hwnd_win = HWND(hwnd as *mut std::ffi::c_void);
        unsafe {
            SetWindowPos(
                hwnd_win,
                HWND::default(), // ignored: SWP_NOZORDER
                rect.loc.x,
                rect.loc.y,
                rect.size.w as i32,
                rect.size.h as i32,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
            )
            .map_err(|e| anyhow::anyhow!("restore_window_rect: hwnd={}: {}", hwnd, e))
        }
    }
}

// ---------------------------------------------------------------------------
// Self-applied tracker — concrete inherent methods, NOT part of BackendApi.
// ---------------------------------------------------------------------------
impl BackendHandle {
    /// Record that wiri just called SetWindowPos for `hwnd`.
    /// The WinEvent hook will suppress the resulting EVENT_OBJECT_LOCATIONCHANGE
    /// for up to SELF_APPLIED_RECENT_MS milliseconds.
    pub fn mark_self_applied(&self, hwnd: isize) {
        let now = std::time::Instant::now();
        let mut map = self.self_applied.write();
        map.insert(hwnd, now);
        // Opportunistically prune stale entries to prevent unbounded growth.
        if map.len() > 256 {
            let cutoff = now - std::time::Duration::from_millis(SELF_APPLIED_PRUNE_MS as u64);
            map.retain(|_, t| *t > cutoff);
        }
    }

    /// Returns true if wiri applied a position to `hwnd` within the last
    /// SELF_APPLIED_RECENT_MS milliseconds. Also prunes entries older than
    /// SELF_APPLIED_PRUNE_MS.
    pub fn is_self_applied_recent(&self, hwnd: isize) -> bool {
        let now = std::time::Instant::now();
        let mut map = self.self_applied.write();
        // Prune stale entry for this hwnd (frees memory, keeps semantics clean).
        if let Some(&t) = map.get(&hwnd) {
            if now.duration_since(t).as_millis() > SELF_APPLIED_PRUNE_MS {
                map.remove(&hwnd);
                return false;
            }
            now.duration_since(t).as_millis() < SELF_APPLIED_RECENT_MS
        } else {
            false
        }
    }

    /// Expose the `self_applied` Arc so hooks.rs can clone it without coupling
    /// to BackendHandle's internal structure.
    pub fn self_applied_map(&self) -> Arc<RwLock<HashMap<isize, std::time::Instant>>> {
        self.self_applied.clone()
    }
}

// ---------------------------------------------------------------------------
// Additional concrete helpers on BackendHandle (used by BackendApi impl below)
// ---------------------------------------------------------------------------
impl BackendHandle {
    /// Send WM_CLOSE to the window identified by `hwnd`.
    pub fn close_window(&self, hwnd: isize) -> Result<()> {
        unsafe {
            PostMessageW(
                HWND(hwnd as *mut std::ffi::c_void),
                WM_CLOSE,
                WPARAM(0),
                LPARAM(0),
            )
            .map_err(|e| {
                anyhow::anyhow!("close_window: PostMessageW failed for hwnd={}: {}", hwnd, e)
            })
        }
    }

    /// Find which monitor covers the given screen point. Returns the `OutputId` of
    /// the monitor whose bounds contain `(x, y)`, or `None` if no match.
    pub fn monitor_at_point(&self, x: i32, y: i32) -> Option<crate::utils::OutputId> {
        use crate::utils::Point;
        let pt = Point::new(x, y);
        self.monitors
            .read()
            .values()
            .find(|m| m.bounds.contains_point(pt))
            .map(|m| m.id)
    }

    /// Find the monitor a window is currently on by calling `MonitorFromWindow` and
    /// matching the result against the cached monitor list by device name.
    pub fn monitor_for_window(&self, hwnd: isize) -> Option<crate::utils::OutputId> {
        self.with_window_monitor(hwnd, |m| m.id)
    }

    /// The bounds of the cached monitor `hwnd` is on, found exactly like
    /// [`Self::monitor_for_window`] finds it but without copying the monitor or its name:
    /// the WinEvent hook asks this for every application-driven location change.
    pub(crate) fn monitor_bounds_for_window(&self, hwnd: isize) -> Option<Rect> {
        self.with_window_monitor(hwnd, |m| m.bounds)
    }

    /// `MonitorFromWindow` (nearest), then the cached monitor with that device name.
    fn with_window_monitor<T>(
        &self,
        hwnd: isize,
        read: impl FnOnce(&MonitorInfo) -> T,
    ) -> Option<T> {
        let hmon = unsafe {
            MonitorFromWindow(
                HWND(hwnd as *mut std::ffi::c_void),
                MONITOR_DEFAULTTONEAREST,
            )
        };
        // Retrieve the device name from the HMONITOR and look it up in the cache.
        let mut info: MONITORINFOEXW = unsafe { std::mem::zeroed() };
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        let info_ptr = &mut info as *mut MONITORINFOEXW as *mut MONITORINFO;
        if !unsafe { GetMonitorInfoW(hmon, info_ptr) }.as_bool() {
            return None;
        }
        let device = &info.szDevice[..info
            .szDevice
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(info.szDevice.len())];
        self.monitors
            .read()
            .values()
            .find(|m| device_name_is(&m.name, device))
            .map(read)
    }

    /// Minimize the window identified by `hwnd`.
    pub fn minimize_window(&self, hwnd: isize) -> Result<()> {
        unsafe {
            let _ = ShowWindow(HWND(hwnd as *mut std::ffi::c_void), SW_MINIMIZE);
        }
        Ok(())
    }

    /// Maximize the window identified by `hwnd`.
    pub fn maximize_window(&self, hwnd: isize) -> Result<()> {
        unsafe {
            let _ = ShowWindow(HWND(hwnd as *mut std::ffi::c_void), SW_MAXIMIZE);
        }
        Ok(())
    }

    /// Restore a minimized or maximized window identified by `hwnd`.
    pub fn restore_window(&self, hwnd: isize) -> Result<()> {
        unsafe {
            let _ = ShowWindow(HWND(hwnd as *mut std::ffi::c_void), SW_RESTORE);
        }
        Ok(())
    }

    /// Take the native maximized state away from a window without waiting for it
    /// (`ShowWindowAsync`): an application that does not answer must not hold wiri up.
    pub fn restore_window_async(&self, hwnd: isize) {
        unsafe {
            let _ = ShowWindowAsync(HWND(hwnd as *mut std::ffi::c_void), SW_RESTORE);
        }
    }
}

// ---------------------------------------------------------------------------
// BackendApi trait
// ---------------------------------------------------------------------------

/// Abstract interface for the platform window-manager backend.
///
/// The current concrete impl is `crate::backend::Backend` (Windows / Win32).
/// This trait was added per the spec for testability and future portability;
/// callers may opt into `&dyn BackendApi` for indirection but most code uses
/// the concrete type directly for ergonomics.
///
/// The `WindowsBackend` type alias below documents the intended name from the
/// spec; the original `Backend` identifier is preserved for API stability.
/// If a second backend implementation is ever added, the public symbol can be
/// renamed in one step (alias → struct, struct → `WindowsBackend`).
pub trait BackendApi: Send + Sync {
    /// Bring a window to the foreground. Implementations may use SetForegroundWindow + AttachThreadInput.
    fn activate_window(&self, hwnd: isize) -> Result<()>;

    /// Position a window. Flags are platform-specific (Win32 SET_WINDOW_POS_FLAGS).
    fn set_window_position(&self, hwnd: isize, rect: Rect, flags_raw: u32) -> Result<()>;

    /// Show or hide a window.
    fn show_window(&self, hwnd: isize, show: bool) -> Result<()>;

    /// Send WM_CLOSE to a window.
    fn close_window(&self, hwnd: isize) -> Result<()>;

    /// Cached snapshot of all currently-tracked windows.
    fn get_windows(&self) -> Vec<WindowInfo>;

    /// Look up a window by HWND.
    fn get_window(&self, hwnd: isize) -> Option<WindowInfo>;

    /// Cached monitor list.
    fn get_monitors(&self) -> Vec<MonitorInfo>;

    /// Find which monitor (by OutputId) covers the given screen point.
    fn monitor_at_point(&self, x: i32, y: i32) -> Option<crate::utils::OutputId>;

    /// Find the monitor a window is currently on.
    fn monitor_for_window(&self, hwnd: isize) -> Option<crate::utils::OutputId>;

    /// Look up the process executable name for a PID.
    fn process_name_for_pid(&self, pid: u32) -> Option<String>;

    /// Mark a window as minimized.
    fn minimize_window(&self, hwnd: isize) -> Result<()>;

    /// Mark a window as maximized.
    fn maximize_window(&self, hwnd: isize) -> Result<()>;

    /// Restore a minimized/maximized window.
    fn restore_window(&self, hwnd: isize) -> Result<()>;
}

impl BackendApi for BackendHandle {
    fn activate_window(&self, hwnd: isize) -> Result<()> {
        self.activate_window(hwnd)
    }

    fn set_window_position(&self, hwnd: isize, rect: Rect, flags_raw: u32) -> Result<()> {
        self.set_window_position(hwnd, rect, SET_WINDOW_POS_FLAGS(flags_raw))
    }

    fn show_window(&self, hwnd: isize, show: bool) -> Result<()> {
        self.show_window(hwnd, show)
    }

    fn close_window(&self, hwnd: isize) -> Result<()> {
        self.close_window(hwnd)
    }

    fn get_windows(&self) -> Vec<WindowInfo> {
        self.get_windows()
    }

    fn get_window(&self, hwnd: isize) -> Option<WindowInfo> {
        self.get_window(hwnd)
    }

    fn get_monitors(&self) -> Vec<MonitorInfo> {
        self.get_monitors()
    }

    fn monitor_at_point(&self, x: i32, y: i32) -> Option<crate::utils::OutputId> {
        self.monitor_at_point(x, y)
    }

    fn monitor_for_window(&self, hwnd: isize) -> Option<crate::utils::OutputId> {
        self.monitor_for_window(hwnd)
    }

    fn process_name_for_pid(&self, pid: u32) -> Option<String> {
        self.process_name_for_pid(pid)
    }

    fn minimize_window(&self, hwnd: isize) -> Result<()> {
        self.minimize_window(hwnd)
    }

    fn maximize_window(&self, hwnd: isize) -> Result<()> {
        self.maximize_window(hwnd)
    }

    fn restore_window(&self, hwnd: isize) -> Result<()> {
        self.restore_window(hwnd)
    }
}

// ---------------------------------------------------------------------------
// LayoutRequest enum + channel helper
// ---------------------------------------------------------------------------

/// Requests sent from the layout engine to the backend.
///
/// The engine continues to call `BackendApi` methods directly for ops that
/// need immediate feedback (set_window_position → applied_state cache update),
/// and opts into this channel via `TilingEngine::dispatch_request` for
/// fire-and-forget ops. `main.rs` wires the drainer that calls `apply()` on
/// each incoming request.
#[derive(Debug, Clone)]
pub enum LayoutRequest {
    PositionWindow { hwnd: isize, rect: Rect, flags: u32 },
    ActivateWindow { hwnd: isize },
    ShowWindow { hwnd: isize, show: bool },
    CloseWindow { hwnd: isize },
    MinimizeWindow { hwnd: isize },
    MaximizeWindow { hwnd: isize },
    RestoreWindow { hwnd: isize },
}

impl LayoutRequest {
    /// Apply this request to a backend implementing `BackendApi`.
    pub fn apply(&self, backend: &dyn BackendApi) -> Result<()> {
        match self {
            LayoutRequest::PositionWindow { hwnd, rect, flags } => {
                backend.set_window_position(*hwnd, *rect, *flags)
            }
            LayoutRequest::ActivateWindow { hwnd } => backend.activate_window(*hwnd),
            LayoutRequest::ShowWindow { hwnd, show } => backend.show_window(*hwnd, *show),
            LayoutRequest::CloseWindow { hwnd } => backend.close_window(*hwnd),
            LayoutRequest::MinimizeWindow { hwnd } => backend.minimize_window(*hwnd),
            LayoutRequest::MaximizeWindow { hwnd } => backend.maximize_window(*hwnd),
            LayoutRequest::RestoreWindow { hwnd } => backend.restore_window(*hwnd),
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_name_comparison_matches_the_lossy_string_it_replaces() {
        let wide = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        for (name, device) in [
            (r"\\.\DISPLAY1", wide(r"\\.\DISPLAY1")),
            (r"\\.\DISPLAY1", wide(r"\\.\DISPLAY10")),
            (r"\\.\DISPLAY10", wide(r"\\.\DISPLAY1")),
            (r"\\.\DISPLAY2", wide(r"\\.\DISPLAY1")),
            ("", Vec::new()),
            ("", wide("x")),
            ("\u{FFFD}", vec![0xD800]), // a lone surrogate decodes lossily
            ("\u{FFFD}", vec![0xDC00, 0xD800]),
            ("\u{FFFD}\u{FFFD}", vec![0xDC00, 0xD800]),
            ("é", wide("é")),
        ] {
            assert_eq!(
                device_name_is(name, &device),
                String::from_utf16_lossy(&device) == name,
                "{name:?} vs {device:?}"
            );
        }
    }

    fn cached(hwnd: isize, bounds: Rect) -> WindowInfo {
        WindowInfo {
            hwnd,
            title: "cached".into(),
            class_name: "Fixture".into(),
            process_id: 7,
            bounds,
            state: WindowState::Normal,
            is_visible: true,
        }
    }

    #[test]
    fn in_place_cache_updates_never_resurrect_a_window() {
        let handle = BackendHandle::default_for_test();
        let before = Rect::new(1, 2, 300, 200);
        let after = Rect::new(5, 6, 310, 210);
        assert!(!handle.has_window(41));
        assert!(!handle.set_window_bounds(41, after));
        assert!(!handle.set_window_visible(41, false));
        assert!(
            !handle.has_window(41),
            "a late notice must not add the window"
        );

        handle.add_window(41, cached(41, before));
        assert!(handle.has_window(41));
        assert_eq!(handle.window_bounds(41), Some(before));
        assert!(handle.set_window_bounds(41, after));
        assert!(handle.set_window_visible(41, false));
        let info = handle.get_window(41).unwrap();
        assert_eq!((info.bounds, info.is_visible), (after, false));
        assert_eq!(
            (info.title.as_str(), info.class_name.as_str()),
            ("cached", "Fixture")
        );

        handle.remove_window(41);
        assert_eq!(handle.window_bounds(41), None);
        assert!(!handle.set_window_bounds(41, before));
    }

    /// Verify that `BackendHandle` can be used as `&dyn BackendApi` and that
    /// the delegating methods don't panic on an empty (test) handle.
    #[test]
    fn test_backend_api_trait_object_dispatch() {
        let handle = BackendHandle::default_for_test();
        let api: &dyn BackendApi = &handle;
        // Both return empty vecs in test mode — no panics expected.
        let monitors = api.get_monitors();
        let windows = api.get_windows();
        assert!(monitors.is_empty());
        assert!(windows.is_empty());
    }

    /// Verify that `LayoutRequest::apply` dispatches correctly to the backend
    /// without panicking (the Win32 call may fail in test; that's fine).
    #[test]
    fn test_layout_request_apply_show_window() {
        let handle = BackendHandle::default_for_test();
        let request = LayoutRequest::ShowWindow {
            hwnd: 0,
            show: true,
        };
        // Result may be Ok or Err (hwnd=0 is invalid); must not panic.
        let _ = request.apply(&handle as &dyn BackendApi);
    }

    /// After mark_self_applied, is_self_applied_recent must return true.
    /// After the PRUNE threshold is passed (simulated by direct map manipulation),
    /// is_self_applied_recent must return false and prune the entry.
    #[test]
    fn test_self_applied_tracker_prunes_old_entries() {
        let handle = BackendHandle::default_for_test();
        let hwnd: isize = 12345;

        // Not marked yet — must be false.
        assert!(!handle.is_self_applied_recent(hwnd));

        // Mark as applied — must be immediately recent.
        handle.mark_self_applied(hwnd);
        assert!(handle.is_self_applied_recent(hwnd));

        // Manually overwrite the timestamp with one that is older than PRUNE_MS.
        {
            let stale = std::time::Instant::now()
                - std::time::Duration::from_millis(SELF_APPLIED_PRUNE_MS as u64 + 1);
            handle.self_applied.write().insert(hwnd, stale);
        }

        // Now the entry is stale — must return false AND be pruned.
        assert!(!handle.is_self_applied_recent(hwnd));
        assert!(
            !handle.self_applied.read().contains_key(&hwnd),
            "stale entry must be removed from the map"
        );
    }

    fn rect(l: i32, t: i32, r: i32, b: i32) -> RECT {
        RECT {
            left: l,
            top: t,
            right: r,
            bottom: b,
        }
    }

    #[test]
    fn test_shadow_margins_from_a_normal_window() {
        // A typical Windows 11 window: 7 px of invisible border left, right
        // and bottom, none on top.
        let frame = rect(93, 100, 807, 507);
        let visible = rect(100, 100, 800, 500);
        assert_eq!(shadow_margins_from(&frame, &visible), Some([7, 0, 7, 7]));
    }

    #[test]
    fn test_shadow_margins_reject_implausible_measurements() {
        // Hidden / minimised window: DWM reports an empty rectangle.
        assert_eq!(
            shadow_margins_from(&rect(19, 26, 553, 413), &rect(0, 0, 0, 0)),
            None
        );
        assert_eq!(
            shadow_margins_from(&rect(0, 0, 23, 23), &rect(0, 0, 0, 0)),
            None
        );
        // Visible rect far outside the frame (mid-move disagreement).
        assert_eq!(
            shadow_margins_from(&rect(100, 100, 700, 500), &rect(10, 10, 600, 400)),
            None
        );
        // Custom non-client area: more than 32 px of "margin".
        assert_eq!(
            shadow_margins_from(&rect(0, 0, 800, 600), &rect(40, 0, 760, 560)),
            None
        );
    }

    #[test]
    fn test_shadow_margins_tolerate_a_pixel_of_rounding() {
        let frame = rect(100, 100, 700, 500);
        let visible = rect(99, 100, 700, 500);
        assert_eq!(shadow_margins_from(&frame, &visible), Some([0, 0, 0, 0]));
    }

    #[test]
    fn settled_frame_refresh_retries_the_same_visible_target_with_corrected_margins() {
        let backend = BackendHandle::default_for_test();
        let hwnd = 0x5EED_0003;
        let target = Rect::new(0, 0, 2560, 1600);
        let stale = WindowPlacement {
            visible: target,
            frame: target,
        };
        backend.placements.write().insert(hwnd, stale);
        assert!(!backend.refresh_placement_frame(hwnd, target, || None));

        let margins = [7, 0, 7, 7];
        assert!(backend.refresh_placement_frame(hwnd, target, || Some((stale.frame, margins))));
        let frame = expand_for_shadow_margin(HWND(hwnd as *mut std::ffi::c_void), target);
        assert_eq!(frame, Rect::new(-7, 0, 2574, 1607));

        backend.placements.write().insert(
            hwnd,
            WindowPlacement {
                visible: target,
                frame,
            },
        );
        assert!(!backend.refresh_placement_frame(hwnd, target, || Some((frame, margins))));
        backend.remove_window(hwnd);
    }

    #[test]
    fn settled_frame_refresh_leaves_app_selected_and_superseded_placements_alone() {
        let backend = BackendHandle::default_for_test();
        let hwnd = 0x5EED_0004;
        let target = Rect::new(-1280, 0, 1280, 760);
        backend.placements.write().insert(
            hwnd,
            WindowPlacement {
                visible: target,
                frame: target,
            },
        );
        let margins = [7, 0, 7, 7];
        let app_frame = Rect::new(-1280, 0, 1200, 700);
        assert!(!backend.refresh_placement_frame(hwnd, target, || Some((app_frame, margins))));
        assert!(!backend.refresh_placement_frame(hwnd, target, || {
            backend.placements.write().insert(
                hwnd,
                WindowPlacement {
                    visible: app_frame,
                    frame: app_frame,
                },
            );
            Some((target, margins))
        }));
        assert!(!SHADOW_MARGINS.lock().contains_key(&hwnd));
        backend.remove_window(hwnd);
    }

    #[test]
    fn test_forget_shadow_margins_drops_the_measurement() {
        // A window that lost its frame (fullscreen) or got it back must be measured again.
        let hwnd: isize = 0x5EED_0001;
        SHADOW_MARGINS.lock().insert(hwnd, [7, 0, 7, 7]);
        assert!(SHADOW_MARGINS.lock().contains_key(&hwnd));
        forget_shadow_margins(hwnd);
        assert!(!SHADOW_MARGINS.lock().contains_key(&hwnd));
        // Forgetting a window that was never measured is harmless.
        forget_shadow_margins(0x5EED_0002);
    }

    #[test]
    fn test_visible_min_width_takes_the_invisible_border_off() {
        // A Windows Terminal window answers 476 px, 14 of which are invisible border:
        // the visible window is at least 462 px wide.
        assert_eq!(visible_min_width(476, 14), Some(462));
        // No border known: the answer is used as it is (a column slightly too wide is
        // better than one that overlaps).
        assert_eq!(visible_min_width(476, 0), Some(476));
        // Nothing, or garbage, is not a minimum.
        assert_eq!(visible_min_width(0, 14), None);
        assert_eq!(visible_min_width(-5, 0), None);
        assert_eq!(visible_min_width(20_000, 14), None);
        // A border as wide as the window leaves nothing to say.
        assert_eq!(visible_min_width(14, 14), None);
    }

    #[test]
    fn native_bounds_conversion_subtracts_asymmetric_margins_on_both_axes() {
        assert_eq!(
            visible_track_bounds([114, 209, 654, 489], [5, 2, 9, 7]),
            NativeBounds {
                min_width: 100,
                min_height: 200,
                max_width: 640,
                max_height: 480
            }
        );
        // Native answers are already physical pixels: DPI is not an argument
        // to this conversion, and Wiri's tile border is not subtracted here.
    }

    #[test]
    fn native_bounds_conversion_preserves_zero_and_discards_invalid_axes() {
        assert_eq!(
            visible_track_bounds([0, 5, -1, 20_000], [7, 4, 7, 4]),
            NativeBounds::default()
        );
    }

    #[test]
    fn native_bounds_review_missing_margin_measurement_is_not_a_successful_sample() {
        // A new outer answer cannot be converted into visible bounds when DWM
        // cannot supply the frame measurement. Returning None lets the engine
        // retain its previously good visible bounds instead of replacing them.
        assert_eq!(
            native_bounds_sample([414, 247, 814, 607], None, NativeBoundsContext::default()),
            None
        );
    }

    #[test]
    fn native_bounds_margin_refresh_failure_retains_unchanged_context_placement() {
        let hwnd: isize = 0x5EED_0084;
        let margins = [7, 2, 9, 8];
        let context = NativeBoundsContext {
            dpi: 144,
            style: 0x00CF_0000,
            ..Default::default()
        };
        let wanted = Rect::new(100, 50, 600, 400);
        SHADOW_MARGINS.lock().insert(hwnd, margins);

        let sample = refresh_native_bounds_sample(
            hwnd,
            [416, 250, 816, 610],
            context,
            || None, // DWM and GetWindowRect temporarily disagree during an asynchronous move.
            || Some(context),
        );
        let placement = expand_for_shadow_margin(HWND(hwnd as *mut std::ffi::c_void), wanted);
        forget_shadow_margins(hwnd);

        assert_eq!(
            sample, None,
            "an unavailable fresh measurement must fail the bounds sample"
        );
        assert_eq!(
            placement,
            apply_shadow_margins(wanted, margins),
            "a failed refresh in an unchanged context must retain usable placement compensation"
        );
    }

    #[test]
    fn native_bounds_margin_refresh_changed_context_discards_obsolete_placement() {
        let hwnd: isize = 0x5EED_0085;
        let context = NativeBoundsContext {
            dpi: 144,
            style: 0x00CF_0000,
            ..Default::default()
        };
        let changed = NativeBoundsContext {
            style: 0,
            ..context
        };
        let wanted = Rect::new(100, 50, 600, 400);
        SHADOW_MARGINS.lock().insert(hwnd, [7, 2, 9, 8]);

        let sample = refresh_native_bounds_sample(
            hwnd,
            [416, 250, 816, 610],
            context,
            || None,
            || Some(changed),
        );
        let retained = SHADOW_MARGINS.lock().get(&hwnd).copied();
        let placement = expand_for_shadow_margin(HWND(hwnd as *mut std::ffi::c_void), wanted);
        forget_shadow_margins(hwnd);

        assert_eq!(sample, None);
        assert_eq!(
            retained, None,
            "a changed native frame context invalidates old margins"
        );
        assert_eq!(
            placement, wanted,
            "obsolete frame margins must not expand later placement"
        );
    }

    #[test]
    fn native_bounds_margin_refresh_success_publishes_after_context_validation() {
        let hwnd: isize = 0x5EED_0086;
        let old = [7, 2, 9, 8];
        let fresh = [5, 1, 7, 6];
        let context = NativeBoundsContext {
            dpi: 144,
            ..Default::default()
        };
        SHADOW_MARGINS.lock().insert(hwnd, old);

        let sample = refresh_native_bounds_sample(
            hwnd,
            [412, 247, 812, 607],
            context,
            || {
                assert_eq!(SHADOW_MARGINS.lock().get(&hwnd).copied(), Some(old));
                Some(fresh)
            },
            || {
                assert_eq!(SHADOW_MARGINS.lock().get(&hwnd).copied(), Some(old));
                Some(context)
            },
        );
        let published = SHADOW_MARGINS.lock().get(&hwnd).copied();
        let wanted = Rect::new(100, 50, 600, 400);
        let placement = expand_for_shadow_margin(HWND(hwnd as *mut std::ffi::c_void), wanted);
        forget_shadow_margins(hwnd);

        assert_eq!(
            sample,
            Some(NativeBoundsSample {
                bounds: NativeBounds {
                    min_width: 400,
                    min_height: 240,
                    max_width: 800,
                    max_height: 600
                },
                context,
            })
        );
        assert_eq!(published, Some(fresh));
        assert_eq!(placement, apply_shadow_margins(wanted, fresh));
    }

    #[test]
    fn native_bounds_margin_refresh_changed_context_rejects_fresh_measurement() {
        let hwnd: isize = 0x5EED_0087;
        let context = NativeBoundsContext {
            dpi: 144,
            ..Default::default()
        };
        SHADOW_MARGINS.lock().insert(hwnd, [7, 2, 9, 8]);

        let sample = refresh_native_bounds_sample(
            hwnd,
            [412, 247, 812, 607],
            context,
            || Some([5, 1, 7, 6]),
            || {
                Some(NativeBoundsContext {
                    dpi: 192,
                    ..context
                })
            },
        );
        let published = SHADOW_MARGINS.lock().get(&hwnd).copied();
        forget_shadow_margins(hwnd);

        assert_eq!(sample, None);
        assert_eq!(
            published, None,
            "neither old nor freshly measured margins survive a context change"
        );
    }

    fn native_bounds_margin_context_engine(
        hwnd: isize,
    ) -> (
        crate::layout::TilingEngine,
        BackendHandle,
        NativeBoundsContext,
    ) {
        let backend = BackendHandle::default_for_test();
        let mut engine = crate::layout::TilingEngine::default();
        engine.register_monitor(
            OutputId::from_name("NativeMarginContextTest"),
            Rect::new(0, 0, 1920, 1080),
            Rect::new(0, 0, 1920, 1040),
        );
        let context = NativeBoundsContext {
            dpi: 144,
            style: 0x00CF_0000,
            process_id: 1000,
            thread_id: 7,
            ..Default::default()
        };
        engine.add_window_with_native_bounds(
            WindowInfo {
                hwnd,
                title: "native margin context fixture".into(),
                class_name: "TestClass".into(),
                process_id: context.process_id,
                bounds: Rect::new(100, 100, 800, 600),
                state: WindowState::Normal,
                is_visible: true,
            },
            &backend,
            false,
            Some(NativeBoundsSample {
                bounds: NativeBounds {
                    min_width: 400,
                    min_height: 240,
                    max_width: 800,
                    max_height: 600,
                },
                context,
            }),
        );
        // Establish real successful refresh provenance in A after admission,
        // rather than merely inserting an unclassified margin-cache entry.
        assert!(refresh_native_bounds_sample(
            hwnd,
            [416, 250, 816, 610],
            context,
            || Some([7, 2, 9, 8]),
            || Some(context),
        )
        .is_some());
        (engine, backend, context)
    }

    #[test]
    fn native_bounds_margin_context_between_queries_discards_previous_placement() {
        use std::time::{Duration, Instant};
        let hwnd: isize = 0x5EED_0088;
        let (mut engine, backend, before) = native_bounds_margin_context_engine(hwnd);
        let current = NativeBoundsContext {
            dpi: 192,
            style: 0,
            monitor: 2,
            ..before
        };
        let id = crate::utils::WindowId::new(hwnd);
        let now = Instant::now() + Duration::from_secs(3);

        // NativeCache::begin observes A -> B. The application then answers in
        // stable B, but DWM cannot yet measure B's new frame.
        let query = engine.native_bounds_query(id, current, now).unwrap();
        let sample = refresh_native_bounds_sample(
            hwnd,
            [416, 250, 816, 610],
            current,
            || None,
            || Some(current),
        );
        engine.finish_native_bounds_query(query, sample, now, &backend);
        let retained = SHADOW_MARGINS.lock().get(&hwnd).copied();
        let wanted = Rect::new(100, 50, 600, 400);
        let placement = expand_for_shadow_margin(HWND(hwnd as *mut std::ffi::c_void), wanted);
        forget_shadow_margins(hwnd);

        assert_eq!(sample, None, "fresh bounds remain unavailable in B");
        assert_eq!(
            placement, wanted,
            "placement in B must not use A's invisible frame margins"
        );
        assert_eq!(
            retained, None,
            "A's margins must not survive a between-query context transition"
        );
    }

    #[test]
    fn native_bounds_margin_context_between_queries_retains_unchanged_placement() {
        use std::time::{Duration, Instant};
        let hwnd: isize = 0x5EED_0089;
        let (mut engine, backend, context) = native_bounds_margin_context_engine(hwnd);
        let id = crate::utils::WindowId::new(hwnd);
        let now = Instant::now() + Duration::from_secs(3);

        let query = engine.native_bounds_query(id, context, now).unwrap();
        let sample = refresh_native_bounds_sample(
            hwnd,
            [416, 250, 816, 610],
            context,
            || None,
            || Some(context),
        );
        engine.finish_native_bounds_query(query, sample, now, &backend);
        let wanted = Rect::new(100, 50, 600, 400);
        let placement = expand_for_shadow_margin(HWND(hwnd as *mut std::ffi::c_void), wanted);
        forget_shadow_margins(hwnd);

        assert_eq!(sample, None);
        assert_eq!(
            placement,
            Rect::new(93, 48, 616, 410),
            "same-context failure retains the good compensation"
        );
    }

    #[test]
    fn native_bounds_margin_context_between_queries_success_then_return_invalidates_only_owner() {
        use std::time::{Duration, Instant};
        let hwnd: isize = 0x5EED_008A;
        let other_hwnd: isize = 0x5EED_008B;
        let (mut engine, backend, before) = native_bounds_margin_context_engine(hwnd);
        let current = NativeBoundsContext {
            dpi: 192,
            style: 0,
            monitor: 2,
            ..before
        };
        let id = crate::utils::WindowId::new(hwnd);
        let mut now = Instant::now() + Duration::from_secs(3);
        let fresh = [5, 1, 7, 6];
        let other_margins = [3, 0, 3, 3];
        SHADOW_MARGINS.lock().insert(other_hwnd, other_margins);

        let query = engine.native_bounds_query(id, current, now).unwrap();
        assert_eq!(SHADOW_MARGINS.lock().get(&hwnd).copied(), None);
        let sample = refresh_native_bounds_sample(
            hwnd,
            [412, 247, 812, 607],
            current,
            || Some(fresh),
            || Some(current),
        );
        engine.finish_native_bounds_query(query, sample, now, &backend);
        assert!(sample.is_some());
        assert_eq!(SHADOW_MARGINS.lock().get(&hwnd).copied(), Some(fresh));

        // A failed later refresh still in B retains B's newly validated margins.
        now += Duration::from_secs(3);
        let query = engine.native_bounds_query(id, current, now).unwrap();
        let sample = refresh_native_bounds_sample(
            hwnd,
            [412, 247, 812, 607],
            current,
            || None,
            || Some(current),
        );
        engine.finish_native_bounds_query(query, sample, now, &backend);
        assert_eq!(SHADOW_MARGINS.lock().get(&hwnd).copied(), Some(fresh));

        // Returning to A is another context transition, not permission to reuse
        // B's margins or resurrect the earlier A entry.
        let query = engine.native_bounds_query(id, before, now).unwrap();
        let sample = refresh_native_bounds_sample(
            hwnd,
            [416, 250, 816, 610],
            before,
            || None,
            || Some(before),
        );
        engine.finish_native_bounds_query(query, sample, now, &backend);
        let owner_margins = SHADOW_MARGINS.lock().get(&hwnd).copied();
        let unrelated_margins = SHADOW_MARGINS.lock().get(&other_hwnd).copied();
        forget_shadow_margins(hwnd);
        forget_shadow_margins(other_hwnd);

        assert_eq!(sample, None);
        assert_eq!(owner_margins, None);
        assert_eq!(
            unrelated_margins,
            Some(other_margins),
            "context invalidation belongs to one HWND"
        );
    }

    #[test]
    fn test_min_track_width_of_a_window_that_is_not_there_is_none() {
        let handle = BackendHandle::default_for_test();
        assert_eq!(handle.min_track_width(0), None);
        assert_eq!(handle.min_track_width(0x0DEA_D001), None);
    }

    #[test]
    fn test_apply_shadow_margins_puts_the_visible_edges_on_the_target() {
        // The visible rect of the window below must land on (100, 50) 600x400:
        // the frame is 7 px wider on both sides and 7 px taller at the bottom.
        let wanted = Rect::new(100, 50, 600, 400);
        let frame = apply_shadow_margins(wanted, [7, 0, 7, 7]);
        assert_eq!(frame, Rect::new(93, 50, 614, 407));
        // And it is a no-op without margins (WinUI windows have none).
        assert_eq!(apply_shadow_margins(wanted, [0, 0, 0, 0]), wanted);
    }

    /// mark_self_applied for many HWNDs triggers the internal prune when len > 256.
    #[test]
    fn test_self_applied_tracker_bulk_prune() {
        let handle = BackendHandle::default_for_test();

        // Insert 257 stale entries manually.
        {
            let stale = std::time::Instant::now()
                - std::time::Duration::from_millis(SELF_APPLIED_PRUNE_MS as u64 + 1);
            let mut map = handle.self_applied.write();
            for i in 0..257isize {
                map.insert(i, stale);
            }
        }
        assert_eq!(handle.self_applied.read().len(), 257);

        // mark_self_applied triggers the len > 256 prune path, removing stale entries.
        handle.mark_self_applied(9999);
        // After prune all stale entries should be gone; only the fresh one remains.
        let len = handle.self_applied.read().len();
        assert_eq!(
            len, 1,
            "only the freshly-marked hwnd should remain after prune"
        );
    }
}

/// Adjust a target visible-bounds rect to compensate for the invisible DWM
/// drop-shadow margin on Windows 10/11.
///
/// `GetWindowRect` returns the frame including the ~11 px transparent shadow
/// on left/right/bottom (top is usually 0).  `DwmGetWindowAttribute(
/// DWMWA_EXTENDED_FRAME_BOUNDS)` returns the *visible* edges.  We compute the
/// per-side delta from the current window state and apply it as a margin so
/// that after `SetWindowPos(rect.expanded)` the visible edges land at `rect`.
///
/// Without this, configured `inner_gaps` between tiles are eaten by the two
/// adjacent windows' overlapping shadows, making the tiles appear flush.
fn expand_for_shadow_margin(hwnd: HWND, rect: Rect) -> Rect {
    match measured_shadow_margins(hwnd) {
        Some(margins) => apply_shadow_margins(rect, margins),
        // Hidden, minimised or mid-move window, or a custom non-client area:
        // placing it uncompensated is better than guessing.
        None => rect,
    }
}

/// The invisible border of `hwnd` as `[left, top, right, bottom]`: cached, or measured now.
///
/// Reuse the last measurement for placement and refresh it once asynchronous
/// changes to the window or its frame settle.
fn measured_shadow_margins(hwnd: HWND) -> Option<[i32; 4]> {
    let key = hwnd.0 as isize;
    if let Some(margins) = SHADOW_MARGINS.lock().get(&key).copied() {
        return Some(margins);
    }

    let margins = fresh_shadow_margins(hwnd)?;
    SHADOW_MARGINS.lock().insert(key, margins);
    Some(margins)
}

/// Read both native rectangles without consulting or publishing placement cache.
fn fresh_shadow_margins(hwnd: HWND) -> Option<[i32; 4]> {
    fresh_window_frame(hwnd).map(|(_, margins)| margins)
}

fn fresh_window_frame(hwnd: HWND) -> Option<(Rect, [i32; 4])> {
    let mut frame = RECT::default();
    let mut visible = RECT::default();
    let mut after = RECT::default();
    unsafe {
        GetWindowRect(hwnd, &mut frame).ok()?;
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut visible as *mut _ as *mut _,
            std::mem::size_of::<RECT>() as u32,
        )
        .ok()?;
        GetWindowRect(hwnd, &mut after).ok()?;
    }
    if frame != after || frame.right <= frame.left || frame.bottom <= frame.top {
        return None;
    }
    let margins = shadow_margins_from(&frame, &visible)?;
    let frame = Rect::new(
        frame.left,
        frame.top,
        (frame.right - frame.left) as u32,
        (frame.bottom - frame.top) as u32,
    );
    Some((frame, margins))
}

/// Convert the layout's visible frame to the raw rectangle the client passes to
/// SetWindowPos. Avoid both guessing hidden-frame margins and populating the
/// live placement cache from a window we haven't admitted.
pub(crate) fn preview_outer_rect(hwnd: HWND, rect: Rect) -> Option<Rect> {
    fresh_shadow_margins(hwnd).map(|margins| apply_shadow_margins(rect, margins))
}

/// How long to wait for a window to answer `WM_GETMINMAXINFO` (a window that has just been
/// created may be busy for a moment).
const MIN_TRACK_QUERY_TIMEOUT_MS: u32 = 120;

/// The minimum *window* width (`ptMinTrackSize.x`) `hwnd` answers to `WM_GETMINMAXINFO`.
/// `None` when it does not answer: it is gone, it is a window of wiri itself, it is hung
/// (`SMTO_ABORTIFHUNG` returns at once), it belongs to a process wiri may not send messages
/// to, or it is too busy to answer within the timeout.
fn query_min_track_width(hwnd: HWND) -> Option<i32> {
    query_track_bounds(hwnd, MIN_TRACK_QUERY_TIMEOUT_MS).map(|info| info.ptMinTrackSize.x)
}

fn query_track_bounds(
    hwnd: HWND,
    timeout_ms: u32,
) -> Option<windows::Win32::UI::WindowsAndMessaging::MINMAXINFO> {
    use windows::Win32::System::Threading::GetCurrentProcessId;
    use windows::Win32::UI::WindowsAndMessaging::{
        SendMessageTimeoutW, MINMAXINFO, SMTO_ABORTIFHUNG, SMTO_BLOCK, WM_GETMINMAXINFO,
    };

    unsafe {
        if !IsWindow(hwnd).as_bool() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == GetCurrentProcessId() {
            return None;
        }
        // The structure is zeroed: a window that answers sets its own minimum, one that does
        // not leaves 0 (or the system default, which no layout is ever narrower than).
        let mut info = MINMAXINFO::default();
        let mut result = 0usize;
        let answered = SendMessageTimeoutW(
            hwnd,
            WM_GETMINMAXINFO,
            WPARAM(0),
            LPARAM(&mut info as *mut MINMAXINFO as isize),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            timeout_ms,
            Some(&mut result),
        );
        if answered.0 == 0 {
            return None;
        }
        Some(info)
    }
}

fn visible_track_bounds(outer: [i32; 4], margins: [i32; 4]) -> NativeBounds {
    let horizontal = margins[0].max(0).saturating_add(margins[2].max(0));
    let vertical = margins[1].max(0).saturating_add(margins[3].max(0));
    let visible = |size: i32, inset: i32| {
        if size <= 0 || size > 16_384 {
            0
        } else {
            size.saturating_sub(inset).max(0) as u32
        }
    };
    // Track maxima are Windows tracking answers. A DefWindowProc default can
    // appear here too; distinguishing it from an app-authored maximum remains
    // provisional pending the owned default-response fixture evidence.
    NativeBounds {
        min_width: visible(outer[0], horizontal),
        min_height: visible(outer[1], vertical),
        max_width: visible(outer[2], horizontal),
        max_height: visible(outer[3], vertical),
    }
}

fn native_bounds_sample(
    outer: [i32; 4],
    measured_margins: Option<[i32; 4]>,
    context: NativeBoundsContext,
) -> Option<NativeBoundsSample> {
    // A failed DWM measurement cannot convert outer tracking sizes to visible
    // bounds. Fail the sample so the engine retains its last good bounds.
    let margins = measured_margins?;
    Some(NativeBoundsSample {
        bounds: visible_track_bounds(outer, margins),
        context,
    })
}

// The fresh measurement remains private until its native context is validated.
// On transient failure, retain the placement cache only in an unchanged context.
fn refresh_native_bounds_sample(
    hwnd: isize,
    outer: [i32; 4],
    context: NativeBoundsContext,
    measure: impl FnOnce() -> Option<[i32; 4]>,
    current_context: impl FnOnce() -> Option<NativeBoundsContext>,
) -> Option<NativeBoundsSample> {
    let margins = measure();
    if current_context() != Some(context) {
        forget_shadow_margins(hwnd);
        return None;
    }
    let sample = native_bounds_sample(outer, margins, context)?;
    SHADOW_MARGINS.lock().insert(hwnd, margins?);
    Some(sample)
}

/// The visible minimum width of a window that answered `outer` (its minimum window width)
/// and has `border` px of invisible border on its two sides together.  `None` when the
/// answer is nothing, or not plausible (no screen is 16384 px wide).
fn visible_min_width(outer: i32, border: i32) -> Option<u32> {
    const MAX_PLAUSIBLE_PX: i32 = 16_384;
    if outer <= 0 || outer > MAX_PLAUSIBLE_PX {
        return None;
    }
    let visible = outer - border.max(0);
    (visible > 0).then_some(visible as u32)
}

/// Invisible-border margins `[left, top, right, bottom]` per window.
static SHADOW_MARGINS: std::sync::LazyLock<parking_lot::Mutex<HashMap<isize, [i32; 4]>>> =
    std::sync::LazyLock::new(|| parking_lot::Mutex::new(HashMap::new()));

/// Forget the invisible-border margins measured for `hwnd`.  Call it when the window's
/// frame changes (fullscreen strips the caption and sizing border, leaving it restores
/// them): the next placement measures the window again instead of compensating for a
/// border it does not have (or has again).
pub fn forget_shadow_margins(hwnd: isize) {
    SHADOW_MARGINS.lock().remove(&hwnd);
}

/// Margins between the full window rect (`frame`, what `GetWindowRect` reports)
/// and the visible one (`visible`, DWM's extended frame bounds), ordered
/// `[left, top, right, bottom]`.  `None` when the pair is not a plausible
/// measurement: the visible rect must lie inside the frame (give or take a
/// pixel of DPI rounding) and no margin may exceed 32 px - anything else is a
/// hidden or minimised window (DWM reports an empty rect) or a window with a
/// custom non-client area where compensating would hurt more than help.
fn shadow_margins_from(
    frame: &windows::Win32::Foundation::RECT,
    visible: &windows::Win32::Foundation::RECT,
) -> Option<[i32; 4]> {
    if visible.right <= visible.left || visible.bottom <= visible.top {
        return None;
    }
    let raw = [
        visible.left - frame.left,
        visible.top - frame.top,
        frame.right - visible.right,
        frame.bottom - visible.bottom,
    ];
    if raw.iter().all(|m| (-2..=32).contains(m)) {
        Some(raw.map(|m| m.max(0)))
    } else {
        None
    }
}

/// Grow `rect` (the wanted *visible* rectangle) by the invisible margins so
/// that, once the window frame occupies the result, the visible edges land on
/// `rect`.
fn apply_shadow_margins(rect: Rect, margins: [i32; 4]) -> Rect {
    let [left, top, right, bottom] = margins;
    Rect::new(
        rect.loc.x - left,
        rect.loc.y - top,
        rect.size.w.saturating_add((left + right) as u32),
        rect.size.h.saturating_add((top + bottom) as u32),
    )
}

/// Returns the default flags for batched SetWindowPos calls.
/// The `mirror` parameter was removed — it was dead code that produced identical
/// output in both branches.
pub fn swp_flags() -> SET_WINDOW_POS_FLAGS {
    SWP_NOZORDER | SWP_NOACTIVATE
}

pub fn default_flags() -> SET_WINDOW_POS_FLAGS {
    SWP_NOZORDER | SWP_NOACTIVATE
}

/// Return `flags` with SWP_NOSIZE cleared so that SetWindowPos WILL resize the window.
/// Previously this accidentally OR-ed in SWP_NOSIZE (0x0001), inverting the intended meaning.
pub fn with_size(flags: SET_WINDOW_POS_FLAGS) -> SET_WINDOW_POS_FLAGS {
    SET_WINDOW_POS_FLAGS(flags.0 & !SWP_NOSIZE.0)
}

/// Return `flags` with SWP_NOMOVE cleared so that SetWindowPos WILL move the window.
/// Previously this accidentally OR-ed in SWP_NOMOVE (0x0002), inverting the intended meaning.
pub fn with_move(flags: SET_WINDOW_POS_FLAGS) -> SET_WINDOW_POS_FLAGS {
    SET_WINDOW_POS_FLAGS(flags.0 & !SWP_NOMOVE.0)
}
