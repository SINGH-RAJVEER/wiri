//! Registering bar windows as Windows app bars (`SHAppBarMessage`), and the
//! native window traits a bar needs that gpui has no option for.
//!
//! ## Hooking gpui's window procedure
//!
//! gpui owns the window class and its `WNDPROC`, and keeps its per-window state
//! in `GWLP_USERDATA`.  We hook it with comctl32's `SetWindowSubclass` rather
//! than swapping `GWLP_WNDPROC`:
//!
//! - it chains correctly with any other subclass (no "who restores whose
//!   pointer" problem if gpui or a future library also subclasses),
//! - per-window data rides in `dwRefData` instead of competing for
//!   `GWLP_USERDATA`, which gpui already uses,
//! - removal is by id, safe at `WM_NCDESTROY`, and comctl32 keeps the chain
//!   valid even when subclasses are removed out of order.
//!
//! ## Re-entrancy rule
//!
//! gpui's `WM_SIZE`/`WM_MOVE` handlers re-enter the gpui `App` through
//! `try_borrow_mut`; if the app is already borrowed (we are inside a gpui
//! update) the resize is dropped and the view keeps a stale size.  So every
//! Win32 call that synchronously moves a bar happens outside gpui updates:
//! from a foreground task (`attach`, `update_monitor`) or from a message we
//! post to ourselves (`MSG_REPOSITION`, `MSG_FULLSCREEN`), which the message
//! loop dispatches at top level.  Shell notifications are re-posted, never
//! handled inline.
//!
//! ## Autohide (`bar.autohide`, like the taskbar's "automatically hide")
//!
//! The bar stays registered (`ABM_NEW`, so full-screen and position
//! notifications still arrive) but never calls `ABM_QUERYPOS`/`ABM_SETPOS`,
//! so it reserves no space and the work area stays the whole monitor.  It is
//! also registered with `ABM_SETAUTOHIDEBAREX` when the edge has no autohide
//! bar yet (a hint some apps honour by leaving the edge pixel free); one edge
//! of a monitor takes only one, so a refusal is fine.  Hidden, the window is
//! a one-pixel topmost sliver along the edge.  The pointer entering the
//! sliver (`WM_MOUSEMOVE`) shows the whole bar; leaving it (`TrackMouseEvent`
//! → `WM_MOUSELEAVE`) starts a 400 ms one-shot timer, after which the bar
//! hides unless the pointer is back over it, a mouse button is held, or one
//! of its panels is open (`set_panel_open`; closing the panel re-checks).
//! [`flash`] shows it for 1.2 s when its monitor's workspace changes.  A
//! full-screen app hides the window entirely, sliver included.  All of it is
//! window messages and one-shot timers: nothing runs while idle.
//!
//! ## Lifecycle
//!
//! `attach` → patch styles, subclass, `ABM_NEW`, `ABM_QUERYPOS`/`ABM_SETPOS`,
//! move, show without activating.  `set_geometry` (the config changed the
//! edge or height) and `update_monitor` re-run `ABM_QUERYPOS`/`ABM_SETPOS` on
//! the same registration.  The registration is removed (`ABM_REMOVE`)
//! by `detach`, which runs on `WM_DESTROY`, when a bar's monitor disappears,
//! from `on_app_quit`, after the gpui loop returns, and (as a last resort) from
//! the console control handler, via `remove_all`.  Removing twice is harmless.

