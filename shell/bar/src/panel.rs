//! Panels: the flyout a bar module opens when clicked (battery now; volume,
//! Wi-Fi, Bluetooth and media next).
//!
//! - **Lifetime.** A panel is a gpui window created on open and destroyed on
//!   close, so a closed panel costs nothing (resource rule). One is open at a
//!   time; [`toggle`] on the module whose panel is open closes it.
//! - **Placement.** Below the clicked module on a top bar, above it on a
//!   bottom bar, centred on it and clamped to that monitor's work area
//!   ([`place`]). The window is transparent around the card (room for its
//!   shadow) and fits its height to the card after the first frame, so it
//!   opens at the work area's height and shrinks to its content unseen.
//! - **Closing.** Esc, a click anywhere else (the panel deactivates; a click
//!   on the bar, which never activates, closes it too), the provider becoming
//!   unavailable, or the footer's settings link.
//! - **Keyboard.** The panel takes the foreground and the keyboard focus. Tab
//!   and Shift+Tab (and the arrow keys) move between controls, Enter and Space
//!   activate (gpui turns them into clicks), and the focused control draws a
//!   ring.
//! - **Accessibility.** Every panel's footer links to the matching Windows
//!   settings page (`ms-settings:`), so the Windows UI stays one step away.
//!
//! Native work (showing, moving, activating) happens in foreground tasks, never
//! inside a gpui update (see `appbar`'s re-entrancy rule).
//!
//! Adding a panel: a variant in [`PanelKind`], its arms in the `impl`
//! (title, settings link, availability, feed to watch, body), and a
//! `module_button` in `ui` whose click calls [`toggle`]. Interactive rows are
//! built from `components` (control, slider, switch, icon button) with a
//! handle from `Controls`, so they get Tab order, Enter/Space and the focus
//! ring for free.

use std::time::Duration;

use gpui::{
    div, point, prelude::*, px, size, AnyElement, App, AsyncApp, Bounds, BoxShadow, Context,
    FocusHandle, Global, KeyDownEvent, MouseButton, Pixels, SharedString, Subscription, Window,
    WindowBackgroundAppearance, WindowBounds, WindowHandle, WindowKind, WindowOptions,
};
use windows::Win32::Foundation::HWND;
use wiri_shell_core::config::BarPosition;
use wiri_shell_core::providers::bluetooth::RadioState;
use wiri_shell_core::providers::brightness::BrightnessCommand;
use wiri_shell_core::providers::network::NetworkCommand;

use crate::appbar;
use crate::bars;
use crate::components::{control, Controls};
use crate::icons;
use crate::monitors::{self, Rect};
use crate::popup::{self, Role};
use crate::services::{self, Needs, ProviderKind, Services};
use crate::theme::Theme;
use crate::widgets;

/// Which panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelKind {
    Battery,
    Volume,
    Network,
    Bluetooth,
    Media,
    Power,
}

