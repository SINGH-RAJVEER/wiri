//! The `shell { }` section of wiri's config, as wiri sends it to the shell.
//!
//! wiri parses and validates the KDL (one file, one reload path, errors in one
//! place) and sends this structure in the `shell_config_changed` event, which is
//! also part of the state a new subscriber is told first.  See
//! docs/design/wiri-shell.md ("Config contract").
//!
//! Wire shape (every field may be omitted; omitted fields take the defaults):
//!
//! ```json
//! {"type":"shell_config_changed","data":{"config":{
//!   "on": true,
//!   "replace_taskbar": false,
//!   "bar": {"position": "top", "height": 32, "autohide": true,
//!           "left": ["workspaces"], "center": ["clock"],
//!           "right": ["media", "network", "bluetooth", "volume", "battery", "power"]},
//!   "clock": {"format": "%a %d %b %H:%M"},
//!   "osd": {"volume": false, "brightness": false},
//!   "notifications": {"on": true, "replace_windows": true}
//! }}}
//! ```

use serde::{Deserialize, Serialize};

/// The whole `shell { }` section.  The default is the shell off, the
/// taskbar kept, and the default bar, clock and OSD settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ShellConfig {
    /// wiri runs (and supervises) wiri-shell.  The shell itself ignores it.
    pub on: bool,
    /// Hide the Windows taskbar while the shell runs.
    pub replace_taskbar: bool,
    pub bar: BarConfig,
    pub clock: ClockConfig,
    pub osd: OsdConfig,
    pub notifications: NotificationsConfig,
}

impl ShellConfig {
    /// A shared `ShellConfig::default()`, to borrow while no config arrived.
    pub fn default_ref() -> &'static ShellConfig {
        static DEFAULT: std::sync::LazyLock<ShellConfig> =
            std::sync::LazyLock::new(ShellConfig::default);
        &DEFAULT
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum BarPosition {
    #[default]
    Top,
    Bottom,
}

/// One bar per monitor; the modules of its three zones, in order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BarConfig {
    pub position: BarPosition,
    /// Logical pixels (scaled by the monitor's DPI).  wiri accepts 16..=128.
    pub height: u32,
    /// Like the Windows taskbar's "automatically hide": the bar reserves no
    /// screen space, slides out when the pointer reaches its edge (and briefly
    /// when the workspace changes), and hides again when the pointer leaves.
    pub autohide: bool,
    pub left: Vec<Module>,
    pub center: Vec<Module>,
    pub right: Vec<Module>,
}

impl Default for BarConfig {
    fn default() -> Self {
        Self {
            position: BarPosition::Top,
            height: 32,
            autohide: true,
            left: vec![Module::Workspaces],
            center: vec![Module::Clock],
            right: vec![
                Module::Media,
                Module::Network,
                Module::Bluetooth,
                Module::Volume,
                Module::Battery,
                Module::Power,
            ],
        }
    }
}

/// A bar module.  The kebab-case name is what the KDL and the wire use.
/// Names wiri does not know are config errors there; a name the shell does not
/// know (a newer wiri) deserialises to `Unknown` and is skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Module {
    Workspaces,
    Title,
    KeyboardLayout,
    Clock,
    // M2 modules (each hidden while its provider has nothing to show).
    Volume,
    Network,
    Bluetooth,
    Battery,
    Media,
    // M3; accepted now so configs written today keep working.
    Tray,
    /// A button whose menu locks, sleeps, signs out, restarts or shuts down.
    Power,
    #[serde(other)]
    Unknown,
}

impl Module {
    /// Whether the bar draws this module yet.  The others (later milestones,
    /// and `Unknown`) are accepted in the config but draw nothing.
    pub fn is_implemented(self) -> bool {
        !matches!(self, Module::Tray | Module::Unknown)
    }

    /// Every name wiri accepts in `left`/`center`/`right`.
    pub const NAMES: &'static [&'static str] = &[
        "workspaces",
        "title",
        "keyboard-layout",
        "clock",
        "volume",
        "network",
        "bluetooth",
        "battery",
        "media",
        "tray",
        "power",
    ];
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClockConfig {
    /// strftime-style: `%H %M %S %I %p %a %A %d %b %B %m %Y %y %e %%`.
    pub format: String,
}

impl Default for ClockConfig {
    fn default() -> Self {
        Self {
            format: "%a %d %b %H:%M".into(),
        }
    }
}

/// Replace the Windows on-screen displays (M2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct OsdConfig {
    pub volume: bool,
    pub brightness: bool,
}

/// `notifications { }`: the shell shows app notifications itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationsConfig {
    /// Show notification pop-ups (read through `UserNotificationListener`).
    pub on: bool,
    /// Turn off Windows' own notification banners while the shell shows
    /// them (restored when the shell stops or this is turned off).
    /// Notifications still reach the Windows notification centre.
    pub replace_windows: bool,
}

impl Default for NotificationsConfig {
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

    #[test]
    fn empty_object_is_default() {
        let c: ShellConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(c, ShellConfig::default());
    }

    #[test]
    fn full_shape_round_trips() {
        let json = r#"{"on":true,"replace_taskbar":true,
            "bar":{"position":"bottom","height":28,"left":["workspaces"],"center":[],"right":["volume","clock","from-the-future"]},
            "clock":{"format":"%a %H:%M"},"osd":{"volume":true,"brightness":false}}"#;
        let c: ShellConfig = serde_json::from_str(json).unwrap();
        assert!(c.on && c.replace_taskbar);
        assert_eq!(c.bar.position, BarPosition::Bottom);
        assert_eq!(c.bar.right, vec![Module::Volume, Module::Clock, Module::Unknown]);
        assert_eq!(c.clock.format, "%a %H:%M");
        assert!(c.osd.volume);
    }

    #[test]
    fn names_match_serde() {
        for name in Module::NAMES {
            let m: Module = serde_json::from_value(serde_json::json!(name)).unwrap();
            assert_ne!(m, Module::Unknown, "{name}");
            assert_eq!(serde_json::to_value(m).unwrap(), serde_json::json!(name));
        }
    }
}