use std::cell::Cell;
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::POINT;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON,
};
use windows::Win32::UI::Shell::{
    DefSubclassProc, RemoveWindowSubclass, SHAppBarMessage, SetWindowSubclass, ABE_BOTTOM, ABE_TOP,
    ABM_ACTIVATE, ABM_NEW, ABM_QUERYPOS, ABM_REMOVE, ABM_SETAUTOHIDEBAREX, ABM_SETPOS,
    ABM_WINDOWPOSCHANGED, ABN_FULLSCREENAPP, ABN_POSCHANGED, APPBARDATA,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetCursorPos, GetForegroundWindow, GetShellWindow, GetWindowLongPtrW,
    GetWindowRect, KillTimer, PostMessageW, SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    GWL_EXSTYLE, GWL_STYLE, HTCLIENT, HWND_TOPMOST, MA_NOACTIVATE, PBT_APMSUSPEND,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE,
    SW_SHOWNOACTIVATE, WINDOW_EX_STYLE, WINDOW_STYLE, WM_ACTIVATE, WM_APP, WM_DESTROY,
    WM_DISPLAYCHANGE, WM_DPICHANGED, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_NCCALCSIZE, WM_NCDESTROY,
    WM_NCHITTEST, WM_POWERBROADCAST, WM_TIMER, WM_WINDOWPOSCHANGED, WS_CLIPCHILDREN,
    WS_CLIPSIBLINGS, WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use wiri_shell_core::config::{BarConfig, BarPosition};

use crate::monitors::{self, Rect};

/// The shell's app bar notifications arrive as this message (`uCallbackMessage`).
const MSG_APPBAR: u32 = WM_APP + 0x57;
/// Re-run `ABM_QUERYPOS`/`ABM_SETPOS` and move the window (posted to ourselves).
const MSG_REPOSITION: u32 = WM_APP + 0x58;
/// A full-screen app opened (`wparam` 1) or closed (0) (posted to ourselves).
const MSG_FULLSCREEN: u32 = WM_APP + 0x59;
/// Autohide: a panel of this bar opened (`wparam` 1) or closed (0).
const MSG_PANEL: u32 = WM_APP + 0x5A;
/// Autohide: show the bar for [`FLASH_FOR`] (the workspace changed).
const MSG_FLASH: u32 = WM_APP + 0x5B;
/// Autohide: the pointer reached the sliver; show the bar.
const MSG_REVEAL: u32 = WM_APP + 0x5C;

/// Autohide timers (`SetTimer` ids on the bar window).
const TIMER_HIDE: usize = 0x5749_0001;
const TIMER_FLASH: usize = 0x5749_0002;
/// How long after the pointer leaves an autohidden bar it hides.
const HIDE_AFTER_MS: u32 = 400;
/// How long a workspace change shows an autohidden bar.
const FLASH_FOR_MS: u32 = 1200;

const SUBCLASS_ID: usize = 0x5749_5249; // "WIRI"

/// Something the bars task (`bars::run`) must act on outside a gpui update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeEvent {
    /// Monitors were added, removed or changed resolution.
    DisplaysChanged,
    /// The config's bar position or height changed (sent by the store).
    GeometryChanged,
    /// Windows is entering system sleep.
    Suspending(std::time::Instant),
}

static EVENTS: OnceLock<async_channel::Sender<NativeEvent>> = OnceLock::new();

/// Every HWND currently registered as an app bar, for removal from any thread.
static REGISTERED: Mutex<Vec<isize>> = Mutex::new(Vec::new());

/// Where native events go.  Call once, before the first `attach`.
pub fn set_event_sink(tx: async_channel::Sender<NativeEvent>) {
    let _ = EVENTS.set(tx);
}

// ---------------------------------------------------------------------------
// Pure geometry
// ---------------------------------------------------------------------------

/// A logical length in physical pixels at `dpi`, rounded to nearest (MulDiv).
pub fn scale(dip: i32, dpi: u32) -> i32 {
    let dpi = dpi.max(1) as i64;
    ((dip as i64 * dpi + 48) / 96) as i32
}

/// Which edge a bar sits on and how tall it is: the part of the config that
/// moves windows and changes work areas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    pub position: BarPosition,
    /// Logical pixels (DIPs), 16..=128.
    pub height_dip: u32,
    /// Reserve no space; show on demand (see the module docs).
    pub autohide: bool,
}

impl Geometry {
    pub const MIN_HEIGHT: u32 = 16;
    pub const MAX_HEIGHT: u32 = 128;

    /// From the config.  wiri validates the height; it is clamped here too so
    /// a bogus value can never take a whole monitor.
    pub fn of(bar: &BarConfig) -> Self {
        Self {
            position: bar.position,
            height_dip: bar.height.clamp(Self::MIN_HEIGHT, Self::MAX_HEIGHT),
            autohide: bar.autohide,
        }
    }

    /// The height in physical pixels on a monitor with this DPI.
    pub fn height_px(&self, dpi: u32) -> i32 {
        scale(self.height_dip as i32, dpi)
    }

    fn edge(&self) -> u32 {
        match self.position {
            BarPosition::Top => ABE_TOP,
            BarPosition::Bottom => ABE_BOTTOM,
        }
    }

    /// What we ask the shell for: the top or bottom strip of the monitor,
    /// full width.
    pub fn requested_rect(&self, monitor: Rect, height: i32) -> Rect {
        match self.position {
            BarPosition::Top => Rect {
                bottom: monitor.top + height,
                ..monitor
            },
            BarPosition::Bottom => Rect {
                top: monitor.bottom - height,
                ..monitor
            },
        }
    }

    /// An autohidden bar's window: the full strip when shown, else a
    /// one-pixel sliver along the edge, which takes the pointer.
    pub fn autohide_rect(&self, monitor: Rect, height: i32, revealed: bool) -> Rect {
        self.requested_rect(monitor, if revealed { height } else { 1 })
    }

