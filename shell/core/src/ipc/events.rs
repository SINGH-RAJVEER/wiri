//! Applying wiri's event stream to a [`ShellState`] (docs/IPC_PROTOCOL.md §6.2).
//!
//! Events arrive in wiri's adjacent envelope, `{"type":"<name>","data":{...}}`
//! (§3.2).  The state events of §6.2 replace or patch the model, and
//! `shell_config_changed` replaces [`ShellState::config`]; `shell_key` is not
//! state but an action, handed back as [`Applied::Key`]; every other event
//! (wiri's legacy `window_focused`, `workspace_switched`, ..., and
//! `config_loaded`, `window_layouts_changed` which the shell does not use) is
//! ignored.

use serde::Deserialize;
use serde_json::Value;

use crate::config::ShellConfig;
use crate::model::{ShellKey, ShellState, Window, Workspace};

/// What applying one line did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Applied {
    /// A §6.2 event the shell keeps.
    Known,
    /// A claimed key wiri swallowed (`shell_key`); the state is unchanged.
    Key(ShellKey),
    /// Any other event (or a `shell_key` this shell does not know): ignored.
    Ignored,
}

/// The model a subscriber keeps: the [`ShellState`] a bar renders, plus the
/// keyboard layout list that `keyboard_layout_switched` indexes into.
#[derive(Debug, Clone, Default)]
pub(crate) struct Tracker {
    pub(crate) state: ShellState,
    layout_names: Vec<String>,
    layout_idx: Option<usize>,
}

#[derive(Deserialize)]
struct Envelope {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    data: Value,
}

#[derive(Deserialize)]
struct WorkspacesChanged {
    workspaces: Vec<Workspace>,
}

#[derive(Deserialize)]
struct WorkspaceActivated {
    id: u64,
    #[serde(default)]
    focused: bool,
}

#[derive(Deserialize)]
struct WorkspaceActiveWindowChanged {
    workspace_id: u64,
    #[serde(default)]
    active_window_id: Option<u64>,
}

#[derive(Deserialize)]
struct Urgency {
    id: u64,
    urgent: bool,
}

#[derive(Deserialize)]
struct WindowsChanged {
    windows: Vec<Window>,
}

#[derive(Deserialize)]
struct WindowOpenedOrChanged {
    window: Window,
}

#[derive(Deserialize)]
struct WindowClosed {
    /// niri's name (1.1+); 0 from an older daemon.
    #[serde(default)]
    id: u64,
    /// wiri's name; the same number.
    #[serde(default)]
    window_hwnd: Option<i64>,
}

#[derive(Deserialize)]
struct WindowFocusChanged {
    #[serde(default)]
    id: Option<u64>,
}

#[derive(Deserialize)]
struct KeyboardLayouts {
    #[serde(default)]
    names: Vec<String>,
    #[serde(default)]
    current_idx: usize,
}

#[derive(Deserialize)]
struct KeyboardLayoutsChanged {
    keyboard_layouts: KeyboardLayouts,
}

#[derive(Deserialize)]
struct KeyboardLayoutSwitched {
    idx: usize,
}

#[derive(Deserialize)]
struct OverviewOpenedOrClosed {
    is_open: bool,
}

/// `{"config": ShellConfig}` (docs/design/wiri-shell.md, "Config contract").
/// `config` itself is required; its fields all default.
#[derive(Deserialize)]
struct ShellConfigChanged {
    config: ShellConfig,
}

/// `{"key":"volume_up"}`.
#[derive(Deserialize)]
struct ShellKeyEvent {
    key: String,
}

fn parse<T:serde::de::DeserializeOwned>(data: Value) -> Result<T, String> {
    serde_json::from_value(data).map_err(|e| e.to_string())
}

impl Tracker {
    /// Apply one line of the event stream.  `Err` for a line that is not JSON,
    /// not an event envelope, or a known event with a malformed payload; the
    /// state is unchanged then.
    pub(crate) fn apply_line(&mut self, line: &str) -> Result<Applied, String> {
        let envelope: Envelope = serde_json::from_str(line).map_err(|e| e.to_string())?;
        self.apply(&envelope.kind, envelope.data)
    }