impl PanelKind {
    /// The heading.
    fn title(self) -> &'static str {
        match self {
            PanelKind::Battery => "Battery",
            PanelKind::Volume => "Sound",
            PanelKind::Network => "Network",
            PanelKind::Bluetooth => "Bluetooth",
            PanelKind::Media => "Now playing",
            PanelKind::Power => "Power",
        }
    }

    /// The footer link: the Windows settings page and its label.
    fn settings(self) -> (&'static str, &'static str) {
        match self {
            PanelKind::Battery => ("ms-settings:batterysaver", "Power & battery settings"),
            PanelKind::Volume => ("ms-settings:sound", "Sound settings"),
            PanelKind::Network => ("ms-settings:network", "Network & internet settings"),
            PanelKind::Bluetooth => ("ms-settings:bluetooth", "Bluetooth & devices settings"),
            PanelKind::Media => ("ms-settings:apps-volume", "App volume settings"),
            PanelKind::Power => ("ms-settings:powersleep", "Power & sleep settings"),
        }
    }

    /// Providers the panel needs on top of the config's while it is open: the
    /// battery panel's brightness sliders.
    fn needs(self) -> Needs {
        match self {
            PanelKind::Battery => Needs::default().with(ProviderKind::Brightness),
            _ => Needs::default(),
        }
    }

    /// Ask the providers for fresh data as the panel opens.
    fn opening(self, cx: &App) {
        let services = cx.global::<Services>();
        match self {
            // A provider started for this panel reads everything anyway.
            PanelKind::Battery if services.brightness.read(cx).is_running() => services
                .brightness
                .read(cx)
                .send(BrightnessCommand::Refresh),
            PanelKind::Network => services.network.read(cx).send(NetworkCommand::Scan),
            _ => {}
        }
    }

    /// Whether the panel has something to show (else it closes).
    fn is_available(self, cx: &App) -> bool {
        let services = cx.global::<Services>();
        match self {
            PanelKind::Battery => services
                .power
                .read(cx)
                .state()
                .is_some_and(|s| s.battery.is_some()),
            PanelKind::Volume => services
                .audio
                .read(cx)
                .state()
                .is_some_and(|s| s.output.is_some()),
            PanelKind::Network => services.network.read(cx).state().is_some(),
            PanelKind::Bluetooth => services
                .bluetooth
                .read(cx)
                .state()
                .is_some_and(|s| s.radio != RadioState::Unavailable),
            PanelKind::Media => services
                .media
                .read(cx)
                .state()
                .is_some_and(|s| s.now_playing.is_some()),
            PanelKind::Power => true,
        }
    }

    /// Re-render (or close) the panel when its providers' state changes.
    fn watch(self, cx: &mut Context<Panel>) -> Vec<Subscription> {
        fn on_change(panel: &mut Panel, cx: &mut Context<Panel>) {
            if !panel.kind.is_available(cx) {
                tracing::debug!(kind = ?panel.kind, "provider unavailable: closing the panel");
                close(cx);
            }
            cx.notify();
        }
        let s = cx.global::<Services>();
        let (power, audio, network, bluetooth, media, brightness) = (
            s.power.clone(),
            s.audio.clone(),
            s.network.clone(),
            s.bluetooth.clone(),
            s.media.clone(),
            s.brightness.clone(),
        );
        match self {
            PanelKind::Battery => {
                let caffeine = s.caffeine.clone();
                vec![
                    cx.observe(&power, |p, _, cx| on_change(p, cx)),
                    cx.observe(&brightness, |p, _, cx| on_change(p, cx)),
                    cx.observe(&caffeine, |_, _, cx| cx.notify()),
                ]
            }
            PanelKind::Volume => vec![cx.observe(&audio, |p, _, cx| on_change(p, cx))],
            PanelKind::Network => vec![cx.observe(&network, |p, _, cx| on_change(p, cx))],
            PanelKind::Bluetooth => vec![cx.observe(&bluetooth, |p, _, cx| on_change(p, cx))],
            PanelKind::Media => vec![cx.observe(&media, |p, _, cx| on_change(p, cx))],
            PanelKind::Power => Vec::new(),
        }
    }

    /// The panel's content between the heading and the footer.
    /// `controls` hands out the focus handles of its buttons, sliders and
    /// list items, in tab order (see `components`).
    fn body(self, theme: &Theme, controls: &mut Controls, cx: &App) -> AnyElement {
        let s = cx.global::<Services>();
        let empty = || div().into_any_element();
        match self {
            PanelKind::Battery => match s.power.read(cx).state() {
                Some(power) => {
                    let brightness = s.brightness.read(cx).state();
                    widgets::battery::panel_body(theme, power, brightness, controls, cx)
                }
                None => empty(),
            },
            PanelKind::Volume => s.audio.read(cx).state().map_or_else(empty, |state| {
                widgets::volume::panel_body(theme, state, controls, cx)
            }),
            PanelKind::Network => s.network.read(cx).state().map_or_else(empty, |state| {
                widgets::network::panel_body(theme, state, controls, cx)
            }),
            PanelKind::Bluetooth => s.bluetooth.read(cx).state().map_or_else(empty, |state| {
                widgets::bluetooth::panel_body(theme, state, controls, cx)
            }),
            PanelKind::Media => s.media.read(cx).state().map_or_else(empty, |state| {
                widgets::media::panel_body(theme, state, controls, cx)
            }),
            PanelKind::Power => widgets::power_menu::panel_body(theme, controls, cx),
        }
    }
}

