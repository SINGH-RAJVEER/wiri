//! Monitor enumeration (Win32 `EnumDisplayMonitors` + `GetMonitorInfoW`).
//!
//! The device name (`\\.\DISPLAY1`) is what wiri's IPC calls a workspace's
//! `output`, so it is the key that ties a bar to its workspaces.  Rects are in
//! physical pixels: the process is per-monitor-v2 DPI aware (see `main`).

use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, MonitorFromWindow, HDC, HMONITOR, MONITORINFO,
    MONITORINFOEXW, MONITOR_DEFAULTTONULL,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;

/// A rectangle in physical screen pixels, right/bottom exclusive (Win32 `RECT`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn width(&self) -> i32 {
        self.right - self.left
    }

    pub fn height(&self) -> i32 {
        self.bottom - self.top
    }

    /// Whether `self` covers all of `other`.
    pub fn contains(&self, other: &Rect) -> bool {
        self.left <= other.left
            && self.top <= other.top
            && self.right >= other.right
            && self.bottom >= other.bottom
    }
}

impl From<RECT> for Rect {
    fn from(r: RECT) -> Self {
        Rect {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        }
    }
}

impl From<Rect> for RECT {
    fn from(r: Rect) -> Self {
        RECT {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        }
    }
}

/// One connected monitor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Monitor {
    /// GDI device name, e.g. `\\.\DISPLAY1`; wiri's `output`.
    pub device: String,
    /// The whole monitor (not the work area), physical pixels.
    pub rect: Rect,
    /// Effective DPI (96 = 100 %).
    pub dpi: u32,
    pub primary: bool,
}

/// Every connected monitor, in `EnumDisplayMonitors` order (which is also the
/// order gpui numbers its `DisplayId`s in).
pub fn enumerate() -> Vec<Monitor> {
    unsafe extern "system" fn collect(
        monitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let list = unsafe { &mut *(data.0 as *mut Vec<HMONITOR>) };
        list.push(monitor);
        BOOL(1)
    }

    let mut handles: Vec<HMONITOR> = Vec::new();
    let ok = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(&mut handles as *mut _ as isize),
        )
    };
    if !ok.as_bool() {
        tracing::warn!("EnumDisplayMonitors failed");
    }
    handles.into_iter().filter_map(describe).collect()
}

/// The device name of the monitor a window is on, if any.
pub fn device_of_window(hwnd: HWND) -> Option<String> {
    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL) };
    if monitor.is_invalid() {
        return None;
    }
    describe(monitor).map(|m| m.device)
}

fn describe(monitor: HMONITOR) -> Option<Monitor> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    let ok = unsafe {
        GetMonitorInfoW(
            monitor,
            &mut info as *mut MONITORINFOEXW as *mut MONITORINFO,
        )
    };
    if !ok.as_bool() {
        return None;
    }
    let len = info
        .szDevice
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(info.szDevice.len());
    let device = String::from_utf16_lossy(&info.szDevice[..len]);

    let (mut dpi_x, mut dpi_y) = (96u32, 96u32);
    if unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }.is_err() {
        dpi_x = 96;
    }

    Some(Monitor {
        device,
        rect: info.monitorInfo.rcMonitor.into(),
        dpi: dpi_x.max(1),
        primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_contains() {
        let monitor = Rect {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1080,
        };
        let window = Rect {
            left: -1928,
            top: -8,
            right: 8,
            bottom: 1088,
        };
        assert!(window.contains(&monitor));
        assert!(!monitor.contains(&window));
        assert_eq!(monitor.width(), 1920);
        assert_eq!(monitor.height(), 1080);
    }

    #[test]
    fn enumerate_finds_a_monitor() {
        // Runs on the developer's desktop; CI without a session may have none.
        for m in enumerate() {
            assert!(m.device.starts_with(r"\\.\"), "{m:?}");
            assert!(m.rect.width() > 0 && m.rect.height() > 0, "{m:?}");
            assert!(m.dpi >= 96 / 2, "{m:?}");
        }
    }
}
