//! The app launcher's data: the installed apps, launching one, their icons,
//! matching a query, and the launch history that breaks ties.
//!
//! - **Index** ([`enumerate`]): every item of the shell's `AppsFolder`
//!   (`FOLDERID_AppsFolder`, what Start's "All apps" lists: packaged apps and
//!   every Start-menu shortcut), through `SHGetKnownFolderItem` and
//!   `IShellItem::BindToHandler(BHID_EnumItems)`. Each entry keeps its
//!   display name and its parsing name (an AppUserModelID such as
//!   `Microsoft.WindowsCalculator_8wekyb3d8bbwe!App`, or a known-folder path
//!   such as `{6D809377-...}\notepad.exe`). Entries that are not apps
//!   (uninstallers, documents, web links) are left out ([`exclusion`]).
//! - **Launch** ([`launch`]): `shell:AppsFolder\<parsing name>` through
//!   `ShellExecuteExW`, which starts packaged and desktop apps alike.
//! - **Icons** ([`icon`]): `IShellItemImageFactory::GetImage` at a pixel
//!   size, as straight-alpha BGRA (what gpui's `RenderImage` holds).
//! - **Matching** ([`matching`]) and **history** ([`history`]): pure.
//!
//! Every Windows call here is synchronous and does COM work, so callers run
//! them on a short-lived thread of their own ([`enumerate`], [`launch`] and
//! [`icon`] initialise an apartment-threaded COM apartment, as the shell's
//! folder objects want, and leave it as they found it). Nothing here runs
//! unless the launcher asks: no thread, no watcher, no idle cost.

pub mod history;
pub mod matching;

use anyhow::Context as _;
use windows::core::{HSTRING, PWSTR};
use windows::Win32::Foundation::SIZE;
use windows::Win32::Graphics::Gdi::{
    DeleteObject, GetDC, GetDIBits, GetObjectW, ReleaseDC, BITMAP, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, DIB_RGB_COLORS, HBITMAP, HGDIOBJ,
};
use windows::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, IBindCtx, COINIT_APARTMENTTHREADED,
    COINIT_DISABLE_OLE1DDE,
};
use windows::Win32::UI::Shell::{
    BHID_EnumItems, FOLDERID_AppsFolder, IEnumShellItems, IShellItem, IShellItemImageFactory,
    SHCreateItemFromParsingName, SHGetKnownFolderItem, ShellExecuteExW, KF_FLAG_DEFAULT,
    SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, SIGDN, SIGDN_NORMALDISPLAY,
    SIGDN_PARENTRELATIVEPARSING, SIIGBF_ICONONLY, SIIGBF_RESIZETOFIT,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

/// One launchable app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct App {
    /// What Start shows ("Visual Studio Code").
    pub name: String,
    /// The `AppsFolder` parsing name: an AUMID or a known-folder path. What
    /// [`launch`] and [`icon`] take, and the history's key.
    pub id: String,
}

/// Why an `AppsFolder` entry is not offered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exclusion {
    /// An uninstaller ("Uninstall Foo", `unins000.exe`).
    Uninstaller,
    /// A document: help, readme, licence, release notes (`.chm`, `.txt`,
    /// `.pdf`, `.htm`, ...).
    Document,
    /// A web link (`.url`, `http:`).
    WebLink,
}

/// Extensions of documents Start-menu folders ship next to the app.
const DOCUMENT_EXTENSIONS: &[&str] = &[
    ".chm", ".txt", ".pdf", ".rtf", ".htm", ".html", ".md", ".doc", ".docx", ".hlp", ".xps",
];

/// Whether (and why) an entry is left out. `name` is the display name, `id`
/// the parsing name.
pub fn exclusion(name: &str, id: &str) -> Option<Exclusion> {
    let id_lower = id.to_ascii_lowercase();
    let name_lower = name.to_lowercase();
    if id_lower.starts_with("http:") || id_lower.starts_with("https:") || id_lower.ends_with(".url")
    {
        return Some(Exclusion::WebLink);
    }
    // `unins000.exe` (Inno Setup), `uninstall.exe`, `uninst.exe` (NSIS), and
    // names such as "Uninstall Foo".
    let file = id_lower.rsplit(['\\', '/']).next().unwrap_or(&id_lower);
    if file.starts_with("unins") || name_lower.starts_with("uninstall") {
        return Some(Exclusion::Uninstaller);
    }
    if DOCUMENT_EXTENSIONS
        .iter()
        .any(|ext| id_lower.ends_with(ext))
    {
        return Some(Exclusion::Document);
    }
    None
}

