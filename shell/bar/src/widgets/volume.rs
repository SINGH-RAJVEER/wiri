//! The volume module (speaker glyph and percent; the wheel steps the volume,
//! a middle click mutes) and its panel (output slider and mute, the output
//! device list, per-app sliders). Data: the audio provider's [`AudioState`].
//! Hidden when there is no output device.

use std::cell::Cell;

use gpui::{
    div, prelude::*, AnyElement, App, Div, MouseButton, ScrollDelta, SharedString, Stateful,
};
use wiri_shell_core::providers::audio::{AudioCommand, AudioState};

use super::{caption, empty_glyph};
use crate::components::{control, icon_button, slider, Controls};
use crate::icons;
use crate::osd::percent_of;
use crate::services::Services;
use crate::theme::Theme;

/// One wheel step: 2 %.
pub const WHEEL_STEP: f32 = 0.02;
/// Pixels of a precise (touchpad) scroll per wheel step.
const PIXELS_PER_STEP: f32 = 50.0;

fn send(cx: &App, command: AudioCommand) {
    cx.global::<Services>().audio.read(cx).send(command);
}

/// What the bar draws: the speaker glyph and the percent. `None` without an
/// output device.
pub fn module(theme: &Theme, state: &AudioState) -> Option<AnyElement> {
    let output = state.output.as_ref()?;
    let percent = percent_of(output.volume);
    Some(
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(theme.space_sm)
            .when(output.muted, |d| d.text_color(theme.fg_dim))
            .child(icons::icon(
                icons::volume(percent, output.muted),
                theme.icon_size,
            ))
            .child(SharedString::from(format!("{percent}%")))
            .into_any_element(),
    )
}

thread_local! {
    /// Precise-scroll pixels not yet turned into a step (UI thread only).
    static CARRY: Cell<f32> = const { Cell::new(0.0) };
}

/// Wheel steps in one scroll event: one per notch-event (sign of the lines),
/// or one per [`PIXELS_PER_STEP`] of precise scrolling, carrying the rest.
/// Positive is up (louder).
pub fn wheel_steps(delta: ScrollDelta, carry: &mut f32) -> i32 {
    match delta {
        ScrollDelta::Lines(lines) => {
            *carry = 0.0;
            if lines.y > 0.0 {
                1
            } else if lines.y < 0.0 {
                -1
            } else {
                0
            }
        }
        ScrollDelta::Pixels(pixels) => {
            *carry += f32::from(pixels.y);
            let steps = (*carry / PIXELS_PER_STEP).trunc();
            *carry -= steps * PIXELS_PER_STEP;
            steps as i32
        }
    }
}

/// The module button's extra input: the wheel steps the volume, a middle
/// click toggles mute.
pub fn module_input(button: Stateful<Div>) -> Stateful<Div> {
    button
        .on_scroll_wheel(|event, _, cx| {
            let steps = CARRY.with(|carry| {
                let mut c = carry.get();
                let steps = wheel_steps(event.delta, &mut c);
                carry.set(c);
                steps
            });
            if steps != 0 {
                send(cx, AudioCommand::StepVolume(steps as f32 * WHEEL_STEP));
            }
            cx.stop_propagation();
        })
        .on_mouse_down(MouseButton::Middle, |_, _, cx| {
            send(cx, AudioCommand::ToggleMute);
            cx.stop_propagation();
        })
}

