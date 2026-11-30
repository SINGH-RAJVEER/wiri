//! Request-local cursor compositing. The cursor handle belongs to the OS; the
//! temporary DIB/DC and GetIconInfo bitmaps are always released.
//!
//! `DrawIconEx` changes only the pixels under the cursor, and each from the pixel below
//! it (mask, colour and alpha blending are per pixel). So only a cursor-sized patch of the
//! frame goes through a DIB, rather than the whole output copied in and back out.
use super::Image;
use anyhow::{ensure, Result};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::*;

/// A rectangle of the frame, in its pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Patch {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

/// The part of a `width` by `height` frame the cursor can touch when its top-left pixel is
/// `(x, y)` and its bitmap is `size`. The cursor's own size is grown by itself on every
/// side so that a cursor drawn larger than its bitmap reports is still inside; an unknown
/// size covers the whole frame. None when the cursor is entirely outside.
fn cursor_patch(
    x: i32,
    y: i32,
    size: Option<(i32, i32)>,
    width: u32,
    height: u32,
) -> Option<Patch> {
    let (left, top, right, bottom) = match size {
        Some((w, h)) if w > 0 && h > 0 => (
            i64::from(x) - i64::from(w),
            i64::from(y) - i64::from(h),
            i64::from(x) + 2 * i64::from(w),
            i64::from(y) + 2 * i64::from(h),
        ),
        _ => (0, 0, i64::from(width), i64::from(height)),
    };
    let (left, top) = (left.max(0), top.max(0));
    let (right, bottom) = (right.min(i64::from(width)), bottom.min(i64::from(height)));
    (left < right && top < bottom).then(|| Patch {
        x: left as u32,
        y: top as u32,
        w: (right - left) as u32,
        h: (bottom - top) as u32,
    })
}

/// Copy `patch` of the frame into `out` (tightly packed rows) or, with `back`, the other way.
fn copy_patch(image: &mut Image, patch: Patch, out: &mut [u8], back: bool) {
    let stride = image.width as usize * 4;
    let row = patch.w as usize * 4;
    for i in 0..patch.h as usize {
        let at = (patch.y as usize + i) * stride + patch.x as usize * 4;
        let frame = &mut image.pixels[at..at + row];
        let local = &mut out[i * row..(i + 1) * row];
        if back {
            frame.copy_from_slice(local);
            // Screenshot frames are opaque; the cursor's blend must not change that.
            for pixel in frame.chunks_exact_mut(4) {
                pixel[3] = 255;
            }
        } else {
            local.copy_from_slice(frame);
        }
    }
}

/// The size a cursor is drawn at with `DrawIconEx(.., 0, 0, .., DI_NORMAL)`: its colour
/// bitmap, or for a monochrome cursor its mask, which holds the AND and XOR halves.
unsafe fn bitmap_size(icon: &ICONINFO) -> Option<(i32, i32)> {
    let (bitmap, halves) = if !icon.hbmColor.is_invalid() {
        (icon.hbmColor, 1)
    } else if !icon.hbmMask.is_invalid() {
        (icon.hbmMask, 2)
    } else {
        return None;
    };
    let mut info = BITMAP::default();
    let read = GetObjectW(
        HGDIOBJ(bitmap.0),
        std::mem::size_of::<BITMAP>() as i32,
        Some((&mut info as *mut BITMAP).cast()),
    );
    (read != 0).then_some((info.bmWidth, info.bmHeight / halves))
}

