//! Notification pop-ups: the bar's own banners for new toasts, drawn from the
//! notifications provider while `notifications.on` (and Windows' own banners
//! turned off by `banner_guard` while `notifications.replace_windows`).
//!
//! - **What pops** ([`should_pop`]): a toast whose id is new to this run and
//!   that arrived no earlier than [`STARTUP_SLACK`] before the shell started,
//!   so the startup listing (everything already in the notification centre)
//!   pops nothing. Nothing pops while Windows itself would not show banners
//!   (`SHQueryUserNotificationState` other than "accepts notifications": do
//!   not disturb, quiet hours, a full-screen app, presenting); the toast is
//!   still in Windows' notification centre.
//! - **Stack:** one window at the top right of the monitor with the
//!   foreground window (else the primary), [`MARGIN`] below the work area's
//!   top (so below a bar that reserves space; a small margin from the edge
//!   with autohide). At most [`MAX_SHOWN`], newest on top, then a "+N more"
//!   line.
//! - **Timing** ([`Countdown`]): each pop-up closes [`SHOW_FOR`] after it
//!   appeared; the pointer over the stack pauses all of them.
//! - **Actions:** × closes the pop-up (the toast stays in Windows' centre);
//!   "Clear" or a right click dismisses the toast from Windows too; a click on
//!   the pop-up opens Windows' notification centre (`ms-actioncenter:`),
//!   where the toast's own buttons are (a listener cannot invoke them).
//! - **Window:** never activated, topmost, a tool window (`popup::Role::Toast`).
//!   Created for the first pop-up, destroyed when the stack empties, so an
//!   empty stack costs nothing. One timer task runs only while pop-ups are
//!   shown and not hovered, sleeping until the next one is due.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    div, img, point, prelude::*, px, size, App, AsyncApp, Bounds, BoxShadow, Context, Entity,
    FontWeight, Global, Image, ImageFormat, MouseButton, Pixels, SharedString, Subscription, Task,
    Window, WindowBackgroundAppearance, WindowBounds, WindowHandle, WindowKind, WindowOptions,
};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Shell::{SHQueryUserNotificationState, QUNS_ACCEPTS_NOTIFICATIONS};
use wiri_shell_core::providers::notifications::{
    Notification, Notifications, NotificationsCommand, NotificationsState,
};

use crate::banner_guard::BannerSlot;
use crate::bars;
use crate::icons;
use crate::monitors::{self, Rect};
use crate::popup::{self, Role};
use crate::services::{Feed, Services};
use crate::theme::Theme;

/// How long a pop-up stays (not counting time hovered).
pub const SHOW_FOR: Duration = Duration::from_secs(6);
/// At most this many pop-ups are drawn; the rest is a "+N more" line.
pub const MAX_SHOWN: usize = 3;
/// A toast that arrived up to this long before the shell started still pops
/// (it raced the start); older ones are history.
pub const STARTUP_SLACK_MS: i64 = 2_000;
/// Between the work area's top-right corner and the stack (logical pixels).
pub const MARGIN: f32 = 12.0;
/// The stack's width (logical pixels).
pub const WIDTH: f32 = 360.0;
/// Where a click on a pop-up goes: Windows' notification centre.
const ACTION_CENTER: &str = "ms-actioncenter:";

// ---------------------------------------------------------------------------
// Pure decisions
// ---------------------------------------------------------------------------

/// Whether a toast pops: new to this run, and not older than the run (with
/// [`STARTUP_SLACK_MS`] of slack).
pub fn should_pop(n: &Notification, seen: &HashSet<u32>, started_unix_ms: i64) -> bool {
    !seen.contains(&n.id) && n.arrived_unix_ms >= started_unix_ms - STARTUP_SLACK_MS
}

/// A pop-up's remaining time, paused while the stack is hovered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Countdown {
    remaining: Duration,
    /// When it last resumed; `None` while paused.
    since: Option<Instant>,
}

impl Countdown {
    pub fn start(now: Instant) -> Self {
        Self {
            remaining: SHOW_FOR,
            since: Some(now),
        }
    }