/// The panel's content.
pub fn panel_body(
    theme: &Theme,
    state: &AudioState,
    controls: &mut Controls,
    cx: &App,
) -> AnyElement {
    let Some(output) = &state.output else {
        return div().into_any_element();
    };
    let mut ids = controls.counter();
    let percent = percent_of(output.volume);
    let muted = output.muted;

    let master = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(theme.space_sm)
        .child(icon_button(
            theme,
            "mute",
            &ids.next(cx),
            icons::volume(percent, muted),
            true,
            move |cx| send(cx, AudioCommand::SetMuted(!muted)),
        ))
        .child(slider(
            theme,
            "volume",
            &ids.next(cx),
            percent,
            muted,
            |v, cx| send(cx, AudioCommand::SetVolume(v as f32 / 100.0)),
        ))
        .child(percent_label(theme, percent));

    let mut body = div()
        .flex()
        .flex_col()
        .gap(theme.space_sm)
        .child(master)
        .child(caption(theme, "Output device"));
    for (i, device) in state.outputs.iter().enumerate() {
        let (id, default) = (device.id.clone(), device.is_default);
        body = body.child(
            control(theme, ("output", i), &ids.next(cx))
                .when(!default, |d| {
                    d.on_click(move |_, _, cx| send(cx, AudioCommand::SetDefaultOutput(id.clone())))
                })
                .child(if default {
                    icons::icon(icons::CHECK, theme.icon_size).text_color(theme.accent)
                } else {
                    empty_glyph(theme)
                })
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(SharedString::from(device.name.clone())),
                ),
        );
    }

    if !state.sessions.is_empty() {
        body = body.child(caption(theme, "Apps"));
    }
    for (i, session) in state.sessions.iter().enumerate() {
        let percent = percent_of(session.volume);
        let (id, muted) = (session.id.clone(), session.muted);
        let id2 = id.clone();
        body = body.child(
            div()
                .flex()
                .flex_col()
                .child(
                    div()
                        .px(theme.space_md)
                        .truncate()
                        .text_size(theme.text_size_small)
                        .text_color(if session.active {
                            theme.fg
                        } else {
                            theme.fg_muted
                        })
                        .child(SharedString::from(session.name.clone())),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(theme.space_sm)
                        .child(icon_button(
                            theme,
                            ("session-mute", i),
                            &ids.next(cx),
                            icons::volume(percent, muted),
                            true,
                            move |cx| {
                                send(
                                    cx,
                                    AudioCommand::SetSessionMuted {
                                        id: id.clone(),
                                        muted: !muted,
                                    },
                                )
                            },
                        ))
                        .child(slider(
                            theme,
                            ("session", i),
                            &ids.next(cx),
                            percent,
                            muted,
                            move |v, cx| {
                                send(
                                    cx,
                                    AudioCommand::SetSessionVolume {
                                        id: id2.clone(),
                                        volume: v as f32 / 100.0,
                                    },
                                )
                            },
                        ))
                        .child(percent_label(theme, percent)),
                ),
        );
    }
    body.into_any_element()
}

fn percent_label(theme: &Theme, percent: u8) -> impl IntoElement {
    div()
        .flex_none()
        .w(gpui::px(32.))
        .flex()
        .justify_end()
        .text_color(theme.fg_muted)
        .child(SharedString::from(percent.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, px};

    #[test]
    fn wheel_lines_step_once_per_event() {
        let mut carry = 0.0;
        assert_eq!(
            wheel_steps(ScrollDelta::Lines(point(0.0, 3.0)), &mut carry),
            1
        );
        assert_eq!(
            wheel_steps(ScrollDelta::Lines(point(0.0, -1.0)), &mut carry),
            -1
        );
        assert_eq!(
            wheel_steps(ScrollDelta::Lines(point(2.0, 0.0)), &mut carry),
            0
        );
    }

    #[test]
    fn wheel_pixels_carry_between_events() {
        let mut carry = 0.0;
        assert_eq!(
            wheel_steps(ScrollDelta::Pixels(point(px(0.), px(30.))), &mut carry),
            0
        );
        assert_eq!(
            wheel_steps(ScrollDelta::Pixels(point(px(0.), px(30.))), &mut carry),
            1
        );
        assert!((carry - 10.0).abs() < 1e-3);
        assert_eq!(
            wheel_steps(ScrollDelta::Pixels(point(px(0.), px(-120.))), &mut carry),
            -2
        );
        assert!((carry + 10.0).abs() < 1e-3);
        // A notch resets the precise carry.
        wheel_steps(ScrollDelta::Lines(point(0.0, 1.0)), &mut carry);
        assert_eq!(carry, 0.0);
    }

    #[test]
    fn a_step_is_two_percent() {
        assert_eq!(WHEEL_STEP * 100.0, 2.0);
    }
}
