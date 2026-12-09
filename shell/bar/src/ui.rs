//! The bar's view and its components.
//!
//! The bar draws the modules of the config's `bar.left`, `bar.center` and
//! `bar.right` zones, in order.  Components are plain functions from data +
//! [`Theme`] to elements, so they stay consistent and every colour/size comes
//! from the theme tokens.
//!
//! Provider-backed modules (battery; volume, network, ... next) read their
//! feed from [`Services`] and draw nothing while it has no snapshot.  Clicking
//! one toggles its panel ([`module_button`]); a click anywhere else on the bar
//! closes an open panel (the bar never activates, so the panel would not see
//! that click as a deactivation).

use std::cell::Cell;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};

use gpui::{
    div, prelude::*, px, relative, AnyElement, App, Bounds, Context, Div, Entity, FontWeight,
    IntoElement, MouseButton, Pixels, SharedString, Stateful, Subscription, Window,
};
use wiri_shell_core::config::{BarPosition, Module};
use wiri_shell_core::ipc::CommandSender;
use wiri_shell_core::{Command, ShellState, Workspace};

use crate::monitors::Rect;
use crate::panel::{self, PanelKind, PanelRequest};
use crate::services::Services;
use crate::state::Store;
use crate::theme::Theme;
use crate::widgets;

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
        let mut _subscriptions = vec![
            cx.observe(&store, |_, _, cx| cx.notify()),
            cx.observe_window_appearance(window, |_, _, cx| cx.notify()),
        ];
        _subscriptions.extend(Services::observe_all(cx));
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
        let store = self.store.read(cx);
        let config = store.shell.config();
        let bar = &config.bar;
        let theme =
            Theme::for_appearance(window.appearance()).fit_to_bar(store.geometry().height_dip);
        let modules = Modules {
            theme: &theme,
            store,
            app: cx,
            device: self.device.as_ref(),
            edge: bar.position,
            commands: &self.commands,
        };

        let root = div()
            .size_full()
            .flex()
            .flex_row()
            .items_center()
            .px(theme.space_lg)
            .gap(theme.space_lg)
            .bg(theme.bg)
            .font_family(theme.font_family.clone())
            .text_size(theme.text_size)
            .text_color(theme.fg)
            .on_mouse_down(MouseButton::Left, |_, _, cx| panel::close(cx));
        // The hairline faces the desktop.
        let root = match bar.position {
            BarPosition::Top => root.border_b_1(),
            BarPosition::Bottom => root.border_t_1(),
        }
        .border_color(theme.border);

        root
            // Left and right share the leftover width equally, so the centre
            // zone stays centred on the monitor whatever their contents.
            .child(
                section()
                    .justify_start()
                    .gap(theme.space_md)
                    .children(modules.render(&bar.left)),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .flex_none()
                    .max_w(relative(0.5))
                    .min_w_0()
                    .overflow_hidden()
                    .gap(theme.space_md)
                    .children(modules.render(&bar.center)),
            )
            .child(
                section()
                    .justify_end()
                    .gap(theme.space_md)
                    .children(modules.render(&bar.right)),
            )
    }
}

/// What a module draws from.
struct Modules<'a> {
    theme: &'a Theme,
    store: &'a Store,
    /// For the provider feeds.
    app: &'a App,
    device: &'a str,
    /// The bar's edge, which decides which way panels open.
    edge: BarPosition,
    commands: &'a CommandSender,
}