    /// After `ABM_QUERYPOS` the shell may have moved our edge inwards
    /// (another app bar on that edge, e.g. a taskbar) or trimmed the sides;
    /// the height is ours to keep, so the inner side follows the granted
    /// outer one.
    pub fn granted_rect(&self, queried: Rect, height: i32) -> Rect {
        match self.position {
            BarPosition::Top => Rect {
                bottom: queried.top + height,
                ..queried
            },
            BarPosition::Bottom => Rect {
                top: queried.bottom - height,
                ..queried
            },
        }
    }
}

impl Default for Geometry {
    fn default() -> Self {
        Self::of(&BarConfig::default())
    }
}

// ---------------------------------------------------------------------------
// Per-window state
// ---------------------------------------------------------------------------

/// Native state of one bar window.  Only touched on the UI thread (the
/// subclass procedure and the gpui foreground executor both run there); it
/// is `Cell`-based so that re-entrant window messages never hit a borrow.
struct BarNative {
    device: String,
    monitor: Cell<Rect>,
    dpi: Cell<u32>,
    geometry: Cell<Geometry>,
    hidden_for_fullscreen: Cell<bool>,
    /// Autohide: the bar is shown (not just the sliver).
    revealed: Cell<bool>,
    /// Autohide: one of its panels is open, so it stays shown.
    panel_open: Cell<bool>,
    /// Autohide: shown by [`flash`] until its timer; the pointer leaving
    /// meanwhile does not hide it early.
    flashing: Cell<bool>,
    /// Autohide: registered with `ABM_SETAUTOHIDEBAREX` (a hint to other
    /// apps; one per edge and monitor, so it may be refused).
    autohide_registered: Cell<bool>,
}

fn native<'a>(refdata: usize) -> Option<&'a BarNative> {
    // SAFETY: refdata is the `Box<BarNative>` leaked in `attach`; it lives until
    // `WM_NCDESTROY`, after which comctl32 no longer calls us for this window.
    (refdata != 0).then(|| unsafe { &*(refdata as *const BarNative) })
}

fn appbar_data(hwnd: HWND) -> APPBARDATA {
    APPBARDATA {
        cbSize: std::mem::size_of::<APPBARDATA>() as u32,
        hWnd: hwnd,
        ..Default::default()
    }
}

/// Make a gpui window a bar: styles, subclass, app bar registration, position,
/// show.  Must run on the UI thread, outside any gpui update.
pub fn attach(
    hwnd: HWND,
    device: String,
    monitor: Rect,
    dpi: u32,
    geometry: Geometry,
) -> anyhow::Result<()> {
    apply_styles(hwnd);

    let state = Box::new(BarNative {
        device,
        monitor: Cell::new(monitor),
        dpi: Cell::new(dpi),
        geometry: Cell::new(geometry),
        hidden_for_fullscreen: Cell::new(false),
        revealed: Cell::new(false),
        panel_open: Cell::new(false),
        flashing: Cell::new(false),
        autohide_registered: Cell::new(false),
    });
    let refdata = Box::into_raw(state) as usize;
    if !unsafe { SetWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID, refdata) }.as_bool() {
        drop(unsafe { Box::from_raw(refdata as *mut BarNative) });
        anyhow::bail!("SetWindowSubclass failed for {hwnd:?}");
    }
    let state = native(refdata).expect("just set");

    // Recompute the frame now that the subclass answers WM_NCCALCSIZE.
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }

    register(hwnd);
    set_autohide_registration(hwnd, state);
    reposition(hwnd, state);
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    }
    tracing::info!(device = %state.device, ?monitor, dpi, "bar attached");
    Ok(())
}

/// `ABM_NEW`: Explorer then sends us app bar notifications (full-screen apps,
/// position changes). Reserves nothing until `ABM_SETPOS`.
fn register(hwnd: HWND) {
    let mut abd = appbar_data(hwnd);
    abd.uCallbackMessage = MSG_APPBAR;
    if unsafe { SHAppBarMessage(ABM_NEW, &mut abd) } == 0 {
        tracing::warn!(?hwnd, "ABM_NEW failed (already registered?)");
    } else {
        REGISTERED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(hwnd.0 as isize);
    }
}

/// Register or unregister the bar as its edge's autohide bar, to match its
/// geometry. Only a hint for other apps (some leave the edge pixel free for
/// an autohide bar); the sliver works without it, so a refusal (the edge
/// already has one, e.g. an autohide taskbar there) is only logged.
fn set_autohide_registration(hwnd: HWND, state: &BarNative) {
    let geometry = state.geometry.get();
    let want = geometry.autohide;
    if want == state.autohide_registered.get() {
        return;
    }
    let mut abd = appbar_data(hwnd);
    abd.uEdge = geometry.edge();
    abd.rc = state.monitor.get().into();
    abd.lParam = LPARAM(want as isize);
    let ok = unsafe { SHAppBarMessage(ABM_SETAUTOHIDEBAREX, &mut abd) } != 0;
    if want && !ok {
        tracing::info!(device = %state.device, "the edge already has an autohide bar; autohiding without registering");
    }
    state.autohide_registered.set(want && ok);
}

