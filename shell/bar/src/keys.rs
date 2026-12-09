//! Keys the shell takes from Windows through wiri: which ones to claim
//! ([`claims_for`], sent by the store whenever they change; the IPC client
//! re-sends them after a daemon restart) and what each reported key does
//! ([`run`]).
//!
//! | Claim | When | Key → action |
//! | --- | --- | --- |
//! | `volume-keys` | `osd.volume` | `volume_up`/`volume_down`: ±2 %; `volume_mute`: toggle; the OSD shows the result |
//! | `quick-settings` | a `volume`, `network` or `bluetooth` module | `quick_settings`: the network panel (until a Quick panel exists); `volume_panel`: the volume panel |
//! | `taskbar-keys` | the taskbar is hidden | `show_bar`: reveal the bar, as a workspace switch does |
//! | `launcher` | always | `launcher`: toggle the app launcher |
//!
//! Panels and the bar reveal go to the monitor under the cursor, anchored at
//! the right end of its bar. Idle cost: one foreground task parked on the
//! key channel.

use gpui::{App, AsyncApp};
use wiri_shell_core::config::{Module, ShellConfig};
use wiri_shell_core::providers::audio::{AudioCommand, AudioState};
use wiri_shell_core::{Claim, ShellKey};

use crate::appbar;
use crate::launcher;
use crate::monitors::{self, Rect};
use crate::osd::{self, OsdKind};
use crate::panel::{self, PanelKind, PanelRequest};
use crate::services::Services;
use crate::widgets::volume::WHEEL_STEP;

/// The claims for a config (`None`: wiri sent none yet) and the
/// `--hide-taskbar` override, in a fixed order so equal sets compare equal.
pub fn claims_for(config: Option<&ShellConfig>, hide_taskbar: bool) -> Vec<Claim> {
    let mut claims = Vec::new();
    if let Some(config) = config {
        if config.osd.volume {
            claims.push(Claim::VolumeKeys);
        }
        let bar = &config.bar;
        let quick = bar
            .left
            .iter()
            .chain(&bar.center)
            .chain(&bar.right)
            .any(|m| matches!(m, Module::Volume | Module::Network | Module::Bluetooth));
        if quick {
            claims.push(Claim::QuickSettings);
        }
    }
    if hide_taskbar || config.is_some_and(|c| c.replace_taskbar) {
        claims.push(Claim::TaskbarKeys);
    }
    claims.push(Claim::Launcher);
    claims
}

/// The OSD for a volume key that changes nothing (already at 100 % or 0 %):
/// the provider then reports no change, but the key still deserves feedback,
/// as Windows gives it. `None` when the step will change the volume (the
/// provider's update shows the OSD then).
pub fn osd_at_limit(state: &AudioState, delta: f32) -> Option<OsdKind> {
    let output = state.output.as_ref()?;
    // A step up also unmutes, which is a change.
    let stuck = if delta > 0.0 {
        output.volume >= 0.995 && !output.muted
    } else {
        output.volume <= 0.005
    };
    stuck.then(|| OsdKind::Volume {
        percent: osd::percent_of(output.volume),
        muted: output.muted,
    })
}

/// Act on every key wiri reports, until the channel closes.
pub async fn run(keys: async_channel::Receiver<ShellKey>, cx: &mut AsyncApp) {
    while let Ok(key) = keys.recv().await {
        if cx.update(|cx| handle(key, cx)).is_err() {
            break;
        }
    }
}

fn handle(key: ShellKey, cx: &mut App) {
    match key {
        ShellKey::VolumeUp => step_volume(WHEEL_STEP, cx),
        ShellKey::VolumeDown => step_volume(-WHEEL_STEP, cx),
        ShellKey::VolumeMute => audio(cx, AudioCommand::ToggleMute),
        ShellKey::QuickSettings => open_panel(PanelKind::Network, true, cx),
        ShellKey::VolumePanel => open_panel(PanelKind::Volume, false, cx),
        ShellKey::ShowBar => {
            if let Some((monitor, _)) = monitors::under_cursor() {
                appbar::flash(&monitor.device);
            }
        }
        ShellKey::Launcher => launcher::toggle(cx),
    }
}

fn audio(cx: &App, command: AudioCommand) {
    cx.global::<Services>().audio.read(cx).send(command);
}

fn step_volume(delta: f32, cx: &mut App) {
    let services = cx.global::<Services>();
    let limit = services
        .audio
        .read(cx)
        .state()
        .and_then(|s| osd_at_limit(s, delta));
    let store = services.store().clone();
    audio(cx, AudioCommand::StepVolume(delta));
    let shown = store.read(cx).shell.config().osd.volume && !panel::is_open(PanelKind::Volume, cx);
    if let (Some(kind), true) = (limit, shown) {
        osd::show(kind, cx);
    }
}

