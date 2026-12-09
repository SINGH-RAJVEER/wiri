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
//! taskbar through [`Taskbar`]; a change of the keys to claim
//! ([`keys::claims_for`]) is sent to wiri (only while connected: the IPC
//! client re-sends the last set itself after a reconnect).

use gpui::{App, AppContext, Context, Entity, Task};
use wiri_shell_core::clock::{self as fmt, Tick};
use wiri_shell_core::ipc::CommandSender;
use wiri_shell_core::{Command, ShellState};

use crate::appbar::{self, Geometry, NativeEvent};
use crate::banner_guard::{self, BannerSlot};
use crate::clock;
use crate::keys;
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

/// The monitors whose active workspace changed between two states, for the
/// autohide flash. Nothing on the first state after connecting (or while
/// disconnected), and nothing for a monitor that just appeared.
pub fn flash_outputs(before: &ShellState, after: &ShellState) -> Vec<String> {
    if !before.connected || !after.connected {
        return Vec::new();
    }
    let active = |state: &ShellState, output: &str| {
        state
            .workspaces
            .iter()
            .find(|w| w.is_active && w.output.as_deref() == Some(output))
            .map(|w| w.id)
    };
    let mut outputs: Vec<String> = Vec::new();
    for ws in &after.workspaces {
        let Some(output) = ws.output.as_deref() else {
            continue;
        };
        if outputs.iter().any(|o| o == output) {
            continue;
        }
        if let (Some(a), Some(b)) = (active(before, output), active(after, output)) {
            if a != b {
                outputs.push(output.to_string());
            }
        }
    }
    outputs
}

impl Store {
    /// Create the store and start feeding it.  `bars` receives
    /// `GeometryChanged`; `hide_taskbar` is the `--hide-taskbar` override;
    /// `commands` takes the claims.
    pub fn start(
        cx: &mut App,
        updates: async_channel::Receiver<ShellState>,
        bars: async_channel::Sender<NativeEvent>,
        taskbar: Taskbar,
        hide_taskbar: bool,
        banners: BannerSlot,
        commands: CommandSender,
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
            // The claims last sent; a new daemon starts with none.
            let mut claimed = Vec::new();
            while let Ok(shell) = updates.recv().await {
                let Ok((geometry_changed, want_hidden, flashes, quiet, claims)) =
                    weak.update(cx, |store, cx| {
                        let flashes = flash_outputs(&store.shell, &shell);
                        let changed = store.apply(shell, cx);
                        let want = taskbar::want_hidden(store.shell.config(), hide_taskbar);
                        let quiet = banner_guard::want_suppressed(&store.shell);
                        let claims = store.shell.connected.then(|| {
                            keys::claims_for(store.shell.config.as_ref(), hide_taskbar)
                        });
                        (changed, want, flashes, quiet, claims)
                    })
                else {
                    break;
                };
                if let Some(claims) = claims.filter(|c| *c != claimed) {
                    tracing::info!(?claims, "claiming keys");
                    claimed.clone_from(&claims);
                    commands.send(Command::ShellClaims(claims));
                }
                // An autohidden bar shows briefly where the workspace changed.
                for device in &flashes {
                    appbar::flash(device);
                }
                if geometry_changed {
                    let _ = bars.try_send(NativeEvent::GeometryChanged);
                }
                taskbar.set_wanted(want_hidden);
                banners.set_wanted(quiet);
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

#[cfg(test)]
mod tests {
    use super::*;
    use wiri_shell_core::Workspace;

    fn ws(id: u64, output: &str, active: bool) -> Workspace {
        Workspace {
            id,
            idx: id as u32,
            name: None,
            output: Some(output.into()),
            is_urgent: false,
            is_active: active,
            is_focused: false,
            active_window_id: None,
        }
    }

    fn state(connected: bool, workspaces: Vec<Workspace>) -> ShellState {
        ShellState {
            connected,
            workspaces,
            ..ShellState::default()
        }
    }

    const A: &str = "DISPLAY1";
    const B: &str = "DISPLAY2";

    #[test]
    fn only_monitors_whose_active_workspace_changed_flash() {
        let before = state(true, vec![ws(1, A, true), ws(2, A, false), ws(3, B, true)]);
        let after = state(true, vec![ws(1, A, false), ws(2, A, true), ws(3, B, true)]);
        assert_eq!(flash_outputs(&before, &after), vec![A.to_string()]);
        assert!(flash_outputs(&before, &before).is_empty());

        // Both monitors switch.
        let both = state(true, vec![ws(1, A, false), ws(2, A, true), ws(4, B, true)]);
        assert_eq!(
            flash_outputs(&before, &both),
            vec![A.to_string(), B.to_string()]
        );
    }

    #[test]
    fn nothing_on_connect_disconnect_or_a_new_monitor() {
        let first = state(true, vec![ws(1, A, true)]);
        assert!(flash_outputs(&ShellState::default(), &first).is_empty());
        let other = state(true, vec![ws(2, A, true)]);
        assert!(flash_outputs(&state(false, vec![ws(1, A, true)]), &other).is_empty());
        assert!(flash_outputs(&first, &state(false, vec![ws(2, A, true)])).is_empty());
        // A monitor that appears has no "before".
        let plugged = state(true, vec![ws(1, A, true), ws(5, B, true)]);
        assert!(flash_outputs(&first, &plugged).is_empty());
    }
}