/// A bar's monitor changed geometry or DPI (and the bar takes `geometry`,
/// in case that changed too).  UI thread, outside gpui updates.
pub fn update_monitor(hwnd: HWND, monitor: Rect, dpi: u32, geometry: Geometry) {
    let refdata = refdata_of(hwnd);
    if let Some(state) = native(refdata) {
        state.monitor.set(monitor);
        state.dpi.set(dpi);
        state.geometry.set(geometry);
        reposition(hwnd, state);
    }
}

/// The config moved the bar to another edge, changed its height or switched
/// autohide.  The registration stays (an app bar may change edges with
/// `ABM_QUERYPOS` + `ABM_SETPOS`, which also hands the old edge's space
/// back), so this is a reposition, except that turning autohide on
/// re-registers, which releases the reserved space.  A bar hidden for a
/// full-screen app takes the new geometry when it is shown again.  UI thread,
/// outside gpui updates.  Does nothing when the geometry is unchanged.
pub fn set_geometry(hwnd: HWND, geometry: Geometry) {
    let refdata = refdata_of(hwnd);
    let Some(state) = native(refdata) else {
        return;
    };
    let before = state.geometry.get();
    if before == geometry {
        return;
    }
    tracing::info!(device = %state.device, ?geometry, "bar geometry changed");
    // Give up the old edge's autohide registration before anything else.
    if state.autohide_registered.get()
        && (before.position != geometry.position || !geometry.autohide)
    {
        state.geometry.set(Geometry {
            autohide: false,
            ..before
        });
        set_autohide_registration(hwnd, state);
    }
    state.geometry.set(geometry);
    if geometry.autohide && !before.autohide && is_registered(hwnd) {
        // Give the reserved space back: a fresh registration reserves none.
        remove_registration(hwnd.0 as isize);
        register(hwnd);
    }
    set_autohide_registration(hwnd, state);
    state.revealed.set(false);
    if !state.hidden_for_fullscreen.get() {
        reposition(hwnd, state);
    }
}

/// Tell a monitor's bar that one of its panels opened or closed: an
/// autohidden bar stays shown while it is open, and hides when it closes
/// unless the pointer is over the bar. Any thread.
pub fn set_panel_open(device: &str, open: bool) {
    post_to_device(device, MSG_PANEL, open as usize);
}

/// The screen rect of a monitor's bar as it is when shown (an autohidden
/// bar's full strip, not its sliver), to anchor a panel opened from the
/// keyboard. `None` when that monitor has no bar. UI thread.
pub fn shown_rect(device: &str) -> Option<Rect> {
    let bars: Vec<isize> = REGISTERED.lock().unwrap_or_else(|e| e.into_inner()).clone();
    bars.into_iter().find_map(|raw| {
        let hwnd = HWND(raw as *mut _);
        let state = native(refdata_of(hwnd)).filter(|s| s.device == device)?;
        let geometry = state.geometry.get();
        if geometry.autohide {
            let height = geometry.height_px(state.dpi.get());
            Some(geometry.autohide_rect(state.monitor.get(), height, true))
        } else {
            popup_rect(hwnd)
        }
    })
}

/// Show an autohidden bar briefly (the workspace changed on its monitor).
/// Not while a full-screen app covers the monitor. UI thread.
pub fn flash(device: &str) {
    post_to_device(device, MSG_FLASH, 0);
}

fn post_to_device(device: &str, msg: u32, wparam: usize) {
    let bars: Vec<isize> = REGISTERED.lock().unwrap_or_else(|e| e.into_inner()).clone();
    for raw in bars {
        let hwnd = HWND(raw as *mut _);
        if native(refdata_of(hwnd)).is_some_and(|s| s.device == device) {
            post(hwnd, msg, wparam);
        }
    }
}

/// Unregister a bar (`ABM_REMOVE`).  Safe to call more than once.
pub fn detach(hwnd: HWND) {
    remove_registration(hwnd.0 as isize);
}

/// Whether a bar is still registered.  `REGISTERED` is the single source of
/// truth, so after `remove_all` (app quit) no late shell notification can
/// re-reserve space for a bar that is going away.
fn is_registered(hwnd: HWND) -> bool {
    REGISTERED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&(hwnd.0 as isize))
}

/// `ABM_REMOVE` every registered bar.  Callable from any thread (the console
/// control handler) and idempotent.
pub fn remove_all() {
    let list = std::mem::take(&mut *REGISTERED.lock().unwrap_or_else(|e| e.into_inner()));
    for raw in list {
        unregister_autohide(raw);
        let mut abd = appbar_data(HWND(raw as *mut _));
        unsafe { SHAppBarMessage(ABM_REMOVE, &mut abd) };
        tracing::info!(hwnd = raw, "app bar removed");
    }
}

