//! The shared model every bar renders: the latest [`ShellState`] from wiri's
//! event stream (including the config in effect) plus the clock text.  One
//! gpui entity; bars observe it.
//!
//! Idle cost: two foreground tasks, both parked on a future.  The IPC task
//! wakes only when wiri sends an update; the clock task wakes once a minute,
//! on the minute, or once a second when the clock format shows seconds
//! (`%S`).  A bar re-renders only when the store notifies, and the store
//! notifies only when something it holds actually changed.
//!
//! Side effects of a config change, all from the IPC task and outside any
//! gpui update: a new clock format restarts the clock task; a new bar position
//! or height is signalled to the bars task (`NativeEvent::GeometryChanged`),
//! which repositions the app bars; `replace_taskbar` hides or shows the
//! taskbar through [`Taskbar`].

use gpui::{App, AppContext, Context, Entity, Task};
use wiri_shell_core::clock::{self as fmt, Tick};
use wiri_shell_core::ShellState;

use crate::appbar::{Geometry, NativeEvent};
use crate::clock;
use crate::taskbar::{self, Taskbar};

pub struct Store {
    pub shell: ShellState,
    /// The clock module's text, in the config's format.
    pub time: String,
    /// The format `time` and `clock_task` follow.
    clock_format: String,
    /// Wakes on every tick of `clock_format`; replaced (and so cancelled) when
    /// the format changes.
    clock_task: Option<Task<()>>,
}

impl Store {
    /// Create the store and start feeding it.  `bars` receives
    /// `GeometryChanged`; `hide_taskbar` is the `--hide-taskbar` override.
    pub fn start(
        cx: &mut App,
        updates: async_channel::Receiver<ShellState>,
        bars: async_channel::Sender<NativeEvent>,
        taskbar: Taskbar,
        hide_taskbar: bool,
    ) -> Entity<Store> {
        let store = cx.new(|cx| {
            let mut store = Store {
                shell: ShellState::default(),
                time: String::new(),
                clock_format: String::new(),
                clock_task: None,
            };
            store.sync_clock(cx);
            store
        });

        // wiri's event stream → store.
        let weak = store.downgrade();
        cx.spawn(async move |cx| {
            while let Ok(shell) = updates.recv().await {
                let Ok((geometry_changed, want_hidden)) = weak.update(cx, |store, cx| {
                    let changed = store.apply(shell, cx);
                    let want = taskbar::want_hidden(store.shell.config(), hide_taskbar);
                    (changed, want)
                }) else {
                    break;
                };
                if geometry_changed {
                    let _ = bars.try_send(NativeEvent::GeometryChanged);
                }
                taskbar.set_wanted(want_hidden);
            }
            tracing::info!("IPC update channel closed");
        })
        .detach();

        store
    }

    /// The bar geometry in effect.
    pub fn geometry(&self) -> Geometry {
        Geometry::of(&self.shell.config().bar)
    }

    /// Take a new state; `true` when the bar geometry changed.
    fn apply(&mut self, shell: ShellState, cx: &mut Context<Self>) -> bool {
        if self.shell == shell {
            return false;
        }
        tracing::debug!(connected = shell.connected, "shell state changed");
        let before = self.geometry();
        if shell.config != self.shell.config {
            tracing::info!(config = ?shell.config, "shell config changed");
        }
        self.shell = shell;
        self.sync_clock(cx);
        cx.notify();
        self.geometry() != before
    }

    /// (Re)start the clock when the format changed (or on the first call).
    fn sync_clock(&mut self, cx: &mut Context<Self>) {
        let format = &self.shell.config().clock.format;
        if self.clock_task.is_some() && *format == self.clock_format {
            return;
        }
        self.clock_format = format.clone();
        self.time = fmt::format(&self.clock_format, &clock::now());
        let tick = Tick::of(&self.clock_format);
        tracing::debug!(format = %self.clock_format, ?tick, "clock");

        let format = self.clock_format.clone();
        self.clock_task = Some(cx.spawn(async move |this, cx| loop {
            let wait = tick.until_next(&clock::now());
            cx.background_executor().timer(wait).await;
            let time = fmt::format(&format, &clock::now());
            let alive = this.update(cx, |store, cx| {
                if store.time != time {
                    store.time = time;
                    cx.notify();
                }
            });
            if alive.is_err() {
                break;
            }
        }));
    }
}
