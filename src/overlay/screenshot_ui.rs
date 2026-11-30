//! Frozen-output screenshot UI. One on-demand HWND/message thread, destroyed on
//! save/copy/cancel. No timer, animation clock, resident worker, or shell snipper.
use super::screenshot_selection::{crop, Region, Selection};
use anyhow::{Context, Result};
use parking_lot::Mutex;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::*;

const KEY: u32 = WM_APP + 146;
static OPEN: AtomicBool = AtomicBool::new(false);
static HOST: AtomicIsize = AtomicIsize::new(0);
static LAST: Mutex<Option<([i32; 4], Region)>> = Mutex::new(None);
// Preserve captured releases even when Enter/Escape already destroyed the host.
// Physical and injected edges cannot retire one another's pair.
static KEYS: Mutex<[[bool; 256]; 2]> = Mutex::new([[false; 256]; 2]);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Options {
    pub show_pointer: bool,
    pub path: Option<String>,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            show_pointer: true,
            path: None,
        }
    }
}
impl Options {
    pub fn parse(words: &[String]) -> Option<Self> {
        let mut out = Self::default();
        let mut pointer_seen = false;
        let mut i = 0;
        while i < words.len() {
            let word = &words[i];
            let (key, inline) = word
                .split_once('=')
                .map_or((word.as_str(), None), |(k, v)| (k, Some(v)));
            match key {
                "--show-pointer" | "-p" | "show-pointer" => {
                    if pointer_seen {
                        return None;
                    }
                    pointer_seen = true;
                    i += 1;
                    let value = inline.or_else(|| words.get(i).map(String::as_str))?;
                    out.show_pointer = match value {
                        "true" => true,
                        "false" => false,
                        _ => return None,
                    };
                    if inline.is_some() {
                        i -= 1;
                    }
                }
                "--path" | "path" => {
                    if out.path.is_some() {
                        return None;
                    }
                    i += 1;
                    out.path = Some(
                        inline
                            .or_else(|| words.get(i).map(String::as_str))?
                            .to_owned(),
                    );
                    if inline.is_some() {
                        i -= 1;
                    }
                }
                _ if !word.starts_with('-') && out.path.is_none() => out.path = Some(word.clone()),
                _ => return None,
            }
            i += 1;
        }
        if let Some(path) = &out.path {
            if !Path::new(path).is_absolute() || path.contains('\0') {
                return None;
            }
        }
        Some(out)
    }
}

pub fn is_active() -> bool {
    OPEN.load(Ordering::Acquire)
}

/// None leaves ordinary dispatch alone. Some(false) advances modal physical
/// state but passes modifiers; Some(true) consumes a paired modal key.
pub fn key_event(vk: u32, pressed: bool, injected: bool, modifiers: u32) -> Option<bool> {
    let hwnd = HOST.load(Ordering::Acquire);
    let slot = vk as usize;
    if slot >= 256 {
        return None;
    }
    let mut keys = KEYS.lock();
    let pair = &mut keys[usize::from(injected)][slot];
    let captured = *pair;
    if !pressed {
        *pair = false;
    }
    if hwnd == 0 {
        return captured.then_some(true);
    }
    if crate::input::keyboard::system_critical(modifiers, vk) {
        return None;
    }
    if crate::input::keyboard::modifier(vk) != 0 {
        return Some(false);
    }
    if pressed {
        *pair = true;
    }
    if pressed || captured {
        let flags = usize::from(pressed)
            | ((modifiers as usize) << 1)
            | (usize::from(captured && pressed) << 8);
        let _ = unsafe {
            PostMessageW(
                HWND(hwnd as *mut _),
                KEY,
                WPARAM(vk as usize),
                LPARAM(flags as isize),
            )
        };
    }
    Some(pressed || captured)
}

pub fn cancel() {
    let hwnd = HOST.load(Ordering::Acquire);
    if hwnd != 0 {
        let _ = unsafe { PostMessageW(HWND(hwnd as *mut _), WM_CLOSE, WPARAM(0), LPARAM(0)) };
    }
}

struct SessionGuard;
impl Drop for SessionGuard {
    fn drop(&mut self) {
        HOST.store(0, Ordering::Release);
        OPEN.store(false, Ordering::Release);
    }
}

pub fn open(options: Options) -> Result<()> {
    if OPEN
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Ok(());
    }
    let guard = SessionGuard;
    // Freeze before any UI HWND exists. Saving never recaptures the changing desktop.
    let (bounds, clean, pointed) = crate::screenshot::interactive::freeze()?;
    // niri announces the screenshot UI; do it once the capture that fills it succeeded.
    crate::a11y::announce_screenshot_ui();
    let previous = unsafe { GetForegroundWindow().0 as isize };
    std::thread::Builder::new()
        .name("wiri-screenshot-ui".into())
        .spawn(move || {
            let _guard = guard;
            if let Err(error) = run(bounds, clean, pointed, previous, options) {
                tracing::warn!("Screenshot UI: {error:#}");
            }
        })
        .context("starting screenshot UI")?;
    Ok(())
}

