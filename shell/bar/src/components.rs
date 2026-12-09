//! Interactive components for panels: focusable controls, a slider, a switch
//! and icon buttons. Every one is reachable with Tab, draws the focus ring
//! when focused, and takes its colours and sizes from the [`Theme`].
//!
//! Focus handles must outlive a render (a control keeps its focus while the
//! panel re-renders), so a panel keeps them in [`Controls`] and hands them out
//! by position.

use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    div, prelude::*, px, relative, App, Bounds, Div, ElementId, FocusHandle, KeyDownEvent,
    MouseButton, MouseMoveEvent, Pixels, SharedString, Stateful,
};

use crate::icons;
use crate::theme::Theme;

/// Focus handles for a panel's controls, by position, kept across renders.
#[derive(Default)]
pub struct Controls(Vec<FocusHandle>);

impl Controls {
    /// The focus handle of the `index`th control (a tab stop).
    pub fn get(&mut self, index: usize, cx: &App) -> FocusHandle {
        while self.0.len() <= index {
            self.0.push(cx.focus_handle().tab_stop(true));
        }
        self.0[index].clone()
    }

    /// Hands out handles in order: `next()` is the next control's.
    pub fn counter(&mut self) -> ControlCounter<'_> {
        ControlCounter {
            controls: self,
            next: 0,
        }
    }
}

/// Numbers controls in render order (see [`Controls::counter`]).
pub struct ControlCounter<'a> {
    controls: &'a mut Controls,
    next: usize,
}

impl ControlCounter<'_> {
    pub fn next(&mut self, cx: &App) -> FocusHandle {
        self.next += 1;
        self.controls.get(self.next - 1, cx)
    }
}

/// A keyboard-reachable control: tracks `focus` (Tab reaches it, Enter and
/// Space click it), hover highlight, and the focus ring. Add `on_click` and
/// children.
pub fn control(theme: &Theme, id: impl Into<ElementId>, focus: &FocusHandle) -> Stateful<Div> {
    let (ring, hover) = (theme.focus_ring, theme.panel_surface_hover);
    div()
        .id(id)
        .track_focus(focus)
        .flex()
        .flex_row()
        .items_center()
        .gap(theme.space_md)
        .px(theme.space_md)
        .py(theme.space_sm)
        .rounded(theme.radius_md)
        .border(theme.focus_ring_width)
        .border_color(gpui::transparent_black())
        .cursor_pointer()
        .hover(move |s| s.bg(hover))
        .focus(move |s| s.border_color(ring))
}

/// A square button with one glyph. Disabled: dimmed, no click, still focusable
/// (so Tab order does not jump around as states change).
pub fn icon_button(
    theme: &Theme,
    id: impl Into<ElementId>,
    focus: &FocusHandle,
    glyph: char,
    enabled: bool,
    on_click: impl Fn(&mut App) + 'static,
) -> Stateful<Div> {
    let button = control(theme, id, focus)
        .px(theme.space_sm)
        .justify_center()
        .child(icons::icon(glyph, theme.icon_size_large));
    if enabled {
        button.on_click(move |_, _, cx| on_click(cx))
    } else {
        button.text_color(theme.fg_dim).cursor_default()
    }
}

/// A labelled on/off switch row. Click, Enter or Space toggles it.
pub fn switch(
    theme: &Theme,
    id: impl Into<ElementId>,
    focus: &FocusHandle,
    label: impl Into<SharedString>,
    on: bool,
    on_toggle: impl Fn(bool, &mut App) + 'static,
) -> Stateful<Div> {
    let knob = px(12.);
    let track = div()
        .flex_none()
        .w(px(34.))
        .h(px(18.))
        .p(px(3.))
        .flex()
        .rounded(px(9.))
        .when(on, |d| d.justify_end().bg(theme.accent))
        .when(!on, |d| {
            d.justify_start()
                .bg(theme.level_track)
                .border_1()
                .border_color(theme.panel_border)
        })
        .child(div().size(knob).rounded(knob).bg(if on {
            theme.accent_fg
        } else {
            theme.fg_muted
        }));
    control(theme, id, focus)
        .justify_between()
        .on_click(move |_, _, cx| on_toggle(!on, cx))
        .child(div().child(label.into()))
        .child(track)
}

// ---------------------------------------------------------------------------
// Slider
// ---------------------------------------------------------------------------

/// The new value for a key pressed on a slider: arrows ±1 (with Shift ±5),
/// Page Up/Down ±5, Home/End to 0/100. `None` for other keys.
pub fn slider_key(key: &str, shift: bool, value: u8) -> Option<u8> {
    let step = if shift { 5 } else { 1 };
    let v = value.min(100) as i16;
    let new = match key {
        "right" | "up" => v + step,
        "left" | "down" => v - step,
        "pageup" => v + 5,
        "pagedown" => v - 5,
        "home" => 0,
        "end" => 100,
        _ => return None,
    };
    Some(new.clamp(0, 100) as u8)
}