/// Whether `kind`'s panel is open (or opening) on any monitor.
pub fn is_open(kind: PanelKind, cx: &App) -> bool {
    cx.try_global::<PanelHost>().is_some_and(|host| {
        host.open.as_ref().is_some_and(|o| o.kind == kind)
            || host.opening.as_ref().is_some_and(|(_, k, _)| *k == kind)
    })
}

/// What a module asks for when clicked.
#[derive(Debug, Clone)]
pub struct PanelRequest {
    pub kind: PanelKind,
    /// The monitor of the bar the module is on.
    pub device: String,
    /// The module's horizontal span and the bar's vertical span, physical
    /// screen pixels.
    pub anchor: Rect,
    /// Which edge the bar is on.
    pub edge: BarPosition,
}

/// The screen rect to anchor a panel to: `bounds` (an element of a bar,
/// logical window coordinates) horizontally, the whole bar vertically.
pub fn anchor_for(window: &Window, bounds: Bounds<Pixels>) -> Option<Rect> {
    let bar = popup::window_rect(popup::hwnd_of(window)?)?;
    let scale = window.scale_factor();
    let x = |v: Pixels| bar.left + (f32::from(v) * scale).round() as i32;
    Some(Rect {
        left: x(bounds.origin.x),
        right: x(bounds.origin.x + bounds.size.width),
        top: bar.top,
        bottom: bar.bottom,
    })
}

// ---------------------------------------------------------------------------
// Placement (pure)
// ---------------------------------------------------------------------------

/// Sizes that decide where a panel window goes, physical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PanelMetrics {
    pub card_width: i32,
    /// Between the bar and the card.
    pub offset: i32,
    /// Shadow room on the card's other three sides.
    pub margin: i32,
}

impl PanelMetrics {
    fn of(theme: &Theme, scale: f32) -> Self {
        let p = |v: Pixels| (f32::from(v) * scale).round() as i32;
        Self {
            card_width: p(theme.panel_width),
            offset: p(theme.panel_offset),
            margin: p(theme.panel_margin),
        }
    }
}

