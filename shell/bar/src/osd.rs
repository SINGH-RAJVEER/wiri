//! The on-screen display for volume and brightness changes: a small pill at
//! the bottom centre of the monitor with the foreground window (else the one
//! under the cursor), with an icon, a level bar and the percent.
//!
//! [`show`] is the whole API. The window is created on the first call, reused
//! by calls while it is visible (which also restart the hide timer), and
//! destroyed [`HIDE_AFTER`] after the last one, so a hidden OSD costs nothing.
//! It never takes focus and clicks go through it (see `popup`).
//!
//! The audio and brightness widgets call it when their provider reports a
//! change the user made, if the config's `osd { }` asks for that OSD.
//!
//! Idle cost: nothing while hidden; one timer while shown.

use std::time::Duration;

use gpui::{
    div, point, prelude::*, px, size, App, AsyncApp, Bounds, BoxShadow, Context, Global,
    SharedString, Task, Window, WindowBackgroundAppearance, WindowBounds, WindowHandle, WindowKind,
    WindowOptions,
};

use crate::bars;
use crate::icons;
use crate::monitors::{self, Rect};
use crate::popup::{self, Role};
use crate::theme::Theme;
use crate::widgets::level_bar;

/// How long the OSD stays after the last update.
pub const HIDE_AFTER: Duration = Duration::from_millis(1500);

/// What the OSD shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // Called by the audio and brightness widgets (next phase).
pub enum OsdKind {
    /// The default output's volume, 0..=100.
    Volume { percent: u8, muted: bool },
    /// The display's brightness, 0..=100.
    Brightness { percent: u8 },
}

impl OsdKind {
    fn glyph(self) -> char {
        match self {
            OsdKind::Volume { percent, muted } => icons::volume(percent, muted),
            OsdKind::Brightness { percent } => icons::brightness(percent),
        }
    }

    fn percent(self) -> u8 {
        match self {
            OsdKind::Volume { percent, .. } | OsdKind::Brightness { percent } => percent.min(100),
        }
    }

    fn muted(self) -> bool {
        matches!(self, OsdKind::Volume { muted: true, .. })
    }
}

#[derive(Default)]
struct OsdHost {
    window: Option<WindowHandle<Osd>>,
    /// The latest kind; what a window being opened shows.
    latest: Option<OsdKind>,
    opening: bool,
    /// Hides (destroys) the window; replaced, and so restarted, on each show.
    hide: Option<Task<()>>,
}

impl Global for OsdHost {}

/// Show (or update) the OSD. Safe to call from anywhere on the UI thread,
/// including inside a gpui update: native work is deferred to a task.
#[allow(dead_code)] // Called by the audio and brightness widgets (next phase).
pub fn show(kind: OsdKind, cx: &mut App) {
    let host = cx.default_global::<OsdHost>();
    host.latest = Some(kind);
    if let Some(window) = host.window {
        // Within the OSD's own update this fails; nothing calls it from there.
        let _ = window.update(cx, |osd, _, cx| {
            if osd.kind != kind {
                osd.kind = kind;
                cx.notify();
            }
        });
    } else if !host.opening {
        host.opening = true;
        cx.spawn(async move |cx| {
            if let Err(e) = open_now(cx) {
                tracing::warn!("opening the OSD failed: {e:#}");
            }
            let _ = cx.update(|cx| cx.default_global::<OsdHost>().opening = false);
        })
        .detach();
    }
    let hide = cx.spawn(async move |cx| {
        cx.background_executor().timer(HIDE_AFTER).await;
        let _ = cx.update(hide_now);
    });
    cx.default_global::<OsdHost>().hide = Some(hide);
}

fn hide_now(cx: &mut App) {
    let host = cx.default_global::<OsdHost>();
    host.hide = None;
    host.latest = None;
    if let Some(window) = host.window.take() {
        let _ = window.update(cx, |_, window, _| window.remove_window());
        tracing::debug!("OSD hidden");
    }
}

/// The OSD's window rect: `width` x `height` centred horizontally on the work
/// area, its bottom `offset` above the work area's bottom. Physical pixels.
pub fn place(work: Rect, width: i32, height: i32, offset: i32) -> Rect {
    let left = work.center_x() - width / 2;
    let bottom = (work.bottom - offset).max(work.top + height);
    Rect {
        left,
        top: bottom - height,
        right: left + width,
        bottom,
    }
}

