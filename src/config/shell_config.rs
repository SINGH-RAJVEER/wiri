//! The `shell { }` section: wiri-shell's bar, clock, OSD and notification options, and whether
//! wiri runs the shell at all.
//!
//! wiri parses and validates the section (one file, one reload path, errors in one place) and
//! sends it to the shell as `{"type":"shell_config_changed","data":{"config":ShellConfig}}`.
//! The shape is the shell's contract: `shell/core/src/config.rs` (`ShellConfig`).  The field
//! names, the defaults and the module names here must match it; the tests below read that file
//! and fail when the two drift apart.

use serde::{Deserialize, Serialize};

/// The whole `shell { }` section, in the shape it is sent to the shell.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShellConfig {
    /// wiri runs (and supervises) `wiri-shell.exe`.  Off without a `shell { }` section.
    pub on: bool,
    /// Hide the Windows taskbar while the shell runs.
    pub replace_taskbar: bool,
    pub bar: ShellBarConfig,
    pub clock: ShellClockConfig,
    pub osd: ShellOsdConfig,
    pub notifications: ShellNotificationsConfig,
}

impl Default for ShellConfig {
    fn default() -> Self {
        Self {
            on: false,
            replace_taskbar: false,
            bar: ShellBarConfig::default(),
            clock: ShellClockConfig::default(),
            osd: ShellOsdConfig::default(),
            notifications: ShellNotificationsConfig::default(),
        }
    }
}

/// The edge of the monitor the bar sits on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ShellBarPosition {
    #[default]
    Top,
    Bottom,
}

impl ShellBarPosition {
    pub const NAMES: &'static [&'static str] = &["top", "bottom"];

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "top" => Some(Self::Top),
            "bottom" => Some(Self::Bottom),
            _ => None,
        }
    }
}

/// `bar { }`: one bar per monitor, and the modules of its three zones, in order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShellBarConfig {
    pub position: ShellBarPosition,
    /// Logical pixels, [`BAR_HEIGHT_MIN`]..=[`BAR_HEIGHT_MAX`].
    pub height: u32,
    /// Hide the bar until the pointer reaches its edge (reserves no screen space).
    pub autohide: bool,
    pub left: Vec<ShellModule>,
    pub center: Vec<ShellModule>,
    pub right: Vec<ShellModule>,
}

pub const BAR_HEIGHT_MIN: u32 = 16;
pub const BAR_HEIGHT_MAX: u32 = 128;

impl Default for ShellBarConfig {
    fn default() -> Self {
        Self {
            position: ShellBarPosition::Top,
            height: 32,
            autohide: true,
            left: vec![ShellModule::Workspaces],
            center: vec![ShellModule::Clock],
            right: vec![
                ShellModule::Media,
                ShellModule::Network,
                ShellModule::Bluetooth,
                ShellModule::Volume,
                ShellModule::Battery,
                ShellModule::Power,
            ],
        }
    }
}

/// A bar module.  The kebab-case name is what the KDL and the wire use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ShellModule {
    Workspaces,
    Title,
    KeyboardLayout,
    Clock,
    Volume,
    Network,
    Bluetooth,
    Battery,
    Media,
    Tray,
    Power,
}

/// Every module name wiri accepts in `left`/`center`/`right`, with its module.
///
/// Keep in step with `Module::NAMES` in `shell/core/src/config.rs`
/// (`module_names_match_the_shell_contract` checks it).
const MODULES: &[(&str, ShellModule)] = &[
    ("workspaces", ShellModule::Workspaces),
    ("title", ShellModule::Title),
    ("keyboard-layout", ShellModule::KeyboardLayout),
    ("clock", ShellModule::Clock),
    ("volume", ShellModule::Volume),
    ("network", ShellModule::Network),
    ("bluetooth", ShellModule::Bluetooth),
    ("battery", ShellModule::Battery),
    ("media", ShellModule::Media),
    ("tray", ShellModule::Tray),
    ("power", ShellModule::Power),
];

impl ShellModule {
    /// Every name wiri accepts, in the order of `Module::NAMES` in the shell.
    pub fn names() -> impl Iterator<Item = &'static str> {
        MODULES.iter().map(|(name, _)| *name)
    }

    pub fn from_name(name: &str) -> Option<Self> {
        MODULES
            .iter()
            .find(|(known, _)| *known == name)
            .map(|(_, module)| *module)
    }

    pub fn name(self) -> &'static str {
        MODULES
            .iter()
            .find(|(_, module)| *module == self)
            .map(|(name, _)| *name)
            .expect("every module has a name")
    }
}

/// `clock { format "..." }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShellClockConfig {
    /// strftime-style; never empty.
    pub format: String,
}

impl Default for ShellClockConfig {
    fn default() -> Self {
        Self {
            format: "%a %d %b %H:%M".into(),
        }
    }
}

/// `osd { volume; brightness }`: replace the Windows on-screen displays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ShellOsdConfig {
    pub volume: bool,
    pub brightness: bool,
}

/// `notifications { on; replace-windows }`: the shell shows app notifications itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShellNotificationsConfig {
    pub on: bool,
    /// Turn off Windows' own banners while the shell shows notifications.
    pub replace_windows: bool,
}

impl Default for ShellNotificationsConfig {
    fn default() -> Self {
        Self {
            on: true,
            replace_windows: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    /// The shell's side of the contract.
    const CONTRACT: &str = include_str!("../../shell/core/src/config.rs");

    #[test]
    fn module_names_match_the_shell_contract() {
        let start = CONTRACT
            .find("pub const NAMES")
            .expect("shell/core/src/config.rs declares Module::NAMES");
        let rest = &CONTRACT[start..];
        let list = &rest[..rest.find("];").expect("NAMES ends with `];`")];
        let theirs: Vec<&str> = list.split('"').skip(1).step_by(2).collect();
        let ours: Vec<&str> = ShellModule::names().collect();
        assert_eq!(
            ours, theirs,
            "wiri's module list and the shell's Module::NAMES differ"
        );
    }

    #[test]
    fn module_names_are_the_serde_names() {
        for name in ShellModule::names() {
            let module = ShellModule::from_name(name).unwrap();
            assert_eq!(module.name(), name);
            assert_eq!(serde_json::to_value(module).unwrap(), json!(name));
            let back: ShellModule = serde_json::from_value(json!(name)).unwrap();
            assert_eq!(back, module);
        }
        assert_eq!(ShellModule::from_name("clok"), None);
    }

    /// The JSON example in the contract's module comment is `on: true` with every other field at
    /// its default: wiri's defaults and field names must produce exactly that object.
    #[test]
    fn defaults_and_field_names_match_the_documented_wire_shape() {
        let mut example = String::new();
        let mut inside = false;
        for line in CONTRACT.lines() {
            let line = line.trim_start().trim_start_matches("//!").trim();
            if line.starts_with("```json") {
                inside = true;
            } else if inside && line.starts_with("```") {
                break;
            } else if inside {
                example.push_str(line);
            }
        }
        let event: Value = serde_json::from_str(&example).expect("the documented example parses");
        assert_eq!(event["type"], "shell_config_changed");
        let config = ShellConfig {
            on: true,
            ..ShellConfig::default()
        };
        assert_eq!(
            serde_json::to_value(&config).unwrap(),
            event["data"]["config"]
        );
    }

    #[test]
    fn an_empty_object_is_the_default_and_the_default_is_off() {
        let config: ShellConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(config, ShellConfig::default());
        assert!(!config.on);
        assert!(!config.replace_taskbar);
    }
}