struct State {
    clean: crate::screenshot::Image,
    pointed: crate::screenshot::Image,
    selection: Selection,
    bounds: [i32; 4],
    show_pointer: bool,
    toolbar_down: bool,
    outcome: Option<bool>,
    /// The frame on show with every pixel dimmed, and which frame that is (`show_pointer`).
    /// Made once per frame rather than on every paint of a drag.
    dimmed: Option<(bool, Vec<u8>)>,
}
impl State {
    fn image(&self) -> &crate::screenshot::Image {
        if self.show_pointer {
            &self.pointed
        } else {
            &self.clean
        }
    }
    /// What a paint shows depends on these alone (the image size is fixed).
    fn look(&self) -> (Region, bool) {
        (self.selection.region(), self.show_pointer)
    }
    fn save_button(&self) -> RECT {
        let w = self.clean.width as i32;
        let h = self.clean.height as i32;
        let left = ((w - 680) / 2).max(8);
        RECT {
            left,
            top: (h - 78).max(0),
            right: (left + 78).min(w),
            bottom: (h - 16).max(1),
        }
    }
}
fn inside(rect: RECT, point: (i32, i32)) -> bool {
    point.0 >= rect.left && point.0 < rect.right && point.1 >= rect.top && point.1 < rect.bottom
}
fn point(lp: LPARAM) -> (i32, i32) {
    (
        (lp.0 as u16 as i16) as i32,
        ((lp.0 >> 16) as u16 as i16) as i32,
    )
}