    /// Apply one event given its `type` and `data`.
    pub(crate) fn apply(&mut self, kind: &str, data: Value) -> Result<Applied, String> {
        let state = &mut self.state;
        match kind {
            "workspaces_changed" => {
                let e: WorkspacesChanged = parse(data)?;
                state.workspaces = e.workspaces;
            }
            "workspace_activated" => {
                let e: WorkspaceActivated = parse(data)?;
                // niri's EventStreamState: the workspace becomes the active one of
                // its output (the others there are not); when `focused`, it is the
                // only focused workspace.  An unknown id changes nothing.
                let Some(output) = state
                    .workspaces
                    .iter()
                    .find(|w| w.id == e.id)
                    .map(|w| w.output.clone())
                else {
                    return Ok(Applied::Known);
                };
                for ws in &mut state.workspaces {
                    let this = ws.id == e.id;
                    if ws.output == output {
                        ws.is_active = this;
                    }
                    if e.focused {
                        ws.is_focused = this;
                    }
                }
            }
            "workspace_active_window_changed" => {
                let e: WorkspaceActiveWindowChanged = parse(data)?;
                if let Some(ws) = state.workspaces.iter_mut().find(|w| w.id == e.workspace_id) {
                    ws.active_window_id = e.active_window_id;
                }
            }
            "workspace_urgency_changed" => {
                let e: Urgency = parse(data)?;
                if let Some(ws) = state.workspaces.iter_mut().find(|w| w.id == e.id) {
                    ws.is_urgent = e.urgent;
                }
            }
            "windows_changed" => {
                let e: WindowsChanged = parse(data)?;
                state.windows = e.windows;
                state.windows.sort_by_key(|w| w.id);
            }
            "window_opened_or_changed" => {
                let e: WindowOpenedOrChanged = parse(data)?;
                let window = e.window;
                let (id, focused) = (window.id, window.is_focused);
                match state.windows.binary_search_by_key(&id, |w| w.id) {
                    Ok(at) => state.windows[at] = window,
                    Err(at) => state.windows.insert(at, window),
                }
                if focused {
                    for w in state.windows.iter_mut().filter(|w| w.id != id) {
                        w.is_focused = false;
                    }
                }
            }
            "window_closed" => {
                let e: WindowClosed = parse(data)?;
                let id = match (e.id, e.window_hwnd) {
                    (0, Some(hwnd)) => hwnd as u64,
                    (id, _) => id,
                };
                state.windows.retain(|w| w.id != id);
            }
            "window_focus_changed" => {
                let e: WindowFocusChanged = parse(data)?;
                for w in &mut state.windows {
                    w.is_focused = Some(w.id) == e.id;
                }
            }
            "window_urgency_changed" => {
                let e: Urgency = parse(data)?;
                if let Some(w) = state.windows.iter_mut().find(|w| w.id == e.id) {
                    w.is_urgent = e.urgent;
                }
            }
            "overview_opened_or_closed" => {
                let e: OverviewOpenedOrClosed = parse(data)?;
                state.overview_open = e.is_open;
            }
            "keyboard_layouts_changed" => {
                let e: KeyboardLayoutsChanged = parse(data)?;
                self.layout_names = e.keyboard_layouts.names;
                self.layout_idx = Some(e.keyboard_layouts.current_idx);
                self.sync_layout();
            }
            "keyboard_layout_switched" => {
                let e: KeyboardLayoutSwitched = parse(data)?;
                self.layout_idx = Some(e.idx);
                self.sync_layout();
            }
            "shell_config_changed" => {
                let e: ShellConfigChanged = parse(data)?;
                state.config = Some(e.config);
            }
            "shell_key" => {
                let e: ShellKeyEvent = parse(data)?;
                return Ok(ShellKey::from_name(&e.key).map_or(Applied::Ignored, Applied::Key));
            }
            _ => return Ok(Applied::Ignored),
        }
        Ok(Applied::Known)
    }