    /// Time left at `now`.
    pub fn left(&self, now: Instant) -> Duration {
        match self.since {
            Some(since) => self
                .remaining
                .saturating_sub(now.saturating_duration_since(since)),
            None => self.remaining,
        }
    }

    pub fn pause(&mut self, now: Instant) {
        self.remaining = self.left(now);
        self.since = None;
    }

    pub fn resume(&mut self, now: Instant) {
        if self.since.is_none() {
            self.since = Some(now);
        }
    }

    pub fn running(&self) -> bool {
        self.since.is_some()
    }
}

/// The stack window: `width` x `height`, its top-right corner `margin` inside
/// the work area's top-right corner; no taller than the work area allows.
pub fn stack_rect(work: Rect, width: i32, height: i32, margin: i32) -> Rect {
    let top = work.top + margin;
    let height = height.min(work.bottom - margin - top).max(0);
    Rect {
        left: work.right - margin - width,
        top,
        right: work.right - margin,
        bottom: top + height,
    }
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

/// One pop-up.
#[derive(Clone)]
struct Popup {
    note: Notification,
    icon: Option<Arc<Image>>,
    countdown: Countdown,
}

#[derive(Default)]
struct PopupHost {
    /// Toast ids seen this run (popped or not).
    seen: HashSet<u32>,
    /// App ids seen this run (their banners are suppressed once).
    apps: HashSet<String>,
    started_unix_ms: i64,
    /// Newest first.
    stack: Vec<Popup>,
    hovered: bool,
    window: Option<(WindowHandle<PopupStack>, isize)>,
    opening: bool,
    /// Sleeps until the next pop-up is due; replaced on every change.
    timer: Option<Task<()>>,
}

impl Global for PopupHost {}

fn now_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Whether Windows would show banners now (not in do-not-disturb, quiet
/// hours, a full-screen app or a presentation).
fn windows_accepts_banners() -> bool {
    unsafe { SHQueryUserNotificationState() }.is_ok_and(|s| s == QUNS_ACCEPTS_NOTIFICATIONS)
}

/// Follow the notifications feed. Call once at startup.
pub fn init(feed: &Entity<Feed<Notifications>>, banners: BannerSlot, cx: &mut App) {
    cx.set_global(PopupHost {
        started_unix_ms: now_unix_ms(),
        ..PopupHost::default()
    });
    cx.observe(feed, move |feed, cx| {
        let Some(state) = feed.read(cx).state().cloned() else {
            return;
        };
        on_state(&state, &banners, cx);
    })
    .detach();
}

fn on_state(state: &NotificationsState, banners: &BannerSlot, cx: &mut App) {
    let host = cx.global_mut::<PopupHost>();
    // Toasts gone from Windows' list (dismissed there) leave the stack.
    let before = host.stack.len();
    host.stack
        .retain(|p| state.items.iter().any(|n| n.id == p.note.id));
    let mut changed = host.stack.len() != before;

    let accepts = windows_accepts_banners();
    let now = Instant::now();
    // Oldest first, so the newest ends up on top.
    for n in state.items.iter().rev() {
        if host.apps.insert(n.app_id.clone()) {
            banners.suppress(&n.app_id);
        }
        let pops = should_pop(n, &host.seen, host.started_unix_ms);
        host.seen.insert(n.id);
        if !pops {
            continue;
        }
        if !accepts {
            tracing::debug!(id = n.id, "Windows is in a quiet mode: not popping");
            continue;
        }
        let icon = n
            .icon
            .as_ref()
            .map(|bytes| Arc::new(Image::from_bytes(ImageFormat::Png, bytes.to_vec())));
        let mut countdown = Countdown::start(now);
        if host.hovered {
            countdown.pause(now);
        }
        host.stack.insert(
            0,
            Popup {
                note: n.clone(),
                icon,
                countdown,
            },
        );
        changed = true;
    }
    if changed {
        refresh(cx);
    }
}

/// The stack changed: open, update or close the window, and re-plan the timer.
fn refresh(cx: &mut App) {
    let host = cx.global_mut::<PopupHost>();
    if host.stack.is_empty() {
        host.timer = None;
        if let Some((handle, hwnd)) = host.window.take() {
            cx.spawn(async move |cx| {
                popup::hide(HWND(hwnd as *mut _));
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            })
            .detach();
        }
        return;
    }
    plan_timer(cx);
    let host = cx.global::<PopupHost>();
    match host.window {
        Some((handle, _)) => {
            let _ = handle.update(cx, |_, _, cx| cx.notify());
        }
        None if !host.opening => {
            cx.global_mut::<PopupHost>().opening = true;
            cx.spawn(async move |cx| {
                if let Err(e) = open_now(cx) {
                    tracing::warn!("opening the notification pop-ups failed: {e:#}");
                }
                let _ = cx.update(|cx| cx.global_mut::<PopupHost>().opening = false);
            })
            .detach();
        }
        None => {}
    }
}

/// Sleep until the next pop-up is due (none while hovered), then drop the
/// expired ones.
fn plan_timer(cx: &mut App) {
    let now = Instant::now();
    let next = cx
        .global::<PopupHost>()
        .stack
        .iter()
        .filter(|p| p.countdown.running())
        .map(|p| p.countdown.left(now))
        .min();
    let timer = next.map(|wait| {
        cx.spawn(async move |cx| {
            cx.background_executor().timer(wait).await;
            let _ = cx.update(|cx| {
                let now = Instant::now();
                let host = cx.global_mut::<PopupHost>();
                host.stack
                    .retain(|p| !p.countdown.running() || !p.countdown.left(now).is_zero());
                refresh(cx);
            });
        })
    });
    cx.global_mut::<PopupHost>().timer = timer;
}

fn set_hovered(hovered: bool, cx: &mut App) {
    let now = Instant::now();
    let host = cx.global_mut::<PopupHost>();
    if host.hovered == hovered {
        return;
    }
    host.hovered = hovered;
    for p in &mut host.stack {
        if hovered {
            p.countdown.pause(now);
        } else {
            p.countdown.resume(now);
        }
    }
    cx.defer(plan_timer);
}

/// Close one pop-up; with `dismiss`, also remove the toast from Windows.
fn close_one(id: u32, dismiss: bool, cx: &mut App) {
    if dismiss {
        if let Some(services) = cx.try_global::<Services>() {
            services
                .notifications
                .read(cx)
                .send(NotificationsCommand::Dismiss(id));
        }
    }
    cx.global_mut::<PopupHost>()
        .stack
        .retain(|p| p.note.id != id);
    // Called from the stack window's own handlers: refresh after its update,
    // so the window can be notified (or closed).
    cx.defer(refresh);
}

// ---------------------------------------------------------------------------
// The window
// ---------------------------------------------------------------------------

/// Where the stack goes: the foreground window's monitor, else the primary.
fn target_monitor() -> Option<(monitors::Monitor, Rect)> {
    monitors::of_foreground().or_else(monitors::primary)
}

/// The stack's window rect for a content `height` (logical), physical pixels.
fn window_rect(work: Rect, scale: f32, height: f32) -> Rect {
    let p = |v: f32| (v * scale).round() as i32;
    stack_rect(work, p(WIDTH), p(height), p(MARGIN))
}

/// Runs in a foreground task, outside gpui updates.
fn open_now(cx: &mut AsyncApp) -> anyhow::Result<()> {
    let (monitor, work) = target_monitor().ok_or_else(|| anyhow::anyhow!("no monitor"))?;
    let scale = monitor.dpi as f32 / 96.0;
    // Opened as tall as the work area allows and fitted to the cards after
    // the first frame (transparent meanwhile), like a panel.
    let rect = window_rect(work, scale, 10_000.0);
    let opened = cx.update(|cx| {
        if cx.global::<PopupHost>().stack.is_empty() {
            return Ok(None);
        }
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
            cx.new(|cx| PopupStack::new(work, scale, window, cx))
        })?;
        let Some(hwnd) = hwnd else {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
            anyhow::bail!("gpui window has no Win32 handle");
        };
        cx.global_mut::<PopupHost>().window = Some((handle, hwnd.0 as isize));
        anyhow::Ok(Some((handle, hwnd)))
    })??;
    let Some((handle, hwnd)) = opened else {
        return Ok(());
    };
    popup::attach(hwnd, Role::Toast)?;
    popup::show_at(hwnd, rect, Role::Toast);
    let _ = handle.update(cx, |stack, _, cx| {
        stack.hwnd = hwnd.0 as isize;
        stack.window_height = rect.height();
        cx.notify();
    });
    tracing::debug!(?rect, "notification pop-ups shown");
    Ok(())
}

