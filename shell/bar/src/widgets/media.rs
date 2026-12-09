//! The media module (play/pause glyph and "title – artist"; hidden when
//! nothing plays) and its panel (app, track, album, and previous / play-pause
//! / next, each disabled when the session does not allow it). Data: the media
//! provider's [`MediaState`].

use gpui::{div, prelude::*, px, AnyElement, App, FontWeight, SharedString};
use wiri_shell_core::providers::media::{MediaCommand, MediaState, NowPlaying};

use crate::components::{icon_button, Controls};
use crate::icons;
use crate::services::Services;
use crate::theme::Theme;

/// The widest the module's text gets before it truncates.
const MAX_LABEL_WIDTH: f32 = 220.0;

fn send(cx: &App, command: MediaCommand) {
    cx.global::<Services>().media.read(cx).send(command);
}

/// "Title – Artist", or whichever of the two is set, else the app's name.
pub fn label(np: &NowPlaying) -> String {
    match (np.title.trim(), np.artist.trim()) {
        ("", "") => np.app_name.clone(),
        (title, "") => title.to_string(),
        ("", artist) => artist.to_string(),
        (title, artist) => format!("{title} – {artist}"),
    }
}

/// What the bar draws; `None` when nothing is playing or paused.
pub fn module(theme: &Theme, state: &MediaState) -> Option<AnyElement> {
    let np = state.now_playing.as_ref()?;
    Some(
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(theme.space_sm)
            .min_w_0()
            .child(icons::icon(icons::play_pause(np.playing), theme.icon_size))
            .child(
                div()
                    .max_w(px(MAX_LABEL_WIDTH))
                    .truncate()
                    .child(SharedString::from(label(np))),
            )
            .into_any_element(),
    )
}

/// The panel's content.
pub fn panel_body(
    theme: &Theme,
    state: &MediaState,
    controls: &mut Controls,
    cx: &App,
) -> AnyElement {
    let Some(np) = &state.now_playing else {
        return div().into_any_element();
    };
    let mut ids = controls.counter();
    let text = |s: &str| SharedString::from(s.to_string());
    let track = div()
        .flex()
        .flex_col()
        .gap(px(2.))
        .child(
            div()
                .text_size(theme.text_size_small)
                .text_color(theme.fg_muted)
                .truncate()
                .child(text(&np.app_name)),
        )
        .child(
            div()
                .text_size(theme.text_size_large)
                .font_weight(FontWeight::SEMIBOLD)
                .truncate()
                .child(text(if np.title.is_empty() {
                    "Unknown title"
                } else {
                    &np.title
                })),
        )
        .when(!np.artist.is_empty(), |d| {
            d.child(div().truncate().child(text(&np.artist)))
        })
        .when(!np.album.is_empty(), |d| {
            d.child(
                div()
                    .truncate()
                    .text_color(theme.fg_muted)
                    .child(text(&np.album)),
            )
        });
    let buttons = div()
        .flex()
        .flex_row()
        .justify_center()
        .gap(theme.space_lg)
        .child(icon_button(
            theme,
            "previous",
            &ids.next(cx),
            icons::PREVIOUS,
            np.can_previous,
            |cx| send(cx, MediaCommand::Previous),
        ))
        .child(icon_button(
            theme,
            "play-pause",
            &ids.next(cx),
            icons::play_pause(np.playing),
            np.can_play_pause,
            |cx| send(cx, MediaCommand::PlayPause),
        ))
        .child(icon_button(
            theme,
            "next",
            &ids.next(cx),
            icons::NEXT,
            np.can_next,
            |cx| send(cx, MediaCommand::Next),
        ));
    div()
        .flex()
        .flex_col()
        .gap(theme.panel_gap)
        .child(track)
        .child(buttons)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn np(title: &str, artist: &str) -> NowPlaying {
        NowPlaying {
            app_name: "Spotify".into(),
            title: title.into(),
            artist: artist.into(),
            ..NowPlaying::default()
        }
    }

    #[test]
    fn labels() {
        assert_eq!(label(&np("Song", "Band")), "Song – Band");
        assert_eq!(label(&np("Song", "")), "Song");
        assert_eq!(label(&np("", "Band")), "Band");
        assert_eq!(label(&np(" ", "")), "Spotify");
    }
}