/// COM for the calling thread, apartment-threaded, undone on drop if this
/// call initialised it.
struct ComApartment(bool);

impl ComApartment {
    fn enter() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        // S_FALSE (already initialised) also needs its CoUninitialize;
        // RPC_E_CHANGED_MODE (another model) does not, and works anyway.
        ComApartment(hr.is_ok())
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn display_name(item: &IShellItem, kind: SIGDN) -> windows::core::Result<String> {
    unsafe {
        let p: PWSTR = item.GetDisplayName(kind)?;
        let text = p.to_string().unwrap_or_default();
        CoTaskMemFree(Some(p.0 as *const _));
        Ok(text)
    }
}

/// What [`enumerate`] found.
#[derive(Debug, Default)]
pub struct Enumeration {
    /// The apps, sorted by name (case-insensitive), without duplicates.
    pub apps: Vec<App>,
    /// The entries left out, with why: `(name, id, reason)`.
    pub excluded: Vec<(String, String, Exclusion)>,
}

/// Every app in `AppsFolder`. Synchronous; a few hundred COM calls (see the
/// module docs for the thread to run it on).
pub fn enumerate() -> anyhow::Result<Enumeration> {
    let _com = ComApartment::enter();
    let folder: IShellItem =
        unsafe { SHGetKnownFolderItem(&FOLDERID_AppsFolder, KF_FLAG_DEFAULT, None) }
            .context("SHGetKnownFolderItem(AppsFolder)")?;
    let items: IEnumShellItems =
        unsafe { folder.BindToHandler(None::<&IBindCtx>, &BHID_EnumItems) }
            .context("AppsFolder: BindToHandler(BHID_EnumItems)")?;

    let mut out = Enumeration::default();
    let mut batch: [Option<IShellItem>; 64] = std::array::from_fn(|_| None);
    loop {
        let mut fetched = 0u32;
        let hr = unsafe { items.Next(&mut batch, Some(&mut fetched)) };
        for slot in batch.iter_mut().take(fetched as usize) {
            let Some(item) = slot.take() else { continue };
            let (Ok(name), Ok(id)) = (
                display_name(&item, SIGDN_NORMALDISPLAY),
                display_name(&item, SIGDN_PARENTRELATIVEPARSING),
            ) else {
                continue;
            };
            if name.trim().is_empty() || id.is_empty() {
                continue;
            }
            match exclusion(&name, &id) {
                Some(reason) => out.excluded.push((name, id, reason)),
                None => out.apps.push(App { name, id }),
            }
        }
        // Fewer than asked (S_FALSE) or an error: the end.
        if hr.is_err() || (fetched as usize) < batch.len() {
            break;
        }
    }
    out.apps.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then(a.id.cmp(&b.id))
    });
    out.apps.dedup_by(|a, b| a.id.eq_ignore_ascii_case(&b.id));
    Ok(out)
}

/// The path `ShellExecuteExW` and `SHCreateItemFromParsingName` take for an
/// app's parsing name.
pub fn shell_path(id: &str) -> String {
    format!(r"shell:AppsFolder\{id}")
}

/// Start an app. Synchronous (returns once Windows took it on).
pub fn launch(id: &str) -> anyhow::Result<()> {
    let _com = ComApartment::enter();
    let file = HSTRING::from(shell_path(id));
    let verb = HSTRING::from("open");
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        // NOASYNC: the calling thread ends soon after; FLAG_NO_UI: an error is
        // ours to report, not a dialog.
        fMask: SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpVerb: windows::core::PCWSTR(verb.as_ptr()),
        lpFile: windows::core::PCWSTR(file.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info) }.with_context(|| format!("launching {id}"))
}

/// An icon: `width * height` pixels, BGRA, straight (not premultiplied)
/// alpha, top row first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Icon {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// An app's icon, `size` pixels square (or smaller, keeping its aspect).
pub fn icon(id: &str, size: u32) -> anyhow::Result<Icon> {
    let _com = ComApartment::enter();
    let factory: IShellItemImageFactory =
        unsafe { SHCreateItemFromParsingName(&HSTRING::from(shell_path(id)), None) }
            .with_context(|| format!("SHCreateItemFromParsingName({id})"))?;
    let side = size.clamp(8, 256) as i32;
    let bitmap = unsafe {
        factory.GetImage(
            SIZE { cx: side, cy: side },
            SIIGBF_ICONONLY | SIIGBF_RESIZETOFIT,
        )
    }
    .with_context(|| format!("GetImage({id})"))?;
    let pixels = bitmap_pixels(bitmap);
    unsafe {
        let _ = DeleteObject(HGDIOBJ(bitmap.0));
    }
    pixels
}