/// The panel window's rect for a card `card_height` tall: off the bar edge of
/// `anchor` by `offset`, centred on it, the card kept `offset` inside the
/// work area horizontally and its height capped to what the work area has.
/// The window adds `margin` around the card except on the bar's side, so the
/// transparent margin never covers the bar.
pub fn place(
    anchor: Rect,
    edge: BarPosition,
    card_height: i32,
    m: PanelMetrics,
    work: Rect,
) -> Rect {
    let lo = work.left + m.offset;
    let hi = work.right - m.offset - m.card_width;
    let card_left = (anchor.center_x() - m.card_width / 2).min(hi).max(lo);
    let (left, right) = (card_left - m.margin, card_left + m.card_width + m.margin);
    match edge {
        BarPosition::Top => {
            let top = anchor.bottom.max(work.top);
            let card_top = top + m.offset;
            let room = (work.bottom - m.margin - card_top).max(0);
            Rect {
                left,
                top,
                right,
                bottom: card_top + card_height.min(room) + m.margin,
            }
        }
        BarPosition::Bottom => {
            let bottom = anchor.top.min(work.bottom);
            let card_bottom = bottom - m.offset;
            let room = (card_bottom - (work.top + m.margin)).max(0);
            Rect {
                left,
                top: card_bottom - card_height.min(room) - m.margin,
                right,
                bottom,
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Opening and closing
// ---------------------------------------------------------------------------

struct OpenPanel {
    kind: PanelKind,
    device: String,
    handle: WindowHandle<Panel>,
    hwnd: isize,
}

/// The one panel (open or opening).
#[derive(Default)]
struct PanelHost {
    open: Option<OpenPanel>,
    /// A panel being opened by a foreground task (and which); cleared to
    /// cancel it.
    opening: Option<(u64, PanelKind, String)>,
    next_id: u64,
}

impl Global for PanelHost {}

/// Open `request`'s panel, or close it when it is the one open. Any other
/// open panel closes first.
pub fn toggle(request: PanelRequest, cx: &mut App) {
    let host = cx.default_global::<PanelHost>();
    let same = |kind: PanelKind, device: &str| kind == request.kind && device == request.device;
    let was_same = host.open.as_ref().is_some_and(|o| same(o.kind, &o.device))
        || host
            .opening
            .as_ref()
            .is_some_and(|(_, kind, device)| same(*kind, device));
    close(cx);
    if was_same {
        return;
    }
    open(request, cx);
}

/// Open `request`'s panel unless it is already the one open (or opening) on
/// that monitor; any other open panel closes first.
pub fn show(request: PanelRequest, cx: &mut App) {
    let host = cx.default_global::<PanelHost>();
    let same = |kind: PanelKind, device: &str| kind == request.kind && device == request.device;
    let already = host.open.as_ref().is_some_and(|o| same(o.kind, &o.device))
        || host
            .opening
            .as_ref()
            .is_some_and(|(_, kind, device)| same(*kind, device));
    if !already {
        toggle(request, cx);
    }
}

/// Close the open panel, if any (and cancel one being opened). Runs in a
/// task, so it is safe from anywhere, including the panel's own handlers.
pub fn close(cx: &mut App) {
    let host = cx.default_global::<PanelHost>();
    let opening = host.opening.take();
    let open = host.open.take();
    // Its (autohidden) bar may hide again.
    if let Some(device) = open
        .as_ref()
        .map(|o| &o.device)
        .or(opening.as_ref().map(|(_, _, d)| d))
    {
        appbar::set_panel_open(device, false);
    }
    services::set_panel_needs(Needs::default(), cx);
    set_caffeine_panel_visible(false, cx);
    let Some(open) = open else {
        return;
    };
    cx.spawn(async move |cx| {
        tracing::debug!(kind = ?open.kind, "closing panel");
        // Hide it first, outside any update, and let gpui handle the
        // deactivation that causes while the window still exists; then
        // destroy it.
        popup::hide(HWND(open.hwnd as *mut _));
        cx.background_executor().timer(CLOSE_DELAY).await;
        let _ = open
            .handle
            .update(cx, |_, window, _| window.remove_window());
    })
    .detach();
}

/// Between hiding a panel and destroying it: long enough for the messages
/// hiding sends to be handled, short enough to be invisible.
const CLOSE_DELAY: Duration = Duration::from_millis(50);

fn open(request: PanelRequest, cx: &mut App) {
    let host = cx.default_global::<PanelHost>();
    host.next_id += 1;
    let id = host.next_id;
    host.opening = Some((id, request.kind, request.device.clone()));
    request.kind.opening(cx);
    services::set_panel_needs(request.kind.needs(), cx);
    set_caffeine_panel_visible(request.kind == PanelKind::Battery, cx);
    // An autohidden bar stays shown while its panel is open.
    appbar::set_panel_open(&request.device, true);
    cx.spawn(async move |cx| {
        if let Err(e) = open_now(id, request, cx) {
            tracing::warn!("opening a panel failed: {e:#}");
            let _ = cx.update(|cx| {
                let host = cx.default_global::<PanelHost>();
                if host.opening.as_ref().is_some_and(|(i, ..)| *i == id) {
                    close(cx);
                }
            });
        }
    })
    .detach();
}

fn set_caffeine_panel_visible(visible: bool, cx: &mut App) {
    let caffeine = cx.global::<Services>().caffeine.clone();
    caffeine.update(cx, |caffeine, cx| caffeine.set_panel_visible(visible, cx));
}

/// Runs in a foreground task: no gpui update is active between the steps.
fn open_now(id: u64, request: PanelRequest, cx: &mut AsyncApp) -> anyhow::Result<()> {
    let (monitor, work) =
        monitors::at_rect(request.anchor).ok_or_else(|| anyhow::anyhow!("no monitor"))?;
    let scale = monitor.dpi as f32 / 96.0;
    let metrics = PanelMetrics::of(&Theme::dark(), scale);
    // Open at the most the work area allows; the first frame measures the
    // card and the window shrinks to it (the rest is transparent meanwhile).
    let rect = place(request.anchor, request.edge, i32::MAX / 4, metrics, work);
    let placement = Placement {
        anchor: request.anchor,
        edge: request.edge,
        work,
        metrics,
        scale,
    };

    let opened = cx.update(|cx| {
        let host = cx.default_global::<PanelHost>();
        if host.opening.as_ref().is_none_or(|(i, ..)| *i != id) {
            return Ok(None); // Cancelled.
        }
        if !request.kind.is_available(cx) {
            close(cx);
            return Ok(None);
        }
        cx.default_global::<PanelHost>().opening = None;
        let bounds = Bounds {
            origin: point(px(rect.left as f32 / scale), px(rect.top as f32 / scale)),
            size: size(
                px(rect.width() as f32 / scale),
                px(rect.height() as f32 / scale),
            ),
        };
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: None,
            focus: false,
            // Shown by `popup::show_at` once styled and positioned.
            show: false,
            kind: WindowKind::PopUp,
            is_movable: false,
            is_resizable: false,
            is_minimizable: false,
            display_id: bars::display_of(cx, &monitor),
            window_background: WindowBackgroundAppearance::Transparent,
            app_id: Some("wiri-shell".into()),
            window_min_size: None,
            window_decorations: None,
            tabbing_identifier: None,
        };
        let mut hwnd = None;
        let handle = cx.open_window(options, |window, cx| {
            hwnd = popup::hwnd_of(window);
            cx.new(|cx| Panel::new(request.kind, placement, window, cx))
        })?;
        let Some(hwnd) = hwnd else {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
            anyhow::bail!("gpui window has no Win32 handle");
        };
        cx.default_global::<PanelHost>().open = Some(OpenPanel {
            kind: request.kind,
            device: request.device.clone(),
            handle,
            hwnd: hwnd.0 as isize,
        });
        anyhow::Ok(Some((handle, hwnd)))
    })??;
    let Some((handle, hwnd)) = opened else {
        return Ok(());
    };

    // Outside any gpui update: these move, show and activate the window.
    if let Err(e) = popup::attach(hwnd, Role::Panel) {
        let _ = cx.update(close);
        return Err(e);
    }
    let foreground = popup::show_at(hwnd, rect, Role::Panel);
    if !foreground {
        // Esc then cannot reach it, and clicking elsewhere does not close it;
        // the module, the bar or a click inside still do.
        tracing::warn!("the panel could not take the foreground");
    }
    tracing::debug!(kind = ?request.kind, ?rect, foreground, "panel open");
    let _ = handle.update(cx, |panel, window, cx| {
        panel.hwnd = hwnd.0 as isize;
        panel.window_height = rect.height();
        panel.foreground = foreground;
        window.focus(&panel.focus);
        cx.notify();
    });
    Ok(())
}

// ---------------------------------------------------------------------------
// The view
// ---------------------------------------------------------------------------

/// Where the panel is anchored, to re-place it when its height changes.
#[derive(Debug, Clone, Copy)]
struct Placement {
    anchor: Rect,
    edge: BarPosition,
    work: Rect,
    metrics: PanelMetrics,
    scale: f32,
}

/// An open panel.
pub struct Panel {
    kind: PanelKind,
    placement: Placement,
    /// The root: focused on open so key events reach the panel; not a tab stop.
    focus: FocusHandle,
    /// The footer link's focus.
    settings_focus: FocusHandle,
    /// The body's controls' focus handles.
    controls: Controls,
    hwnd: isize,
    /// The window's current height, physical pixels (0 until shown).
    window_height: i32,
    /// The panel has been the active window: losing that closes it.
    was_active: bool,
    /// It took the foreground when shown. A panel that could not (opened by
    /// a key wiri reported, without foreground rights) may still be made
    /// the active window of our own thread and lose that to the panel it
    /// replaced being destroyed; only a real foreground loss closes it.
    foreground: bool,
    _subscriptions: Vec<Subscription>,
}

impl Panel {
    fn new(
        kind: PanelKind,
        placement: Placement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut _subscriptions = kind.watch(cx);
        _subscriptions.extend([
            cx.observe_window_activation(window, |panel, window, cx| {
                if window.is_window_active() {
                    panel.was_active = true;
                    panel.foreground |= popup::is_foreground(panel.hwnd);
                } else if panel.was_active && panel.foreground {
                    tracing::debug!("panel deactivated: closing");
                    close(cx);
                }
            }),
            cx.observe_window_appearance(window, |_, _, cx| cx.notify()),
        ]);
        Self {
            kind,
            placement,
            focus: cx.focus_handle(),
            settings_focus: cx.focus_handle().tab_stop(true),
            controls: Controls::default(),
            hwnd: 0,
            window_height: 0,
            was_active: false,
            foreground: false,
            _subscriptions,
        }
    }

    /// The card was laid out `card_height` logical pixels tall: fit the
    /// window to it (in a foreground task, outside this frame's update).
    fn fit(&mut self, card_height: Pixels, cx: &mut App) {
        if self.hwnd == 0 {
            return;
        }
        let p = self.placement;
        let card = (f32::from(card_height) * p.scale).round() as i32;
        let rect = place(p.anchor, p.edge, card, p.metrics, p.work);
        if rect.height() == self.window_height {
            return;
        }
        self.window_height = rect.height();
        let hwnd = self.hwnd;
        cx.spawn(async move |_| {
            // A tick later than the frame that measured it.
            popup::move_to(HWND(hwnd as *mut _), rect);
        })
        .detach();
    }

    fn on_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let shift = event.keystroke.modifiers.shift;
        match event.keystroke.key.as_str() {
            "escape" => close(cx),
            "tab" if shift => window.focus_prev(),
            "tab" => window.focus_next(),
            "up" | "left" => window.focus_prev(),
            "down" | "right" => window.focus_next(),
            _ => return,
        }
        cx.stop_propagation();
    }
}

impl Render for Panel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::for_appearance(window.appearance());
        let kind = self.kind;
        let (uri, label) = kind.settings();
        let body = kind.body(&theme, &mut self.controls, cx);
        let top = self.placement.edge == BarPosition::Top;

        let card = div()
            .id("panel-card")
            .w(theme.panel_width)
            .flex()
            .flex_col()
            .gap(theme.panel_gap)
            .p(theme.panel_padding)
            .bg(theme.panel_bg)
            .border_1()
            .border_color(theme.panel_border)
            .rounded(theme.panel_radius)
            .shadow(vec![BoxShadow {
                color: theme.panel_shadow,
                offset: point(px(0.), theme.panel_shadow_offset),
                blur_radius: theme.panel_shadow_blur,
                spread_radius: px(0.),
            }])
            .overflow_hidden()
            .text_color(theme.fg)
            // Clicks on the card stay on the card (see the root's handler).
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .text_size(theme.text_size)
                    .text_color(theme.fg_muted)
                    .child(kind.title()),
            )
            .child(body)
            .child(div().h(px(1.)).bg(theme.panel_border))
            .child(settings_link(&theme, &self.settings_focus, uri, label));

        let root = div()
            .size_full()
            .flex()
            .flex_col()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            // A click in the transparent margin is a click outside the card.
            .on_mouse_down(MouseButton::Left, |_, _, cx| close(cx))
            .font_family(theme.font_family.clone())
            .text_size(theme.text_size)
            .px(theme.panel_margin);
        let root = if top {
            root.justify_start()
                .pt(theme.panel_offset)
                .pb(theme.panel_margin)
        } else {
            root.justify_end()
                .pt(theme.panel_margin)
                .pb(theme.panel_offset)
        };
        let this = cx.entity().downgrade();
        root.on_children_prepainted(move |bounds, _, cx| {
            if let Some(card) = bounds.first() {
                let height = card.size.height;
                let _ = this.update(cx, |panel, cx| panel.fit(height, cx));
            }
        })
        .child(card)
    }
}

