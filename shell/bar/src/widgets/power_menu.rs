//! The power module (a power glyph, by default at the right end of the bar) and
//! its menu: lock, sleep, sign out, restart and shut down, in Start's order.
//! No provider and no state: a row closes the menu, then runs one call from
//! [`power_actions`] on a short-lived thread (sleep and sign-out can take a
//! moment to return, and the UI thread must not wait on them).

use gpui::{div, prelude::*, px, AnyElement, App};
use wiri_shell_core::power_actions::{self, PowerAction};

use crate::components::{control, Controls};
use crate::icons;
use crate::panel;
use crate::theme::Theme;

/// What the bar draws.
pub fn module(theme: &Theme) -> AnyElement {
    icons::icon(icons::POWER, theme.icon_size).into_any_element()
}

/// The glyph beside each action.
pub fn glyph(action: PowerAction) -> char {
    match action {
        PowerAction::Lock => icons::LOCK,
        PowerAction::Sleep => icons::SLEEP,
        PowerAction::SignOut => icons::SIGN_OUT,
        PowerAction::Restart => icons::RESTART,
        PowerAction::ShutDown => icons::POWER,
    }
}

/// The menu.
pub fn panel_body(theme: &Theme, controls: &mut Controls, cx: &App) -> AnyElement {
    let mut ids = controls.counter();
    let mut body = div().flex().flex_col().gap(px(2.));
    for (i, action) in PowerAction::ALL.into_iter().enumerate() {
        body = body.child(
            control(theme, ("power", i), &ids.next(cx))
                .on_click(move |_, _, cx| {
                    panel::close(cx);
                    std::thread::spawn(move || {
                        if let Err(e) = power_actions::run(action) {
                            tracing::warn!(?action, "power action failed: {e:#}");
                        }
                    });
                })
                .child(icons::icon(glyph(action), theme.icon_size))
                .child(action.label()),
        );
    }
    body.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_action_has_its_own_glyph() {
        let glyphs: std::collections::HashSet<char> =
            PowerAction::ALL.iter().map(|&a| glyph(a)).collect();
        assert_eq!(glyphs.len(), PowerAction::ALL.len());
    }
}