/// Open `kind`'s panel on the monitor under the cursor, anchored at the right
/// end of its bar. `toggle`: close it instead when it is the one open there.
fn open_panel(kind: PanelKind, toggle: bool, cx: &mut App) {
    let Some((monitor, _)) = monitors::under_cursor() else {
        return;
    };
    let services = cx.global::<Services>();
    let edge = services.store().read(cx).shell.config().bar.position;
    let Some(bar) = appbar::shown_rect(&monitor.device) else {
        tracing::debug!(device = %monitor.device, "no bar on the monitor under the cursor");
        return;
    };
    let request = PanelRequest {
        kind,
        device: monitor.device,
        anchor: right_end(bar),
        edge,
    };
    if toggle {
        panel::toggle(request, cx);
    } else {
        panel::show(request, cx);
    }
}

/// A one-pixel anchor at the right end of a bar: the panel is then placed
/// against the monitor's right edge, under (or over) the bar.
fn right_end(bar: Rect) -> Rect {
    Rect {
        left: bar.right - 1,
        ..bar
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiri_shell_core::config::{BarConfig, OsdConfig};
    use wiri_shell_core::providers::audio::Endpoint;

    fn config(modules: &[Module], volume_osd: bool, replace_taskbar: bool) -> ShellConfig {
        ShellConfig {
            replace_taskbar,
            bar: BarConfig {
                left: vec![Module::Workspaces],
                center: vec![],
                right: modules.to_vec(),
                ..BarConfig::default()
            },
            osd: OsdConfig {
                volume: volume_osd,
                brightness: false,
            },
            ..ShellConfig::default()
        }
    }

    #[test]
    fn the_launcher_is_always_claimed() {
        assert_eq!(claims_for(None, false), [Claim::Launcher]);
        assert_eq!(
            claims_for(Some(&config(&[Module::Clock], false, false)), false),
            [Claim::Launcher]
        );
    }

    #[test]
    fn claims_follow_the_config() {
        let c = config(&[Module::Volume], true, true);
        assert_eq!(
            claims_for(Some(&c), false),
            [
                Claim::VolumeKeys,
                Claim::QuickSettings,
                Claim::TaskbarKeys,
                Claim::Launcher
            ]
        );
        for m in [Module::Network, Module::Bluetooth] {
            assert!(claims_for(Some(&config(&[m], false, false)), false)
                .contains(&Claim::QuickSettings));
        }
        for m in [Module::Battery, Module::Media, Module::Clock] {
            assert!(!claims_for(Some(&config(&[m], false, false)), false)
                .contains(&Claim::QuickSettings));
        }
        // A module in any zone counts.
        let mut c = config(&[], false, false);
        c.bar.center = vec![Module::Bluetooth];
        assert!(claims_for(Some(&c), false).contains(&Claim::QuickSettings));
        // The OSD option alone claims the volume keys.
        assert_eq!(
            claims_for(Some(&config(&[], true, false)), false),
            [Claim::VolumeKeys, Claim::Launcher]
        );
    }

    #[test]
    fn the_hidden_taskbar_claims_its_keys_even_before_a_config() {
        assert_eq!(
            claims_for(None, true),
            [Claim::TaskbarKeys, Claim::Launcher]
        );
        assert!(claims_for(Some(&config(&[], false, true)), false).contains(&Claim::TaskbarKeys));
        assert!(!claims_for(Some(&config(&[], false, false)), false).contains(&Claim::TaskbarKeys));
    }

    #[test]
    fn the_default_config_claims() {
        // The default bar has volume, network and Bluetooth; the volume OSD is off.
        assert_eq!(
            claims_for(Some(&ShellConfig::default()), false),
            [Claim::QuickSettings, Claim::Launcher]
        );
    }

    fn audio(volume: f32, muted: bool) -> AudioState {
        AudioState {
            output: Some(Endpoint {
                id: "spk".into(),
                name: "Speakers".into(),
                volume,
                muted,
            }),
            ..AudioState::default()
        }
    }

    #[test]
    fn keys_at_a_limit_still_show_the_osd() {
        assert_eq!(
            osd_at_limit(&audio(1.0, false), 0.02),
            Some(OsdKind::Volume {
                percent: 100,
                muted: false
            })
        );
        assert_eq!(
            osd_at_limit(&audio(0.0, true), -0.02),
            Some(OsdKind::Volume {
                percent: 0,
                muted: true
            })
        );
        // Changes the provider will report: no extra OSD.
        assert_eq!(osd_at_limit(&audio(0.5, false), 0.02), None);
        assert_eq!(osd_at_limit(&audio(0.5, false), -0.02), None);
        assert_eq!(osd_at_limit(&audio(1.0, true), 0.02), None, "up unmutes");
        assert_eq!(osd_at_limit(&AudioState::default(), 0.02), None);
    }
}
