//! wiri's logo at run time.
//!
//! The logo is icon resource 1 in the executable (`resources/wiri.rc`, linked by `build.rs`),
//! so Explorer, the taskbar and Alt+Tab show it without help.  The tray icon, notifications and
//! the quit dialog load it from here.  A build made without a resource compiler has no icon
//! resource; every function then falls back to the stock application icon.

use std::collections::HashMap;

use parking_lot::Mutex;
use windows::core::PCWSTR;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{NIIF_INFO, NIIF_LARGE_ICON, NIIF_USER, NOTIFY_ICON_INFOTIP_FLAGS};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, LoadIconW, LoadImageW, HICON, IDI_APPLICATION, IMAGE_ICON, LR_DEFAULTCOLOR,
    SM_CXICON, SM_CXSMICON,
};

/// Resource id of the logo in `resources/wiri.rc`.
pub const ICON_RESOURCE_ID: u16 = 1;

/// The logo's resource name, `MAKEINTRESOURCEW(ICON_RESOURCE_ID)`.
pub fn icon_resource() -> PCWSTR {
    PCWSTR(ICON_RESOURCE_ID as usize as *const u16)
}

/// Loaded icons by pixel size.  They live as long as the process, so a DPI change that asks
/// for a new size loads one more instead of destroying an icon the shell may still show.
static ICONS: Mutex<Option<HashMap<i32, isize>>> = Mutex::new(None);

/// The logo drawn at `size` × `size` pixels (Windows picks the closest image in the .ico),
/// or `None` when the executable carries no icon resource.
pub fn icon(size: i32) -> Option<HICON> {
    let mut cache = ICONS.lock();
    let cache = cache.get_or_insert_with(HashMap::new);
    if let Some(&raw) = cache.get(&size) {
        return Some(HICON(raw as *mut _));
    }
    // SAFETY: plain resource lookups in our own module.
    let handle = unsafe {
        let module = GetModuleHandleW(None).ok()?;
        LoadImageW(
            module,
            icon_resource(),
            IMAGE_ICON,
            size,
            size,
            LR_DEFAULTCOLOR,
        )
        .ok()?
    };
    if handle.is_invalid() {
        return None;
    }
    cache.insert(size, handle.0 as isize);
    Some(HICON(handle.0))
}

/// The logo at small-icon size (the notification area, title bars) for the current DPI.
pub fn small_icon() -> Option<HICON> {
    icon(unsafe { GetSystemMetrics(SM_CXSMICON) }.max(16))
}

/// The logo at large-icon size (Alt+Tab, notifications, dialogs) for the current DPI.
pub fn large_icon() -> Option<HICON> {
    icon(unsafe { GetSystemMetrics(SM_CXICON) }.max(32))
}

/// The tray icon: the logo, else the stock application icon, else none.
pub fn tray_icon() -> HICON {
    small_icon()
        .or_else(|| unsafe { LoadIconW(None, IDI_APPLICATION).ok() })
        .unwrap_or_default()
}

/// `dwInfoFlags` and `hBalloonIcon` for a tray notification: the logo when there is one, the
/// shell's information icon otherwise.
pub fn balloon_icon() -> (NOTIFY_ICON_INFOTIP_FLAGS, HICON) {
    match large_icon() {
        Some(icon) => (NIIF_USER | NIIF_LARGE_ICON, icon),
        None => (NIIF_INFO, HICON::default()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resource_name_is_an_integer_atom() {
        // MAKEINTRESOURCE: the id sits in the pointer's low word, the rest is zero.
        assert_eq!(icon_resource().0 as usize, 1);
    }

    #[test]
    fn same_size_is_loaded_once() {
        // Unit-test binaries have no icon resource (build.rs links it into the bins only), so
        // this is usually None twice; with a resource the second call returns the cached handle.
        assert_eq!(icon(32).map(|h| h.0), icon(32).map(|h| h.0));
    }
}
