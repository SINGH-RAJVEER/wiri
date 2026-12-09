//! Icons: glyphs of the system icon font, so the bar ships no image assets.
//!
//! Windows 11 has `Segoe Fluent Icons`; Windows 10 has `Segoe MDL2 Assets`,
//! which shares the code points used here. [`init`] picks one once at startup
//! from the text system's font list; [`family`] is what an icon element sets
//! as its font.
//!
//! Code points follow Microsoft's reference ("Segoe Fluent Icons font",
//! learn.microsoft.com/windows/apps/design/style/segoe-fluent-icons-font), and
//! each one was drawn from both fonts on Windows 11 to check that it exists
//! and looks right. Where the font has no glyph for a state (Bluetooth off or
//! connected), the selector returns the plain glyph with a [`Tone`] that the
//! widget colours.

use std::sync::OnceLock;

use gpui::{div, prelude::*, App, Div, Hsla, Pixels, SharedString};

use crate::theme::Theme;

/// Windows 11's icon font.
pub const FLUENT: &str = "Segoe Fluent Icons";
/// Windows 10's icon font (same code points for everything below).
pub const MDL2: &str = "Segoe MDL2 Assets";

static FAMILY: OnceLock<SharedString> = OnceLock::new();

/// Choose the icon font from the fonts the system has. Call once at startup.
pub fn init(cx: &App) {
    let names = cx.text_system().all_font_names();
    let family = choose_family(names.iter().map(String::as_str));
    tracing::debug!(%family, "icon font");
    let _ = FAMILY.set(family.into());
}

/// The icon font: Fluent when present, else MDL2 (also before [`init`]).
pub fn family() -> SharedString {
    FAMILY.get().cloned().unwrap_or_else(|| MDL2.into())
}

fn choose_family<'a>(mut names: impl Iterator<Item = &'a str>) -> &'static str {
    if names.any(|n| n.eq_ignore_ascii_case(FLUENT)) {
        FLUENT
    } else {
        MDL2
    }
}

/// How a glyph should be coloured, for states the font has no glyph for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// The normal foreground.
    Normal,
    /// Off or unavailable: the muted foreground.
    Muted,
    /// Active or connected: the accent.
    Accent,
    /// Degraded (connected without internet): the warning colour.
    Warning,
}

impl Tone {
    /// The theme colour for this tone.
    pub fn color(self, theme: &Theme) -> Hsla {
        match self {
            Tone::Normal => theme.fg,
            Tone::Muted => theme.fg_dim,
            Tone::Accent => theme.accent,
            Tone::Warning => theme.warning,
        }
    }
}

/// A glyph element: the icon font, the given size, line height = size so it
/// centres in a row. The caller sets the colour (default: inherited).
pub fn icon(glyph: char, size: Pixels) -> Div {
    div()
        .flex_none()
        .font_family(family())
        .text_size(size)
        .line_height(size)
        .child(SharedString::from(glyph.to_string()))
}

// ---------------------------------------------------------------------------
// Code points
// ---------------------------------------------------------------------------

/// Speaker with a cross (Mute).
pub const MUTE: char = '\u{E74F}';
/// Speaker with 0..=3 waves (Volume0..Volume3).
pub const VOLUME: [char; 4] = ['\u{E992}', '\u{E993}', '\u{E994}', '\u{E995}'];

/// Wi-Fi with 1..=4 bars (Wifi1, Wifi2, Wifi3, Wifi). Wifi1 is the dot only.
pub const WIFI: [char; 4] = ['\u{E872}', '\u{E873}', '\u{E874}', '\u{E701}'];
/// Full Wi-Fi with a cross (WifiError4): on, not connected.
pub const WIFI_DISCONNECTED: char = '\u{EB5E}';
/// Globe with a slash (NetworkOffline): Wi-Fi off and no other connection.
pub const NETWORK_OFFLINE: char = '\u{F384}';
/// Wired connection (Ethernet).
pub const ETHERNET: char = '\u{E839}';