/// Runs in a foreground task, outside gpui updates.
fn open_now(cx: &mut AsyncApp) -> anyhow::Result<()> {
    let (monitor, work) = monitors::for_osd().ok_or_else(|| anyhow::anyhow!("no monitor"))?;
    let scale = monitor.dpi as f32 / 96.0;
    let theme = Theme::dark();
    let p = |v: gpui::Pixels| (f32::from(v) * scale).round() as i32;
    let margin = p(theme.panel_margin);
    let card = place(
        work,
        p(theme.osd_width),
        p(theme.osd_height),
        p(theme.osd_bottom_offset),
    );
    let rect = Rect {
        left: card.left - margin,
        top: card.top - margin,
        right: card.right + margin,
        bottom: card.bottom + margin,
    };

    let opened = cx.update(|cx| {
        let Some(kind) = cx.default_global::<OsdHost>().latest else {
            return Ok(None); // Hidden before it opened.
        };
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
            cx.new(|cx| Osd::new(kind, window, cx))
        })?;
        cx.default_global::<OsdHost>().window = Some(handle);
        anyhow::Ok(Some((handle, hwnd)))
    })??;
    let Some((handle, hwnd)) = opened else {
        return Ok(());
    };
    let Some(hwnd) = hwnd else {
        let _ = cx.update(hide_now);
        let _ = handle;
        anyhow::bail!("gpui window has no Win32 handle");
    };
    popup::attach(hwnd, Role::Osd)?;
    popup::show_at(hwnd, rect, Role::Osd);
    tracing::debug!(?rect, "OSD shown");
    Ok(())
}

/// The OSD's view.
pub struct Osd {
    kind: OsdKind,
    _appearance: gpui::Subscription,
}

impl Osd {
    fn new(kind: OsdKind, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self {
            kind,
            _appearance: cx.observe_window_appearance(window, |_, _, cx| cx.notify()),
        }
    }
}

impl Render for Osd {
    fn render(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::for_appearance(window.appearance());
        let kind = self.kind;
        let (fg, fill) = if kind.muted() {
            (theme.fg_dim, theme.fg_dim)
        } else {
            (theme.fg, theme.level_fill)
        };
        let card = div()
            .w(theme.osd_width)
            .h(theme.osd_height)
            .flex()
            .flex_row()
            .items_center()
            .gap(theme.space_lg)
            .px(theme.panel_padding)
            .bg(theme.panel_bg)
            .border_1()
            .border_color(theme.panel_border)
            .rounded(theme.osd_height)
            .shadow(vec![BoxShadow {
                color: theme.panel_shadow,
                offset: point(px(0.), theme.panel_shadow_offset),
                blur_radius: theme.panel_shadow_blur,
                spread_radius: px(0.),
            }])
            .text_color(fg)
            .child(icons::icon(kind.glyph(), theme.icon_size_large))
            .child(
                div()
                    .flex_1()
                    .child(level_bar(&theme, kind.percent(), fill)),
            )
            .child(
                div()
                    .min_w(px(28.))
                    .flex()
                    .justify_end()
                    .font_family(theme.font_family.clone())
                    .text_size(theme.text_size)
                    .child(SharedString::from(kind.percent().to_string())),
            );
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(card)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bottom_centre_of_the_work_area() {
        let work = Rect {
            left: 0,
            top: 32,
            right: 2560,
            bottom: 1600,
        };
        assert_eq!(
            place(work, 440, 104, 128),
            Rect {
                left: 1060,
                top: 1600 - 128 - 104,
                right: 1500,
                bottom: 1600 - 128
            }
        );
        let left_monitor = Rect {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1040,
        };
        let r = place(left_monitor, 200, 50, 60);
        assert_eq!((r.left, r.right), (-1060, -860));
        assert_eq!(r.bottom, 980);
    }

    #[test]
    fn a_tiny_work_area_keeps_it_inside() {
        let work = Rect {
            left: 0,
            top: 0,
            right: 300,
            bottom: 80,
        };
        let r = place(work, 200, 50, 60);
        assert_eq!(r.top, 0);
    }

    #[test]
    fn kinds() {
        let v = OsdKind::Volume {
            percent: 120,
            muted: true,
        };
        assert_eq!(v.percent(), 100);
        assert!(v.muted());
        assert_eq!(v.glyph(), icons::MUTE);
        let b = OsdKind::Brightness { percent: 80 };
        assert!(!b.muted());
        assert_eq!(b.glyph(), icons::BRIGHTNESS);
    }
}