    fn sync_layout(&mut self) {
        self.state.keyboard_layout = self
            .layout_idx
            .and_then(|idx| self.layout_names.get(idx))
            .cloned();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The §6.2 replay, from the examples in docs/IPC_PROTOCOL.md.
    const REPLAY: &[&str] = &[
        r#"{"type":"workspaces_changed","data":{"workspaces":[
            {"id":4294967296,"idx":1,"name":null,"output":"\\\\.\\DISPLAY1","is_urgent":false,"is_active":true,"is_focused":true,"active_window_id":328756},
            {"id":4294967297,"idx":2,"name":"dev","output":"\\\\.\\DISPLAY1","is_urgent":false,"is_active":false,"is_focused":false,"active_window_id":null},
            {"id":8589934592,"idx":1,"name":null,"output":"\\\\.\\DISPLAY2","is_urgent":false,"is_active":true,"is_focused":false,"active_window_id":null}
        ]}}"#,
        r#"{"type":"windows_changed","data":{"windows":[
            {"id":400000,"title":"Notes","app_id":"notepad.exe","pid":1,"workspace_id":4294967297,"is_focused":false,"is_floating":false,"is_urgent":false,"layout":{"pos_in_scrolling_layout":[1,1],"tile_size":[640.0,704.0],"window_size":[638,702],"tile_pos_in_workspace_view":null,"window_offset_in_tile":[1.0,1.0]},"focus_timestamp":null,"class_name":"Notepad","output":"\\\\.\\DISPLAY1","is_fullscreen":false,"is_maximized":false,"is_minimized":false},
            {"id":328756,"title":"Terminal","app_id":"WindowsTerminal.exe","pid":4242,"workspace_id":4294967296,"is_focused":true,"is_floating":false,"is_urgent":false,"layout":{"pos_in_scrolling_layout":[1,1],"tile_size":[640.0,704.0],"window_size":[638,702],"tile_pos_in_workspace_view":[12.0,12.0],"window_offset_in_tile":[1.0,1.0]},"focus_timestamp":{"secs":12,"nanos":345},"class_name":"CASCADIA_HOSTING_WINDOW_CLASS","output":"\\\\.\\DISPLAY1","is_fullscreen":false,"is_maximized":false,"is_minimized":false}
        ]}}"#,
        r#"{"type":"overview_opened_or_closed","data":{"is_open":false}}"#,
        r#"{"type":"keyboard_layouts_changed","data":{"keyboard_layouts":{"names":["US","German"],"current_idx":0}}}"#,
        r#"{"type":"config_loaded","data":{"failed":false}}"#,
    ];

    fn replayed() -> Tracker {
        let mut t = Tracker::default();
        for line in REPLAY {
            t.apply_line(line).unwrap();
        }
        t
    }

    fn ws(t: &Tracker, id: u64) -> &Workspace {
        t.state.workspaces.iter().find(|w| w.id == id).unwrap()
    }

    fn focused_ids(t: &Tracker) -> Vec<u64> {
        t.state.windows.iter().filter(|w| w.is_focused).map(|w| w.id).collect()
    }

    #[test]
    fn replay_builds_the_whole_state() {
        let t = replayed();
        let s = &t.state;
        assert!(!s.connected, "the tracker never sets `connected`");
        assert_eq!(s.workspaces.len(), 3);
        assert_eq!(ws(&t, 4294967297).label(), "dev");
        assert_eq!(ws(&t, 4294967296).label(), "1");
        // Sorted by ascending id although the daemon's list was not.
        assert_eq!(s.windows.iter().map(|w| w.id).collect::<Vec<_>>(), [328756, 400000]);
        assert_eq!(s.focused_window().unwrap().title.as_deref(), Some("Terminal"));
        assert_eq!(
            s.active_window_on(r"\\.\DISPLAY1").unwrap().app_id.as_deref(),
            Some("WindowsTerminal.exe")
        );
        assert!(!s.overview_open);
        assert_eq!(s.keyboard_layout.as_deref(), Some("US"));
        assert!(s.is_occupied(4294967297));
        assert!(!s.is_occupied(8589934592));
    }

    #[test]
    fn workspace_activated_only_deactivates_the_same_monitor() {
        let mut t = replayed();
        t.apply_line(r#"{"type":"workspace_activated","data":{"id":4294967297,"focused":true}}"#)
            .unwrap();
        assert!(ws(&t, 4294967297).is_active && ws(&t, 4294967297).is_focused);
        assert!(!ws(&t, 4294967296).is_active && !ws(&t, 4294967296).is_focused);
        // The other monitor keeps its active workspace.
        assert!(ws(&t, 8589934592).is_active && !ws(&t, 8589934592).is_focused);

        // Focus moves to DISPLAY2: DISPLAY1 stays active on its workspace.
        t.apply_line(r#"{"type":"workspace_activated","data":{"id":8589934592,"focused":true}}"#)
            .unwrap();
        assert!(ws(&t, 8589934592).is_focused && ws(&t, 8589934592).is_active);
        assert!(ws(&t, 4294967297).is_active && !ws(&t, 4294967297).is_focused);
    }

    #[test]
    fn workspace_activated_without_focus_keeps_the_focused_flags() {
        let mut t = replayed();
        t.apply_line(r#"{"type":"workspace_activated","data":{"id":4294967297,"focused":false}}"#)
            .unwrap();
        assert!(ws(&t, 4294967297).is_active && !ws(&t, 4294967297).is_focused);
        assert!(!ws(&t, 4294967296).is_active);
        assert!(ws(&t, 4294967296).is_focused, "focused flags untouched");
        assert!(ws(&t, 8589934592).is_active);
    }

    #[test]
    fn unknown_workspace_activation_changes_nothing() {
        let mut t = replayed();
        let before = t.state.clone();
        t.apply_line(r#"{"type":"workspace_activated","data":{"id":1,"focused":true}}"#)
            .unwrap();
        assert_eq!(t.state, before);
    }

    #[test]
    fn workspace_active_window_and_urgency() {
        let mut t = replayed();
        t.apply_line(r#"{"type":"workspace_active_window_changed","data":{"workspace_id":4294967296,"active_window_id":null}}"#).unwrap();
        assert_eq!(ws(&t, 4294967296).active_window_id, None);
        t.apply_line(r#"{"type":"workspace_active_window_changed","data":{"workspace_id":4294967297,"active_window_id":400000}}"#).unwrap();
        assert_eq!(ws(&t, 4294967297).active_window_id, Some(400000));
        t.apply_line(r#"{"type":"workspace_urgency_changed","data":{"id":4294967296,"urgent":true}}"#).unwrap();
        assert!(ws(&t, 4294967296).is_urgent);
        t.apply_line(r#"{"type":"workspace_urgency_changed","data":{"id":4294967296,"urgent":false}}"#).unwrap();
        assert!(!ws(&t, 4294967296).is_urgent);
    }

    #[test]
    fn window_opened_or_changed_inserts_sorted_and_takes_focus() {
        let mut t = replayed();
        t.apply_line(r#"{"type":"window_opened_or_changed","data":{"window":{"id":350000,"title":"New","app_id":"x.exe","workspace_id":4294967296,"is_focused":true,"is_floating":true,"is_urgent":false,"output":"\\\\.\\DISPLAY1"}}}"#).unwrap();
        assert_eq!(
            t.state.windows.iter().map(|w| w.id).collect::<Vec<_>>(),
            [328756, 350000, 400000]
        );
        assert_eq!(focused_ids(&t), [350000]);
        assert!(t.state.window(350000).unwrap().is_floating);

        // A change that is not focused replaces in place and leaves focus alone.
        t.apply_line(r#"{"type":"window_opened_or_changed","data":{"window":{"id":328756,"title":"Terminal 2","app_id":"WindowsTerminal.exe","workspace_id":4294967296,"is_focused":false}}}"#).unwrap();
        assert_eq!(t.state.windows.len(), 3);
        assert_eq!(t.state.window(328756).unwrap().title.as_deref(), Some("Terminal 2"));
        assert_eq!(focused_ids(&t), [350000]);
    }

    #[test]
    fn window_focus_changed_is_exclusive_and_null_clears() {
        let mut t = replayed();
        t.apply_line(r#"{"type":"window_focus_changed","data":{"id":400000}}"#).unwrap();
        assert_eq!(focused_ids(&t), [400000]);
        t.apply_line(r#"{"type":"window_focus_changed","data":{"id":null}}"#).unwrap();
        assert!(focused_ids(&t).is_empty());
        assert!(t.state.focused_window().is_none());
    }

    #[test]
    fn window_closed_removes_by_either_name() {
        let mut t = replayed();
        t.apply_line(r#"{"type":"window_closed","data":{"window_hwnd":328756,"id":328756}}"#).unwrap();
        assert!(t.state.window(328756).is_none());
        assert_eq!(t.state.windows.len(), 1);
        // A pre-1.1 daemon only sent `window_hwnd`.
        t.apply_line(r#"{"type":"window_closed","data":{"window_hwnd":400000}}"#).unwrap();
        assert!(t.state.windows.is_empty());
        // Closing an unknown window is harmless.
        t.apply_line(r#"{"type":"window_closed","data":{"window_hwnd":1,"id":1}}"#).unwrap();
    }

    #[test]
    fn window_urgency_and_overview() {
        let mut t = replayed();
        t.apply_line(r#"{"type":"window_urgency_changed","data":{"id":400000,"urgent":true}}"#).unwrap();
        assert!(t.state.window(400000).unwrap().is_urgent);
        t.apply_line(r#"{"type":"overview_opened_or_closed","data":{"is_open":true}}"#).unwrap();
        assert!(t.state.overview_open);
    }

    #[test]
    fn keyboard_layouts_switch_by_index() {
        let mut t = replayed();
        t.apply_line(r#"{"type":"keyboard_layout_switched","data":{"idx":1}}"#).unwrap();
        assert_eq!(t.state.keyboard_layout.as_deref(), Some("German"));
        // Out of range: no name.
        t.apply_line(r#"{"type":"keyboard_layout_switched","data":{"idx":5}}"#).unwrap();
        assert_eq!(t.state.keyboard_layout, None);
        // A new list keeps working with its own index.
        t.apply_line(r#"{"type":"keyboard_layouts_changed","data":{"keyboard_layouts":{"names":["US"],"current_idx":0}}}"#).unwrap();
        assert_eq!(t.state.keyboard_layout.as_deref(), Some("US"));
    }

    #[test]
    fn a_switch_before_any_list_has_no_name() {
        let mut t = Tracker::default();
        t.apply_line(r#"{"type":"keyboard_layout_switched","data":{"idx":0}}"#).unwrap();
        assert_eq!(t.state.keyboard_layout, None);
    }

    #[test]
    fn workspaces_and_windows_changed_replace() {
        let mut t = replayed();
        t.apply_line(r#"{"type":"workspaces_changed","data":{"workspaces":[{"id":7,"idx":1,"output":"\\\\.\\DISPLAY1","is_active":true,"is_focused":true}]}}"#).unwrap();
        assert_eq!(t.state.workspaces.len(), 1);
        assert_eq!(t.state.workspaces[0].active_window_id, None);
        t.apply_line(r#"{"type":"windows_changed","data":{"windows":[]}}"#).unwrap();
        assert!(t.state.windows.is_empty());
    }

    #[test]
    fn other_events_are_ignored() {
        let mut t = replayed();
        let before = t.state.clone();
        for line in [
            r#"{"type":"window_focused","data":{"window_hwnd":328756}}"#,
            r#"{"type":"workspace_switched","data":{"workspace_id":2,"monitor_id":17629372411}}"#,
            r#"{"type":"window_layouts_changed","data":{"changes":[]}}"#,
            r#"{"type":"window_focus_timestamp_changed","data":{"id":328756,"focus_timestamp":{"secs":1,"nanos":2}}}"#,
            r#"{"type":"config_loaded","data":{"failed":true}}"#,
            r#"{"type":"something_new"}"#,
        ] {
            assert_eq!(t.apply_line(line).unwrap(), Applied::Ignored, "{line}");
        }
        assert_eq!(t.state, before);
    }

    #[test]
    fn malformed_lines_are_errors_and_change_nothing() {
        let mut t = replayed();
        let before = t.state.clone();
        for line in [
            "not json",
            "[1,2]",
            r#"{"data":{}}"#,
            r#"{"type":"window_focus_changed","data":{"id":"abc"}}"#,
            r#"{"type":"workspaces_changed","data":{}}"#,
            r#"{"type":"overview_opened_or_closed"}"#,
        ] {
            assert!(t.apply_line(line).is_err(), "{line}");
        }
        assert_eq!(t.state, before);
    }

    #[test]
    fn shell_config_changed_replaces_the_config() {
        use crate::config::{BarPosition, Module};

        let mut t = replayed();
        assert_eq!(t.state.config, None);
        assert_eq!(t.state.config(), &ShellConfig::default(), "defaults until one arrives");

        let applied = t
            .apply_line(r#"{"type":"shell_config_changed","data":{"config":{
                "on":true,"replace_taskbar":true,
                "bar":{"position":"bottom","height":40,"left":["clock"],"center":[],"right":["workspaces","title"]},
                "clock":{"format":"%H:%M:%S"}}}}"#)
            .unwrap();
        assert_eq!(applied, Applied::Known);
        let c = t.state.config.clone().unwrap();
        assert!(c.on && c.replace_taskbar);
        assert_eq!(c.bar.position, BarPosition::Bottom);
        assert_eq!(c.bar.height, 40);
        assert_eq!(c.bar.left, [Module::Clock]);
        assert!(c.bar.center.is_empty());
        assert_eq!(c.bar.right, [Module::Workspaces, Module::Title]);
        assert_eq!(c.clock.format, "%H:%M:%S");
        assert_eq!(t.state.config(), &c);
        // The rest of the state is untouched.
        assert_eq!(t.state.workspaces, replayed().state.workspaces);

        // A later one replaces it whole: omitted fields are the defaults again.
        t.apply_line(r#"{"type":"shell_config_changed","data":{"config":{}}}"#)
            .unwrap();
        assert_eq!(t.state.config, Some(ShellConfig::default()));

        // Other events leave it alone.
        t.apply_line(r#"{"type":"config_loaded","data":{"failed":false}}"#).unwrap();
        t.apply_line(r#"{"type":"windows_changed","data":{"windows":[]}}"#).unwrap();
        assert_eq!(t.state.config, Some(ShellConfig::default()));
    }

    #[test]
    fn a_malformed_shell_config_changes_nothing() {
        let mut t = replayed();
        t.apply_line(r#"{"type":"shell_config_changed","data":{"config":{"bar":{"height":28}}}}"#)
            .unwrap();
        let before = t.state.clone();
        for line in [
            r#"{"type":"shell_config_changed","data":{}}"#,
            r#"{"type":"shell_config_changed"}"#,
            r#"{"type":"shell_config_changed","data":{"config":null}}"#,
            r#"{"type":"shell_config_changed","data":{"config":{"bar":{"height":"tall"}}}}"#,
            r#"{"type":"shell_config_changed","data":{"config":{"bar":{"height":-1}}}}"#,
            r#"{"type":"shell_config_changed","data":{"config":{"bar":{"position":"left"}}}}"#,
            r#"{"type":"shell_config_changed","data":{"config":{"bar":{"left":"clock"}}}}"#,
            r#"{"type":"shell_config_changed","data":{"config":{"bar":{"left":[7]}}}}"#,
            r#"{"type":"shell_config_changed","data":{"config":{"clock":{"format":3}}}}"#,
            r#"{"type":"shell_config_changed","data":{"config":{"replace_taskbar":"yes"}}}"#,
        ] {
            assert!(t.apply_line(line).is_err(), "{line}");
        }
        assert_eq!(t.state, before);
        assert_eq!(t.state.config().bar.height, 28);
    }

    #[test]
    fn an_unknown_module_name_is_kept_as_unknown() {
        use crate::config::Module;

        let mut t = Tracker::default();
        t.apply_line(r#"{"type":"shell_config_changed","data":{"config":{"bar":{
            "left":["workspaces","sparkles"],"center":["from-the-future"],"right":["tray","clock"]}}}}"#)
            .unwrap();
        let bar = &t.state.config().bar;
        assert_eq!(bar.left, [Module::Workspaces, Module::Unknown]);
        assert_eq!(bar.center, [Module::Unknown]);
        assert_eq!(bar.right, [Module::Tray, Module::Clock]);
        assert!(!Module::Unknown.is_implemented());
        assert!(!Module::Tray.is_implemented());
        assert!(Module::Clock.is_implemented());
    }

    #[test]
    fn shell_keys_are_actions_not_state() {
        let mut t = replayed();
        let before = t.state.clone();
        for (name, key) in [
            ("volume_up", ShellKey::VolumeUp),
            ("volume_down", ShellKey::VolumeDown),
            ("volume_mute", ShellKey::VolumeMute),
            ("quick_settings", ShellKey::QuickSettings),
            ("volume_panel", ShellKey::VolumePanel),
            ("show_bar", ShellKey::ShowBar),
            ("launcher", ShellKey::Launcher),
        ] {
            let line = format!(r#"{{"type":"shell_key","data":{{"key":"{name}"}}}}"#);
            assert_eq!(t.apply_line(&line).unwrap(), Applied::Key(key), "{name}");
        }
        // A key from a newer wiri is ignored; a malformed one is an error.
        assert_eq!(
            t.apply_line(r#"{"type":"shell_key","data":{"key":"notification_centre"}}"#)
                .unwrap(),
            Applied::Ignored
        );
        assert!(t.apply_line(r#"{"type":"shell_key","data":{}}"#).is_err());
        assert!(t.apply_line(r#"{"type":"shell_key","data":{"key":3}}"#).is_err());
        assert_eq!(t.state, before);
    }

    #[test]
    fn a_repeated_replay_is_idempotent() {
        // The daemon re-sends the state to a lagging client (§6).
        let mut t = replayed();
        let once = t.state.clone();
        for line in REPLAY {
            t.apply_line(line).unwrap();
        }
        assert_eq!(t.state, once);
    }
}