pub fn draw(image: &mut Image, bounds: RECT, receiving_window: Option<HWND>) -> Result<()> {
    unsafe {
        let mut cursor = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        GetCursorInfo(&mut cursor)?;
        if cursor.flags != CURSOR_SHOWING {
            return Ok(());
        }
        if let Some(hwnd) = receiving_window {
            // niri only draws a window's pointer while that window receives it.
            let receiver = GetAncestor(WindowFromPoint(cursor.ptScreenPos), GA_ROOT);
            if receiver != GetAncestor(hwnd, GA_ROOT) {
                return Ok(());
            }
        }
        let mut icon = ICONINFO::default();
        GetIconInfo(cursor.hCursor, &mut icon)?;
        let x = cursor.ptScreenPos.x - bounds.left - icon.xHotspot as i32;
        let y = cursor.ptScreenPos.y - bounds.top - icon.yHotspot as i32;
        let size = bitmap_size(&icon);
        if !icon.hbmMask.is_invalid() {
            let _ = DeleteObject(icon.hbmMask);
        }
        if !icon.hbmColor.is_invalid() {
            let _ = DeleteObject(icon.hbmColor);
        }
        let Some(patch) = cursor_patch(x, y, size, image.width, image.height) else {
            // Nothing of the cursor is on this frame.
            return Ok(());
        };
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: patch.w as i32,
                biHeight: -(patch.h as i32),
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let dc = CreateCompatibleDC(None);
        ensure!(!dc.is_invalid(), "cannot allocate cursor DC");
        let mut data = std::ptr::null_mut();
        let bitmap = match CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut data, None, 0) {
            Ok(bitmap) => bitmap,
            Err(error) => {
                let _ = DeleteDC(dc);
                return Err(error.into());
            }
        };
        let previous = SelectObject(dc, bitmap);
        let len = patch.w as usize * patch.h as usize * 4;
        let pixels = std::slice::from_raw_parts_mut(data.cast::<u8>(), len);
        copy_patch(image, patch, pixels, false);
        let result = DrawIconEx(
            dc,
            x - patch.x as i32,
            y - patch.y as i32,
            cursor.hCursor,
            0,
            0,
            0,
            None,
            DI_NORMAL,
        );
        let _ = GdiFlush();
        if result.is_ok() {
            copy_patch(image, patch, pixels, true);
        }
        SelectObject(dc, previous);
        let _ = DeleteObject(bitmap);
        let _ = DeleteDC(dc);
        result?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_patch_is_the_cursor_grown_by_itself_and_clipped_to_the_frame() {
        assert_eq!(
            cursor_patch(100, 50, Some((32, 32)), 1920, 1080),
            Some(Patch {
                x: 68,
                y: 18,
                w: 96,
                h: 96
            })
        );
        // At the top-left corner, with a negative hotspot offset.
        assert_eq!(
            cursor_patch(-5, -10, Some((32, 48)), 1920, 1080),
            Some(Patch {
                x: 0,
                y: 0,
                w: 59,
                h: 86
            })
        );
        // At the bottom-right corner.
        assert_eq!(
            cursor_patch(1910, 1075, Some((32, 32)), 1920, 1080),
            Some(Patch {
                x: 1878,
                y: 1043,
                w: 42,
                h: 37
            })
        );
        // Far outside the frame: nothing to draw.
        assert_eq!(cursor_patch(5000, 10, Some((32, 32)), 1920, 1080), None);
        assert_eq!(cursor_patch(10, -500, Some((32, 32)), 1920, 1080), None);
        // An unknown size falls back to the whole frame.
        let whole = Some(Patch {
            x: 0,
            y: 0,
            w: 1920,
            h: 1080,
        });
        assert_eq!(cursor_patch(100, 50, None, 1920, 1080), whole);
        assert_eq!(cursor_patch(100, 50, Some((0, 32)), 1920, 1080), whole);
    }

    #[test]
    fn a_patch_round_trips_and_only_its_pixels_change() {
        let mut image = Image {
            width: 5,
            height: 4,
            pixels: (0..80u8)
                .map(|b| if b % 4 == 3 { 255 } else { b })
                .collect(),
        };
        let original = image.pixels.clone();
        let patch = Patch {
            x: 1,
            y: 1,
            w: 3,
            h: 2,
        };
        let mut local = vec![0u8; 24];
        copy_patch(&mut image, patch, &mut local, false);
        assert_eq!(&local[..12], &original[24..36]);
        assert_eq!(&local[12..], &original[44..56]);
        // A drawn cursor changes the patch, translucent pixels included.
        local.iter_mut().for_each(|b| *b = 7);
        copy_patch(&mut image, patch, &mut local, true);
        for (i, (&now, &was)) in image.pixels.iter().zip(&original).enumerate() {
            let (px, py) = ((i / 4) % 5, (i / 4) / 5);
            let inside = (1..4).contains(&px) && (1..3).contains(&py);
            let expected = match (inside, i % 4 == 3) {
                (false, _) => was,
                (true, true) => 255,
                (true, false) => 7,
            };
            assert_eq!(now, expected, "byte {i}");
        }
    }
}