/// The pop-up stack's view.
pub struct PopupStack {
    work: Rect,
    scale: f32,
    hwnd: isize,
    window_height: i32,
    _appearance: Subscription,
}

impl PopupStack {
    fn new(work: Rect, scale: f32, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self {
            work,
            scale,
            hwnd: 0,
            window_height: 0,
            _appearance: cx.observe_window_appearance(window, |_, _, cx| cx.notify()),
        }
    }

    /// Fit the window to the cards (in a task, outside this frame).
    fn fit(&mut self, height: Pixels, cx: &mut App) {
        if self.hwnd == 0 {
            return;
        }
        let rect = window_rect(self.work, self.scale, f32::from(height));
        if rect.height() == self.window_height {
            return;
        }
        self.window_height = rect.height();
        let hwnd = self.hwnd;
        cx.spawn(async move |_| popup::move_to(HWND(hwnd as *mut _), rect))
            .detach();
    }
}

impl Render for PopupStack {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::for_appearance(window.appearance());
        let host = cx.global::<PopupHost>();
        let shown: Vec<Popup> = host.stack.iter().take(MAX_SHOWN).cloned().collect();
        let more = host.stack.len().saturating_sub(MAX_SHOWN);

        let mut column = div()
            .id("popups")
            .w_full()
            .flex()
            .flex_col()
            .gap(theme.space_md)
            .on_hover(|hovered, _, cx| set_hovered(*hovered, cx))
            .children(shown.iter().map(|p| card(&theme, p)));
        if more > 0 {
            column = column.child(
                div()
                    .px(theme.panel_padding)
                    .py(theme.space_sm)
                    .rounded(theme.panel_radius)
                    .bg(theme.panel_bg)
                    .border_1()
                    .border_color(theme.panel_border)
                    .text_color(theme.fg_muted)
                    .text_size(theme.text_size_small)
                    .child(SharedString::from(format!("+{more} more"))),
            );
        }
        let this = cx.entity().downgrade();
        div()
            .size_full()
            .flex()
            .flex_col()
            .font_family(theme.font_family.clone())
            .text_size(theme.text_size)
            .text_color(theme.fg)
            .on_children_prepainted(move |bounds, _, cx| {
                if let Some(b) = bounds.first() {
                    let height = b.size.height;
                    let _ = this.update(cx, |stack, cx| stack.fit(height, cx));
                }
            })
            .child(column)
    }
}