fn remove_registration(raw: isize) {
    let mut list = REGISTERED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(pos) = list.iter().position(|&h| h == raw) {
        list.remove(pos);
        drop(list);
        unregister_autohide(raw);
        let mut abd = appbar_data(HWND(raw as *mut _));
        unsafe { SHAppBarMessage(ABM_REMOVE, &mut abd) };
        tracing::info!(hwnd = raw, "app bar removed");
    }
}

/// Drop an autohide registration, if the bar has one, on both edges (it may
/// be torn down from the console handler's thread, so no bar state is read).
fn unregister_autohide(raw: isize) {
    for edge in [ABE_TOP, ABE_BOTTOM] {
        let mut abd = appbar_data(HWND(raw as *mut _));
        abd.uEdge = edge;
        abd.lParam = LPARAM(0);
        // Fails harmlessly when this bar is not that edge's autohide bar.
        unsafe { SHAppBarMessage(ABM_SETAUTOHIDEBAREX, &mut abd) };
    }
}

/// The subclass's ref data for a window, found by asking our own subclass.
fn refdata_of(hwnd: HWND) -> usize {
    use windows::Win32::UI::Shell::GetWindowSubclass;
    let mut refdata = 0usize;
    let ok =
        unsafe { GetWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID, Some(&mut refdata)) };
    if ok.as_bool() {
        refdata
    } else {
        0
    }
}

/// No taskbar button, never activated by clicks, topmost, no frame.
fn apply_styles(hwnd: HWND) {
    unsafe {
        let ex = WINDOW_EX_STYLE(GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32);
        let ex = (ex & !WS_EX_APPWINDOW) | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST;
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex.0 as isize);

        let style = WINDOW_STYLE(GetWindowLongPtrW(hwnd, GWL_STYLE) as u32);
        let visible = style & windows::Win32::UI::WindowsAndMessaging::WS_VISIBLE;
        let style = WS_POPUP | WS_CLIPSIBLINGS | WS_CLIPCHILDREN | visible;
        SetWindowLongPtrW(hwnd, GWL_STYLE, style.0 as isize);
    }
}

/// `ABM_QUERYPOS` + `ABM_SETPOS` for the bar's edge of its monitor, then
/// move the window to the granted rect.
fn reposition(hwnd: HWND, state: &BarNative) {
    let geometry = state.geometry.get();
    let height = geometry.height_px(state.dpi.get());
    if geometry.autohide {
        // No ABM_QUERYPOS/ABM_SETPOS: the bar reserves nothing.
        let rect = geometry.autohide_rect(state.monitor.get(), height, state.revealed.get());
        move_bar(hwnd, rect);
        return;
    }
    let wanted = geometry.requested_rect(state.monitor.get(), height);
    let mut granted = wanted;
    if is_registered(hwnd) {
        let mut abd = appbar_data(hwnd);
        abd.uEdge = geometry.edge();
        abd.rc = wanted.into();
        unsafe { SHAppBarMessage(ABM_QUERYPOS, &mut abd) };
        abd.rc = RECT::from(geometry.granted_rect(abd.rc.into(), height));
        unsafe { SHAppBarMessage(ABM_SETPOS, &mut abd) };
        granted = abd.rc.into();
    }
    tracing::debug!(device = %state.device, ?wanted, ?granted, "bar position");
    move_bar(hwnd, granted);
}

fn move_bar(hwnd: HWND, rect: Rect) {
    unsafe {
        if let Err(e) = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            rect.left,
            rect.top,
            rect.width(),
            rect.height(),
            SWP_NOACTIVATE,
        ) {
            tracing::warn!(%e, "SetWindowPos for bar failed");
        }
    }
}

// ---------------------------------------------------------------------------
// Autohide
// ---------------------------------------------------------------------------

/// What can keep an autohidden bar shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HideBlockers {
    /// The pointer is over the bar.
    pub pointer_over: bool,
    /// A mouse button is held (a click or drag in progress).
    pub button_down: bool,
    /// One of the bar's panels is open.
    pub panel_open: bool,
}

impl HideBlockers {
    /// Whether the bar may hide now.
    pub fn may_hide(self) -> bool {
        !(self.pointer_over || self.button_down || self.panel_open)
    }
}

fn blockers(hwnd: HWND, state: &BarNative) -> HideBlockers {
    let mut pt = POINT::default();
    let pointer_over = unsafe { GetCursorPos(&mut pt) }.is_ok()
        && popup_rect(hwnd)
            .is_some_and(|r| pt.x >= r.left && pt.x < r.right && pt.y >= r.top && pt.y < r.bottom);
    let held = |vk: windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY| unsafe {
        GetKeyState(vk.0 as i32) < 0
    };
    HideBlockers {
        pointer_over,
        button_down: held(VK_LBUTTON) || held(VK_RBUTTON) || held(VK_MBUTTON),
        panel_open: state.panel_open.get(),
    }
}

