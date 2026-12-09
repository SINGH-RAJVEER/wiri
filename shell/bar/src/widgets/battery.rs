//! The battery module (icon and percent on the bar) and its panel (display
//! brightness, charge, a level bar, charging state, time left, energy saver).
//! Data: the power provider's [`PowerState`], and the brightness provider's
//! [`BrightnessState`] for the sliders (the panel keeps that provider running
//! while it is open). Hidden when there is no battery.

use gpui::{div, prelude::*, AnyElement, App, FontWeight, SharedString};
use wiri_shell_core::providers::brightness::{BrightnessCommand, BrightnessState};
use wiri_shell_core::providers::power::{Battery, PowerState};

use super::{level_bar, row};
use crate::components::{slider, Controls};
use crate::icons;
use crate::services::Services;
use crate::theme::Theme;

/// What the bar draws: the battery glyph and the percent. `None` without a
/// battery.
pub fn module(theme: &Theme, state: &PowerState) -> Option<AnyElement> {
    let battery = state.battery.as_ref()?;
    Some(
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(theme.space_sm)
            .child(icons::icon(
                icons::battery(battery.percent, battery.charging, state.saver),
                theme.icon_size,
            ))
            .child(SharedString::from(format!("{}%", battery.percent)))
            .into_any_element(),
    )
}

/// One brightness slider per display, the built-in one first.
fn brightness_rows(
    theme: &Theme,
    brightness: &BrightnessState,
    controls: &mut Controls,
    cx: &App,
) -> Option<AnyElement> {
    if brightness.displays.is_empty() {
        return None;
    }
    let named = brightness.displays.len() > 1;
    let mut ids = controls.counter();
    let mut rows = div().flex().flex_col().gap(theme.space_sm);
    for (i, display) in brightness.displays.iter().enumerate() {
        let id = display.id.clone();
        rows = rows
            .when(named, |d| {
                d.child(
                    div()
                        .text_size(theme.text_size_small)
                        .text_color(theme.fg_muted)
                        .child(SharedString::from(display.name.clone())),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme.space_md)
                    .child(icons::icon(
                        icons::brightness(display.percent),
                        theme.icon_size_large,
                    ))
                    .child(slider(
                        theme,
                        ("brightness", i),
                        &ids.next(cx),
                        display.percent,
                        false,
                        move |percent, cx| {
                            cx.global::<Services>().brightness.read(cx).send(
                                BrightnessCommand::Set {
                                    id: id.clone(),
                                    percent,
                                },
                            )
                        },
                    )),
            );
    }
    Some(rows.into_any_element())
}

/// The panel's content.
pub fn panel_body(
    theme: &Theme,
    state: &PowerState,
    brightness: Option<&BrightnessState>,
    controls: &mut Controls,
    cx: &App,
) -> AnyElement {
    let Some(battery) = &state.battery else {
        return div().into_any_element();
    };
    let sliders = brightness.and_then(|b| brightness_rows(theme, b, controls, cx));
    let headline = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(theme.space_md)
        .child(icons::icon(
            icons::battery(battery.percent, battery.charging, state.saver),
            theme.icon_size_large,
        ))
        .child(
            div()
                .text_size(theme.text_size_large)
                .font_weight(FontWeight::SEMIBOLD)
                .child(SharedString::from(format!("{}%", battery.percent))),
        )
        .child(
            div()
                .flex_1()
                .flex()
                .justify_end()
                .text_color(theme.fg_muted)
                .child(status(battery, state.on_ac)),
        );

    let mut body = div()
        .flex()
        .flex_col()
        .gap(theme.panel_gap)
        .children(sliders)
        .child(headline)
        .child(level_bar(theme, battery.percent, theme.level_fill));
    if let Some(minutes) = battery.minutes_left {
        body = body.child(row(
            theme,
            "Time left",
            SharedString::from(time_left(minutes)),
        ));
    }
    let saver = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(theme.space_sm)
        .when(state.saver, |d| {
            d.child(icons::icon(icons::LEAF, theme.icon_size).text_color(theme.accent))
        })
        .child(if state.saver { "On" } else { "Off" });
    body.child(row(theme, "Energy saver", saver))
        .into_any_element()
}

/// Charging, plugged in (on AC, not charging: full or held at a limit), or
/// on battery.
pub fn status(battery: &Battery, on_ac: bool) -> &'static str {
    if battery.charging {
        "Charging"
    } else if on_ac {
        "Plugged in"
    } else {
        "On battery"
    }
}

/// `95` → "1 h 35 min", `120` → "2 h", `7` → "7 min".
pub fn time_left(minutes: u32) -> String {
    let (h, m) = (minutes / 60, minutes % 60);
    match (h, m) {
        (0, m) => format!("{m} min"),
        (h, 0) => format!("{h} h"),
        (h, m) => format!("{h} h {m} min"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn battery(charging: bool) -> Battery {
        Battery {
            percent: 50,
            charging,
            minutes_left: None,
        }
    }

    #[test]
    fn status_text() {
        assert_eq!(status(&battery(true), true), "Charging");
        assert_eq!(status(&battery(false), true), "Plugged in");
        assert_eq!(status(&battery(false), false), "On battery");
    }

    #[test]
    fn time_left_formatting() {
        assert_eq!(time_left(0), "0 min");
        assert_eq!(time_left(7), "7 min");
        assert_eq!(time_left(60), "1 h");
        assert_eq!(time_left(95), "1 h 35 min");
        assert_eq!(time_left(600), "10 h");
    }

    #[test]
    fn no_battery_no_module() {
        let theme = Theme::dark();
        assert!(module(&theme, &PowerState::default()).is_none());
        let state = PowerState {
            battery: Some(battery(false)),
            on_ac: false,
            saver: false,
        };
        assert!(module(&theme, &state).is_some());
    }
}
