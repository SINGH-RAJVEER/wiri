//! Zoomed workspace overview, rendered with live DWM thumbnails.
//!
//! Source HWNDs are never resized here. All HWND/DWM/GDI operations belong to
//! a session-local message thread, which is destroyed on exit (no idle thread
//! or timer). Engine calls only publish snapshots and post messages: in
//! particular, `exit` never waits while the engine lock is held.
//!
//! The engine publishes workspace backgrounds, keyboard focus and tiles in one frame.
//! Mouse selections are delivered to `set_handler` on the overlay thread. The
//! handler must route them through the engine, not activate source HWNDs directly.

use crate::config::overview_config::OverviewConfig;
use crate::layout::overview_geometry::intersect;
use crate::utils::{Point, Rect, WindowId};
#[path = "overview_appearance.rs"]
mod appearance;
#[cfg(target_os = "windows")]
#[path = "overview_wallpaper.rs"]
mod wallpaper;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;

/// A zoomed workspace background, in screen pixels, including empty workspaces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverviewWorkspace {
    /// The monitor-local stable workspace key (never its visible position).
    pub id: i32,
    /// The session-stable IPC identity (`Workspace::ipc_id`), the id `windows` reports.
    pub ipc_id: u64,
    /// The workspace's name, else "Workspace N" by its visible position.
    pub label: String,
    pub rect: Rect,
    pub active: bool,
    /// `depth { overview }`: the row's size relative to the overview zoom, in thousandths
    /// (1000: flat), and its opacity (255: flat).
    pub depth_milli: u16,
    pub opacity: u8,
}

/// The opacity of a thumbnail cropped to `clip`: that of the workspace row it belongs to
/// (`depth { overview }` dims rows away from the current one), else fully opaque.
pub(crate) fn row_opacity(workspaces: &[OverviewWorkspace], clip: Option<Rect>) -> u8 {
    clip.and_then(|clip| {
        workspaces
            .iter()
            .find(|ws| ws.rect.loc.y == clip.loc.y && ws.rect.size.h == clip.size.h)
    })
    .map_or(255, |ws| ws.opacity)
}

/// Blend the three low bytes independently. Callers supply matching channel order.
pub(crate) fn blend_colorref(color: u32, under: u32, opacity: u8) -> u32 {
    let t = opacity as u32;
    let ch = |shift: u32| {
        let (a, b) = ((color >> shift) & 0xff, (under >> shift) & 0xff);
        ((a * t + b * (255 - t) + 127) / 255) << shift
    };
    ch(16) | ch(8) | ch(0)
}

#[cfg(test)]
impl OverviewWorkspace {
    /// A workspace background without a name (tests and pure geometry).
    pub fn new(id: i32, rect: Rect, active: bool) -> Self {
        Self {
            id,
            ipc_id: id.max(0) as u64,
            label: format!("Workspace {id}"),
            rect,
            active,
            depth_milli: 1000,
            opacity: 255,
        }
    }
}

/// Publish this after computing an overview layout, including after keyboard
/// navigation. Bounds are the focused monitor, not the primary screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverviewContext {
    pub bounds: Rect,
    pub workspaces: Vec<OverviewWorkspace>,
    pub focused: Option<WindowId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverviewCommand {
    /// Focus the window (switching workspace if needed), then exit overview.
    SelectWindow(WindowId),
    /// Activate even an empty workspace, then exit overview.
    SelectWorkspace(i32),
    /// Drag dwell changes the camera without closing it.
    ActivateWorkspace(i32),
    PreviousWorkspace,
    NextWorkspace,
    DropWindow {
        window: WindowId,
        target: crate::overlay::overview_pointer::DropTarget,
    },
    /// A horizontal scroll of the camera, in screen pixels (a right-drag or the
    /// horizontal axis of a two-finger scroll).
    ScrollView(i32),
    Close,
}

