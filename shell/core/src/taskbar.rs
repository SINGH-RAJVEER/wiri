//! Hiding and restoring the Windows taskbar, so a wiri-shell bar can replace it.
//!
//! CONTRACT (the bar crate depends on exactly this surface):
//!
//! ```ignore
//! let guard = wiri_shell_core::taskbar::TaskbarGuard::hide()?; // hides every taskbar
//! // ... keeps them hidden across Explorer restarts and display changes ...
//! drop(guard);                                                 // restores them as they were
//! wiri_shell_core::taskbar::restore_after_crash()?;            // undo a previous run that died
//! ```
//!
//! How it works:
//!
//! - [`TaskbarGuard::hide`] records the auto-hide setting (`ABM_GETSTATE`) and
//!   the visibility of `Shell_TrayWnd` and every `Shell_SecondaryTrayWnd` in
//!   `%LOCALAPPDATA%\wiri\shell-taskbar-state.json` *before* changing anything,
//!   then turns auto-hide on (so the taskbar gives up its work area) and hides
//!   every taskbar window.
//! - A keeper thread with a hidden top-level window re-hides them on
//!   `"TaskbarCreated"` (Explorer restarted), `WM_DISPLAYCHANGE` (a monitor
//!   came or went), and `EVENT_OBJECT_SHOW` for a taskbar window (Explorer
//!   showed one again).  Re-hides are rate-limited so it can't fight Explorer
//!   in a tight loop.  It also restores on `WM_ENDSESSION`, since a logoff may
//!   kill the process before the guard drops.
//! - Dropping the guard stops the thread, shows the windows that were visible,
//!   puts back the auto-hide setting and deletes the state file.
//! - [`restore_after_crash`] does the same from the state file a run that died
//!   left behind.
//!
//! `TaskbarGuard` is `Send` (not `Sync`; it has no `&self` methods).  At most one guard is alive per
//! process; a second `hide()` fails.

mod state;
mod win32;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::Context as _;

use state::{choose_original, read_state, remove_state, state_file_path, write_state, SavedState};

/// Whether a guard is alive in this process.
static ACTIVE: AtomicBool = AtomicBool::new(false);

/// Keeps the Windows taskbars hidden while alive.
pub struct TaskbarGuard {
    keeper: Option<win32::Keeper>,
    shared: Arc<win32::Shared>,
}

impl TaskbarGuard {
    pub fn hide() -> anyhow::Result<Self> {
        if ACTIVE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            anyhow::bail!("the taskbar is already hidden by this process");
        }
        let result = Self::hide_inner();
        if result.is_err() {
            ACTIVE.store(false, Ordering::Release);
        }
        result
    }

    fn hide_inner() -> anyhow::Result<Self> {
        let path = state_file_path()?;

        // Record first, change later.
        let observed = SavedState::new(win32::appbar_state(), win32::find_taskbars());
        let existing = match read_state(&path) {
            Ok(existing) => existing,
            Err(e) => {
                // A leftover we can't read: the windows were probably hidden by
                // that run, so restore shows them all and leaves auto-hide be.
                tracing::warn!("taskbar: ignoring unreadable state file: {e:#}");
                Some(SavedState::unknown())
            }
        };
        if existing.is_some() {
            tracing::info!(
                "taskbar: a previous run did not restore the taskbar; keeping its record"
            );
        }
        let original = choose_original(existing, observed);
        write_state(&path, &original).context("saving the taskbar state")?;
        tracing::info!(appbar = ?original.appbar_state, windows = ?original.windows, "taskbar: hiding");

        let shared = Arc::new(win32::Shared::new(original, path));
        let keeper = match win32::Keeper::spawn(shared.clone()) {
            Ok(k) => k,
            Err(e) => {
                // Nothing changed yet (or a leftover from a crash is undone).
                if let Err(re) = shared.restore() {
                    tracing::warn!("taskbar: restore after failed start: {re:#}");
                }
                return Err(e.context("starting the taskbar keeper"));
            }
        };
        shared.rehide(true);
        Ok(Self {
            keeper: Some(keeper),
            shared,
        })
    }
}

impl Drop for TaskbarGuard {
    fn drop(&mut self) {
        if let Some(keeper) = self.keeper.take() {
            keeper.stop();
        }
        if let Err(e) = self.shared.restore() {
            tracing::warn!("taskbar: restore: {e:#}");
        }
        ACTIVE.store(false, Ordering::Release);
    }
}

/// Restore the taskbar if a previous run hid it and did not restore it.
///
/// Does nothing if there is no state file, or while a [`TaskbarGuard`] is
/// alive in this process.  Call it before [`TaskbarGuard::hide`], from a single
/// wiri-shell instance: it can't tell a dead run from another live instance.
pub fn restore_after_crash() -> anyhow::Result<()> {
    if ACTIVE.load(Ordering::Acquire) {
        return Ok(());
    }
    let path = state_file_path()?;
    match read_state(&path) {
        Ok(None) => Ok(()),
        Ok(Some(saved)) => {
            tracing::info!(pid = saved.pid, "taskbar: restoring after a previous run");
            win32::restore_from(&saved);
            remove_state(&path)
        }
        Err(e) => {
            // Best effort: show every taskbar, leave auto-hide as it is, and
            // drop the file so this doesn't repeat on every start.
            win32::restore_from(&SavedState::unknown());
            remove_state(&path)?;
            Err(e.context("the taskbar state file was unreadable; showed the taskbar but left the auto-hide setting as it is"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send<T: Send>() {}

    #[test]
    fn guard_is_send() {
        assert_send::<TaskbarGuard>();
    }

    /// MANUAL ONLY: really hides the taskbar for five seconds, then restores it.
    /// Run on a machine where that is fine, with
    /// `WIRI_SHELL_LIVE_TASKBAR_TEST=1 cargo test -p wiri-shell-core live_hide_and_restore -- --ignored --nocapture`.
    /// While it runs, try restarting Explorer or plugging in a monitor.
    #[test]
    #[ignore = "changes the real taskbar; manual only"]
    fn live_hide_and_restore() {
        assert_eq!(
            std::env::var("WIRI_SHELL_LIVE_TASKBAR_TEST").as_deref(),
            Ok("1"),
            "set WIRI_SHELL_LIVE_TASKBAR_TEST=1 to really hide the taskbar"
        );
        let before = (win32::appbar_state(), win32::find_taskbars());
        let guard = TaskbarGuard::hide().expect("hide");
        assert!(TaskbarGuard::hide().is_err(), "second guard must fail");
        std::thread::sleep(std::time::Duration::from_secs(5));
        drop(guard);
        std::thread::sleep(std::time::Duration::from_millis(500));
        let after = (win32::appbar_state(), win32::find_taskbars());
        assert_eq!(
            before.0 & state::ABS_AUTOHIDE,
            after.0 & state::ABS_AUTOHIDE
        );
        assert_eq!(
            before.1.iter().filter(|w| w.visible).count(),
            after.1.iter().filter(|w| w.visible).count()
        );
        assert!(!state_file_path().unwrap().exists());
    }
}