/// Bluetooth. The font has no off/connected variants: see [`bluetooth`].
pub const BLUETOOTH: char = '\u{E702}';
/// Paired-device kinds: Headphone, KeyboardClassic, CellPhone,
/// DeviceLaptopNoPic, Stopwatch (a watch), Devices.
pub const HEADPHONE: char = '\u{E7F6}';
pub const KEYBOARD: char = '\u{E765}';
pub const PHONE: char = '\u{E8EA}';
pub const LAPTOP: char = '\u{E7F8}';
pub const WATCH: char = '\u{E916}';
pub const DEVICES: char = '\u{E772}';
/// A padlock (Lock): a secured Wi-Fi network.
pub const LOCK: char = '\u{E72E}';
/// The power menu: power button, sleep (moon), sign out, restart.
pub const POWER: char = '\u{E7E8}';
pub const SLEEP: char = '\u{E708}';
pub const SIGN_OUT: char = '\u{F3B1}';
pub const RESTART: char = '\u{E777}';
/// A tick (CheckMark): the selected item of a list.
pub const CHECK: char = '\u{E73E}';

/// Battery0..Battery10 (Battery10 sits apart from the rest).
pub const BATTERY: [char; 11] = [
    '\u{E850}', '\u{E851}', '\u{E852}', '\u{E853}', '\u{E854}', '\u{E855}', '\u{E856}', '\u{E857}',
    '\u{E858}', '\u{E859}', '\u{E83F}',
];
/// BatteryCharging0..BatteryCharging10.
pub const BATTERY_CHARGING: [char; 11] = [
    '\u{E85A}', '\u{E85B}', '\u{E85C}', '\u{E85D}', '\u{E85E}', '\u{E85F}', '\u{E860}', '\u{E861}',
    '\u{E862}', '\u{E83E}', '\u{EA93}',
];
/// BatterySaver0..BatterySaver10.
pub const BATTERY_SAVER: [char; 11] = [
    '\u{E863}', '\u{E864}', '\u{E865}', '\u{E866}', '\u{E867}', '\u{E868}', '\u{E869}', '\u{E86A}',
    '\u{E86B}', '\u{EA94}', '\u{EA95}',
];
/// A leaf (Leaf): energy saver.
pub const LEAF: char = '\u{E8BE}';

/// Sun (Brightness) and a smaller sun (LowerBrightness).
pub const BRIGHTNESS: char = '\u{E706}';
pub const BRIGHTNESS_LOW: char = '\u{EC8A}';

pub const PLAY: char = '\u{E768}';
pub const PAUSE: char = '\u{E769}';
pub const NEXT: char = '\u{E893}';
pub const PREVIOUS: char = '\u{E892}';

/// A bell (Ringer): a notification without an app icon.
pub const NOTIFICATION: char = '\u{EA8F}';
/// Magnifier (Search): the launcher's text field.
pub const SEARCH: char = '\u{E721}';
/// A generic app (AppIconDefault), while an app's own icon loads.
pub const APP: char = '\u{ECAA}';
/// Gear (Settings).
pub const SETTINGS: char = '\u{E713}';
/// Chevrons (ChevronUp/Down/Left/Right), for expandable rows; no panel
/// expands rows yet.
#[allow(dead_code)]
pub const CHEVRON_UP: char = '\u{E70E}';
#[allow(dead_code)]
pub const CHEVRON_DOWN: char = '\u{E70D}';
#[allow(dead_code)]
pub const CHEVRON_LEFT: char = '\u{E76B}';
#[allow(dead_code)]
pub const CHEVRON_RIGHT: char = '\u{E76C}';

// ---------------------------------------------------------------------------
// Selection by state
// ---------------------------------------------------------------------------

/// The battery glyph for a charge: the nearest tenth, the charging or saver
/// variant when that applies (charging wins).
pub fn battery(percent: u8, charging: bool, saver: bool) -> char {
    let step = ((percent.min(100) as usize) + 5) / 10;
    if charging {
        BATTERY_CHARGING[step]
    } else if saver {
        BATTERY_SAVER[step]
    } else {
        BATTERY[step]
    }
}

/// The speaker glyph: muted (or at 0) shows the cross; otherwise 1..=3 waves
/// by thirds.
pub fn volume(percent: u8, muted: bool) -> char {
    match percent.min(100) {
        _ if muted => MUTE,
        0 => MUTE,
        1..=33 => VOLUME[1],
        34..=66 => VOLUME[2],
        _ => VOLUME[3],
    }
}

/// Wi-Fi state as the network widget sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WifiIcon {
    /// The radio is off.
    Off,
    /// On, not connected.
    Disconnected,
    /// Connected with this signal quality, 0..=100.
    Signal(u8),
}