/// The value under the pointer at `x` on a track starting at `left`, `width`
/// wide (all in the same units). Clamped to 0..=100.
pub fn slider_value_at(x: f32, left: f32, width: f32) -> u8 {
    if width <= 0.0 {
        return 0;
    }
    (((x - left) / width).clamp(0.0, 1.0) * 100.0).round() as u8
}

/// A horizontal 0..=100 slider. Keys: see [`slider_key`]; a click jumps to
/// the pointer and dragging follows it (while the pointer stays over the
/// slider). `dimmed` draws the fill muted (a muted output). `on_change` gets
/// each new value; the caller sends it to the provider, whose snapshot then
/// re-renders the slider.
pub fn slider(
    theme: &Theme,
    id: impl Into<ElementId>,
    focus: &FocusHandle,
    value: u8,
    dimmed: bool,
    on_change: impl Fn(u8, &mut App) + 'static,
) -> Stateful<Div> {
    let on_change = Rc::new(on_change);
    let value = value.min(100);
    let fraction = value as f32 / 100.0;
    let thumb = px(14.);
    // The track's bounds this frame (for pointer → value), and the last value
    // sent, so a drag does not resend the same one on every move.
    let track: Rc<Cell<Option<Bounds<Pixels>>>> = Rc::default();
    let sent = Rc::new(Cell::new(value));
    let fill = if dimmed {
        theme.fg_dim
    } else {
        theme.level_fill
    };
    let ring = theme.focus_ring;

    let set = {
        let (track, sent, on_change) = (track.clone(), sent.clone(), on_change.clone());
        move |x: Pixels, cx: &mut App| {
            if let Some(b) = track.get() {
                let v =
                    slider_value_at(f32::from(x), f32::from(b.origin.x), f32::from(b.size.width));
                if sent.replace(v) != v {
                    on_change(v, cx);
                }
            }
        }
    };
    let set = Rc::new(set);

    let bar = div()
        .relative()
        .w_full()
        .h(theme.level_height)
        .rounded(theme.level_height)
        .bg(theme.level_track)
        .child(
            div()
                .h_full()
                .w(relative(fraction))
                .rounded(theme.level_height)
                .bg(fill),
        )
        .child(
            div()
                .absolute()
                .top(-(thumb - theme.level_height) / 2.)
                .left(relative(fraction))
                .ml(-thumb / 2.)
                .size(thumb)
                .rounded(thumb)
                .bg(fill)
                .border_2()
                .border_color(theme.panel_bg),
        );
    let record = track.clone();
    div()
        .id(id)
        .track_focus(focus)
        .flex_1()
        .h(px(24.))
        .flex()
        .items_center()
        .px(thumb / 2. + px(2.))
        .rounded(theme.radius_md)
        .border(theme.focus_ring_width)
        .border_color(gpui::transparent_black())
        .focus(move |s| s.border_color(ring))
        .cursor_pointer()
        .on_key_down({
            let on_change = on_change.clone();
            move |event: &KeyDownEvent, _, cx| {
                let k = &event.keystroke;
                if let Some(v) = slider_key(&k.key, k.modifiers.shift, value) {
                    if v != value {
                        on_change(v, cx);
                    }
                    cx.stop_propagation();
                }
            }
        })
        .on_mouse_down(MouseButton::Left, {
            let (set, focus) = (set.clone(), focus.clone());
            move |event, window, cx| {
                window.focus(&focus);
                set(event.position.x, cx);
                cx.stop_propagation();
            }
        })
        .on_mouse_move({
            let focus = focus.clone();
            move |event: &MouseMoveEvent, window, cx| {
                if event.pressed_button == Some(MouseButton::Left) && focus.is_focused(window) {
                    set(event.position.x, cx);
                }
            }
        })
        .child(
            div()
                .w_full()
                .on_children_prepainted(move |bounds, _, _| record.set(bounds.first().copied()))
                .child(bar),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_step_and_clamp() {
        assert_eq!(slider_key("right", false, 50), Some(51));
        assert_eq!(slider_key("up", true, 50), Some(55));
        assert_eq!(slider_key("left", false, 0), Some(0));
        assert_eq!(slider_key("down", true, 3), Some(0));
        assert_eq!(slider_key("pageup", false, 98), Some(100));
        assert_eq!(slider_key("pagedown", false, 50), Some(45));
        assert_eq!(slider_key("home", false, 50), Some(0));
        assert_eq!(slider_key("end", false, 50), Some(100));
        assert_eq!(slider_key("tab", false, 50), None);
        assert_eq!(slider_key("a", false, 50), None);
    }

    #[test]
    fn pointer_maps_to_values() {
        assert_eq!(slider_value_at(10.0, 10.0, 200.0), 0);
        assert_eq!(slider_value_at(110.0, 10.0, 200.0), 50);
        assert_eq!(slider_value_at(210.0, 10.0, 200.0), 100);
        assert_eq!(slider_value_at(-50.0, 10.0, 200.0), 0);
        assert_eq!(slider_value_at(999.0, 10.0, 200.0), 100);
        assert_eq!(slider_value_at(5.0, 0.0, 0.0), 0);
    }
}
