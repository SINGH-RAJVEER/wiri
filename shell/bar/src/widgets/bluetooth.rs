//! The Bluetooth module (the glyph: muted when off, accent when a device is
//! connected; hidden without an adapter) and its panel (the radio switch and
//! the paired devices with their kind, state and battery). Data: the
//! Bluetooth provider's [`BluetoothState`]. Connecting and disconnecting
//! devices has no public API, so the panel only shows them.

use gpui::{div, prelude::*, AnyElement, App, SharedString};
use wiri_shell_core::providers::bluetooth::{
    BluetoothCommand, BluetoothDevice, BluetoothState, DeviceKind, RadioState,
};

use super::caption;
use crate::components::{switch, Controls};
use crate::icons::{self, Tone};
use crate::services::Services;
use crate::theme::Theme;

fn send(cx: &App, command: BluetoothCommand) {
    cx.global::<Services>().bluetooth.read(cx).send(command);
}

/// The module's glyph and colour; `None` without an adapter.
pub fn icon(state: &BluetoothState) -> Option<(char, Tone)> {
    let on = match state.radio {
        RadioState::Unavailable => return None,
        RadioState::Off => false,
        RadioState::On => true,
    };
    Some(icons::bluetooth(
        on,
        state.devices.iter().any(|d| d.connected),
    ))
}

/// A paired device's glyph.
pub fn device_glyph(kind: DeviceKind) -> char {
    match kind {
        DeviceKind::Audio => icons::HEADPHONE,
        DeviceKind::Input => icons::KEYBOARD,
        DeviceKind::Phone => icons::PHONE,
        DeviceKind::Computer => icons::LAPTOP,
        DeviceKind::Wearable => icons::WATCH,
        DeviceKind::Other => icons::DEVICES,
    }
}

/// What the bar draws; `None` without an adapter.
pub fn module(theme: &Theme, state: &BluetoothState) -> Option<AnyElement> {
    let (glyph, tone) = icon(state)?;
    Some(
        icons::icon(glyph, theme.icon_size)
            .text_color(tone.color(theme))
            .into_any_element(),
    )
}

/// The panel's content.
pub fn panel_body(
    theme: &Theme,
    state: &BluetoothState,
    controls: &mut Controls,
    cx: &App,
) -> AnyElement {
    let mut ids = controls.counter();
    let on = state.radio == RadioState::On;
    let mut body = div().flex().flex_col().gap(theme.space_sm).child(switch(
        theme,
        "radio",
        &ids.next(cx),
        "Bluetooth",
        on,
        |on, cx| send(cx, BluetoothCommand::SetEnabled(on)),
    ));
    if !on {
        return body.into_any_element();
    }
    body = body.child(caption(theme, "Paired devices"));
    if state.devices.is_empty() {
        body = body.child(
            div()
                .px(theme.space_md)
                .text_color(theme.fg_muted)
                .child("No paired devices"),
        );
    }
    for device in &state.devices {
        body = body.child(device_row(theme, device));
    }
    body.into_any_element()
}

fn device_row(theme: &Theme, device: &BluetoothDevice) -> impl IntoElement {
    let status = if device.connected {
        "Connected"
    } else {
        "Paired"
    };
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(theme.space_md)
        .px(theme.space_md)
        .py(theme.space_sm)
        .child(
            icons::icon(device_glyph(device.kind), theme.icon_size_large).text_color(
                if device.connected {
                    theme.accent
                } else {
                    theme.fg_muted
                },
            ),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .truncate()
                        .child(SharedString::from(device.name.clone())),
                )
                .child(
                    div()
                        .text_size(theme.text_size_small)
                        .text_color(theme.fg_muted)
                        .child(status),
                ),
        )
        .when_some(device.battery, |d, percent| {
            d.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme.space_sm)
                    .text_color(theme.fg_muted)
                    .child(icons::icon(
                        icons::battery(percent, false, false),
                        theme.icon_size,
                    ))
                    .child(SharedString::from(format!("{percent}%"))),
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(radio: RadioState, connected: bool) -> BluetoothState {
        BluetoothState {
            radio,
            devices: vec![BluetoothDevice {
                id: "x".into(),
                name: "Buds".into(),
                connected,
                kind: DeviceKind::Audio,
                battery: Some(70),
            }],
        }
    }

    #[test]
    fn icons_by_state() {
        assert_eq!(icon(&state(RadioState::Unavailable, true)), None);
        assert_eq!(
            icon(&state(RadioState::Off, true)),
            Some((icons::BLUETOOTH, Tone::Muted))
        );
        assert_eq!(
            icon(&state(RadioState::On, false)),
            Some((icons::BLUETOOTH, Tone::Normal))
        );
        assert_eq!(
            icon(&state(RadioState::On, true)),
            Some((icons::BLUETOOTH, Tone::Accent))
        );
    }

    #[test]
    fn device_glyphs_are_distinct() {
        let mut all: Vec<char> = [
            DeviceKind::Audio,
            DeviceKind::Input,
            DeviceKind::Phone,
            DeviceKind::Computer,
            DeviceKind::Wearable,
            DeviceKind::Other,
        ]
        .into_iter()
        .map(device_glyph)
        .collect();
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), 6);
    }
}
