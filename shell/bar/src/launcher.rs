//! The app launcher: a search box that finds installed apps and starts one,
//! replacing Start's app search.
//!
//! - **Opening.** [`toggle`]: from wiri's `shell_key launcher` (Super+Space,
//!   the four-finger swipe down, a lone Win tap) or from
//!   `wiri-shell --toggle-launcher`, which sets the named event
//!   [`TOGGLE_EVENT`] that a thread of the running shell waits on
//!   ([`listen`]).
//! - **Window.** Created on open and destroyed on close, so a closed launcher
//!   costs nothing: a card [`Theme::launcher_width`] wide, centred on the
//!   monitor under the cursor, a fifth of the way down its work area
//!   ([`place`]). Topmost, a tool window, and it takes the foreground and
//!   the keyboard (`popup::Role::Panel`).
//! - **Text field.** gpui's [`EntityInputHandler`], so typed text, dead keys
//!   and IME composition arrive as the platform's text input; editing keys
//!   (Backspace, Ctrl+Backspace, Delete, arrows, Home/End, Ctrl+A, Ctrl+V)
//!   are handled on key down.
//! - **Results.** Up to [`MAX_ROWS`] apps, ranked by
//!   `wiri_shell_core::apps::matching` with the launch history's frecency
//!   breaking ties; an empty query lists the most-used apps. ↑/↓ (and Tab)
//!   move, Enter or a click launches, Esc, a click outside the card or
//!   losing the foreground closes.
//! - **Index.** Built on a background thread the first time the launcher
//!   opens, and rebuilt in the background on every open while the previous
//!   one answers at once (apps installed since then appear a moment later).
//!   Kept between opens: a few hundred names.
//! - **Icons.** Only for the rows shown, fetched on a short-lived thread and
//!   cached in the open window (dropped with it).
//!
//! Idle cost while closed: the toggle thread parked in
//! `WaitForSingleObject`; nothing else.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    div, fill, img, point, prelude::*, px, relative, size, App, AsyncApp, Bounds, BoxShadow,
    Context, Element, ElementId, ElementInputHandler, Entity, EntityInputHandler, FocusHandle,
    Global, GlobalElementId, InspectorElementId, KeyDownEvent, LayoutId, MouseButton, Pixels,
    RenderImage, ShapedLine, SharedString, Style, Subscription, TextRun, UTF16Selection,
    UnderlineStyle, Window, WindowBackgroundAppearance, WindowBounds, WindowHandle, WindowKind,
    WindowOptions,
};
use windows::core::HSTRING;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
use windows::Win32::System::Threading::{
    CreateEventW, OpenEventW, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE, INFINITE,
};
use windows::Win32::UI::WindowsAndMessaging::{AllowSetForegroundWindow, ASFW_ANY};
use wiri_shell_core::apps::{self, history, history::History, matching::Index};

use crate::bars;
use crate::icons;
use crate::monitors::{self, Rect};
use crate::panel;
use crate::popup::{self, Role};
use crate::theme::Theme;

/// The most results shown.
pub const MAX_ROWS: usize = 8;

/// Set by `wiri-shell --toggle-launcher`; waited on by the running shell.
pub const TOGGLE_EVENT: &str = r"Local\wiri-shell-launcher";

/// Between hiding the window and destroying it (see `panel`'s `CLOSE_DELAY`).
const CLOSE_DELAY: Duration = Duration::from_millis(50);

// ---------------------------------------------------------------------------
// Toggling from another process
// ---------------------------------------------------------------------------

/// `--toggle-launcher`: signal the running shell and return. Also lets any
/// process take the foreground, so the shell's launcher may come to the
/// front (this process was just started by the user, so it may grant that).
pub fn signal_running_instance() -> anyhow::Result<()> {
    unsafe {
        let event = OpenEventW(EVENT_MODIFY_STATE, false, &HSTRING::from(TOGGLE_EVENT))
            .map_err(|_| anyhow::anyhow!("wiri-shell is not running in this session"))?;
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let set = SetEvent(event);
        let _ = CloseHandle(event);
        set.map_err(|e| anyhow::anyhow!("signalling the launcher: {e}"))
    }
}

