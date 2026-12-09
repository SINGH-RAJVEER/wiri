//! One bar window per monitor: opening them, and keeping the set in step with
//! the connected monitors.

use std::time::{Duration, Instant};

use gpui::{
    point, px, size, App, AppContext, AsyncApp, Bounds, DisplayId, Entity,
    WindowBackgroundAppearance, WindowBounds, WindowHandle, WindowKind, WindowOptions,
};
use windows::Win32::Foundation::HWND;
use wiri_shell_core::ipc::CommandSender;

use crate::appbar::{self, Geometry, NativeEvent};
use crate::monitors::{self, Monitor};
use crate::popup;
use crate::services::Services;
use crate::state::Store;
use crate::ui::Bar;

struct BarWindow {
    monitor: Monitor,
    handle: WindowHandle<Bar>,
    hwnd: isize,
}

impl BarWindow {
    fn hwnd(&self) -> HWND {
        HWND(self.hwnd as *mut _)
    }
}

/// Open a bar on every monitor, then follow display changes and config
/// geometry changes until the app quits.  Display-change notifications are
/// debounced: Windows sends a burst of `WM_DISPLAYCHANGE` (one per bar,
/// sometimes several per change).  Geometry changes (position, height) are
/// applied at once, to the existing app bar registrations; `reconcile` applies
/// the current geometry too, so one swallowed by the debounce is not lost.
pub async fn run(
    cx: &mut AsyncApp,
    store: Entity<Store>,
    commands: CommandSender,
    events: async_channel::Receiver<NativeEvent>,
) {
    let mut bars: Vec<BarWindow> = Vec::new();
    reconcile(cx, &mut bars, &store, &commands);
    while let Ok(event) = events.recv().await {
        match event {
            NativeEvent::DisplaysChanged => {
                cx.background_executor()
                    .timer(Duration::from_millis(500))
                    .await;
                while let Ok(event) = events.try_recv() {
                    if let NativeEvent::Suspending(at) = event {
                        stop_caffeine_on_suspend(cx, at);
                    }
                }
                tracing::info!("displays changed");
                reconcile(cx, &mut bars, &store, &commands);
            }
            NativeEvent::GeometryChanged => {
                let Ok(geometry) = store.read_with(cx, |store, _| store.geometry()) else {
                    break;
                };
                // Outside any gpui update: this moves and resizes windows.
                for bar in &bars {
                    appbar::set_geometry(bar.hwnd(), geometry);
                }
            }
            NativeEvent::Suspending(at) => stop_caffeine_on_suspend(cx, at),
        }
    }
}

fn stop_caffeine_on_suspend(cx: &mut AsyncApp, at: Instant) {
    let _ = cx.update(|cx| {
        let caffeine = cx.global::<Services>().caffeine.clone();
        caffeine.update(cx, |caffeine, cx| caffeine.suspending(at, cx));
    });
}

