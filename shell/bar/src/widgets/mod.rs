//! Widgets: what each provider-backed bar module draws on the bar, in its
//! panel and (for volume and brightness) in the OSD, plus the components they
//! share. Components are plain functions from data + [`Theme`] to elements,
//! like the bar's own (`ui`), so every colour and size comes from the theme.

pub mod battery;
pub mod bluetooth;
pub mod media;
pub mod network;
pub mod power_menu;
pub mod volume;

use gpui::{div, prelude::*, relative, Div, Hsla};

use crate::icons;

use crate::theme::Theme;

/// A horizontal level bar, `percent` filled (0..=100), full width of its
/// parent. `fill` is usually `theme.level_fill`; a muted volume passes a
/// dimmer colour.
pub fn level_bar(theme: &Theme, percent: u8, fill: Hsla) -> impl IntoElement {
    let fraction = percent.min(100) as f32 / 100.0;
    div()
        .w_full()
        .h(theme.level_height)
        .rounded(theme.level_height)
        .bg(theme.level_track)
        .overflow_hidden()
        .child(
            div()
                .h_full()
                .w(relative(fraction))
                .rounded(theme.level_height)
                .bg(fill),
        )
}

/// A panel row: a label on the left, a value on the right.
pub fn row(theme: &Theme, label: &'static str, value: impl IntoElement) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(theme.space_md)
        .child(div().text_color(theme.fg_muted).child(label))
        .child(value)
}

/// A small muted heading over a group of panel rows.
pub fn caption(theme: &Theme, text: &'static str) -> impl IntoElement {
    div()
        .px(theme.space_md)
        .pt(theme.space_sm)
        .text_size(theme.text_size_small)
        .text_color(theme.fg_muted)
        .child(text)
}

/// A blank the size of a glyph, to keep list rows aligned.
pub fn empty_glyph(theme: &Theme) -> Div {
    icons::icon(' ', theme.icon_size).w(theme.icon_size)
}