/// Create [`TOGGLE_EVENT`] and toggle the launcher whenever it is set. One
/// thread, parked in `WaitForSingleObject` until then.
pub fn listen(cx: &mut App) {
    let event = match unsafe { CreateEventW(None, false, false, &HSTRING::from(TOGGLE_EVENT)) } {
        Ok(event) => event.0 as isize,
        Err(e) => {
            tracing::warn!("launcher: no toggle event ({e}); --toggle-launcher will not work");
            return;
        }
    };
    let (tx, rx) = async_channel::bounded::<()>(1);
    let spawned = std::thread::Builder::new()
        .name("launcher-toggle".into())
        .spawn(move || loop {
            let wait = unsafe { WaitForSingleObject(HANDLE(event as *mut _), INFINITE) };
            if wait.0 != 0 || tx.send_blocking(()).is_err() {
                return;
            }
        });
    if let Err(e) = spawned {
        tracing::warn!("launcher: toggle thread: {e}");
        return;
    }
    cx.spawn(async move |cx| {
        while rx.recv().await.is_ok() {
            tracing::debug!("launcher: toggled by --toggle-launcher");
            if cx.update(toggle).is_err() {
                break;
            }
        }
    })
    .detach();
}

// ---------------------------------------------------------------------------
// Opening and closing
// ---------------------------------------------------------------------------

struct OpenLauncher {
    handle: WindowHandle<Launcher>,
    hwnd: isize,
}

#[derive(Default)]
struct LauncherHost {
    open: Option<OpenLauncher>,
    /// A window is being created.
    opening: bool,
    /// The last index built (empty until the first build ends).
    index: Arc<Index>,
    /// A build is running.
    indexing: bool,
}

impl Global for LauncherHost {}

/// Open the launcher, or close it when it is open.
pub fn toggle(cx: &mut App) {
    let host = cx.default_global::<LauncherHost>();
    if host.opening {
        return;
    }
    if host.open.is_some() {
        close(cx);
    } else {
        open(cx);
    }
}

/// Close the launcher, if open. Safe from anywhere, including its own
/// handlers: the native work runs in a task.
pub fn close(cx: &mut App) {
    let Some(open) = cx.default_global::<LauncherHost>().open.take() else {
        return;
    };
    cx.spawn(async move |cx| {
        tracing::debug!("launcher: closing");
        popup::hide(HWND(open.hwnd as *mut _));
        cx.background_executor().timer(CLOSE_DELAY).await;
        let _ = open
            .handle
            .update(cx, |_, window, _| window.remove_window());
    })
    .detach();
}

fn open(cx: &mut App) {
    cx.default_global::<LauncherHost>().opening = true;
    // A panel and the launcher both want the keyboard; the launcher wins.
    panel::close(cx);
    rebuild_index(cx);
    cx.spawn(async move |cx| {
        if let Err(e) = open_now(cx) {
            tracing::warn!("opening the launcher failed: {e:#}");
        }
        let _ = cx.update(|cx| cx.default_global::<LauncherHost>().opening = false);
    })
    .detach();
}

/// The launcher window's rect: `width` x `height` physical pixels, centred
/// horizontally on the work area, its top a fifth of the way down (the card
/// sits in the upper third), moved up if it would leave the work area.
pub fn place(work: Rect, width: i32, height: i32) -> Rect {
    let left = work.left + (work.width() - width) / 2;
    let top = (work.top + work.height() / 5)
        .min(work.bottom - height)
        .max(work.top);
    Rect {
        left,
        top,
        right: left + width,
        bottom: top + height,
    }
}