fn popup_rect(hwnd: HWND) -> Option<Rect> {
    let mut rc = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut rc) }.ok()?;
    Some(rc.into())
}

/// Show the whole bar (autohide only), and watch for the pointer leaving.
fn reveal(hwnd: HWND, state: &BarNative) {
    if !state.geometry.get().autohide || state.hidden_for_fullscreen.get() {
        return;
    }
    track_leave(hwnd);
    if !state.revealed.replace(true) {
        reposition(hwnd, state);
    }
}

/// Hide to the sliver if nothing keeps the bar shown; else try again later
/// (a held button) or wait for the next leave / panel close.
fn try_hide(hwnd: HWND, state: &BarNative) {
    if !state.geometry.get().autohide || !state.revealed.get() {
        return;
    }
    let b = blockers(hwnd, state);
    if b.may_hide() {
        state.revealed.set(false);
        reposition(hwnd, state);
    } else if b.button_down && !b.pointer_over {
        schedule(hwnd, TIMER_HIDE, HIDE_AFTER_MS);
    }
}

fn track_leave(hwnd: HWND) {
    let mut tme = TRACKMOUSEEVENT {
        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_LEAVE,
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    let _ = unsafe { TrackMouseEvent(&mut tme) };
}

fn schedule(hwnd: HWND, timer: usize, ms: u32) {
    unsafe { SetTimer(Some(hwnd), timer, ms, None) };
}

fn cancel(hwnd: HWND, timer: usize) {
    let _ = unsafe { KillTimer(Some(hwnd), timer) };
}

/// Whether the foreground window is a full-screen app on this bar's monitor.
fn fullscreen_app_on(state: &BarNative) -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_invalid() || fg == GetShellWindow() {
            return false;
        }
        let mut class = [0u16; 64];
        let len = GetClassNameW(fg, &mut class).max(0) as usize;
        let class = String::from_utf16_lossy(&class[..len]);
        if class == "WorkerW" || class == "Progman" {
            return false;
        }
        let mut rc = RECT::default();
        if GetWindowRect(fg, &mut rc).is_err() {
            return false;
        }
        monitors::device_of_window(fg).as_deref() == Some(state.device.as_str())
            && Rect::from(rc).contains(&state.monitor.get())
    }
}

fn on_fullscreen(hwnd: HWND, state: &BarNative, opening: bool) {
    let covered = fullscreen_app_on(state);
    if opening && covered && !state.hidden_for_fullscreen.get() {
        state.hidden_for_fullscreen.set(true);
        state.revealed.set(false);
        state.flashing.set(false);
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        tracing::info!(device = %state.device, "full-screen app: bar hidden");
    } else if !opening && !covered && state.hidden_for_fullscreen.get() {
        state.hidden_for_fullscreen.set(false);
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        reposition(hwnd, state);
        tracing::info!(device = %state.device, "full-screen app gone: bar shown");
    }
}

fn post(hwnd: HWND, msg: u32, wparam: usize) {
    unsafe {
        let _ = PostMessageW(Some(hwnd), msg, WPARAM(wparam), LPARAM(0));
    }
}

