//! The bar's view and its components.
//!
//! Components are plain functions from data + [`Theme`] to elements, so they
//! stay consistent and every colour/size comes from the theme tokens.

use gpui::{
    div, prelude::*, px, relative, AnyElement, Context, Entity, FontWeight, IntoElement,
    SharedString, Subscription, Window,
};
use wiri_shell_core::ipc::CommandSender;
use wiri_shell_core::{Command, ShellState, Workspace};

use crate::state::Store;
use crate::theme::Theme;

/// One monitor's bar.
pub struct Bar {
    /// The monitor's device name (`\\.\DISPLAY1`), wiri's `output`.
    device: SharedString,
    store: Entity<Store>,
    commands: CommandSender,
    _subscriptions: Vec<Subscription>,
}

impl Bar {
    pub fn new(
        device: String,
        store: Entity<Store>,
        commands: CommandSender,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let _subscriptions = vec![
            cx.observe(&store, |_, _, cx| cx.notify()),
            cx.observe_window_appearance(window, |_, _, cx| cx.notify()),
        ];
        Self {
            device: device.into(),
            store,
            commands,
            _subscriptions,
        }
    }
}

impl Render for Bar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::for_appearance(window.appearance());
        let store = self.store.read(cx);
        let shell = &store.shell;
        let device = self.device.as_ref();

        let left: AnyElement = if shell.connected {
            workspace_strip(&theme, shell, device, &self.commands).into_any_element()
        } else {
            notice(&theme, "wiri is not running").into_any_element()
        };

        let title: Option<SharedString> = shell
            .connected
            .then(|| shell.active_window_on(device))
            .flatten()
            .and_then(|w| w.title.clone())
            .filter(|t| !t.is_empty())
            .map(Into::into);

        let mut right = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_end()
            .gap(theme.space_md);
        if let Some(layout) = shell.keyboard_layout.clone().filter(|_| shell.connected) {
            right = right.child(chip(&theme, layout));
        }
        right = right.child(clock(&theme, store.time.clone()));

        div()
            .size_full()
            .flex()
            .flex_row()
            .items_center()
            .px(theme.space_lg)
            .gap(theme.space_lg)
            .bg(theme.bg)
            .border_b_1()
            .border_color(theme.border)
            .font_family(theme.font_family.clone())
            .text_size(theme.text_size)
            .text_color(theme.fg)
            // Left and right share the leftover width equally, so the title
            // stays centred on the monitor whatever their contents.
            .child(section().justify_start().child(left))
            .child(
                div()
                    .flex_none()
                    .max_w(relative(0.5))
                    .min_w_0()
                    .overflow_hidden()
                    .children(title.map(|t| window_title(&theme, t))),
            )
            .child(section().justify_end().child(right))
    }
}

/// A flexible side section of the bar.
fn section() -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .flex_1()
        .flex_basis(px(0.))
        .min_w_0()
        .overflow_hidden()
}

// ---------------------------------------------------------------------------
// Components
// ---------------------------------------------------------------------------

/// How a workspace pill looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PillKind {
    Active,
    Occupied,
    Empty,
}

impl PillKind {
    pub fn of(ws: &Workspace, occupied: bool) -> Self {
        if ws.is_active {
            PillKind::Active
        } else if occupied {
            PillKind::Occupied
        } else {
            PillKind::Empty
        }
    }
}

fn workspace_strip(
    theme: &Theme,
    shell: &ShellState,
    device: &str,
    commands: &CommandSender,
) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(theme.space_sm)
        .children(shell.workspaces_on(device).map(|ws| {
            workspace_pill(
                theme,
                ws,
                PillKind::of(ws, shell.is_occupied(ws.id)),
                commands.clone(),
            )
        }))
}

/// A workspace button: active = accent fill, occupied = surface fill,
/// empty = muted text only; urgent adds a ring in the urgent colour.
fn workspace_pill(
    theme: &Theme,
    ws: &Workspace,
    kind: PillKind,
    commands: CommandSender,
) -> impl IntoElement {
    let id = ws.id;
    let (bg, fg, hover_bg) = match kind {
        PillKind::Active => (theme.accent, theme.accent_fg, theme.accent),
        PillKind::Occupied => (theme.surface, theme.fg, theme.surface_hover),
        PillKind::Empty => (gpui::transparent_black(), theme.fg_muted, theme.surface),
    };
    let mut pill = div()
        .id(("workspace", id))
        .flex()
        .items_center()
        .justify_center()
        .h(theme.pill_height)
        .min_w(theme.pill_min_width)
        .px(theme.space_md)
        .rounded(theme.radius_md)
        .bg(bg)
        .text_color(fg)
        .text_size(theme.text_size_small)
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_click(move |_, _, _| {
            tracing::debug!(id, "workspace pill clicked");
            commands.send(Command::FocusWorkspace { id });
        })
        .child(ws.label());
    if kind == PillKind::Active {
        pill = pill.font_weight(FontWeight::SEMIBOLD);
    }
    if ws.is_urgent {
        pill = pill.border(theme.urgent_ring).border_color(theme.urgent);
        if kind != PillKind::Active {
            pill = pill.text_color(theme.urgent);
        }
    }
    pill
}

fn window_title(theme: &Theme, title: SharedString) -> impl IntoElement {
    div().w_full().truncate().text_color(theme.fg).child(title)
}

/// A small labelled chip (keyboard layout, later: tray-ish indicators).
fn chip(theme: &Theme, text: String) -> impl IntoElement {
    div()
        .flex_none()
        .px(theme.space_md)
        .h(theme.pill_height)
        .flex()
        .items_center()
        .rounded(theme.radius_sm)
        .bg(theme.surface)
        .text_size(theme.text_size_small)
        .text_color(theme.fg_muted)
        .child(text)
}

fn clock(theme: &Theme, time: String) -> impl IntoElement {
    div()
        .flex_none()
        .text_color(theme.fg)
        .font_weight(FontWeight::MEDIUM)
        .child(time)
}

fn notice(theme: &Theme, text: &'static str) -> impl IntoElement {
    div().truncate().text_color(theme.fg_dim).child(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ws(id: u64, active: bool) -> Workspace {
        Workspace {
            id,
            idx: id as u32,
            name: None,
            output: Some(r"\\.\DISPLAY1".into()),
            is_urgent: false,
            is_active: active,
            is_focused: false,
            active_window_id: None,
        }
    }

    #[test]
    fn pill_kind_prefers_active_over_occupied() {
        assert_eq!(PillKind::of(&ws(1, true), true), PillKind::Active);
        assert_eq!(PillKind::of(&ws(1, true), false), PillKind::Active);
        assert_eq!(PillKind::of(&ws(2, false), true), PillKind::Occupied);
        assert_eq!(PillKind::of(&ws(3, false), false), PillKind::Empty);
    }
}