impl Modules<'_> {
    /// One zone's modules, in order.  Modules with nothing to show (no
    /// title, no layout name, not built yet) are left out.
    fn render(&self, zone: &[Module]) -> Vec<AnyElement> {
        zone.iter().filter_map(|&m| self.module(m)).collect()
    }

    fn module(&self, module: Module) -> Option<AnyElement> {
        let (theme, shell) = (self.theme, &self.store.shell);
        match module {
            Module::Workspaces if shell.connected => {
                Some(workspace_strip(theme, shell, self.device, self.commands).into_any_element())
            }
            Module::Workspaces => Some(notice(theme, "wiri is not running").into_any_element()),
            Module::Title => shell
                .connected
                .then(|| shell.active_window_on(self.device))
                .flatten()
                .and_then(|w| w.title.clone())
                .filter(|t| !t.is_empty())
                .map(|t| window_title(theme, t.into()).into_any_element()),
            Module::KeyboardLayout => shell
                .keyboard_layout
                .clone()
                .filter(|_| shell.connected)
                .map(|layout| chip(theme, layout).into_any_element()),
            Module::Clock => Some(clock(theme, self.store.time.clone()).into_any_element()),
            Module::Battery => {
                let state = self.services().power.read(self.app).state()?;
                let content = widgets::battery::module(theme, state)?;
                Some(self.button("battery", content, PanelKind::Battery, |b| b))
            }
            Module::Volume => {
                let state = self.services().audio.read(self.app).state()?;
                let content = widgets::volume::module(theme, state)?;
                Some(self.button(
                    "volume",
                    content,
                    PanelKind::Volume,
                    widgets::volume::module_input,
                ))
            }
            Module::Network => {
                let state = self.services().network.read(self.app).state()?;
                let content = widgets::network::module(theme, state);
                Some(self.button("network", content, PanelKind::Network, |b| b))
            }
            Module::Bluetooth => {
                let state = self.services().bluetooth.read(self.app).state()?;
                let content = widgets::bluetooth::module(theme, state)?;
                Some(self.button("bluetooth", content, PanelKind::Bluetooth, |b| b))
            }
            Module::Media => {
                let state = self.services().media.read(self.app).state()?;
                let content = widgets::media::module(theme, state)?;
                Some(self.button("media", content, PanelKind::Media, |b| b))
            }
            Module::Power => Some(self.button(
                "power",
                widgets::power_menu::module(theme),
                PanelKind::Power,
                |b| b,
            )),
            Module::Tray | Module::Unknown => {
                log_unimplemented_once(module);
                None
            }
        }
    }
}

impl Modules<'_> {
    fn services(&self) -> &Services {
        self.app.global::<Services>()
    }

    /// A module button that toggles `kind`'s panel, anchored to the module;
    /// `input` adds the module's own input handlers (the volume wheel).
    fn button(
        &self,
        id: &'static str,
        content: AnyElement,
        kind: PanelKind,
        input: impl FnOnce(Stateful<Div>) -> Stateful<Div>,
    ) -> AnyElement {
        let (device, edge) = (self.device.to_string(), self.edge);
        let on_click = move |anchor, cx: &mut App| {
            panel::toggle(
                PanelRequest {
                    kind,
                    device: device.clone(),
                    anchor,
                    edge,
                },
                cx,
            )
        };
        module_button(id, self.theme, content, on_click, input)
    }
}

/// A clickable module: hover highlight, and `on_click` with the module's
/// screen rect (its span across the whole bar), which anchors its panel.
fn module_button(
    id: &'static str,
    theme: &Theme,
    content: AnyElement,
    on_click: impl Fn(Rect, &mut App) + 'static,
    input: impl FnOnce(Stateful<Div>) -> Stateful<Div>,
) -> AnyElement {
    // Where the button was laid out this frame, for the click to anchor to.
    let laid_out: Rc<Cell<Option<Bounds<Pixels>>>> = Rc::default();
    let record = laid_out.clone();
    let hover = theme.surface;
    div()
        .flex_none()
        .on_children_prepainted(move |bounds, _, _| record.set(bounds.first().copied()))
        .child(input(
            div()
                .id(id)
                .flex()
                .items_center()
                .h(theme.pill_height)
                .px(theme.space_md)
                .rounded(theme.radius_md)
                .cursor_pointer()
                .hover(move |s| s.bg(hover))
                // Not the bar's "click elsewhere closes the panel": the click
                // toggles it.
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, window, cx| {
                    let anchor = laid_out
                        .get()
                        .and_then(|bounds| panel::anchor_for(window, bounds));
                    match anchor {
                        Some(anchor) => on_click(anchor, cx),
                        None => tracing::warn!(id, "module clicked before it was laid out"),
                    }
                })
                .child(content),
        ))
        .into_any_element()
}

/// A module the config names but the bar cannot draw yet: say so once per
/// module per process (renders run often; the log should not).
fn log_unimplemented_once(module: Module) {
    static LOGGED: AtomicU32 = AtomicU32::new(0);
    let bit = 1u32 << (module as u32 % 32);
    if LOGGED.fetch_or(bit, Ordering::Relaxed) & bit == 0 {
        tracing::debug!(?module, "bar module not implemented yet; drawing nothing");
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
        // Numbers only: a workspace's name (`dev`) is wiri's, not the bar's.
        .child(ws.idx.to_string());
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
    // Shrinks (and truncates) before anything else in its zone.
    div()
        .min_w_0()
        .flex_shrink()
        .truncate()
        .text_color(theme.fg)
        .child(title)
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