/// The card's tallest: the search row and [`MAX_ROWS`] results.
fn card_height(theme: &Theme) -> Pixels {
    theme.panel_padding * 2.
        + theme.launcher_row_height * (MAX_ROWS as f32 + 1.)
        + theme.space_md * 2.
        + px(1.)
}

/// Runs in a foreground task: no gpui update is active between the steps.
fn open_now(cx: &mut AsyncApp) -> anyhow::Result<()> {
    let (monitor, work) = monitors::under_cursor().ok_or_else(|| anyhow::anyhow!("no monitor"))?;
    let scale = monitor.dpi as f32 / 96.0;
    let theme = Theme::dark();
    let phys = |v: Pixels| (f32::from(v) * scale).round() as i32;
    let rect = place(
        work,
        phys(theme.launcher_width + theme.panel_margin * 2.),
        phys(card_height(&theme) + theme.panel_margin * 2.),
    );
    let icon_px = phys(theme.launcher_icon_size).max(16) as u32;
    let history = history::path()
        .map(|p| History::load(&p))
        .unwrap_or_default();

    let opened = cx.update(|cx| {
        let index = cx.default_global::<LauncherHost>().index.clone();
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
            cx.new(|cx| Launcher::new(index, history, icon_px, window, cx))
        })?;
        let Some(hwnd) = hwnd else {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
            anyhow::bail!("gpui window has no Win32 handle");
        };
        cx.default_global::<LauncherHost>().open = Some(OpenLauncher {
            handle,
            hwnd: hwnd.0 as isize,
        });
        anyhow::Ok((handle, hwnd))
    })??;
    let (handle, hwnd) = opened;

    // Outside any gpui update: these move, show and activate the window.
    if let Err(e) = popup::attach(hwnd, Role::Panel) {
        let _ = cx.update(close);
        return Err(e);
    }
    let foreground = popup::show_at(hwnd, rect, Role::Panel);
    if !foreground {
        tracing::warn!("the launcher could not take the foreground");
    }
    tracing::debug!(?rect, foreground, "launcher open");
    let _ = handle.update(cx, |launcher, window, cx| {
        launcher.hwnd = hwnd.0 as isize;
        launcher.foreground = foreground;
        window.focus(&launcher.focus);
        cx.notify();
    });
    Ok(())
}

/// Enumerate the apps on a background thread; the result replaces the index
/// (and re-ranks an open launcher). One build at a time.
fn rebuild_index(cx: &mut App) {
    let host = cx.default_global::<LauncherHost>();
    if host.indexing {
        return;
    }
    host.indexing = true;
    let (tx, rx) = async_channel::bounded(1);
    let spawned = std::thread::Builder::new()
        .name("launcher-index".into())
        .spawn(move || {
            let started = Instant::now();
            let result = apps::enumerate();
            let _ = tx.send_blocking((result, started.elapsed()));
        });
    if let Err(e) = spawned {
        tracing::warn!("launcher: index thread: {e}");
        cx.default_global::<LauncherHost>().indexing = false;
        return;
    }
    cx.spawn(async move |cx| {
        let built = rx.recv().await;
        let _ = cx.update(|cx| {
            let host = cx.default_global::<LauncherHost>();
            host.indexing = false;
            let Ok((result, took)) = built else { return };
            let found = match result {
                Ok(found) => found,
                Err(e) => {
                    tracing::warn!("launcher: listing the apps: {e:#}");
                    return;
                }
            };
            tracing::info!(
                apps = found.apps.len(),
                excluded = found.excluded.len(),
                ms = took.as_secs_f64() * 1000.0,
                "launcher: apps indexed"
            );
            let index = Arc::new(Index::new(found.apps));
            host.index = index.clone();
            if let Some(handle) = host.open.as_ref().map(|o| o.handle) {
                let _ = handle.update(cx, |launcher, _, cx| launcher.set_index(index, cx));
            }
        });
    })
    .detach();
}

// ---------------------------------------------------------------------------
// The view
// ---------------------------------------------------------------------------