/// Make the set of bars match the connected monitors.  New bars are opened
/// before old ones are closed, because gpui quits when its last window closes.
fn reconcile(
    cx: &mut AsyncApp,
    bars: &mut Vec<BarWindow>,
    store: &Entity<Store>,
    commands: &CommandSender,
) {
    let monitors = monitors::enumerate();
    if monitors.is_empty() {
        tracing::warn!("no monitors; keeping the current bars");
        return;
    }
    let geometry = store
        .read_with(cx, |store, _| store.geometry())
        .unwrap_or_default();

    for monitor in &monitors {
        match bars.iter_mut().find(|b| b.monitor.device == monitor.device) {
            Some(bar) if bar.monitor != *monitor => {
                tracing::info!(device = %monitor.device, "monitor changed; repositioning its bar");
                bar.monitor = monitor.clone();
                appbar::update_monitor(bar.hwnd(), monitor.rect, monitor.dpi, geometry);
            }
            Some(bar) => appbar::set_geometry(bar.hwnd(), geometry),
            None => match cx.update(|cx| open_bar(cx, monitor, geometry, store, commands)) {
                Ok(Ok((handle, hwnd))) => {
                    // Outside the gpui update: attaching moves the window.
                    if let Err(e) = appbar::attach(
                        hwnd,
                        monitor.device.clone(),
                        monitor.rect,
                        monitor.dpi,
                        geometry,
                    ) {
                        tracing::error!(device = %monitor.device, "{e:#}");
                    }
                    bars.push(BarWindow {
                        monitor: monitor.clone(),
                        handle,
                        hwnd: hwnd.0 as isize,
                    });
                }
                Ok(Err(e)) => {
                    tracing::error!(device = %monitor.device, "opening bar failed: {e:#}")
                }
                Err(e) => tracing::error!("app gone: {e:#}"),
            },
        }
    }

    bars.retain(|bar| {
        if monitors.iter().any(|m| m.device == bar.monitor.device) {
            return true;
        }
        tracing::info!(device = %bar.monitor.device, "monitor gone; closing its bar");
        appbar::detach(bar.hwnd());
        let _ = bar.handle.update(cx, |_, window, _| window.remove_window());
        false
    });
}

fn open_bar(
    cx: &mut App,
    monitor: &Monitor,
    geometry: Geometry,
    store: &Entity<Store>,
    commands: &CommandSender,
) -> anyhow::Result<(WindowHandle<Bar>, HWND)> {
    let scale = monitor.dpi as f32 / 96.0;
    // gpui's logical coordinates for a display divide its physical origin by
    // that display's own scale; the window is moved to the exact physical
    // rect by `appbar::attach` anyway, this only picks the right display.
    let bounds = Bounds {
        origin: point(
            px(monitor.rect.left as f32 / scale),
            px(monitor.rect.top as f32 / scale),
        ),
        size: size(
            px(monitor.rect.width() as f32 / scale),
            px(geometry.height_dip as f32),
        ),
    };
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: None,
        focus: false,
        // Shown by `appbar::attach` with SW_SHOWNOACTIVATE once positioned;
        // gpui's own show path would activate the window.
        show: false,
        kind: WindowKind::PopUp,
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        display_id: display_for(cx, &bounds),
        window_background: WindowBackgroundAppearance::Opaque,
        app_id: Some("wiri-shell".into()),
        window_min_size: None,
        window_decorations: None,
        tabbing_identifier: None,
    };

    let device = monitor.device.clone();
    let store = store.clone();
    let commands = commands.clone();
    let mut hwnd = None;
    let handle = cx.open_window(options, |window, cx| {
        hwnd = popup::hwnd_of(window);
        cx.new(|cx| Bar::new(device, store, commands, window, cx))
    })?;
    let hwnd = hwnd.ok_or_else(|| anyhow::anyhow!("gpui window has no Win32 handle"))?;
    Ok((handle, hwnd))
}

/// The gpui display whose bounds match the monitor's.
fn display_for(cx: &App, bounds: &Bounds<gpui::Pixels>) -> Option<DisplayId> {
    let close = |a: gpui::Pixels, b: gpui::Pixels| (f32::from(a) - f32::from(b)).abs() < 1.5;
    cx.displays()
        .into_iter()
        .find(|d| {
            let db = d.bounds();
            close(db.origin.x, bounds.origin.x)
                && close(db.origin.y, bounds.origin.y)
                && close(db.size.width, bounds.size.width)
        })
        .map(|d| d.id())
}

/// The gpui display of a monitor, for opening other windows (panels, the
/// OSD) on it.
pub fn display_of(cx: &App, monitor: &Monitor) -> Option<DisplayId> {
    let scale = monitor.dpi as f32 / 96.0;
    let bounds = Bounds {
        origin: point(
            px(monitor.rect.left as f32 / scale),
            px(monitor.rect.top as f32 / scale),
        ),
        size: size(
            px(monitor.rect.width() as f32 / scale),
            px(monitor.rect.height() as f32 / scale),
        ),
    };
    display_for(cx, &bounds)
}