pub type OverviewHandler = Arc<dyn Fn(OverviewCommand) + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OverviewTile {
    pub rect: Rect,
    pub clip: Rect,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OverviewFrame {
    pub context: OverviewContext,
    pub tiles: HashMap<WindowId, OverviewTile>,
    pub appearance: OverviewConfig,
    pub zoom: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OverviewWindowState {
    pub id: WindowId,
    pub visible: bool,
    pub rect: Option<Rect>,
}

pub trait ThumbnailOverviewSink: Send + Sync {
    fn enter(&self, frame: OverviewFrame);
    fn update(&self, frame: OverviewFrame);
    /// The overview's opaque host is on screen and has painted. Until then a window
    /// shown for its preview would appear over the desktop for a moment.
    fn covering(&self) -> bool {
        true
    }
    fn selection_at(&self, _point: Point) -> Option<OverviewCommand> {
        None
    }
    /// Asynchronous: safe while holding the engine lock.
    fn exit(&self);
    fn exit_after_layout(&self, _changes: Vec<OverviewWindowState>) {
        self.exit();
    }
    fn registered_count(&self) -> usize;
}

#[derive(Default)]
pub struct MockThumbnailOverview {
    inner: Mutex<MockState>,
}

#[derive(Default)]
struct MockState {
    register_calls: u32,
    unregister_calls: u32,
    enter_calls: u32,
    exit_calls: u32,
    frame: Option<OverviewFrame>,
    /// Whether the host is still coming up (`covering` is false).
    uncovered: bool,
}

impl MockState {
    fn replace_frame(&mut self, frame: Option<OverviewFrame>) {
        let previous = std::mem::replace(&mut self.frame, frame);
        let old = previous.as_ref().map(|f| &f.tiles);
        let new = self.frame.as_ref().map(|f| &f.tiles);
        if let Some(tiles) = old {
            self.unregister_calls += tiles
                .keys()
                .filter(|id| new.is_none_or(|tiles| !tiles.contains_key(id)))
                .count() as u32;
        }
        if let Some(tiles) = new {
            self.register_calls += tiles
                .keys()
                .filter(|id| old.is_none_or(|tiles| !tiles.contains_key(id)))
                .count() as u32;
        }
    }
}

impl MockThumbnailOverview {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
    pub fn register_calls(&self) -> u32 {
        self.inner.lock().register_calls
    }
    pub fn unregister_calls(&self) -> u32 {
        self.inner.lock().unregister_calls
    }
    pub fn enter_calls(&self) -> u32 {
        self.inner.lock().enter_calls
    }
    pub fn exit_calls(&self) -> u32 {
        self.inner.lock().exit_calls
    }
    pub fn last_dst_rect(&self, id: WindowId) -> Option<Rect> {
        Some(self.inner.lock().frame.as_ref()?.tiles.get(&id)?.rect)
    }
    /// The workspace crop the engine published for this tile, if it published one.
    pub fn last_clip(&self, id: WindowId) -> Option<Rect> {
        Some(self.inner.lock().frame.as_ref()?.tiles.get(&id)?.clip)
    }
    pub fn last_context(&self) -> Option<OverviewContext> {
        Some(self.inner.lock().frame.as_ref()?.context.clone())
    }
    pub fn registered_count(&self) -> usize {
        self.inner
            .lock()
            .frame
            .as_ref()
            .map_or(0, |f| f.tiles.len())
    }
    /// Simulate a host that has not painted yet (false) or is up (true).
    pub fn set_covering(&self, covering: bool) {
        self.inner.lock().uncovered = !covering;
    }
}

impl ThumbnailOverviewSink for MockThumbnailOverview {
    fn covering(&self) -> bool {
        !self.inner.lock().uncovered
    }
    fn enter(&self, frame: OverviewFrame) {
        let mut state = self.inner.lock();
        state.enter_calls += 1;
        state.replace_frame(None);
        state.replace_frame(Some(frame));
    }
    fn update(&self, frame: OverviewFrame) {
        let mut state = self.inner.lock();
        if state.frame.is_some() {
            state.replace_frame(Some(frame));
        }
    }
    #[cfg(any(target_os = "windows", test))]
    fn selection_at(&self, point: Point) -> Option<OverviewCommand> {
        let state = self.inner.lock();
        let frame = state.frame.as_ref()?;
        let tiles = frame.tiles.iter().filter_map(|(&id, tile)| {
            thumbnail_destination(tile.rect, frame.context.bounds, Some(tile.clip))
                .map(|rect| (id, rect))
        });
        Some(hit_test(Some(&frame.context), tiles, point.x, point.y))
    }
    fn exit(&self) {
        let mut state = self.inner.lock();
        state.exit_calls += 1;
        state.replace_frame(None);
    }
    fn registered_count(&self) -> usize {
        self.registered_count()
    }
}

// Geometry/hit-testing deliberately contain no Win32 calls.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn contains(rect: Rect, x: i32, y: i32) -> bool {
    let (x, y) = (i64::from(x), i64::from(y));
    x >= i64::from(rect.loc.x)
        && y >= i64::from(rect.loc.y)
        && x < i64::from(rect.loc.x) + i64::from(rect.size.w)
        && y < i64::from(rect.loc.y) + i64::from(rect.size.h)
}

#[cfg(any(target_os = "windows", test))]
fn hit_test(
    context: Option<&OverviewContext>,
    tiles: impl IntoIterator<Item = (WindowId, Rect)>,
    x: i32,
    y: i32,
) -> OverviewCommand {
    if context.is_some_and(|ctx| !contains(ctx.bounds, x, y)) {
        return OverviewCommand::Close;
    }
    let focused = context.and_then(|ctx| ctx.focused);
    let mut first_hit = None;
    for (id, rect) in tiles {
        if contains(rect, x, y) {
            // The focused tile is visually on top when rectangles overlap.
            if focused.is_none() || focused == Some(id) {
                return OverviewCommand::SelectWindow(id);
            }
            first_hit.get_or_insert(id);
        }
    }
    if let Some(id) = first_hit {
        return OverviewCommand::SelectWindow(id);
    }
    if let Some(context) = context {
        if let Some(ws) = context.workspaces.iter().find(|w| contains(w.rect, x, y)) {
            return OverviewCommand::SelectWorkspace(ws.id);
        }
    }
    OverviewCommand::Close
}

/// Clip to the monitor and convert screen -> host coordinates, cropping the
/// source proportionally. Merely clipping rcDestination would squash previews.
///
/// `clip` limits the tile to its workspace row in screen space. The row spans
/// the monitor's width, allowing the strip to extend past the workspace card.
#[cfg(test)]
fn thumbnail_geometry(
    dst: Rect,
    bounds: Rect,
    source: (i32, i32),
    clip: Option<Rect>,
) -> Option<(Rect, Rect)> {
    source_crop(
        dst,
        bounds,
        thumbnail_destination(dst, bounds, clip)?,
        source,
    )
}

#[cfg(any(target_os = "windows", test))]
fn thumbnail_destination(dst: Rect, bounds: Rect, clip: Option<Rect>) -> Option<Rect> {
    let clip_bounds = match clip {
        Some(clip) => intersect(bounds, clip)?,
        None => bounds,
    };
    intersect(dst, clip_bounds)
}

/// Width of the ring painted around the focused tile, outside the tile.
#[cfg(any(target_os = "windows", test))]
const FOCUS_RING: u32 = 4;

/// Keep a neighbouring preview off the focus ring. DWM draws previews over anything
/// the host paints, and a fullscreen column has no gap, so the column beside it
/// would cover the ring. A preview that reaches into the ring band without covering
/// the focused tile itself is trimmed to its largest part outside the band.
#[cfg(any(target_os = "windows", test))]
fn clear_of_focus_ring(visible: Rect, focused: Rect) -> Option<Rect> {
    let w = FOCUS_RING as i32;
    let ring = Rect::new(
        focused.loc.x - w,
        focused.loc.y - w,
        focused.size.w + 2 * FOCUS_RING,
        focused.size.h + 2 * FOCUS_RING,
    );
    if intersect(visible, ring).is_none() || intersect(visible, focused).is_some() {
        return Some(visible);
    }
    let (x, y, right, bottom) = (
        visible.loc.x,
        visible.loc.y,
        visible.right(),
        visible.bottom(),
    );
    let span = |from: i32, to: i32| (to > from).then(|| (to - from) as u32);
    [
        span(x, ring.loc.x).map(|w| Rect::new(x, y, w, visible.size.h)),
        span(ring.right(), right).map(|w| Rect::new(ring.right(), y, w, visible.size.h)),
        span(y, ring.loc.y).map(|h| Rect::new(x, y, visible.size.w, h)),
        span(ring.bottom(), bottom).map(|h| Rect::new(x, ring.bottom(), visible.size.w, h)),
    ]
    .into_iter()
    .flatten()
    .max_by_key(|r| u64::from(r.size.w) * u64::from(r.size.h))
}

#[cfg(any(target_os = "windows", test))]
fn source_crop(dst: Rect, bounds: Rect, visible: Rect, source: (i32, i32)) -> Option<(Rect, Rect)> {
    if source.0 <= 0 || source.1 <= 0 {
        return None;
    }
    let x = i64::from(visible.loc.x);
    let y = i64::from(visible.loc.y);
    let right = x + i64::from(visible.size.w);
    let bottom = y + i64::from(visible.size.h);
    let sx =
        |v: i64| ((v - i64::from(dst.loc.x)) * i64::from(source.0) / i64::from(dst.size.w)) as i32;
    let sy =
        |v: i64| ((v - i64::from(dst.loc.y)) * i64::from(source.1) / i64::from(dst.size.h)) as i32;
    let src = Rect::new(
        sx(x),
        sy(y),
        (sx(right) - sx(x)).max(1) as u32,
        (sy(bottom) - sy(y)).max(1) as u32,
    );
    Some((
        Rect::new(
            (x - i64::from(bounds.loc.x)) as i32,
            (y - i64::from(bounds.loc.y)) as i32,
            (right - x) as u32,
            (bottom - y) as u32,
        ),
        src,
    ))
}

/// Place the caption above the card when the whole line fits between cards.
/// DWM draws window previews over anything painted inside the card.
fn workspace_caption(card: Rect, previous_bottom: i32, text_height: u32) -> Rect {
    let above = card.loc.y - 5 - text_height as i32;
    let top = if above >= previous_bottom.max(0) + 4 {
        above
    } else {
        card.loc.y + 5
    };
    Rect::new(
        card.loc.x + 6,
        top,
        card.size.w.saturating_sub(12),
        text_height,
    )
}

#[cfg(target_os = "windows")]
mod win {
    use super::*;
    use crate::overlay::overview_pointer::TOUCH_LONG_PRESS_MS;
    use std::sync::{
        atomic::{AtomicBool, AtomicIsize, Ordering},
        OnceLock,
    };
    use std::time::{Duration, Instant};
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{
        BOOL, COLORREF, HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
    };
    use windows::Win32::Graphics::Dwm::{
        DwmFlush, DwmQueryThumbnailSourceSize, DwmRegisterThumbnail, DwmUnregisterThumbnail,
        DwmUpdateThumbnailProperties, DWM_THUMBNAIL_PROPERTIES, DWM_TNP_OPACITY,
        DWM_TNP_RECTDESTINATION, DWM_TNP_RECTSOURCE, DWM_TNP_SOURCECLIENTAREAONLY, DWM_TNP_VISIBLE,
    };
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint, FillRect, GetTextMetricsW,
        InvalidateRect, SetBkMode, SetTextColor, UpdateWindow, DT_END_ELLIPSIS, DT_NOPREFIX,
        DT_SINGLELINE, HDC, PAINTSTRUCT, TEXTMETRICW, TRANSPARENT,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
    use windows::Win32::UI::WindowsAndMessaging::*;

    const DRAG_DWELL: usize = 1;
    const LONG_PRESS: usize = 2;
    const HANDOFF: usize = 3;
    const HANDOFF_TIMEOUT: Duration = Duration::from_millis(100);
    const REFRESH: u32 = WM_APP + 0x219;
    const BACKDROP: u32 = 0x0018_1210;
    const WORKSPACE: u32 = 0x0036_2b24;
    const FOCUS: u32 = 0x00ff_c878;
    const HOVER: u32 = 0x00aa_aaa0;

    #[derive(Default)]
    struct HitTargets {
        scene: Option<Arc<OverviewFrame>>,
        tiles: Vec<(WindowId, Rect)>,
    }

    struct Session {
        scene: Mutex<Arc<OverviewFrame>>,
        hit_targets: Mutex<HitTargets>,
        hwnd: AtomicIsize,
        queued: AtomicBool,
        closed: AtomicBool,
        /// Set once the host is shown and its first frame composed.
        covering: AtomicBool,
        handoff: Mutex<Option<(Instant, Vec<OverviewWindowState>)>>,
        handler: Arc<Mutex<Option<OverviewHandler>>>,
    }
    impl Session {
        fn wake(&self) {
            let raw = self.hwnd.load(Ordering::Acquire);
            if raw != 0 && !self.queued.swap(true, Ordering::AcqRel) {
                if unsafe { PostMessageW(HWND(raw as *mut _), REFRESH, WPARAM(0), LPARAM(0)) }
                    .is_err()
                {
                    self.queued.store(false, Ordering::Release);
                }
            }
        }
        fn close(&self) {
            self.closed.store(true, Ordering::Release);
            self.wake();
        }
        fn selection_at(&self, point: Point) -> Option<OverviewCommand> {
            let targets = self.hit_targets.lock();
            let scene = targets.scene.as_ref()?;
            Some(hit_test(
                Some(&scene.context),
                targets.tiles.iter().copied(),
                point.x,
                point.y,
            ))
        }
        fn command(&self, command: OverviewCommand) {
            if self.closed.load(Ordering::Acquire) || self.handoff.lock().is_some() {
                return;
            }
            // Do not hold any overlay mutex across a callback into the engine.
            let handler = self.handler.lock().clone();
            if let Some(handler) = handler {
                handler(command);
            }
        }
    }

    pub struct DwmThumbnailOverview {
        session: Mutex<Option<Arc<Session>>>,
        handler: Arc<Mutex<Option<OverviewHandler>>>,
    }
    impl DwmThumbnailOverview {
        pub fn new() -> Arc<Self> {
            Arc::new(Self {
                session: Mutex::new(None),
                handler: Arc::new(Mutex::new(None)),
            })
        }
        /// Called once daemon engine/backend handles are available. Use a weak
        /// engine reference to avoid an engine -> sink -> engine reference cycle.
        /// Calls execute on the session thread; enter/update/exit never wait on it.
        pub fn set_handler(&self, handler: OverviewHandler) {
            *self.handler.lock() = Some(handler);
        }
    }
    impl ThumbnailOverviewSink for DwmThumbnailOverview {
        fn enter(&self, frame: OverviewFrame) {
            self.exit();
            let session = Arc::new(Session {
                scene: Mutex::new(Arc::new(frame)),
                hit_targets: Mutex::new(HitTargets::default()),
                hwnd: AtomicIsize::new(0),
                queued: AtomicBool::new(false),
                closed: AtomicBool::new(false),
                covering: AtomicBool::new(false),
                handoff: Mutex::new(None),
                handler: self.handler.clone(),
            });
            *self.session.lock() = Some(session.clone());
            let worker = session.clone();
            if std::thread::Builder::new()
                .name("wiri-overview-host".into())
                .spawn(move || unsafe { run(worker) })
                .is_err()
            {
                session.close();
            }
        }
        fn update(&self, frame: OverviewFrame) {
            if let Some(session) = self.session.lock().as_ref() {
                *session.scene.lock() = Arc::new(frame);
                session.wake();
            }
        }
        fn covering(&self) -> bool {
            self.session
                .lock()
                .as_ref()
                .is_some_and(|session| session.covering.load(Ordering::Acquire))
        }
        fn selection_at(&self, point: Point) -> Option<OverviewCommand> {
            self.session.lock().as_ref()?.selection_at(point)
        }
        fn exit(&self) {
            if let Some(session) = self.session.lock().take() {
                session.close();
            }
        }
        fn exit_after_layout(&self, changes: Vec<OverviewWindowState>) {
            if changes.is_empty() {
                self.exit();
            } else if let Some(session) = self.session.lock().as_ref() {
                *session.handoff.lock() = Some((Instant::now() + HANDOFF_TIMEOUT, changes));
                session.wake();
            }
        }
        fn registered_count(&self) -> usize {
            self.session
                .lock()
                .as_ref()
                .map(|s| s.scene.lock().tiles.len())
                .unwrap_or(0)
        }
    }
    impl Drop for DwmThumbnailOverview {
        fn drop(&mut self) {
            self.exit();
        }
    }

    struct Thumbnail {
        handle: isize,
        geometry: Option<(Rect, Rect)>,
    }
    struct Host {
        session: Arc<Session>,
        scene: Arc<OverviewFrame>,
        bounds: Rect,
        thumbnails: HashMap<WindowId, Thumbnail>,
        hit_tiles: Vec<(WindowId, Rect)>,
        hovered: Option<WindowId>,
        background: Vec<u32>,
        wallpaper: wallpaper::Cache,
        pointer: crate::overlay::overview_pointer::Pointer,
        dwell_target: Option<i32>,
        /// The one-shot touch long-press timer is armed (only while a touch is held).
        long_press_armed: bool,
    }
    impl Drop for Host {
        fn drop(&mut self) {
            self.session.hwnd.store(0, Ordering::Release);
            for (_, thumbnail) in self.thumbnails.drain() {
                unsafe {
                    let _ = DwmUnregisterThumbnail(thumbnail.handle);
                }
            }
        }
    }
    impl Host {
        fn tile_geometry(&self, id: WindowId, tile: &OverviewTile) -> (Rect, Option<Rect>) {
            let rect = self.pointer.dragged_rect(id, tile.rect);
            (rect, (rect == tile.rect).then_some(tile.clip))
        }

        unsafe fn update(&mut self, hwnd: HWND) {
            let scene = self.session.scene.lock().clone();
            let bounds = scene.context.bounds;
            let session = self.session.clone();
            let wallpaper_changed = self
                .wallpaper
                .update(bounds, scene.appearance, move || session.wake());
            let background_changed = wallpaper_changed
                || self.background.is_empty()
                || self.bounds != bounds
                || self
                    .scene
                    .context
                    .workspaces
                    .iter()
                    .map(|ws| (ws.rect, ws.opacity))
                    .ne(scene
                        .context
                        .workspaces
                        .iter()
                        .map(|ws| (ws.rect, ws.opacity)))
                || self.scene.appearance != scene.appearance
                || self.scene.zoom != scene.zoom;
            self.bounds = bounds;
            self.scene = scene;
            self.thumbnails.retain(|id, thumbnail| {
                let keep = self.scene.tiles.contains_key(id);
                if !keep {
                    let _ = DwmUnregisterThumbnail(thumbnail.handle);
                }
                keep
            });
            self.hit_tiles.clear();
            for (&id, tile) in &self.scene.tiles {
                if self.session.closed.load(Ordering::Acquire) {
                    return;
                }
                let (rect, clip) = self.tile_geometry(id, tile);
                let focused = self.scene.context.focused.filter(|&focused| focused != id);
                let visible = thumbnail_destination(rect, bounds, clip).and_then(|visible| {
                    // A dragged preview floats over everything, the ring included.
                    match focused.and_then(|f| self.scene.tiles.get(&f)) {
                        Some(focused) if clip.is_some() => {
                            clear_of_focus_ring(visible, focused.rect)
                        }
                        _ => Some(visible),
                    }
                });
                let thumbnail = match self.thumbnails.entry(id) {
                    std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        let Ok(handle) = DwmRegisterThumbnail(hwnd, HWND(id.as_isize() as *mut _))
                        else {
                            continue;
                        };
                        entry.insert(Thumbnail {
                            handle,
                            geometry: None,
                        })
                    }
                };
                let geometry = visible.and_then(|visible| {
                    let size: SIZE = DwmQueryThumbnailSourceSize(thumbnail.handle).ok()?;
                    source_crop(rect, bounds, visible, (size.cx, size.cy))
                });
                if thumbnail.geometry != geometry {
                    let mut props = DWM_THUMBNAIL_PROPERTIES {
                        dwFlags: DWM_TNP_VISIBLE,
                        fVisible: BOOL(0),
                        ..Default::default()
                    };
                    if let Some((dst, src)) = geometry {
                        props.dwFlags |= DWM_TNP_RECTDESTINATION
                            | DWM_TNP_RECTSOURCE
                            | DWM_TNP_OPACITY
                            | DWM_TNP_SOURCECLIENTAREAONLY;
                        props.rcDestination = native_rect(dst);
                        props.rcSource = native_rect(src);
                        props.opacity = super::row_opacity(&self.scene.context.workspaces, clip);
                        props.fVisible = BOOL(1);
                        props.fSourceClientAreaOnly = BOOL(0);
                    }
                    if DwmUpdateThumbnailProperties(thumbnail.handle, &props).is_ok() {
                        thumbnail.geometry = geometry;
                    }
                }
                if let Some((dst, _)) = thumbnail.geometry {
                    let rect = Rect::new(
                        bounds.loc.x + dst.loc.x,
                        bounds.loc.y + dst.loc.y,
                        dst.size.w,
                        dst.size.h,
                    );
                    self.hit_tiles.push((id, rect));
                }
            }
            {
                // Enter and clicks resolve against the same applied DWM geometry.
                let mut targets = self.session.hit_targets.lock();
                targets.scene = Some(self.scene.clone());
                std::mem::swap(&mut targets.tiles, &mut self.hit_tiles);
                // The camera can move a thumbnail away from a stationary pointer.
                let mut cursor = POINT::default();
                self.hovered = if GetPhysicalCursorPos(&mut cursor).is_ok() {
                    match hit_test(
                        Some(&self.scene.context),
                        targets.tiles.iter().copied(),
                        cursor.x,
                        cursor.y,
                    ) {
                        OverviewCommand::SelectWindow(id) => Some(id),
                        _ => None,
                    }
                } else {
                    None
                };
            }
            if self.session.closed.load(Ordering::Acquire) {
                return;
            }
            // Session-local properties let the live harness assert real DWM
            // registrations and focus geometry, rather than trusting screenshots.
            property(
                hwnd,
                "WiriOverviewThumbnailCount",
                self.thumbnails.len() as isize,
            );
            let focused = self.scene.context.focused;
            property(
                hwnd,
                "WiriOverviewFocusedWindow",
                focused.map(WindowId::as_isize).unwrap_or(0),
            );
            property(
                hwnd,
                "WiriOverviewWorkspaceCount",
                self.scene.context.workspaces.len() as isize,
            );
            {
                let context = &self.scene.context;
                for (index, ws) in context.workspaces.iter().enumerate() {
                    let prefix = format!("WiriOverviewWorkspace{index}");
                    for (suffix, value) in [
                        ("Id", ws.id),
                        ("X", ws.rect.loc.x),
                        ("Y", ws.rect.loc.y),
                        ("W", ws.rect.size.w as i32),
                        ("H", ws.rect.size.h as i32),
                    ] {
                        property(hwnd, &format!("{prefix}{suffix}"), value as isize);
                    }
                    // The id `wiri-ctl windows` reports for the workspace (stable across
                    // reordering, unlike the monitor-local key above).
                    property(hwnd, &format!("{prefix}IpcId"), ws.ipc_id as isize);
                }
                let active = context.workspaces.iter().find(|ws| ws.active);
                property(
                    hwnd,
                    "WiriOverviewActiveWorkspace",
                    active.map_or(0, |ws| ws.id) as isize,
                );
                property(
                    hwnd,
                    "WiriOverviewActiveWorkspaceIpcId",
                    active.map_or(0, |ws| ws.ipc_id) as isize,
                );
            }
            let rect = focused
                .and_then(|id| self.scene.tiles.get(&id))
                .map(|t| t.rect)
                .unwrap_or_default();
            property(hwnd, "WiriOverviewFocusX", rect.loc.x as isize);
            property(hwnd, "WiriOverviewFocusY", rect.loc.y as isize);
            property(hwnd, "WiriOverviewFocusW", rect.size.w as isize);
            property(hwnd, "WiriOverviewFocusH", rect.size.h as isize);
            // Per-tile destination geometry in draw order (top to bottom, then left to
            // right), so the live harness can read where each column of each workspace row
            // actually sits instead of trusting a screenshot. Session-local like the rest.
            let mut tiles: Vec<(WindowId, Rect)> = self
                .scene
                .tiles
                .iter()
                .map(|(id, tile)| (*id, self.tile_geometry(*id, tile).0))
                .collect();
            tiles.sort_by_key(|(id, rect)| (rect.loc.y, rect.loc.x, id.as_isize()));
            property(hwnd, "WiriOverviewTileCount", tiles.len() as isize);
            for (index, (id, rect)) in tiles.iter().enumerate() {
                let prefix = format!("WiriOverviewTile{index}");
                property(hwnd, &format!("{prefix}Window"), id.as_isize());
                property(hwnd, &format!("{prefix}X"), rect.loc.x as isize);
                property(hwnd, &format!("{prefix}Y"), rect.loc.y as isize);
                property(hwnd, &format!("{prefix}W"), rect.size.w as isize);
                property(hwnd, &format!("{prefix}H"), rect.size.h as isize);
            }
            if background_changed && !self.session.closed.load(Ordering::Acquire) {
                appearance::background_into(
                    &mut self.background,
                    self.bounds,
                    self.scene.context.workspaces.iter().map(|ws| ws.rect),
                    self.scene.appearance,
                    self.scene.zoom,
                );
                if let Some(wallpaper) = self.wallpaper.pixels() {
                    for ws in &self.scene.context.workspaces {
                        appearance::workspace_wallpaper(
                            &mut self.background,
                            wallpaper,
                            self.bounds,
                            ws.rect,
                            ws.opacity,
                        );
                    }
                }
                property(
                    hwnd,
                    "WiriOverviewWallpaperLoaded",
                    self.wallpaper.pixels().is_some() as isize,
                );
            }
            property(
                hwnd,
                "WiriOverviewZoomMillionths",
                (self.scene.zoom * 1_000_000.0).round() as isize,
            );
            let [r, g, b, _] = self.scene.appearance.backdrop_color;
            property(
                hwnd,
                "WiriOverviewBackdropRgb",
                ((r as u32) << 16 | (g as u32) << 8 | b as u32) as isize,
            );
            let _ = InvalidateRect(hwnd, None, false);
        }
        unsafe fn paint(&self, hwnd: HWND) {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            appearance::paint(dc, self.bounds, &self.background);
            {
                let context = &self.scene.context;
                let mut metrics = TEXTMETRICW::default();
                let _ = GetTextMetricsW(dc, &mut metrics);
                let mut previous_bottom = 0;
                let _ = SetBkMode(dc, TRANSPARENT);
                let _ = SetTextColor(dc, COLORREF(0x00df_d8d0));
                for ws in &context.workspaces {
                    let r = local(ws.rect, self.bounds);
                    if self.wallpaper.pixels().is_none() {
                        fill(
                            dc,
                            r,
                            super::blend_colorref(WORKSPACE, BACKDROP, ws.opacity),
                        );
                    }
                    ring(dc, r, if ws.active { HOVER } else { BACKDROP }, 1);
                    let caption =
                        workspace_caption(r, previous_bottom, metrics.tmHeight.max(1) as u32);
                    previous_bottom = r.bottom();
                    let mut text: Vec<u16> = ws.label.encode_utf16().collect();
                    let _ = DrawTextW(
                        dc,
                        &mut text,
                        &mut native_rect(caption),
                        DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
                    );
                }
                if let Some(id) = self.hovered.filter(|id| Some(*id) != context.focused) {
                    if let Some(rect) = self
                        .scene
                        .tiles
                        .get(&id)
                        .map(|t| self.tile_geometry(id, t).0)
                    {
                        ring(dc, local(rect, self.bounds), HOVER, 2);
                    }
                }
                if let Some(rect) = context
                    .focused
                    .and_then(|id| self.scene.tiles.get(&id))
                    .map(|t| t.rect)
                {
                    ring(dc, local(rect, self.bounds), FOCUS, FOCUS_RING);
                }
            }
            let _ = EndPaint(hwnd, &ps);
        }
    }

    unsafe fn refresh(ptr: *mut Host, hwnd: HWND) {
        let session = (*ptr).session.clone();
        session.queued.store(false, Ordering::Release);
        if session.closed.load(Ordering::Acquire) {
            let _ = DestroyWindow(hwnd);
            return;
        }
        let handing_off = session.handoff.lock().is_some();
        if handing_off {
            // The native requests were queued on foreign UI threads. Keep the
            // last frame up until they land, with a deadline for unresponsive apps.
            if !(*ptr).background.is_empty() {
                (*ptr).update(hwnd);
            }
            finish_handoff(hwnd, &session);
            return;
        }
        let previous_bounds = (*ptr).bounds;
        (*ptr).update(hwnd);
        if session.closed.load(Ordering::Acquire) {
            let _ = DestroyWindow(hwnd);
            return;
        }
        let bounds = (*ptr).bounds;
        if bounds == previous_bounds {
            return;
        }
        // SetWindowPos/DestroyWindow may re-enter WndProc. No Host borrow is
        // alive across them, and no engine/scene lock is held here.
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            bounds.loc.x,
            bounds.loc.y,
            bounds.size.w.max(1) as i32,
            bounds.size.h.max(1) as i32,
            SWP_NOACTIVATE,
        );
    }

    unsafe fn finish_handoff(hwnd: HWND, session: &Session) {
        let ready = session
            .handoff
            .lock()
            .as_ref()
            .is_none_or(|(deadline, changes)| {
                Instant::now() >= *deadline || changes.iter().all(window_ready)
            });
        if ready || SetTimer(hwnd, HANDOFF, 10, None) == 0 {
            let _ = DestroyWindow(hwnd);
        }
    }

    fn window_ready(state: &OverviewWindowState) -> bool {
        let hwnd = HWND(state.id.as_isize() as *mut _);
        if !unsafe { IsWindow(hwnd).as_bool() } {
            return true;
        }
        let visible =
            unsafe { IsWindowVisible(hwnd).as_bool() } && !crate::window::is_dwm_cloaked(hwnd);
        visible == state.visible
            && state.rect.is_none_or(|rect| {
                crate::backend::get_dwm_window_bounds(hwnd)
                    .or_else(|| crate::window::get_window_bounds(hwnd))
                    .is_some_and(|actual| {
                        actual.loc.x.abs_diff(rect.loc.x) <= 2
                            && actual.loc.y.abs_diff(rect.loc.y) <= 2
                            && actual.size.w.abs_diff(rect.size.w) <= 2
                            && actual.size.h.abs_diff(rect.size.h) <= 2
                    })
            })
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }
    fn native_rect(r: Rect) -> RECT {
        RECT {
            left: r.loc.x,
            top: r.loc.y,
            right: r.loc.x.saturating_add(r.size.w.min(i32::MAX as u32) as i32),
            bottom: r.loc.y.saturating_add(r.size.h.min(i32::MAX as u32) as i32),
        }
    }
    fn local(r: Rect, bounds: Rect) -> Rect {
        Rect::new(
            r.loc.x.saturating_sub(bounds.loc.x),
            r.loc.y.saturating_sub(bounds.loc.y),
            r.size.w,
            r.size.h,
        )
    }
    unsafe fn fill(dc: HDC, r: Rect, color: u32) {
        let brush = CreateSolidBrush(COLORREF(color));
        let _ = FillRect(dc, &native_rect(r), brush);
        let _ = DeleteObject(brush);
    }
    /// Outside the thumbnail: DWM composites on top of the host's GDI content.
    unsafe fn ring(dc: HDC, r: Rect, color: u32, width: u32) {
        let d = width as i32;
        fill(
            dc,
            Rect::new(r.loc.x - d, r.loc.y - d, r.size.w + width * 2, width),
            color,
        );
        fill(
            dc,
            Rect::new(
                r.loc.x - d,
                r.loc.y + r.size.h as i32,
                r.size.w + width * 2,
                width,
            ),
            color,
        );
        fill(dc, Rect::new(r.loc.x - d, r.loc.y, width, r.size.h), color);
        fill(
            dc,
            Rect::new(r.loc.x + r.size.w as i32, r.loc.y, width, r.size.h),
            color,
        );
    }
    /// Windows tags touch and pen input it promotes to mouse messages in the message's
    /// extra info (`MI_WP_SIGNATURE`); bit 0x80 distinguishes touch from pen.
    fn is_touch_event() -> bool {
        // SAFETY: reads the current message's extra info on the owning thread.
        let extra = unsafe { GetMessageExtraInfo() }.0 as u32;
        extra & 0xFFFF_FF00 == 0xFF51_5700 && extra & 0x80 != 0
    }
    unsafe fn stop_long_press(host: &mut Host, hwnd: HWND) {
        if host.long_press_armed {
            host.long_press_armed = false;
            let _ = KillTimer(hwnd, LONG_PRESS);
        }
    }
    unsafe fn property(hwnd: HWND, name: &str, value: isize) {
        let _ = SetPropW(hwnd, PCWSTR(wide(name).as_ptr()), HANDLE(value as *mut _));
    }
    unsafe fn register_class() {
        static CLASS: OnceLock<()> = OnceLock::new();
        CLASS.get_or_init(|| {
            let Ok(instance) = windows::Win32::System::LibraryLoader::GetModuleHandleW(None) else {
                return;
            };
            let name = wide("WiriThumbnailOverviewHost");
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(wnd_proc),
                hInstance: instance.into(),
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: PCWSTR(name.as_ptr()),
                ..Default::default()
            };
            let _ = RegisterClassExW(&wc);
        });
    }
    unsafe fn run(session: Arc<Session>) {
        if session.closed.load(Ordering::Acquire) {
            return;
        }
        register_class();
        let Ok(instance) = windows::Win32::System::LibraryLoader::GetModuleHandleW(None) else {
            return;
        };
        let scene = session.scene.lock().clone();
        let bounds = scene.context.bounds;
        let mut host = Box::new(Host {
            session: session.clone(),
            scene,
            bounds,
            thumbnails: HashMap::new(),
            hit_tiles: Vec::new(),
            hovered: None,
            background: Vec::new(),
            wallpaper: Default::default(),
            pointer: Default::default(),
            dwell_target: None,
            long_press_armed: false,
        });
        let Ok(hwnd) = CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            PCWSTR(wide("WiriThumbnailOverviewHost").as_ptr()),
            PCWSTR(wide("").as_ptr()),
            WS_POPUP,
            bounds.loc.x,
            bounds.loc.y,
            bounds.size.w as i32,
            bounds.size.h as i32,
            None,
            None,
            instance,
            Some((&mut *host as *mut Host).cast()),
        ) else {
            return;
        };
        session.hwnd.store(hwnd.0 as isize, Ordering::Release);
        crate::window::block_out::apply_to(
            crate::window::block_out::Overlay::OverviewHost,
            hwnd.0 as isize,
        );
        // Catches enter/exit racing before window creation; no ready-channel wait.
        refresh(&mut *host, hwnd);
        if !session.closed.load(Ordering::Acquire) && session.handoff.lock().is_none() {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            // Paint now and wait for DWM to compose it: the engine shows the windows
            // hidden on other workspaces only once they cannot appear over the desktop.
            let _ = UpdateWindow(hwnd);
            let _ = DwmFlush();
            session.covering.store(true, Ordering::Release);
        }
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        // DWM handles and the HWND are destroyed by this thread only.
        if IsWindow(hwnd).as_bool() {
            let _ = DestroyWindow(hwnd);
        }
        session.hwnd.store(0, Ordering::Release);
        session.close();
    }
    unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        if msg == WM_NCCREATE {
            let create = &*(l.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Host;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, msg, w, l);
        }
        // Do not hold a &mut Host across DestroyWindow/SetWindowPos: they can
        // synchronously re-enter this WndProc on the owning thread.
        match msg {
            REFRESH => {
                refresh(ptr, hwnd);
                LRESULT(0)
            }
            WM_PAINT => {
                (*ptr).paint(hwnd);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MOUSEMOVE => {
                let x = (l.0 as u16 as i16 as i32) + (*ptr).bounds.loc.x;
                let y = ((l.0 >> 16) as u16 as i16 as i32) + (*ptr).bounds.loc.y;
                let scene = (&(*ptr).scene).as_ref();
                let hit = (*ptr)
                    .session
                    .selection_at(Point::new(x, y))
                    .unwrap_or(OverviewCommand::Close);
                let mut command = None;
                match msg {
                    WM_LBUTTONDOWN => {
                        let anchor = match hit {
                            OverviewCommand::SelectWindow(id) => {
                                scene.tiles.get(&id).map(|t| t.rect)
                            }
                            _ => None,
                        };
                        if is_touch_event() {
                            // Windows promotes the primary finger to mouse input. It pans;
                            // resting on a window picks that window up after the long press.
                            (*ptr).pointer.press_touch(hit, x, y);
                            (*ptr).long_press_armed =
                                SetTimer(hwnd, LONG_PRESS, TOUCH_LONG_PRESS_MS, None) != 0;
                        } else {
                            (*ptr).pointer.press(hit, x, y);
                        }
                        (*ptr).pointer.set_anchor(anchor);
                        SetCapture(hwnd);
                    }
                    WM_LBUTTONUP => {
                        let was_dragging = (*ptr).pointer.dragging_window().is_some();
                        command = (*ptr).pointer.release(Some(&scene.context), x, y);
                        (*ptr).dwell_target = None;
                        let _ = KillTimer(hwnd, DRAG_DWELL);
                        stop_long_press(&mut *ptr, hwnd);
                        let _ = ReleaseCapture();
                        if was_dragging {
                            (*ptr).update(hwnd);
                        }
                    }
                    WM_RBUTTONDOWN => {
                        (*ptr).pointer.right_press(x);
                        SetCapture(hwnd);
                    }
                    WM_RBUTTONUP => {
                        (*ptr).pointer.right_release();
                        let _ = ReleaseCapture();
                    }
                    _ => {
                        command = (*ptr).pointer.motion(x, y);
                        if !(*ptr).pointer.touch_pending() {
                            stop_long_press(&mut *ptr, hwnd);
                        }
                        let hovered = match hit {
                            OverviewCommand::SelectWindow(id) => Some(id),
                            _ => None,
                        };
                        if (*ptr).hovered != hovered {
                            (*ptr).hovered = hovered;
                            let _ = InvalidateRect(hwnd, None, false);
                        }
                        let target = if (*ptr).pointer.dragging_window().is_some() {
                            scene
                                .context
                                .workspaces
                                .iter()
                                .find(|ws| !ws.active && contains(ws.rect, x, y))
                                .map(|ws| ws.id)
                        } else {
                            None
                        };
                        if (*ptr).dwell_target != target {
                            let _ = KillTimer(hwnd, DRAG_DWELL);
                            (*ptr).dwell_target = target;
                            if target.is_some() {
                                SetTimer(hwnd, DRAG_DWELL, 350, None);
                            }
                        }
                        if (*ptr).pointer.dragging_window().is_some() {
                            (*ptr).update(hwnd);
                        }
                    }
                }
                if let Some(command) = command {
                    (*ptr).session.clone().command(command);
                }
                LRESULT(0)
            }
            WM_TIMER if w.0 == LONG_PRESS => {
                stop_long_press(&mut *ptr, hwnd);
                if (*ptr).pointer.long_press() {
                    // The window is now picked up: show the drag image under the finger.
                    (*ptr).update(hwnd);
                }
                LRESULT(0)
            }
            WM_TIMER if w.0 == HANDOFF => {
                let session = (*ptr).session.clone();
                finish_handoff(hwnd, &session);
                LRESULT(0)
            }
            WM_TIMER if w.0 == DRAG_DWELL => {
                let _ = KillTimer(hwnd, DRAG_DWELL);
                if let Some(id) = (*ptr)
                    .dwell_target
                    .take()
                    .filter(|_| (*ptr).pointer.dragging_window().is_some())
                {
                    (*ptr)
                        .session
                        .clone()
                        .command(OverviewCommand::ActivateWorkspace(id));
                }
                LRESULT(0)
            }
            WM_CAPTURECHANGED | WM_CANCELMODE => {
                (*ptr).pointer.cancel();
                (*ptr).dwell_target = None;
                let _ = KillTimer(hwnd, DRAG_DWELL);
                stop_long_press(&mut *ptr, hwnd);
                LRESULT(0)
            }
            WM_CONTEXTMENU => LRESULT(0),
            WM_MOUSEWHEEL => {
                let delta = ((w.0 >> 16) as u16) as i16 as i32;
                let commands = (*ptr).pointer.wheel(delta);
                let session = (*ptr).session.clone();
                for command in commands {
                    session.command(command);
                }
                LRESULT(0)
            }
            WM_MOUSEHWHEEL => {
                let delta = ((w.0 >> 16) as u16) as i16 as i32;
                (*ptr)
                    .session
                    .clone()
                    .command(OverviewCommand::ScrollView(delta / 4));
                LRESULT(0)
            }
            WM_KEYDOWN if w.0 == 0x1b => {
                (*ptr).session.clone().command(OverviewCommand::Close);
                LRESULT(0)
            }
            WM_CLOSE => {
                (&(*ptr).session).closed.store(true, Ordering::Release);
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            WM_NCDESTROY => {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                DefWindowProcW(hwnd, msg, w, l)
            }
            _ => DefWindowProcW(hwnd, msg, w, l),
        }
    }
}