/// An open launcher.
pub struct Launcher {
    focus: FocusHandle,
    /// The query.
    text: String,
    /// The selection in `text` (byte offsets); empty: the cursor.
    selection: Range<usize>,
    /// IME composition in `text` (byte offsets).
    marked: Option<Range<usize>>,
    last_layout: Option<ShapedLine>,
    last_bounds: Option<Bounds<Pixels>>,
    index: Arc<Index>,
    history: History,
    /// Indices into `index.apps`, best first.
    results: Vec<usize>,
    selected: usize,
    /// Icons by app id, for the rows shown so far.
    icons: HashMap<String, Arc<RenderImage>>,
    /// Ids whose icon was asked for (loaded or not).
    icons_asked: HashSet<String>,
    icon_px: u32,
    /// Has been the active window: losing that closes it, if it was the
    /// foreground window (see `panel::Panel::foreground`).
    was_active: bool,
    foreground: bool,
    hwnd: isize,
    _subscriptions: Vec<Subscription>,
}

impl Launcher {
    fn new(
        index: Arc<Index>,
        history: History,
        icon_px: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let _subscriptions = vec![
            cx.observe_window_activation(window, |launcher, window, cx| {
                if window.is_window_active() {
                    launcher.was_active = true;
                    launcher.foreground |= popup::is_foreground(launcher.hwnd);
                } else if launcher.was_active && launcher.foreground {
                    tracing::debug!("launcher deactivated: closing");
                    close(cx);
                }
            }),
            cx.observe_window_appearance(window, |_, _, cx| cx.notify()),
        ];
        let mut launcher = Self {
            focus: cx.focus_handle(),
            text: String::new(),
            selection: 0..0,
            marked: None,
            last_layout: None,
            last_bounds: None,
            index,
            history,
            results: Vec::new(),
            selected: 0,
            icons: HashMap::new(),
            icons_asked: HashSet::new(),
            icon_px,
            was_active: false,
            foreground: false,
            hwnd: 0,
            _subscriptions,
        };
        launcher.rank(cx);
        launcher
    }

    /// A fresh index arrived: re-rank, keeping the selected app if it is
    /// still listed.
    fn set_index(&mut self, index: Arc<Index>, cx: &mut Context<Self>) {
        let selected = self.selected_app().map(|a| a.id.clone());
        self.index = index;
        self.rank(cx);
        if let Some(id) = selected {
            if let Some(at) = self
                .results
                .iter()
                .position(|&i| self.index.apps[i].id == id)
            {
                self.selected = at;
            }
        }
    }

    fn selected_app(&self) -> Option<&apps::App> {
        let i = *self.results.get(self.selected)?;
        self.index.apps.get(i)
    }

    /// Rank the apps for the query and load the icons of the rows shown.
    fn rank(&mut self, cx: &mut Context<Self>) {
        self.results = self
            .index
            .rank(&self.text, &self.history, history::now(), MAX_ROWS);
        self.selected = 0;
        self.load_icons(cx);
        cx.notify();
    }