/// A 32-bit `HBITMAP`'s pixels as straight-alpha BGRA, top row first.
fn bitmap_pixels(bitmap: HBITMAP) -> anyhow::Result<Icon> {
    let mut bm = BITMAP::default();
    let got = unsafe {
        GetObjectW(
            HGDIOBJ(bitmap.0),
            std::mem::size_of::<BITMAP>() as i32,
            Some((&mut bm as *mut BITMAP).cast()),
        )
    };
    anyhow::ensure!(got != 0 && bm.bmWidth > 0 && bm.bmHeight != 0, "GetObjectW");
    let (width, height) = (bm.bmWidth as u32, bm.bmHeight.unsigned_abs());
    let mut info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            // Negative: top-down rows.
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bgra = vec![0u8; (width * height * 4) as usize];
    let lines = unsafe {
        let dc = GetDC(None);
        let lines = GetDIBits(
            dc,
            bitmap,
            0,
            height,
            Some(bgra.as_mut_ptr().cast()),
            &mut info,
            DIB_RGB_COLORS,
        );
        ReleaseDC(None, dc);
        lines
    };
    anyhow::ensure!(lines == height as i32, "GetDIBits");
    straighten_alpha(&mut bgra);
    Ok(Icon {
        width,
        height,
        bgra,
    })
}

/// The shell hands out premultiplied alpha; gpui wants it straight. A bitmap
/// whose alpha is 0 everywhere has none (an old-style icon) and is opaque.
pub fn straighten_alpha(bgra: &mut [u8]) {
    if bgra.as_chunks::<4>().0.iter().all(|p| p[3] == 0) {
        for p in bgra.as_chunks_mut::<4>().0.iter_mut() {
            p[3] = 255;
        }
        return;
    }
    for p in bgra.as_chunks_mut::<4>().0.iter_mut() {
        let a = p[3] as u32;
        if a != 0 && a != 255 {
            for c in &mut p[..3] {
                *c = ((*c as u32 * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusions() {
        let none = |name: &str, id: &str| assert_eq!(exclusion(name, id), None, "{name}");
        none(
            "Calculator",
            "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App",
        );
        none(
            "Visual Studio Code",
            r"{6D809377-6AF0-444B-8957-A3773F02200E}\Microsoft VS Code\Code.exe",
        );
        none(
            "Notepad",
            r"{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\notepad.exe",
        );
        none("Chrome", "Chrome");
        // "Uninstall" mid-name is an app (a hypothetical "Revo Uninstaller").
        none("Revo Uninstaller", r"C:\Program Files\Revo\Revo.exe");

        let is = |name: &str, id: &str, why| assert_eq!(exclusion(name, id), Some(why), "{name}");
        is(
            "Uninstall 7-Zip",
            r"{6D809377-6AF0-444B-8957-A3773F02200E}\7-Zip\Uninstall.exe",
            Exclusion::Uninstaller,
        );
        is(
            "Foo",
            r"{7C5A40EF-A0FB-4BFC-874A-C0F2E0B9FA8E}\Foo\unins000.exe",
            Exclusion::Uninstaller,
        );
        is(
            "7-Zip Help",
            r"{6D809377-6AF0-444B-8957-A3773F02200E}\7-Zip\7-zip.chm",
            Exclusion::Document,
        );
        is(
            "Readme",
            r"{7C5A40EF-A0FB-4BFC-874A-C0F2E0B9FA8E}\Foo\README.TXT",
            Exclusion::Document,
        );
        is("Website", "https://example.com/", Exclusion::WebLink);
        is(
            "Foo on the web",
            r"C:\ProgramData\Microsoft\Windows\Start Menu\Programs\Foo\Foo.url",
            Exclusion::WebLink,
        );
    }

    #[test]
    fn alpha_is_straightened() {
        // Half-transparent white, premultiplied: 128,128,128,128.
        let mut px = vec![128, 128, 128, 128, 0, 0, 0, 0, 10, 20, 30, 255];
        straighten_alpha(&mut px);
        assert_eq!(px, [255, 255, 255, 128, 0, 0, 0, 0, 10, 20, 30, 255]);
        // No alpha at all: opaque.
        let mut px = vec![1, 2, 3, 0, 4, 5, 6, 0];
        straighten_alpha(&mut px);
        assert_eq!(px, [1, 2, 3, 255, 4, 5, 6, 255]);
    }

    #[test]
    fn shell_paths() {
        assert_eq!(
            shell_path("Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"),
            r"shell:AppsFolder\Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"
        );
    }
}
