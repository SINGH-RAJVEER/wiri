//! Keeping Windows' own notification banners off while the bar draws its
//! pop-ups (`notifications.on && notifications.replace_windows`), switched at
//! runtime, like `taskbar` does for the taskbar.
//!
//! The guard (`wiri_shell_core::banners::BannerGuard`) lives in a
//! [`BannerSlot`] (`Arc<Mutex<..>>`) that `main` owns through a
//! [`BannerOwner`] and the store's IPC task and the pop-ups share.  Creating
//! it (`suppress_all`) and dropping it (restoring) do registry I/O for every
//! app, so both run on a short-lived background thread, never on the UI
//! thread.  [`BannerSlot::suppress`] (an app seen for the first time) does too.
//!
//! The wish is only ever "on" for a config wiri actually sent: the defaults
//! the store uses before one arrives would otherwise rewrite every app's
//! banner setting on a run that is about to be told otherwise.
//!
//! Exit paths: dropping the [`BannerOwner`] restores synchronously (the
//! process is about to end) and closes the slot.  A crash leaves the guard's
//! state file, which the next start (or `--restore-notifications`) restores.

use std::sync::{Arc, Mutex};

use wiri_shell_core::banners::BannerGuard;
use wiri_shell_core::ShellState;

/// Whether Windows' banners should be off for this state: only for a config
/// wiri sent that turns both notification options on.
pub fn want_suppressed(shell: &ShellState) -> bool {
    shell
        .config
        .as_ref()
        .is_some_and(|c| c.notifications.on && c.notifications.replace_windows)
}

#[derive(Default)]
struct Slot {
    guard: Option<BannerGuard>,
    /// The last wish acted on.
    wanted: bool,
    /// The owner is gone: never suppress again.
    closed: bool,
}

/// A shared handle to the guard.
#[derive(Clone, Default)]
pub struct BannerSlot(Arc<Mutex<Slot>>);

/// `main`'s handle: dropping it restores the banners for good.
pub struct BannerOwner(BannerSlot);

impl BannerSlot {
    pub fn new() -> (BannerSlot, BannerOwner) {
        let slot = BannerSlot::default();
        (slot.clone(), BannerOwner(slot))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Slot> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Suppress (create the guard) or restore (drop it) when the wish
    /// changes.  Returns at once; the registry work runs on a thread.
    pub fn set_wanted(&self, want: bool) {
        {
            let mut slot = self.lock();
            if slot.closed || slot.wanted == want {
                return;
            }
            slot.wanted = want;
        }
        let slot = self.clone();
        let spawned = std::thread::Builder::new()
            .name("banner-guard".into())
            .spawn(move || {
                if !want {
                    let guard = slot.lock().guard.take();
                    if guard.is_some() {
                        drop(guard);
                        tracing::info!("notification banners: restored");
                    }
                    return;
                }
                match BannerGuard::suppress_all() {
                    Ok(guard) => {
                        let mut s = slot.lock();
                        // The wish may have changed (or the shell quit) while
                        // this ran; then the guard drops here and restores.
                        if s.wanted && !s.closed && s.guard.is_none() {
                            s.guard = Some(guard);
                            tracing::info!("notification banners: off");
                        }
                    }
                    Err(e) => tracing::error!("turning notification banners off: {e:#}"),
                }
            });
        if let Err(e) = spawned {
            tracing::warn!("banner guard thread: {e}");
        }
    }

    /// Turn off one more app's banner (an app the pop-ups saw first), if
    /// banners are being suppressed.  On a thread.
    pub fn suppress(&self, app_id: &str) {
        if !self.lock().wanted {
            return;
        }
        let (slot, app_id) = (self.clone(), app_id.to_string());
        let _ = std::thread::Builder::new()
            .name("banner-guard".into())
            .spawn(move || {
                if let Some(guard) = slot.lock().guard.as_mut() {
                    if let Err(e) = guard.suppress(&app_id) {
                        tracing::warn!(%app_id, "turning a notification banner off: {e:#}");
                    }
                }
            });
    }
}

impl Drop for BannerOwner {
    fn drop(&mut self) {
        let guard = {
            let mut slot = self.0.lock();
            slot.closed = true;
            slot.guard.take()
        };
        if guard.is_some() {
            tracing::info!("notification banners: restoring on exit");
        }
        drop(guard);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiri_shell_core::config::NotificationsConfig;
    use wiri_shell_core::ShellConfig;

    #[test]
    fn only_a_received_config_with_both_options_suppresses() {
        let mut shell = ShellState::default();
        assert!(
            !want_suppressed(&shell),
            "no config yet: the defaults never suppress"
        );
        shell.config = Some(ShellConfig::default());
        assert!(want_suppressed(&shell), "both default to on");
        shell.config = Some(ShellConfig {
            notifications: NotificationsConfig {
                on: true,
                replace_windows: false,
            },
            ..ShellConfig::default()
        });
        assert!(!want_suppressed(&shell));
        shell.config = Some(ShellConfig {
            notifications: NotificationsConfig {
                on: false,
                replace_windows: true,
            },
            ..ShellConfig::default()
        });
        assert!(!want_suppressed(&shell));
    }
}