/// The Wi-Fi glyph: 1..=4 bars by quarters of the signal quality.
pub fn wifi(state: WifiIcon) -> char {
    match state {
        WifiIcon::Off => NETWORK_OFFLINE,
        WifiIcon::Disconnected => WIFI_DISCONNECTED,
        WifiIcon::Signal(q) => WIFI[(q.min(100) as usize * 4 / 101).min(3)],
    }
}

/// The Bluetooth glyph and how to colour it.
pub fn bluetooth(on: bool, connected: bool) -> (char, Tone) {
    match (on, connected) {
        (false, _) => (BLUETOOTH, Tone::Muted),
        (true, false) => (BLUETOOTH, Tone::Normal),
        (true, true) => (BLUETOOTH, Tone::Accent),
    }
}

/// The brightness glyph: the small sun below half.
pub fn brightness(percent: u8) -> char {
    if percent < 50 {
        BRIGHTNESS_LOW
    } else {
        BRIGHTNESS
    }
}

/// Play when paused, pause when playing.
pub fn play_pause(playing: bool) -> char {
    if playing {
        PAUSE
    } else {
        PLAY
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn family_prefers_fluent() {
        assert_eq!(
            choose_family(["Arial", "segoe fluent icons"].into_iter()),
            FLUENT
        );
        assert_eq!(
            choose_family(["Arial", "Segoe MDL2 Assets"].into_iter()),
            MDL2
        );
        assert_eq!(choose_family(std::iter::empty()), MDL2);
    }

    #[test]
    fn battery_rounds_to_tenths() {
        assert_eq!(battery(0, false, false), BATTERY[0]);
        assert_eq!(battery(4, false, false), BATTERY[0]);
        assert_eq!(battery(5, false, false), BATTERY[1]);
        assert_eq!(battery(54, false, false), BATTERY[5]);
        assert_eq!(battery(95, false, false), '\u{E83F}');
        assert_eq!(battery(100, false, false), '\u{E83F}');
        assert_eq!(battery(255, false, false), '\u{E83F}');
        assert_eq!(battery(100, true, false), '\u{EA93}');
        assert_eq!(
            battery(90, true, true),
            '\u{E83E}',
            "charging wins over saver"
        );
        assert_eq!(battery(20, false, true), BATTERY_SAVER[2]);
    }

    #[test]
    fn battery_tables_are_distinct() {
        let mut all: Vec<char> = BATTERY
            .iter()
            .chain(&BATTERY_CHARGING)
            .chain(&BATTERY_SAVER)
            .copied()
            .collect();
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), 33);
    }

    #[test]
    fn volume_levels() {
        assert_eq!(volume(50, true), MUTE);
        assert_eq!(volume(0, false), MUTE);
        assert_eq!(volume(1, false), VOLUME[1]);
        assert_eq!(volume(33, false), VOLUME[1]);
        assert_eq!(volume(34, false), VOLUME[2]);
        assert_eq!(volume(67, false), VOLUME[3]);
        assert_eq!(volume(100, false), VOLUME[3]);
    }

    #[test]
    fn wifi_levels() {
        assert_eq!(wifi(WifiIcon::Off), NETWORK_OFFLINE);
        assert_eq!(wifi(WifiIcon::Disconnected), WIFI_DISCONNECTED);
        assert_eq!(wifi(WifiIcon::Signal(0)), WIFI[0]);
        assert_eq!(wifi(WifiIcon::Signal(25)), WIFI[0]);
        assert_eq!(wifi(WifiIcon::Signal(26)), WIFI[1]);
        assert_eq!(wifi(WifiIcon::Signal(60)), WIFI[2]);
        assert_eq!(wifi(WifiIcon::Signal(100)), WIFI[3]);
        assert_eq!(wifi(WifiIcon::Signal(200)), WIFI[3]);
    }

    #[test]
    fn other_selectors() {
        assert_eq!(bluetooth(false, true).1, Tone::Muted);
        assert_eq!(bluetooth(true, false), (BLUETOOTH, Tone::Normal));
        assert_eq!(bluetooth(true, true).1, Tone::Accent);
        assert_eq!(brightness(10), BRIGHTNESS_LOW);
        assert_eq!(brightness(80), BRIGHTNESS);
        assert_eq!(play_pause(true), PAUSE);
        assert_eq!(play_pause(false), PLAY);
    }
}