    fn load_icons(&mut self, cx: &mut Context<Self>) {
        let wanted: Vec<String> = self
            .results
            .iter()
            .map(|&i| self.index.apps[i].id.clone())
            .filter(|id| self.icons_asked.insert(id.clone()))
            .collect();
        if wanted.is_empty() {
            return;
        }
        let size = self.icon_px;
        let (tx, rx) = async_channel::bounded(1);
        let spawned = std::thread::Builder::new()
            .name("launcher-icons".into())
            .spawn(move || {
                let loaded: Vec<(String, Option<apps::Icon>)> = wanted
                    .into_iter()
                    .map(|id| {
                        let icon = apps::icon(&id, size)
                            .map_err(|e| tracing::debug!("launcher: {e:#}"))
                            .ok();
                        (id, icon)
                    })
                    .collect();
                let _ = tx.send_blocking(loaded);
            });
        if let Err(e) = spawned {
            tracing::warn!("launcher: icon thread: {e}");
            return;
        }
        cx.spawn(async move |this, cx| {
            let Ok(loaded) = rx.recv().await else { return };
            let _ = this.update(cx, |launcher, cx| {
                for (id, icon) in loaded {
                    if let Some(image) = icon.and_then(render_image) {
                        launcher.icons.insert(id, image);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn launch(&mut self, row: usize, cx: &mut Context<Self>) {
        let Some(app) = self
            .results
            .get(row)
            .and_then(|&i| self.index.apps.get(i))
            .cloned()
        else {
            return;
        };
        tracing::info!(name = %app.name, id = %app.id, "launcher: launching");
        self.history.record(&app.id, history::now());
        let history = self.history.clone();
        let spawned = std::thread::Builder::new()
            .name("launcher-launch".into())
            .spawn(move || {
                if let Err(e) = apps::launch(&app.id) {
                    tracing::warn!("launcher: {e:#}");
                }
                match history::path() {
                    Ok(path) => {
                        if let Err(e) = history.save(&path) {
                            tracing::warn!("launcher: saving the history: {e:#}");
                        }
                    }
                    Err(e) => tracing::warn!("launcher: {e:#}"),
                }
            });
        if let Err(e) = spawned {
            tracing::warn!("launcher: launch thread: {e}");
        }
        close(cx);
    }

    fn move_selection(&mut self, by: isize, cx: &mut Context<Self>) {
        if self.results.is_empty() {
            return;
        }
        let n = self.results.len() as isize;
        self.selected = (self.selected as isize + by).rem_euclid(n) as usize;
        cx.notify();
    }

    // ---- editing ----

    /// Replace `range` (byte offsets) with `new`, put the cursor after it and
    /// re-rank.
    fn replace(&mut self, range: Range<usize>, new: &str, cx: &mut Context<Self>) {
        let new: String = new.chars().filter(|c| !c.is_control()).collect();
        self.text.replace_range(range.clone(), &new);
        let cursor = range.start + new.len();
        self.selection = cursor..cursor;
        self.marked = None;
        self.rank(cx);
    }

    fn backspace(&mut self, word: bool, cx: &mut Context<Self>) {
        let range = if !self.selection.is_empty() {
            self.selection.clone()
        } else if word {
            word_start(&self.text, self.selection.start)..self.selection.start
        } else {
            prev_char(&self.text, self.selection.start)..self.selection.start
        };
        if !range.is_empty() {
            self.replace(range, "", cx);
        }
    }

    fn delete_forward(&mut self, cx: &mut Context<Self>) {
        let range = if self.selection.is_empty() {
            self.selection.end..next_char(&self.text, self.selection.end)
        } else {
            self.selection.clone()
        };
        if !range.is_empty() {
            self.replace(range, "", cx);
        }
    }

    fn move_cursor(&mut self, to: usize, cx: &mut Context<Self>) {
        self.selection = to..to;
        cx.notify();
    }

    fn on_key(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let k = &event.keystroke;
        let ctrl = k.modifiers.control;
        let cursor = self.selection.end;
        match k.key.as_str() {
            "escape" => close(cx),
            "enter" => self.launch(self.selected, cx),
            "up" => self.move_selection(-1, cx),
            "down" => self.move_selection(1, cx),
            "tab" => self.move_selection(if k.modifiers.shift { -1 } else { 1 }, cx),
            "backspace" => self.backspace(ctrl, cx),
            "delete" => self.delete_forward(cx),
            "left" if ctrl => self.move_cursor(word_start(&self.text, cursor), cx),
            "left" if !self.selection.is_empty() => self.move_cursor(self.selection.start, cx),
            "left" => self.move_cursor(prev_char(&self.text, cursor), cx),
            "right" if !self.selection.is_empty() => self.move_cursor(self.selection.end, cx),
            "right" => self.move_cursor(next_char(&self.text, cursor), cx),
            "home" => self.move_cursor(0, cx),
            "end" => self.move_cursor(self.text.len(), cx),
            "a" if ctrl => {
                self.selection = 0..self.text.len();
                cx.notify();
            }
            "v" if ctrl => {
                if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                    let line = text.replace(['\r', '\n', '\t'], " ");
                    self.replace(self.selection.clone(), &line, cx);
                }
            }
            // Characters arrive through the input handler instead.
            _ => return,
        }
        cx.stop_propagation();
    }

    // ---- UTF-16 offsets (the platform's) ----

    fn offset_from_utf16(&self, offset: usize) -> usize {
        let mut utf16 = 0;
        for (i, c) in self.text.char_indices() {
            if utf16 >= offset {
                return i;
            }
            utf16 += c.len_utf16();
        }
        self.text.len()
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        self.text[..offset.min(self.text.len())]
            .chars()
            .map(char::len_utf16)
            .sum()
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range.start)..self.offset_from_utf16(range.end)
    }
}

/// The byte offset of the character before `at`.
fn prev_char(text: &str, at: usize) -> usize {
    text[..at].char_indices().next_back().map_or(0, |(i, _)| i)
}

/// The byte offset after the character at `at`.
fn next_char(text: &str, at: usize) -> usize {
    text[at..]
        .chars()
        .next()
        .map_or(text.len(), |c| at + c.len_utf8())
}

/// Where Ctrl+Backspace deletes back to: over spaces, then over the word.
pub fn word_start(text: &str, at: usize) -> usize {
    let before = &text[..at];
    let trimmed = before.trim_end_matches(|c: char| !c.is_alphanumeric());
    trimmed
        .char_indices()
        .rev()
        .find(|(_, c)| !c.is_alphanumeric())
        .map_or(0, |(i, c)| i + c.len_utf8())
}

/// A core icon as a gpui image (both BGRA with straight alpha).
fn render_image(icon: apps::Icon) -> Option<Arc<RenderImage>> {
    let buffer = image::RgbaImage::from_raw(icon.width, icon.height, icon.bgra)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
}

impl EntityInputHandler for Launcher {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        actual_range.replace(self.range_to_utf16(&range));
        Some(self.text[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selection),
            reversed: false,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked.as_ref().map(|r| self.range_to_utf16(r))
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.marked = None;
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|r| self.range_from_utf16(r))
            .or(self.marked.clone())
            .unwrap_or(self.selection.clone());
        self.replace(range, new_text, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|r| self.range_from_utf16(r))
            .or(self.marked.clone())
            .unwrap_or(self.selection.clone());
        self.text.replace_range(range.clone(), new_text);
        self.marked = (!new_text.is_empty()).then(|| range.start..range.start + new_text.len());
        let end = range.start + new_text.len();
        self.selection = new_selected_range_utf16
            .as_ref()
            .map(|r| {
                // Relative to the inserted text, in UTF-16 units.
                let base = self.offset_to_utf16(range.start);
                self.offset_from_utf16(base + r.start)..self.offset_from_utf16(base + r.end)
            })
            .unwrap_or(end..end);
        // Composition text is not a query yet; the commit re-ranks.
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let layout = self.last_layout.as_ref()?;
        let range = self.range_from_utf16(&range_utf16);
        Some(Bounds::from_corners(
            point(
                bounds.left() + layout.x_for_index(range.start),
                bounds.top(),
            ),
            point(
                bounds.left() + layout.x_for_index(range.end),
                bounds.bottom(),
            ),
        ))
    }

    fn character_index_for_point(
        &mut self,
        point: gpui::Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let bounds = self.last_bounds?;
        let layout = self.last_layout.as_ref()?;
        let index = layout.closest_index_for_x(point.x - bounds.left());
        Some(self.offset_to_utf16(index))
    }
}

/// The text field's line: the query (or the placeholder), the IME
/// composition underlined, the selection and the cursor. Registers the
/// launcher as the window's input handler while it has the focus.
struct TextField {
    launcher: Entity<Launcher>,
    placeholder: SharedString,
    theme: Theme,
}

struct Prepainted {
    line: Option<ShapedLine>,
    cursor: Option<gpui::PaintQuad>,
    selection: Option<gpui::PaintQuad>,
}

impl IntoElement for TextField {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for TextField {
    type RequestLayoutState = ();
    type PrepaintState = Prepainted;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = window.line_height().into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let launcher = self.launcher.read(cx);
        let style = window.text_style();
        let (text, color) = if launcher.text.is_empty() {
            (self.placeholder.clone(), self.theme.fg_dim)
        } else {
            (SharedString::from(launcher.text.clone()), style.color)
        };
        let run = TextRun {
            len: text.len(),
            font: style.font(),
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let runs = match launcher
            .marked
            .as_ref()
            .filter(|_| !launcher.text.is_empty())
        {
            Some(marked) => [
                TextRun {
                    len: marked.start,
                    ..run.clone()
                },
                TextRun {
                    len: marked.end - marked.start,
                    underline: Some(UnderlineStyle {
                        color: Some(run.color),
                        thickness: px(1.),
                        wavy: false,
                    }),
                    ..run.clone()
                },
                TextRun {
                    len: text.len() - marked.end,
                    ..run
                },
            ]
            .into_iter()
            .filter(|r| r.len > 0)
            .collect(),
            None => vec![run],
        };
        let font_size = style.font_size.to_pixels(window.rem_size());
        let line = window
            .text_system()
            .shape_line(text, font_size, &runs, None);
        let selection = &launcher.selection;
        let (selection, cursor) = if launcher.text.is_empty() || selection.is_empty() {
            let x = if launcher.text.is_empty() {
                px(0.)
            } else {
                line.x_for_index(selection.end)
            };
            (
                None,
                Some(fill(
                    Bounds::new(
                        point(bounds.left() + x, bounds.top()),
                        size(px(2.), bounds.size.height),
                    ),
                    self.theme.accent,
                )),
            )
        } else {
            (
                Some(fill(
                    Bounds::from_corners(
                        point(
                            bounds.left() + line.x_for_index(selection.start),
                            bounds.top(),
                        ),
                        point(
                            bounds.left() + line.x_for_index(selection.end),
                            bounds.bottom(),
                        ),
                    ),
                    self.theme.accent.opacity(0.35),
                )),
                None,
            )
        };
        Prepainted {
            line: Some(line),
            cursor,
            selection,
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        prepainted: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus = self.launcher.read(cx).focus.clone();
        window.handle_input(
            &focus,
            ElementInputHandler::new(bounds, self.launcher.clone()),
            cx,
        );
        if let Some(selection) = prepainted.selection.take() {
            window.paint_quad(selection);
        }
        let Some(line) = prepainted.line.take() else {
            return;
        };
        let _ = line.paint(bounds.origin, window.line_height(), window, cx);
        if focus.is_focused(window) {
            if let Some(cursor) = prepainted.cursor.take() {
                window.paint_quad(cursor);
            }
        }
        // The placeholder's layout is not the query's.
        let is_query = !self.launcher.read(cx).text.is_empty();
        self.launcher.update(cx, |launcher, _| {
            launcher.last_layout = is_query.then_some(line);
            launcher.last_bounds = Some(bounds);
        });
    }
}

impl Render for Launcher {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::for_appearance(window.appearance());
        let field = div()
            .h(theme.launcher_row_height)
            .flex()
            .flex_row()
            .items_center()
            .gap(theme.space_md)
            .px(theme.space_md)
            .child(icons::icon(icons::SEARCH, theme.icon_size_large).text_color(theme.fg_muted))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(theme.launcher_text_size)
                    .line_height(theme.launcher_text_size * 1.4)
                    .child(TextField {
                        launcher: cx.entity(),
                        placeholder: "Search apps".into(),
                        theme: theme.clone(),
                    }),
            );

        let mut list = div().flex().flex_col().gap(px(2.));
        let note = |text: &'static str| {
            div()
                .h(theme.launcher_row_height)
                .flex()
                .items_center()
                .px(theme.space_md)
                .text_color(theme.fg_muted)
                .child(text)
        };
        if self.results.is_empty() {
            let text = if self.index.is_empty() {
                "Finding apps…"
            } else if self.text.trim().is_empty() {
                "Type to search apps"
            } else {
                "No apps match"
            };
            list = list.child(note(text));
        }
        for (row, &i) in self.results.iter().enumerate() {
            let app = &self.index.apps[i];
            let selected = row == self.selected;
            let icon = match self.icons.get(&app.id) {
                Some(image) => img(image.clone())
                    .size(theme.launcher_icon_size)
                    .flex_none()
                    .into_any_element(),
                None => icons::icon(icons::APP, theme.icon_size_large)
                    .w(theme.launcher_icon_size)
                    .flex_none()
                    .text_color(theme.fg_dim)
                    .into_any_element(),
            };
            let hover = theme.panel_surface_hover;
            list = list.child(
                div()
                    .id(("app", row))
                    .h(theme.launcher_row_height)
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme.space_md)
                    .px(theme.space_md)
                    .rounded(theme.radius_md)
                    .cursor_pointer()
                    .when(selected, |d| d.bg(theme.panel_surface_hover))
                    .hover(move |s| s.bg(hover))
                    .on_click(cx.listener(move |launcher, _, _, cx| launcher.launch(row, cx)))
                    .child(icon)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(SharedString::from(app.name.clone())),
                    ),
            );
        }

        let card = div()
            .id("launcher-card")
            .w(theme.launcher_width)
            .flex()
            .flex_col()
            .gap(theme.space_md)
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
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(field)
            .child(div().h(px(1.)).bg(theme.panel_border))
            .child(list);

        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .p(theme.panel_margin)
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            // A click in the transparent margin is a click outside the card.
            .on_mouse_down(MouseButton::Left, |_, _, cx| close(cx))
            .font_family(theme.font_family.clone())
            .text_size(theme.text_size)
            .child(card)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placed_centred_in_the_upper_part_of_the_work_area() {
        let work = Rect {
            left: 0,
            top: 48,
            right: 2560,
            bottom: 1600,
        };
        let r = place(work, 1184, 900);
        assert_eq!(r.left, (2560 - 1184) / 2);
        assert_eq!(r.width(), 1184);
        assert_eq!(r.top, 48 + 1552 / 5);
        assert_eq!(r.height(), 900);
        // A short work area: moved up, never above it.
        let short = Rect {
            bottom: 800,
            ..work
        };
        assert_eq!(place(short, 1184, 700).top, 100);
        assert_eq!(place(short, 1184, 2000).top, 48);
        // A monitor left of the primary.
        let left = Rect {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1080,
        };
        let r = place(left, 600, 400);
        assert_eq!((r.left, r.top), (-1260, 216));
    }

    #[test]
    fn ctrl_backspace_deletes_a_word() {
        assert_eq!(word_start("visual studio", 13), 7);
        assert_eq!(word_start("visual studio  ", 15), 7);
        assert_eq!(word_start("visual", 6), 0);
        assert_eq!(word_start("visual studio", 3), 0);
        assert_eq!(word_start("", 0), 0);
        assert_eq!(word_start("café bar", 9), 6);
    }

    #[test]
    fn char_steps_respect_utf8() {
        let s = "aé€b";
        assert_eq!(next_char(s, 0), 1);
        assert_eq!(next_char(s, 1), 3);
        assert_eq!(next_char(s, 3), 6);
        assert_eq!(prev_char(s, 6), 3);
        assert_eq!(prev_char(s, 3), 1);
        assert_eq!(prev_char(s, 0), 0);
        assert_eq!(next_char(s, s.len()), s.len());
    }
}
