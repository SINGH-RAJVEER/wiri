//! Eager PNG + CF_DIB clipboard data. Windows owns successful HGLOBAL transfers after return.
use super::Image;
use anyhow::{ensure, Result};
use windows::core::w;
use windows::Win32::Foundation::{HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::*;
use windows::Win32::UI::WindowsAndMessaging::*;

/// The BITMAPINFOHEADER of the CF_DIB data; the pixels follow it directly.
fn dib_header(image: &Image) -> [u8; 40] {
    let mut header = [0u8; 40];
    header[..4].copy_from_slice(&40u32.to_le_bytes());
    header[4..8].copy_from_slice(&image.width.to_le_bytes());
    header[8..12].copy_from_slice(&(-(image.height as i32)).to_le_bytes());
    header[12..14].copy_from_slice(&1u16.to_le_bytes());
    header[14..16].copy_from_slice(&32u16.to_le_bytes());
    header[16..20].copy_from_slice(&0u32.to_le_bytes()); // BI_RGB
    header[20..24].copy_from_slice(&(image.pixels.len() as u32).to_le_bytes());
    // Resolution and palette fields stay zero.
    header
}

#[cfg(test)]
pub fn dib(image: &Image) -> Vec<u8> {
    [&dib_header(image)[..], &image.pixels].concat()
}

struct Clipboard(HWND);
impl Drop for Clipboard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
            let _ = DestroyWindow(self.0);
        }
    }
}
struct Memory(HGLOBAL);
impl Drop for Memory {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Foundation::GlobalFree(self.0);
        }
    }
}

/// Hand the concatenation of `parts` to the clipboard. The parts are written straight into
/// the clipboard's memory: a full-output DIB is not first assembled in another buffer.
unsafe fn put(format: u32, parts: &[&[u8]]) -> Result<()> {
    let len = parts.iter().map(|part| part.len()).sum();
    let memory = Memory(GlobalAlloc(GMEM_MOVEABLE, len)?);
    let ptr = GlobalLock(memory.0);
    ensure!(!ptr.is_null(), "GlobalLock for clipboard failed");
    let mut at = ptr.cast::<u8>();
    for part in parts {
        std::ptr::copy_nonoverlapping(part.as_ptr(), at, part.len());
        at = at.add(part.len());
    }
    let _ = GlobalUnlock(memory.0);
    SetClipboardData(format, HANDLE(memory.0 .0))?;
    std::mem::forget(memory); // ownership passed to the clipboard
    Ok(())
}

pub fn copy(image: &Image, png: &[u8]) -> Result<()> {
    unsafe {
        // A real owner is required after EmptyClipboard. This unshown stock-class window
        // exists for this call only, also when the tray is disabled. No message loop/thread.
        let owner = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            w!("STATIC"),
            w!("wiri screenshot clipboard"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            None,
            None,
        )?;
        if let Err(error) = OpenClipboard(owner) {
            let _ = DestroyWindow(owner);
            return Err(error.into());
        }
        let _clipboard = Clipboard(owner);
        EmptyClipboard()?;
        let png_format = RegisterClipboardFormatW(w!("PNG"));
        ensure!(png_format != 0, "RegisterClipboardFormat PNG failed");
        // CF_DIB: compatible with WinForms, Paint and older Win32 apps
        put(8, &[&dib_header(image), &image.pixels])?;
        put(png_format, &[png])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dib_is_top_down_opaque_bgra_without_bitmap_file_header() {
        let bytes = dib(&Image {
            width: 1,
            height: 2,
            pixels: vec![3, 2, 1, 255, 9, 8, 7, 255],
        });
        assert_eq!(bytes.len(), 48);
        assert_eq!(&bytes[..4], &40u32.to_le_bytes());
        assert_eq!(&bytes[8..12], &(-2i32).to_le_bytes());
        assert_eq!(&bytes[40..], &[3, 2, 1, 255, 9, 8, 7, 255]);
    }

    #[test]
    fn the_header_is_the_one_the_assembled_buffer_had() {
        let image = Image {
            width: 3,
            height: 2,
            pixels: vec![9; 24],
        };
        // The former one-buffer construction, field by field.
        let mut old = Vec::new();
        old.extend_from_slice(&40u32.to_le_bytes());
        old.extend_from_slice(&3u32.to_le_bytes());
        old.extend_from_slice(&(-2i32).to_le_bytes());
        old.extend_from_slice(&1u16.to_le_bytes());
        old.extend_from_slice(&32u16.to_le_bytes());
        old.extend_from_slice(&0u32.to_le_bytes());
        old.extend_from_slice(&24u32.to_le_bytes());
        old.extend_from_slice(&[0; 16]);
        assert_eq!(&dib_header(&image)[..], &old[..]);
        old.extend_from_slice(&image.pixels);
        assert_eq!(dib(&image), old);
    }
}
