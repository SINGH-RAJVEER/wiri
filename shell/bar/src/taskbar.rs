//! Hiding the Windows taskbar while the config's `replace_taskbar` (or the
//! `--hide-taskbar` override) asks for it, switched at runtime.
//!
//! Where the guard lives: in a [`Taskbar`] slot (`Arc<Mutex<..>>`) that `main`
//! owns through a [`TaskbarOwner`] and the store's IPC task shares.  The store
//! decides ([`want_hidden`]) after every state update and calls
//! [`Taskbar::set_wanted`] from its foreground task, outside any gpui update
//! or render (hiding and restoring talk to Explorer, which notifies our app
//! bars).  The guard is created or dropped only when the wish changes.
//!
//! Exit paths: dropping the [`TaskbarOwner`] drops the guard (taskbar shown
//! again) and closes the slot, so nothing re-creates it afterwards.  `main`
//! drops the owner after the event loop, and its declaration order makes a
//! panic unwind out of `main` drop it too.  A crash leaves the guard's state
//! file, which the next start (or `--restore-taskbar`) restores from.

use std::sync::{Arc, Mutex};

use wiri_shell_core::taskbar::TaskbarGuard;
use wiri_shell_core::ShellConfig;

/// Whether the taskbar should be hidden: the CLI's `--hide-taskbar` forces it,
/// else the config decides.  `config` is the config in effect: the last one
/// wiri sent (kept while the daemon restarts), or the defaults (not hidden)
/// before any arrives.
pub fn want_hidden(config: &ShellConfig, forced: bool) -> bool {
    forced || config.replace_taskbar
}

/// The guard's state, generic over the guard so the switching logic is
/// testable without touching the real taskbar.
struct Slot<G> {
    guard: Option<G>,
    /// The last wish acted on.  A failed hide is not retried until the wish
    /// changes, so a broken Explorer is not hammered on every IPC update.
    wanted: bool,
    /// The owner is gone (the process is exiting): never hide again.
    closed: bool,
}

impl<G> Slot<G> {
    fn new() -> Self {
        Self {
            guard: None,
            wanted: false,
            closed: false,
        }
    }

    /// Create or drop the guard when the wish changes.  Returns the guard
    /// to drop, so the caller can drop it outside the lock.
    fn set_wanted(&mut self, want: bool, hide: impl FnOnce() -> anyhow::Result<G>) -> Option<G> {
        if self.closed || self.wanted == want {
            return None;
        }
        self.wanted = want;
        if !want {
            tracing::info!("taskbar: showing it again");
            return self.guard.take();
        }
        match hide() {
            Ok(guard) => {
                tracing::info!("taskbar: hidden");
                self.guard = Some(guard);
            }
            Err(e) => tracing::error!("hiding the taskbar: {e:#}"),
        }
        None
    }

    fn close(&mut self) -> Option<G> {
        self.closed = true;
        self.guard.take()
    }
}

/// A shared handle to the slot.
#[derive(Clone)]
pub struct Taskbar(Arc<Mutex<Slot<TaskbarGuard>>>);

/// `main`'s handle: dropping it restores the taskbar for good.
pub struct TaskbarOwner(Taskbar);

impl Taskbar {
    pub fn new() -> (Taskbar, TaskbarOwner) {
        let taskbar = Taskbar(Arc::new(Mutex::new(Slot::new())));
        (taskbar.clone(), TaskbarOwner(taskbar))
    }

    /// Hide (create the guard) or show (drop it) the taskbar, if that changes
    /// anything.  Call on the UI thread, outside gpui updates.
    pub fn set_wanted(&self, want: bool) {
        let dropped = self
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_wanted(want, TaskbarGuard::hide);
        drop(dropped);
    }
}

impl Drop for TaskbarOwner {
    fn drop(&mut self) {
        let dropped = (self.0).0.lock().unwrap_or_else(|e| e.into_inner()).close();
        if dropped.is_some() {
            tracing::info!("taskbar: restoring on exit");
        }
        drop(dropped);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use super::*;

    #[test]
    fn the_flag_forces_and_the_config_decides_otherwise() {
        let mut config = ShellConfig::default();
        assert!(
            !want_hidden(&config, false),
            "the default keeps the taskbar"
        );
        assert!(want_hidden(&config, true));
        config.replace_taskbar = true;
        assert!(want_hidden(&config, false));
        assert!(want_hidden(&config, true));
        assert!(!want_hidden(ShellConfig::default_ref(), false));
    }

    /// Counts how many fake guards are alive.
    struct Fake(Rc<Cell<i32>>);

    impl Drop for Fake {
        fn drop(&mut self) {
            self.0.set(self.0.get() - 1);
        }
    }

    fn hider(
        alive: &Rc<Cell<i32>>,
        calls: &Rc<Cell<i32>>,
    ) -> impl FnOnce() -> anyhow::Result<Fake> {
        let (alive, calls) = (alive.clone(), calls.clone());
        move || {
            calls.set(calls.get() + 1);
            alive.set(alive.get() + 1);
            Ok(Fake(alive))
        }
    }

    #[test]
    fn the_guard_follows_changes_of_the_wish_only() {
        let alive = Rc::new(Cell::new(0));
        let calls = Rc::new(Cell::new(0));
        let mut slot = Slot::new();

        drop(slot.set_wanted(false, hider(&alive, &calls)));
        assert_eq!((alive.get(), calls.get()), (0, 0), "not wanted at start");

        drop(slot.set_wanted(true, hider(&alive, &calls)));
        assert_eq!((alive.get(), calls.get()), (1, 1));
        // Every IPC update repeats the wish; nothing happens.
        drop(slot.set_wanted(true, hider(&alive, &calls)));
        assert_eq!((alive.get(), calls.get()), (1, 1));

        let dropped = slot.set_wanted(false, hider(&alive, &calls));
        assert!(dropped.is_some());
        assert_eq!(alive.get(), 1, "the caller drops it");
        drop(dropped);
        assert_eq!(alive.get(), 0);

        drop(slot.set_wanted(true, hider(&alive, &calls)));
        assert_eq!((alive.get(), calls.get()), (1, 2));
        drop(slot.close());
        assert_eq!(alive.get(), 0, "closing drops it");
        drop(slot.set_wanted(false, hider(&alive, &calls)));
        drop(slot.set_wanted(true, hider(&alive, &calls)));
        assert_eq!(
            (alive.get(), calls.get()),
            (0, 2),
            "never again once closed"
        );
    }

    #[test]
    fn a_failed_hide_is_retried_only_when_the_wish_changes() {
        let mut slot: Slot<Fake> = Slot::new();
        let calls = Cell::new(0);
        let failing = || {
            calls.set(calls.get() + 1);
            anyhow::bail!("Explorer is gone")
        };
        assert!(slot.set_wanted(true, failing).is_none());
        assert!(slot.set_wanted(true, failing).is_none());
        assert_eq!(calls.get(), 1);
        assert!(slot.set_wanted(false, failing).is_none());
        assert!(slot.set_wanted(true, failing).is_none());
        assert_eq!(calls.get(), 2);
    }
}