/// One pop-up card.
fn card(theme: &Theme, p: &Popup) -> impl IntoElement {
    let id = p.note.id;
    let icon_size = px(32.);
    let icon = match &p.icon {
        Some(image) => img(image.clone()).size(icon_size).into_any_element(),
        None => icons::icon(icons::NOTIFICATION, theme.icon_size_large)
            .size(icon_size)
            .flex()
            .items_center()
            .justify_center()
            .text_color(theme.fg_muted)
            .into_any_element(),
    };
    let text = |s: &str| SharedString::from(s.to_string());
    let small_button = |label: &'static str, name: &'static str| {
        div()
            .id((name, id as usize))
            .px(theme.space_sm)
            .rounded(theme.radius_sm)
            .text_size(theme.text_size_small)
            .text_color(theme.fg_muted)
            .cursor_pointer()
            .hover({
                let hover = theme.panel_surface_hover;
                move |s| s.bg(hover)
            })
            .child(label)
    };
    div()
        .id(("popup", id as usize))
        .flex()
        .flex_row()
        .gap(theme.space_md)
        .p(theme.panel_padding)
        .bg(theme.panel_bg)
        .border_1()
        .border_color(theme.panel_border)
        .rounded(theme.panel_radius)
        .shadow(vec![BoxShadow {
            color: theme.panel_shadow,
            offset: point(px(0.), px(2.)),
            blur_radius: px(6.),
            spread_radius: px(0.),
        }])
        .cursor_pointer()
        .on_click(move |_, _, cx| {
            popup::open_uri(ACTION_CENTER);
            close_one(id, false, cx);
        })
        .on_mouse_down(MouseButton::Right, move |_, _, cx| {
            cx.stop_propagation();
            close_one(id, true, cx);
        })
        .child(icon)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(theme.space_sm)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(theme.text_size_small)
                                .text_color(theme.fg_muted)
                                .child(text(&p.note.app_name)),
                        )
                        .child(small_button("Clear", "clear").on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            close_one(id, true, cx);
                        }))
                        .child(small_button("×", "close").on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            close_one(id, false, cx);
                        })),
                )
                .when(!p.note.title.is_empty(), |d| {
                    d.child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .truncate()
                            .child(text(&p.note.title)),
                    )
                })
                .when(!p.note.body.is_empty(), |d| {
                    d.child(
                        div()
                            .text_color(theme.fg_muted)
                            .line_clamp(3)
                            .child(text(&p.note.body)),
                    )
                }),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(id: u32, arrived: i64) -> Notification {
        Notification {
            id,
            arrived_unix_ms: arrived,
            ..Notification::default()
        }
    }

    #[test]
    fn which_toasts_pop() {
        let started = 1_000_000;
        let mut seen = HashSet::new();
        assert!(should_pop(&note(1, started + 5), &seen, started), "new");
        assert!(
            should_pop(&note(2, started - 1_500), &seen, started),
            "raced the start"
        );
        assert!(
            !should_pop(&note(3, started - 60_000), &seen, started),
            "history"
        );
        seen.insert(1);
        assert!(
            !should_pop(&note(1, started + 5), &seen, started),
            "already seen"
        );
    }

    #[test]
    fn countdowns_pause_and_resume() {
        let t0 = Instant::now();
        let mut c = Countdown::start(t0);
        assert_eq!(c.left(t0), SHOW_FOR);
        assert_eq!(c.left(t0 + Duration::from_secs(2)), Duration::from_secs(4));
        c.pause(t0 + Duration::from_secs(2));
        assert!(!c.running());
        // Hovered for a minute: nothing runs out.
        assert_eq!(c.left(t0 + Duration::from_secs(62)), Duration::from_secs(4));
        c.resume(t0 + Duration::from_secs(62));
        assert_eq!(c.left(t0 + Duration::from_secs(65)), Duration::from_secs(1));
        assert!(c.left(t0 + Duration::from_secs(70)).is_zero());
        // Resuming twice keeps the first start.
        c.resume(t0 + Duration::from_secs(66));
        assert_eq!(c.left(t0 + Duration::from_secs(65)), Duration::from_secs(1));
    }

    #[test]
    fn stack_sits_in_the_top_right_of_the_work_area() {
        // A reserved 32 px top bar: the stack starts below it.
        let work = Rect {
            left: 0,
            top: 32,
            right: 2560,
            bottom: 1600,
        };
        assert_eq!(
            stack_rect(work, 360, 300, 12),
            Rect {
                left: 2188,
                top: 44,
                right: 2548,
                bottom: 344
            }
        );
        // Autohide: the work area is the whole monitor; a margin from its edge.
        let full = Rect { top: 0, ..work };
        assert_eq!(stack_rect(full, 360, 300, 12).top, 12);
        // Taller than the work area: capped.
        assert_eq!(stack_rect(work, 360, 99_999, 12).bottom, 1600 - 12);
        // A monitor left of the primary, at 150 %.
        let left = Rect {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1080,
        };
        assert_eq!(window_rect(left, 1.5, 100.0).right, -18);
        assert_eq!(window_rect(left, 1.5, 100.0).width(), 540);
    }
}