fn run(
    bounds: RECT,
    clean: crate::screenshot::Image,
    pointed: crate::screenshot::Image,
    previous: isize,
    options: Options,
) -> Result<()> {
    let key = [bounds.left, bounds.top, bounds.right, bounds.bottom];
    let remembered = LAST.lock().filter(|(b, _)| *b == key).map(|(_, r)| r);
    let mut state = Box::new(State {
        selection: Selection::new(clean.width as i32, clean.height as i32, remembered),
        bounds: key,
        clean,
        pointed,
        show_pointer: options.show_pointer,
        toolbar_down: false,
        outcome: None,
        dimmed: None,
    });
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: w!("WiriScreenshotUI"),
            hCursor: LoadCursorW(None, IDC_CROSS)?,
            ..Default::default()
        };
        // A process-wide class is tiny and holds no HWND/GDI resources. Reopening
        // uses the same procedure; a failed creation below still releases the frame.
        RegisterClassW(&class);
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            w!("WiriScreenshotUI"),
            w!("wiri screenshot"),
            WS_POPUP,
            bounds.left,
            bounds.top,
            bounds.right - bounds.left,
            bounds.bottom - bounds.top,
            None,
            None,
            instance,
            Some((&mut *state as *mut State).cast()),
        )?;
        HOST.store(hwnd.0 as isize, Ordering::Release);
        crate::window::block_out::apply_to(
            crate::window::block_out::Overlay::ScreenshotUi,
            hwnd.0 as isize,
        );
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = InvalidateRect(hwnd, None, false);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        if IsWindow(hwnd).as_bool() {
            let _ = DestroyWindow(hwnd);
        }
        if GetForegroundWindow() == hwnd
            && previous != 0
            && IsWindow(HWND(previous as *mut _)).as_bool()
        {
            let _ = SetForegroundWindow(HWND(previous as *mut _));
        }
    }
    if let Some(write_to_disk) = state.outcome {
        let source = if state.show_pointer {
            &state.pointed
        } else {
            &state.clean
        };
        let image = crop(source, state.selection.region())?;
        crate::screenshot::save_image(
            &image,
            write_to_disk,
            options.path.as_deref().map(Path::new),
        )?;
    }
    Ok(())
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_NCCREATE {
        let create = &*(lp.0 as *const CREATESTRUCTW);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    let state = &mut *ptr;
    let before = state.look();
    match msg {
        WM_ERASEBKGND => return LRESULT(1),
        WM_MOUSEACTIVATE => {
            let _ = SetForegroundWindow(hwnd);
            return LRESULT(MA_NOACTIVATE as isize);
        }
        WM_PAINT => {
            paint(hwnd, state);
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let pos = point(lp);
            state.toolbar_down = inside(state.save_button(), pos);
            if !state.toolbar_down {
                state.selection.begin(pos);
            }
            SetCapture(hwnd);
        }
        WM_MOUSEMOVE => {
            if state.toolbar_down || !state.selection.dragging {
                return LRESULT(0);
            }
            state.selection.motion(point(lp));
        }
        WM_LBUTTONUP => {
            let save = if state.toolbar_down {
                state.toolbar_down = false;
                inside(state.save_button(), point(lp))
            } else {
                state.selection.end_at(point(lp));
                false
            };
            if save {
                state.outcome = Some(true);
            }
            // ReleaseCapture reenters through WM_CAPTURECHANGED: finish the
            // release coordinate and stop borrowing State before that callback.
            let _ = ReleaseCapture();
            if save {
                let _ = DestroyWindow(hwnd);
            }
        }
        WM_CAPTURECHANGED => state.selection.dragging = false,
        KEY => {
            let down = lp.0 & 1 != 0;
            let mods = (lp.0 as u32 >> 1) & 15;
            let repeat = lp.0 & 256 != 0;
            let vk = wp.0 as u32;
            if vk == 0x20 {
                state.selection.space(down);
            }
            if down {
                if vk == 0x1B {
                    let _ = DestroyWindow(hwnd);
                } else if mods & 5 == 0 {
                    match vk {
                        0x20 if mods & 2 == 0 && state.selection.can_confirm_space(repeat) => {
                            state.outcome = Some(true);
                            let _ = DestroyWindow(hwnd);
                        }
                        0x0D if mods & 2 == 0 => {
                            state.outcome = Some(true);
                            let _ = DestroyWindow(hwnd);
                        }
                        0x43 if mods & 2 != 0 => {
                            state.outcome = Some(false);
                            let _ = DestroyWindow(hwnd);
                        }
                        0x50 if mods & 2 == 0 && !repeat => {
                            state.show_pointer = !state.show_pointer
                        }
                        0x25 => state.selection.translate(-50, 0),
                        0x27 => state.selection.translate(50, 0),
                        0x26 => state.selection.translate(0, -50),
                        0x28 => state.selection.translate(0, 50),
                        _ => {}
                    }
                } else if mods == 4 {
                    match vk {
                        0x25 => state.selection.resize(-10, 0),
                        0x27 => state.selection.resize(10, 0),
                        0x26 => state.selection.resize(0, -10),
                        0x28 => state.selection.resize(0, 10),
                        _ => {}
                    }
                }
            }
        }
        WM_CLOSE | WM_DISPLAYCHANGE | WM_DPICHANGED => {
            let _ = DestroyWindow(hwnd);
        }
        WM_DESTROY => {
            *LAST.lock() = Some((state.bounds, state.selection.region()));
            HOST.store(0, Ordering::Release);
            PostQuitMessage(0);
        }
        WM_NCDESTROY => {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    invalidate_changes(hwnd, state, before);
    LRESULT(0)
}

/// The rectangle of the selection's white border, which holds the selection itself.
fn border_rect(r: Region) -> RECT {
    RECT {
        left: r.x - 1,
        top: r.y - 1,
        right: r.x + r.width + 1,
        bottom: r.y + r.height + 1,
    }
}

/// The toolbar panel: its text shows the selection size and the pointer state.
fn panel_rect(state: &State) -> RECT {
    let button = state.save_button();
    RECT {
        left: button.left,
        top: button.top,
        right: (button.left + 680).min(state.clean.width as i32),
        bottom: button.bottom,
    }
}

/// Repaint what a change of selection or pointer can alter, not the whole output. A
/// moved selection only changes pixels inside its old and new borders (dimming and the
/// frame) and the panel text; everything else would be painted exactly as it is.
unsafe fn invalidate_changes(hwnd: HWND, state: &State, before: (Region, bool)) {
    let after = state.look();
    if after == before {
        return;
    }
    if after.1 != before.1 {
        let _ = InvalidateRect(hwnd, None, false);
        return;
    }
    for rect in [
        border_rect(before.0),
        border_rect(after.0),
        panel_rect(state),
    ] {
        let _ = InvalidateRect(hwnd, Some(&rect), false);
    }
}

/// Every pixel with its blue, green and red halved and its alpha kept: the dimming the UI
/// gives everything outside the selection. Four bytes at a time, like the frame's BGRA.
fn dimmed(pixels: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(pixels.len());
    for p in pixels.chunks_exact(4) {
        let v = u32::from_le_bytes([p[0], p[1], p[2], p[3]]);
        // A byte shifted right is that byte halved; the mask drops the bit each channel
        // would receive from the one above it.
        let half = ((v >> 1) & 0x007f_7f7f) | (v & 0xff00_0000);
        out.extend_from_slice(&half.to_le_bytes());
    }
    out.extend_from_slice(pixels.chunks_exact(4).remainder());
    out
}

unsafe fn paint(hwnd: HWND, state: &mut State) {
    let mut ps = PAINTSTRUCT::default();
    let dc = BeginPaint(hwnd, &mut ps);
    if state.dimmed.as_ref().map(|(p, _)| *p) != Some(state.show_pointer) {
        state.dimmed = Some((state.show_pointer, dimmed(&state.image().pixels)));
    }
    let image = state.image();
    let shade = &state.dimmed.as_ref().expect("made above").1;
    let r = state.selection.region();
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: image.width as i32,
            biHeight: -(image.height as i32),
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    // The dimmed frame outside the selection and the frame itself inside it: the same
    // pixels as dimming a copy outside the selection, without a copy per paint. GDI clips
    // both to the invalid area too, so a drag only redraws what moved.
    for (pixels, inside) in [(shade, false), (&image.pixels, true)] {
        let saved = SaveDC(dc);
        let (left, top, right, bottom) = (r.x, r.y, r.x + r.width, r.y + r.height);
        if inside {
            IntersectClipRect(dc, left, top, right, bottom);
        } else {
            ExcludeClipRect(dc, left, top, right, bottom);
        }
        StretchDIBits(
            dc,
            0,
            0,
            image.width as i32,
            image.height as i32,
            0,
            0,
            image.width as i32,
            image.height as i32,
            Some(pixels.as_ptr().cast()),
            &info,
            DIB_RGB_COLORS,
            SRCCOPY,
        );
        let _ = RestoreDC(dc, saved);
    }
    let border = RECT {
        left: r.x - 1,
        top: r.y - 1,
        right: r.x + r.width + 1,
        bottom: r.y + r.height + 1,
    };
    FrameRect(dc, &border, HBRUSH(GetStockObject(WHITE_BRUSH).0));
    let button = state.save_button();
    let panel = RECT {
        left: button.left,
        top: button.top,
        right: (button.left + 680).min(image.width as i32),
        bottom: button.bottom,
    };
    FillRect(dc, &panel, HBRUSH(GetStockObject(BLACK_BRUSH).0));
    FrameRect(dc, &button, HBRUSH(GetStockObject(WHITE_BRUSH).0));
    let _ = SetTextColor(dc, windows::Win32::Foundation::COLORREF(0x00ffffff));
    SetBkMode(dc, TRANSPARENT);
    let mut save = " Save ".encode_utf16().collect::<Vec<_>>();
    let mut br = button;
    DrawTextW(
        dc,
        &mut save,
        &mut br,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
    );
    let text=format!("Enter/Space: save    Ctrl+C: copy    Esc: cancel\nP: pointer {}   Drag: select   Space-drag: move   {} x {}",
        if state.show_pointer {"on"} else {"off"},r.width,r.height);
    let mut text = text.encode_utf16().collect::<Vec<_>>();
    let mut tr = RECT {
        left: button.right + 10,
        top: button.top + 10,
        right: panel.right,
        bottom: panel.bottom,
    };
    DrawTextW(dc, &mut text, &mut tr, DT_LEFT | DT_NOPREFIX);
    let _ = EndPaint(hwnd, &ps);
}

#[cfg(test)]
mod tests {
    use super::*;
    fn words(s: &[&str]) -> Vec<String> {
        s.iter().map(|s| s.to_string()).collect()
    }
    #[test]
    fn ui_options_have_niri_defaults_and_absolute_paths() {
        assert_eq!(Options::parse(&[]), Some(Options::default()));
        assert_eq!(
            Options::parse(&words(&[
                "--show-pointer=false",
                "--path",
                r"C:\shots\s.png"
            ])),
            Some(Options {
                show_pointer: false,
                path: Some(r"C:\shots\s.png".into())
            })
        );
        for bad in [
            &["--show-pointer", "yes"][..],
            &["relative.png"],
            &["--write-to-disk", "false"],
            &["--path"],
        ] {
            assert!(Options::parse(&words(bad)).is_none());
        }
    }
    #[test]
    fn dimming_halves_every_colour_byte_and_keeps_alpha() {
        let pixels: Vec<u8> = (0..=255u8)
            .chain((0..=255u8).rev())
            .cycle()
            .take(4096)
            .collect();
        let mut expected = pixels.clone();
        // The loop the paint used per pixel outside the selection.
        for pixel in expected.chunks_exact_mut(4) {
            for c in &mut pixel[..3] {
                *c /= 2;
            }
        }
        assert_eq!(dimmed(&pixels), expected);
        assert_eq!(dimmed(&[]), Vec::<u8>::new());
    }

    #[test]
    fn capture_button_hit_test_has_exclusive_right_bottom_edges() {
        let r = RECT {
            left: 1,
            top: 2,
            right: 10,
            bottom: 20,
        };
        assert!(inside(r, (1, 2)));
        assert!(!inside(r, (10, 2)));
        assert!(!inside(r, (2, 20)));
    }
}
