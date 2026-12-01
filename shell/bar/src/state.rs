//! The shared model every bar renders: the latest [`ShellState`] from wiri's
//! event stream plus the clock.  One gpui entity; bars observe it.
//!
//! Idle cost: two foreground tasks, both parked on a future.  The IPC task
//! wakes only when wiri sends an update; the clock task wakes once a minute,
//! on the minute.  A bar re-renders only when the store notifies, and the store
//! notifies only when something it holds actually changed.

use gpui::{App, AppContext, Entity};
use wiri_shell_core::ShellState;

use crate::clock::Now;

pub struct Store {
    pub shell: ShellState,
    /// `HH:MM`.
    pub time: String,
}

impl Store {
    /// Create the store and start feeding it.
    pub fn start(cx: &mut App, updates: async_channel::Receiver<ShellState>) -> Entity<Store> {
        let store = cx.new(|_| Store {
            shell: ShellState::default(),
            time: Now::local().hhmm(),
        });

        // wiri's event stream → store.
        let weak = store.downgrade();
        cx.spawn(async move |cx| {
            while let Ok(shell) = updates.recv().await {
                let alive = weak.update(cx, |store, cx| {
                    if store.shell != shell {
                        tracing::debug!(connected = shell.connected, "shell state changed");
                        store.shell = shell;
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
            tracing::info!("IPC update channel closed");
        })
        .detach();

        // Clock: sleep to the next minute boundary, render, repeat.
        let weak = store.downgrade();
        cx.spawn(async move |cx| loop {
            let wait = Now::local().until_next_minute();
            cx.background_executor().timer(wait).await;
            let time = Now::local().hhmm();
            let alive = weak.update(cx, |store, cx| {
                if store.time != time {
                    store.time = time;
                    cx.notify();
                }
            });
            if alive.is_err() {
                break;
            }
        })
        .detach();

        store
    }
}