unsafe extern "system" fn subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    refdata: usize,
) -> LRESULT {
    let Some(state) = native(refdata) else {
        return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    };
    match msg {
        // Clicks reach gpui, but never activate the bar or steal focus.
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        // No non-client area at all: the client rect is the window rect.
        WM_NCCALCSIZE if wparam.0 != 0 => return LRESULT(0),
        WM_NCHITTEST => return LRESULT(HTCLIENT as isize),
        MSG_APPBAR => {
            match wparam.0 as u32 {
                ABN_POSCHANGED => post(hwnd, MSG_REPOSITION, 0),
                ABN_FULLSCREENAPP => post(hwnd, MSG_FULLSCREEN, (lparam.0 != 0) as usize),
                _ => {}
            }
            return LRESULT(0);
        }
        MSG_REPOSITION => {
            if !state.hidden_for_fullscreen.get() {
                reposition(hwnd, state);
            }
            return LRESULT(0);
        }
        MSG_FULLSCREEN => {
            on_fullscreen(hwnd, state, wparam.0 != 0);
            return LRESULT(0);
        }
        // Autohide. Moves happen here, from posted messages, so never inside
        // a gpui update (see the re-entrancy rule above).
        WM_MOUSEMOVE if state.geometry.get().autohide => {
            cancel(hwnd, TIMER_HIDE);
            if !state.revealed.get() {
                post(hwnd, MSG_REVEAL, 0);
            } else {
                track_leave(hwnd);
            }
        }
        WM_MOUSELEAVE
            if state.geometry.get().autohide && state.revealed.get() && !state.flashing.get() =>
        {
            schedule(hwnd, TIMER_HIDE, HIDE_AFTER_MS);
        }
        MSG_REVEAL => {
            reveal(hwnd, state);
            return LRESULT(0);
        }
        MSG_PANEL => {
            let open = wparam.0 != 0;
            state.panel_open.set(open);
            if !open {
                try_hide(hwnd, state);
            }
            return LRESULT(0);
        }
        MSG_FLASH => {
            if state.geometry.get().autohide && !state.hidden_for_fullscreen.get() {
                state.flashing.set(true);
                cancel(hwnd, TIMER_HIDE);
                reveal(hwnd, state);
                schedule(hwnd, TIMER_FLASH, FLASH_FOR_MS);
            }
            return LRESULT(0);
        }
        WM_TIMER if wparam.0 == TIMER_HIDE || wparam.0 == TIMER_FLASH => {
            cancel(hwnd, wparam.0);
            if wparam.0 == TIMER_FLASH {
                state.flashing.set(false);
            }
            if !state.flashing.get() {
                try_hide(hwnd, state);
            }
            return LRESULT(0);
        }
        WM_ACTIVATE if is_registered(hwnd) => {
            let mut abd = appbar_data(hwnd);
            unsafe { SHAppBarMessage(ABM_ACTIVATE, &mut abd) };
        }
        WM_WINDOWPOSCHANGED if is_registered(hwnd) => {
            let mut abd = appbar_data(hwnd);
            unsafe { SHAppBarMessage(ABM_WINDOWPOSCHANGED, &mut abd) };
        }
        WM_DPICHANGED => {
            // gpui moves/resizes to the suggested rect and rescales; then we
            // re-apply our own (DPI-dependent) height.
            let result = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
            state.dpi.set((wparam.0 & 0xffff) as u32);
            post(hwnd, MSG_REPOSITION, 0);
            return result;
        }
        WM_DISPLAYCHANGE => {
            if let Some(tx) = EVENTS.get() {
                let _ = tx.try_send(NativeEvent::DisplaysChanged);
            }
        }
        WM_POWERBROADCAST if wparam.0 == PBT_APMSUSPEND as usize => {
            if let Some(tx) = EVENTS.get() {
                let _ = tx.try_send(NativeEvent::Suspending(std::time::Instant::now()));
            }
        }
        WM_DESTROY => {
            remove_registration(hwnd.0 as isize);
        }
        WM_NCDESTROY => {
            let result = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
            unsafe {
                let _ = RemoveWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID);
                drop(Box::from_raw(refdata as *mut BarNative));
            }
            return result;
        }
        _ => {}
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn geometry(position: BarPosition, height_dip: u32) -> Geometry {
        Geometry {
            position,
            height_dip,
            autohide: false,
        }
    }

    const PRIMARY: Rect = Rect {
        left: 0,
        top: 0,
        right: 2560,
        bottom: 1600,
    };

    #[test]
    fn height_scales_with_dpi() {
        let g = Geometry::default();
        assert_eq!(g.height_dip, 32);
        assert_eq!(g.height_px(96), 32);
        assert_eq!(g.height_px(120), 40);
        assert_eq!(g.height_px(144), 48);
        assert_eq!(g.height_px(168), 56);
        assert_eq!(g.height_px(192), 64);
        // 110 % rounds to nearest: 32 * 1.0833 = 34.67
        assert_eq!(g.height_px(104), 35);
        assert_eq!(geometry(BarPosition::Top, 40).height_px(144), 60);
    }

    #[test]
    fn geometry_comes_from_the_config_clamped() {
        let mut bar = BarConfig {
            position: BarPosition::Bottom,
            height: 28,
            autohide: false,
            ..BarConfig::default()
        };
        assert_eq!(Geometry::of(&bar), geometry(BarPosition::Bottom, 28));
        bar.height = 0;
        assert_eq!(Geometry::of(&bar).height_dip, 16);
        bar.height = 5000;
        assert_eq!(Geometry::of(&bar).height_dip, 128);
        assert_eq!(
            Geometry::default(),
            Geometry {
                autohide: true,
                ..geometry(BarPosition::Top, 32)
            }
        );
        bar.autohide = true;
        assert!(Geometry::of(&bar).autohide);
    }

    #[test]
    fn edges() {
        assert_eq!(geometry(BarPosition::Top, 32).edge(), ABE_TOP);
        assert_eq!(geometry(BarPosition::Bottom, 32).edge(), ABE_BOTTOM);
    }

    #[test]
    fn scale_rounds_to_nearest() {
        assert_eq!(scale(1, 144), 2); // 1.5 rounds up
        assert_eq!(scale(10, 120), 13); // 12.5 rounds up
        assert_eq!(scale(0, 144), 0);
        assert_eq!(scale(32, 0), 0); // a bogus 0 DPI is clamped, not a panic
    }

    #[test]
    fn requested_rect_is_top_strip_of_monitor() {
        let top = geometry(BarPosition::Top, 32);
        assert_eq!(
            top.requested_rect(PRIMARY, 48),
            Rect {
                bottom: 48,
                ..PRIMARY
            }
        );
        // A monitor left of and above the primary has negative coordinates.
        let secondary = Rect {
            left: -1920,
            top: -300,
            right: 0,
            bottom: 780,
        };
        assert_eq!(
            top.requested_rect(secondary, 32),
            Rect {
                left: -1920,
                top: -300,
                right: 0,
                bottom: -268
            }
        );
    }

    #[test]
    fn requested_rect_is_bottom_strip_of_monitor() {
        let bottom = geometry(BarPosition::Bottom, 32);
        assert_eq!(
            bottom.requested_rect(PRIMARY, 48),
            Rect {
                top: 1552,
                ..PRIMARY
            }
        );
        let secondary = Rect {
            left: -1920,
            top: -300,
            right: 0,
            bottom: 780,
        };
        assert_eq!(
            bottom.requested_rect(secondary, 32),
            Rect {
                top: 748,
                ..secondary
            }
        );
    }

    #[test]
    fn granted_rect_keeps_height_below_moved_top() {
        let top = geometry(BarPosition::Top, 32);
        // Another top app bar (e.g. a top taskbar) took the first 40 px.
        let queried = Rect {
            left: 0,
            top: 40,
            right: 2560,
            bottom: 48,
        };
        assert_eq!(
            top.granted_rect(queried, 48),
            Rect {
                left: 0,
                top: 40,
                right: 2560,
                bottom: 88
            }
        );
        // Sides trimmed by side bars are kept.
        let queried = Rect {
            left: 60,
            top: 0,
            right: 2500,
            bottom: 48,
        };
        assert_eq!(top.granted_rect(queried, 48), queried);
    }

    #[test]
    fn granted_rect_keeps_height_above_moved_bottom() {
        let bottom = geometry(BarPosition::Bottom, 32);
        // The taskbar holds the bottom 48 px: the shell moves our bottom up
        // and may leave the top where we asked.
        let queried = Rect {
            left: 0,
            top: 1552,
            right: 2560,
            bottom: 1552,
        };
        assert_eq!(
            bottom.granted_rect(queried, 48),
            Rect {
                left: 0,
                top: 1504,
                right: 2560,
                bottom: 1552
            }
        );
        let queried = Rect {
            left: 60,
            top: 1552,
            right: 2500,
            bottom: 1600,
        };
        assert_eq!(bottom.granted_rect(queried, 48), queried);
    }

    #[test]
    fn autohide_rects_per_edge_dpi_and_monitor() {
        let top = Geometry {
            autohide: true,
            ..geometry(BarPosition::Top, 32)
        };
        let h = top.height_px(144);
        assert_eq!(h, 48);
        assert_eq!(
            top.autohide_rect(PRIMARY, h, true),
            Rect {
                bottom: 48,
                ..PRIMARY
            }
        );
        assert_eq!(
            top.autohide_rect(PRIMARY, h, false),
            Rect {
                bottom: 1,
                ..PRIMARY
            }
        );
        let bottom = Geometry {
            autohide: true,
            ..geometry(BarPosition::Bottom, 32)
        };
        assert_eq!(
            bottom.autohide_rect(PRIMARY, 40, true),
            Rect {
                top: 1560,
                ..PRIMARY
            }
        );
        assert_eq!(
            bottom.autohide_rect(PRIMARY, 40, false),
            Rect {
                top: 1599,
                ..PRIMARY
            }
        );
        // A monitor above-left of the primary, at 100 %.
        let secondary = Rect {
            left: -1920,
            top: -300,
            right: 0,
            bottom: 780,
        };
        assert_eq!(
            top.autohide_rect(secondary, top.height_px(96), false),
            Rect {
                bottom: -299,
                ..secondary
            }
        );
        assert_eq!(
            bottom.autohide_rect(secondary, bottom.height_px(96), true),
            Rect {
                top: 748,
                ..secondary
            }
        );
    }

    #[test]
    fn hide_decision() {
        assert!(HideBlockers::default().may_hide());
        for b in [
            HideBlockers {
                pointer_over: true,
                ..Default::default()
            },
            HideBlockers {
                button_down: true,
                ..Default::default()
            },
            HideBlockers {
                panel_open: true,
                ..Default::default()
            },
        ] {
            assert!(!b.may_hide(), "{b:?}");
        }
    }
}
