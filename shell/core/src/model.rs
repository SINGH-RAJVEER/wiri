//! The state a bar renders, kept from wiri's event stream.
//!
//! The objects are niri's `Workspace` and `Window` as wiri sends them
//! (docs/IPC_PROTOCOL.md §6.2).  Fields the shell does not use are ignored, and
//! fields wiri may omit default, so a newer daemon never breaks the shell.

use serde::Deserialize;

use crate::config::ShellConfig;

/// A workspace (docs/IPC_PROTOCOL.md §6.2, "Workspace").
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Workspace {
    pub id: u64,
    /// Counted from 1 at the top of its monitor.
    pub idx: u32,
    #[serde(default)]
    pub name: Option<String>,
    /// Monitor device name, e.g. `\\.\DISPLAY1`.
    #[serde(default)]
    pub output: Option<String>,
    #[serde(default)]
    pub is_urgent: bool,
    #[serde(default)]
    pub is_active: bool,
    #[serde(default)]
    pub is_focused: bool,
    #[serde(default)]
    pub active_window_id: Option<u64>,
}

impl Workspace {
    /// The label a bar shows: the name, else the index.
    pub fn label(&self) -> String {
        match &self.name {
            Some(name) if !name.is_empty() => name.clone(),
            _ => self.idx.to_string(),
        }
    }
}

/// A window (docs/IPC_PROTOCOL.md §6.2, "Window"); only the fields the shell uses.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Window {
    /// The HWND as a number.
    pub id: u64,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub app_id: Option<String>,
    #[serde(default)]
    pub workspace_id: Option<u64>,
    #[serde(default)]
    pub is_focused: bool,
    #[serde(default)]
    pub is_floating: bool,
    #[serde(default)]
    pub is_urgent: bool,
    #[serde(default)]
    pub output: Option<String>,
}

/// Everything a bar renders.  Replaced as a whole on every update.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShellState {
    /// The event stream is connected and the state below is current.
    pub connected: bool,
    /// Every workspace of every monitor, in wiri's order.
    pub workspaces: Vec<Workspace>,
    /// Every managed window, by ascending id.
    pub windows: Vec<Window>,
    pub overview_open: bool,
    /// The current keyboard layout's name, if wiri reported one.
    pub keyboard_layout: Option<String>,
    /// The last `shell { }` config wiri sent (`shell_config_changed`); `None`
    /// until one arrives.  Unlike everything above, it is kept while the
    /// daemon is unreachable and across a reconnect until the new daemon sends
    /// its own, so the bar keeps its layout, position and taskbar setting
    /// through a daemon restart instead of flickering to the defaults and back.
    /// Read it through [`ShellState::config`].
    pub config: Option<ShellConfig>,
}

impl ShellState {
    /// The config in effect: the last one wiri sent, else the defaults.
    pub fn config(&self) -> &ShellConfig {
        self.config.as_ref().unwrap_or_else(|| ShellConfig::default_ref())
    }

    /// The workspaces of one monitor, top to bottom.
    pub fn workspaces_on<'a>(&'a self, output: &'a str) -> impl Iterator<Item = &'a Workspace> + 'a {
        let mut list: Vec<&Workspace> = self
            .workspaces
            .iter()
            .filter(move |w| w.output.as_deref() == Some(output))
            .collect();
        list.sort_by_key(|w| w.idx);
        list.into_iter()
    }

    pub fn window(&self, id: u64) -> Option<&Window> {
        self.windows.iter().find(|w| w.id == id)
    }

    /// The window with the keyboard focus, if wiri manages it.
    pub fn focused_window(&self) -> Option<&Window> {
        self.windows.iter().find(|w| w.is_focused)
    }

    /// The active window of the active workspace of one monitor: what that
    /// monitor's bar shows as its title.
    pub fn active_window_on(&self, output: &str) -> Option<&Window> {
        let ws = self
            .workspaces
            .iter()
            .find(|w| w.is_active && w.output.as_deref() == Some(output))?;
        self.window(ws.active_window_id?)
    }

    /// Whether a workspace has any window on it.
    pub fn is_occupied(&self, workspace_id: u64) -> bool {
        self.windows.iter().any(|w| w.workspace_id == Some(workspace_id))
    }
}

/// What a bar asks wiri to do.  Sent on its own connection (an event-stream
/// connection is dedicated to events).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// niri's `FocusWorkspace` with an `Id` reference.
    FocusWorkspace { id: u64 },
    /// niri's `FocusWindow`.
    FocusWindow { id: u64 },
    /// `toggle-overview`.
    ToggleOverview,
    /// wiri's `ShellClaims`: the keys wiri should swallow and report as
    /// [`ShellKey`] events while this connection is open. Replaces the
    /// previous set; an empty list releases them. The IPC client re-sends the
    /// last set after every reconnect.
    ShellClaims(Vec<Claim>),
}

/// A group of keys the shell asks wiri to take from Windows
/// (`{"ShellClaims":{"claims":[...]}}`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Claim {
    /// The volume keys (`volume_up`, `volume_down`, `volume_mute`).
    VolumeKeys,
    /// Win+A (`quick_settings`), Win+Ctrl+V and wiri's volume-flyout action
    /// (`volume_panel`).
    QuickSettings,
    /// Win+T and Win+B (`show_bar`).
    TaskbarKeys,
    /// wiri's `toggle-start-menu` action and a lone Win tap (`launcher`).
    Launcher,
}

impl Claim {
    /// The name on the wire.
    pub fn name(self) -> &'static str {
        match self {
            Claim::VolumeKeys => "volume-keys",
            Claim::QuickSettings => "quick-settings",
            Claim::TaskbarKeys => "taskbar-keys",
            Claim::Launcher => "launcher",
        }
    }
}

/// A claimed key wiri swallowed and reported (`{"type":"shell_key",
/// "data":{"key":"volume_up"}}`). Not state: each one is an action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShellKey {
    VolumeUp,
    VolumeDown,
    VolumeMute,
    QuickSettings,
    VolumePanel,
    ShowBar,
    Launcher,
}

impl ShellKey {
    /// The event's `key`; `None` for a name this shell does not know (a newer
    /// wiri), which is ignored.
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "volume_up" => ShellKey::VolumeUp,
            "volume_down" => ShellKey::VolumeDown,
            "volume_mute" => ShellKey::VolumeMute,
            "quick_settings" => ShellKey::QuickSettings,
            "volume_panel" => ShellKey::VolumePanel,
            "show_bar" => ShellKey::ShowBar,
            "launcher" => ShellKey::Launcher,
            _ => return None,
        })
    }
}