#[cfg(target_os = "windows")]
pub use win::DwmThumbnailOverview;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_preview_flush_against_the_focused_tile_leaves_its_ring_visible() {
        let focused = Rect::new(81, 104, 1280, 800);
        // The column left of a fullscreen one, with no gap between them.
        assert_eq!(
            clear_of_focus_ring(Rect::new(-500, 104, 581, 800), focused),
            Some(Rect::new(-500, 104, 577, 800))
        );
        // Below it, overlapping the band by two pixels.
        assert_eq!(
            clear_of_focus_ring(Rect::new(81, 906, 1280, 300), focused),
            Some(Rect::new(81, 908, 1280, 298))
        );
        // Clear of the band already, or wholly inside it: left alone / dropped.
        let far = Rect::new(1400, 104, 300, 800);
        assert_eq!(clear_of_focus_ring(far, focused), Some(far));
        assert_eq!(
            clear_of_focus_ring(Rect::new(79, 300, 2, 100), focused),
            None
        );
    }

    #[test]
    fn a_preview_over_the_focused_tile_is_not_trimmed() {
        // A floating window drawn over the focused tile keeps its whole preview.
        let focused = Rect::new(81, 104, 1280, 800);
        let float = Rect::new(60, 200, 400, 300);
        assert_eq!(clear_of_focus_ring(float, focused), Some(float));
    }

    #[test]
    fn a_thumbnail_takes_its_rows_depth_opacity() {
        let mut far = OverviewWorkspace::new(1, Rect::new(100, 500, 600, 300), false);
        far.opacity = 200;
        let near = OverviewWorkspace::new(0, Rect::new(80, 100, 640, 360), true);
        let rows = [near, far];
        assert_eq!(row_opacity(&rows, Some(Rect::new(0, 500, 1366, 300))), 200);
        assert_eq!(row_opacity(&rows, Some(Rect::new(0, 100, 1366, 360))), 255);
        assert_eq!(row_opacity(&rows, None), 255);
        assert_eq!(row_opacity(&[], Some(Rect::new(0, 500, 1366, 300))), 255);
        assert_eq!(blend_colorref(0x0036_2b24, 0x0018_1210, 255), 0x0036_2b24);
        assert_eq!(blend_colorref(0x0036_2b24, 0x0018_1210, 0), 0x0018_1210);
        let half = blend_colorref(0x00ff_0000, 0x0000_00ff, 128);
        assert_eq!((half >> 16) & 0xff, 128);
        assert_eq!(half & 0xff, 127);
    }
    fn context() -> OverviewContext {
        OverviewContext {
            bounds: Rect::new(-1920, 0, 1920, 1080),
            focused: Some(WindowId::new(1)),
            workspaces: vec![OverviewWorkspace::new(
                2,
                Rect::new(-1800, 100, 900, 400),
                true,
            )],
        }
    }
    #[test]
    fn complete_frames_update_geometry_and_retire_sources() {
        let sink = MockThumbnailOverview::new();
        let window = WindowId::new(1);
        let tile = OverviewTile {
            rect: Rect::new(4, 5, 6, 7),
            clip: context().bounds,
        };
        let mut frame = OverviewFrame {
            context: context(),
            tiles: HashMap::from([(window, tile)]),
            appearance: OverviewConfig::default(),
            zoom: 0.5,
        };
        sink.enter(frame.clone());
        sink.update(frame.clone());
        assert_eq!(sink.register_calls(), 1);
        assert_eq!(sink.last_dst_rect(window), Some(tile.rect));
        assert_eq!(sink.last_context(), Some(context()));
        frame.tiles.clear();
        sink.update(frame);
        assert_eq!(sink.registered_count(), 0);
        assert_eq!(sink.unregister_calls(), 1);
        assert_eq!(sink.last_dst_rect(window), None);
        sink.exit();
        assert_eq!(sink.last_context(), None);
    }
    #[test]
    fn negative_monitor_origin_is_translated_and_source_is_cropped() {
        let bounds = context().bounds;
        let (dst, src) =
            thumbnail_geometry(Rect::new(-2020, -50, 400, 200), bounds, (800, 400), None).unwrap();
        assert_eq!(dst, Rect::new(0, 0, 300, 150));
        assert_eq!(src, Rect::new(200, 100, 600, 300));
        assert_eq!(
            thumbnail_geometry(Rect::new(1, 0, 400, 200), bounds, (800, 400), None),
            None
        );
        assert_eq!(
            thumbnail_geometry(Rect::new(-1800, 0, 0, 200), bounds, (800, 400), None),
            None
        );
        assert_eq!(
            thumbnail_geometry(Rect::new(-1800, 0, 100, 200), bounds, (0, 400), None),
            None
        );
    }
    #[test]
    fn workspace_caption_clears_previews_and_stays_within_card_width() {
        let card = Rect::new(60, 84, 280, 130);
        let label = workspace_caption(card, 50, 16);
        assert!(label.loc.y >= 54 && label.bottom() < card.loc.y);
        assert!(label.loc.x >= card.loc.x && label.right() <= card.right());
        assert_eq!(workspace_caption(card, 80, 16).loc.y, 89);
        assert_eq!(workspace_caption(Rect::new(0, 1, 8, 12), 0, 16).size.w, 0);
    }

    #[test]
    fn entire_thumbnail_has_uncropped_source() {
        let bounds = context().bounds;
        let row = crate::layout::overview_geometry::workspace_tile_clip(
            context().workspaces[0].rect,
            bounds,
        );
        assert_eq!(
            thumbnail_geometry(
                Rect::new(-1920, 100, 400, 200),
                bounds,
                (800, 400),
                Some(row)
            ),
            Some((Rect::new(0, 100, 400, 200), Rect::new(0, 0, 800, 400)))
        );
    }
    #[test]
    fn thumbnail_cropped_at_a_row_and_monitor_edge_keeps_a_proportional_source() {
        let bounds = Rect::new(0, 0, 1366, 768);
        let card = Rect::new(342, 192, 683, 384);
        let clip = crate::layout::overview_geometry::workspace_tile_clip(card, bounds);
        let tile = Rect::new(1100, 160, 400, 384);
        let (dst, src) = thumbnail_geometry(tile, bounds, (800, 768), Some(clip)).unwrap();
        assert_eq!(dst, Rect::new(1100, 192, 266, 352));
        assert_eq!(src, Rect::new(0, 64, 532, 704));
        assert_eq!(
            thumbnail_destination(Rect::new(1100, 576, 100, 100), bounds, Some(clip)),
            None
        );

        let context = OverviewContext {
            bounds,
            workspaces: vec![OverviewWorkspace::new(1, card, true)],
            focused: None,
        };
        let id = WindowId::new(1);
        let visible = thumbnail_destination(tile, bounds, Some(clip)).unwrap();
        assert_eq!(
            hit_test(Some(&context), [(id, visible)], 1200, 250),
            OverviewCommand::SelectWindow(id)
        );
        assert_eq!(
            hit_test(Some(&context), [(id, visible)], 1200, 180),
            OverviewCommand::Close
        );
    }
    #[test]
    fn mouse_targets_window_before_workspace_and_supports_empty_workspace() {
        let c = context();
        let tiles = [(WindowId::new(1), Rect::new(-1750, 150, 100, 100))];
        assert_eq!(
            hit_test(Some(&c), tiles, -1700, 200),
            OverviewCommand::SelectWindow(WindowId::new(1))
        );
        assert_eq!(
            hit_test(Some(&c), tiles, -1100, 200),
            OverviewCommand::SelectWorkspace(2)
        );
        assert_eq!(hit_test(Some(&c), tiles, -1900, 20), OverviewCommand::Close);
        // Half-open edges and out-of-monitor coordinates must not select a tile.
        assert_eq!(
            hit_test(Some(&c), tiles, -1650, 250),
            OverviewCommand::SelectWorkspace(2)
        );
        assert_eq!(hit_test(Some(&c), tiles, 0, 200), OverviewCommand::Close);
    }
    #[test]
    fn keyboard_focus_wins_overlapping_hit_targets() {
        let c = context();
        let tiles = [
            (WindowId::new(2), Rect::new(-1750, 150, 100, 100)),
            (WindowId::new(1), Rect::new(-1750, 150, 100, 100)),
        ];
        assert_eq!(
            hit_test(Some(&c), tiles, -1700, 200),
            OverviewCommand::SelectWindow(WindowId::new(1))
        );
    }
}