/// The footer link to the Windows settings page. Opens it and closes the panel.
fn settings_link(
    theme: &Theme,
    focus: &FocusHandle,
    uri: &'static str,
    label: &'static str,
) -> impl IntoElement {
    control(theme, "settings-link", focus)
        .text_color(theme.link)
        .on_click(move |_, _, cx| {
            popup::open_uri(uri);
            close(cx);
        })
        .child(icons::icon(icons::SETTINGS, theme.icon_size))
        .child(SharedString::from(label))
}

#[cfg(test)]
mod tests {
    use super::*;

    const M: PanelMetrics = PanelMetrics {
        card_width: 320,
        offset: 6,
        margin: 16,
    };
    /// A 2560x1600 monitor with a 32 px top bar.
    const WORK_TOP: Rect = Rect {
        left: 0,
        top: 32,
        right: 2560,
        bottom: 1600,
    };

    fn anchor(left: i32, right: i32, top: i32, bottom: i32) -> Rect {
        Rect {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn below_a_top_bar_centred_on_the_module() {
        let r = place(
            anchor(1000, 1080, 0, 32),
            BarPosition::Top,
            200,
            M,
            WORK_TOP,
        );
        // Card 880..1200, window 16 px wider each side.
        assert_eq!(
            r,
            Rect {
                left: 864,
                top: 32,
                right: 1216,
                bottom: 32 + 6 + 200 + 16
            }
        );
    }

    #[test]
    fn above_a_bottom_bar() {
        let work = Rect {
            left: 0,
            top: 0,
            right: 2560,
            bottom: 1568,
        };
        let r = place(
            anchor(1000, 1080, 1568, 1600),
            BarPosition::Bottom,
            200,
            M,
            work,
        );
        assert_eq!(r.bottom, 1568);
        assert_eq!(r.top, 1568 - 6 - 200 - 16);
        assert_eq!(r.left, 864);
    }

    #[test]
    fn clamped_at_the_right_and_left_edges() {
        // A module at the far right: the card ends `offset` inside the edge.
        let r = place(
            anchor(2500, 2560, 0, 32),
            BarPosition::Top,
            100,
            M,
            WORK_TOP,
        );
        assert_eq!(r.right - M.margin, 2560 - M.offset);
        let r = place(anchor(0, 40, 0, 32), BarPosition::Top, 100, M, WORK_TOP);
        assert_eq!(r.left + M.margin, M.offset);
    }

    #[test]
    fn on_a_monitor_left_of_the_primary() {
        let work = Rect {
            left: -1920,
            top: -268,
            right: 0,
            bottom: 780,
        };
        let r = place(anchor(-60, -10, -300, -268), BarPosition::Top, 100, M, work);
        assert_eq!(r.top, -268);
        assert_eq!(r.right - M.margin, -M.offset);
    }

    #[test]
    fn tall_cards_are_capped_to_the_work_area() {
        let r = place(
            anchor(1000, 1080, 0, 32),
            BarPosition::Top,
            i32::MAX / 4,
            M,
            WORK_TOP,
        );
        assert_eq!(r.bottom, WORK_TOP.bottom);
        let work = Rect {
            left: 0,
            top: 0,
            right: 2560,
            bottom: 1568,
        };
        let r = place(
            anchor(1000, 1080, 1568, 1600),
            BarPosition::Bottom,
            i32::MAX / 4,
            M,
            work,
        );
        assert_eq!(r.top, 0);
    }

    #[test]
    fn the_bar_edge_follows_the_work_area_when_another_bar_is_closer() {
        // A taskbar above our bar pushed the work area further down.
        let work = Rect {
            top: 80,
            ..WORK_TOP
        };
        let r = place(anchor(1000, 1080, 0, 32), BarPosition::Top, 100, M, work);
        assert_eq!(r.top, 80);
    }

    #[test]
    fn narrower_work_area_than_the_card_pins_left() {
        let work = Rect {
            left: 0,
            top: 32,
            right: 200,
            bottom: 600,
        };
        let r = place(anchor(100, 120, 0, 32), BarPosition::Top, 100, M, work);
        assert_eq!(r.left + M.margin, M.offset);
    }
}
