//! Overview background rasterization, reusing the decoration shadow renderer.
use crate::config::overview_config::OverviewConfig;
use crate::layout::overview_geometry::intersect;
use crate::overlay::decor::paint::{draw_shadow, RRect, Rgba, Surface};
use crate::utils::Rect;

pub(super) fn backdrop_pixel(rgba: [u8; 4]) -> u32 {
    let [r, g, b, a] = rgba.map(u32::from);
    0xff00_0000 | ((r * a / 255) << 16) | ((g * a / 255) << 8) | (b * a / 255)
}

/// Scale the full wallpaper to the workspace, then clip it to the monitor.
pub(super) fn workspace_wallpaper(
    pixels: &mut [u32],
    wallpaper: &[u32],
    bounds: Rect,
    workspace: Rect,
    opacity: u8,
) {
    // Both buffers cover `bounds`; a wallpaper decoded for other bounds is skipped.
    let len = bounds.size.w as usize * bounds.size.h as usize;
    if wallpaper.len() != len || pixels.len() != len {
        return;
    }
    let Some(visible) = intersect(bounds, workspace) else {
        return;
    };
    let stride = bounds.size.w as usize;
    let left = (visible.loc.x - bounds.loc.x) as usize;
    let top = (visible.loc.y - bounds.loc.y) as usize;
    let source_left = (visible.loc.x - workspace.loc.x) as usize;
    let source_top = (visible.loc.y - workspace.loc.y) as usize;
    let width = visible.size.w as usize;
    for y in 0..visible.size.h as usize {
        let source_y = (source_top + y) * bounds.size.h as usize / workspace.size.h as usize;
        let dst = (top + y) * stride + left;
        let source = &wallpaper[source_y * stride..][..stride];
        for (x, pixel) in pixels[dst..][..width].iter_mut().enumerate() {
            let source_x = (source_left + x) * stride / workspace.size.w as usize;
            let color = source[source_x];
            *pixel = if opacity == 255 {
                color
            } else {
                0xff00_0000 | super::blend_colorref(color, *pixel, opacity)
            };
        }
    }
}

/// The host is opaque for DWM thumbnails. Workspace shadows are painted over
/// the solid overview backdrop.
#[cfg(test)]
pub(super) fn background(
    bounds: Rect,
    workspaces: impl IntoIterator<Item = Rect>,
    style: OverviewConfig,
    zoom: f64,
) -> Vec<u32> {
    let mut pixels = Vec::new();
    background_into(&mut pixels, bounds, workspaces, style, zoom);
    pixels
}

/// [`background`] into `pixels`, which keeps its allocation. The zoom animation and every
/// workspace move redraw the background; a monitor-sized buffer allocated each time is
/// fresh, page-faulting memory on every frame (8 MB at 1080p, 33 MB at 4K).
pub(super) fn background_into(
    pixels: &mut Vec<u32>,
    bounds: Rect,
    workspaces: impl IntoIterator<Item = Rect>,
    style: OverviewConfig,
    zoom: f64,
) {
    let len = bounds.size.w as usize * bounds.size.h as usize;
    pixels.clear();
    pixels.resize(len, backdrop_pixel(style.backdrop_color));
    let shadow = style.workspace_shadow;
    if shadow.off || shadow.color[3] == 0 {
        return;
    }
    let mut surface = Surface::new(bounds.size.w as i32, bounds.size.h as i32, pixels);
    let scale = zoom.clamp(0.0, 1.0) as f32;
    for rect in workspaces {
        // Skip workspaces whose entire shadow is outside the viewport.
        let tile = RRect::of(rect, (bounds.loc.x, bounds.loc.y), 0.0);
        let shape = tile.outset(shadow.spread as f32 * scale).moved(
            shadow.offset_x as f32 * scale,
            shadow.offset_y as f32 * scale,
        );
        draw_shadow(
            &mut surface,
            &shape,
            &tile,
            shadow.softness as f32 * scale,
            Rgba::from_array(shadow.color),
            false,
        );
    }
}

#[cfg(target_os = "windows")]
pub(super) unsafe fn paint(dc: windows::Win32::Graphics::Gdi::HDC, bounds: Rect, pixels: &[u32]) {
    use windows::Win32::Graphics::Gdi::*;
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: bounds.size.w as i32,
            biHeight: -(bounds.size.h as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let _ = SetDIBitsToDevice(
        dc,
        0,
        0,
        bounds.size.w,
        bounds.size.h,
        0,
        0,
        0,
        bounds.size.h,
        pixels.as_ptr().cast(),
        &info,
        DIB_RGB_COLORS,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn backdrop_and_shadow_off_have_exact_pixels() {
        let mut style = OverviewConfig {
            backdrop_color: [20, 40, 60, 255],
            ..Default::default()
        };
        style.workspace_shadow.off = true;
        assert_eq!(
            background(
                Rect::new(-10, -20, 40, 40),
                [Rect::new(0, 0, 10, 10)],
                style,
                0.5
            ),
            vec![0xff14_283c; 1600]
        );
    }
    #[test]
    fn shadow_offset_softness_spread_and_alpha_affect_pixels() {
        let bounds = Rect::new(-40, 0, 100, 100);
        let tile = Rect::new(-10, 30, 40, 40);
        let mut style = OverviewConfig {
            backdrop_color: [255; 4],
            ..Default::default()
        };
        style.workspace_shadow.color = [0, 0, 0, 255];
        style.workspace_shadow.offset_y = 8.0;
        let a = background(bounds, [tile], style, 0.5);
        style.workspace_shadow.spread = -8.0;
        style.workspace_shadow.softness = 0.0;
        let b = background(bounds, [tile], style, 0.5);
        assert_ne!(a, b);
        assert!(a.iter().any(|p| *p != 0xffff_ffff));
        assert!(
            b.iter().all(|p| *p == 0xffff_ffff),
            "contracted zero-softness shadow is behind the opaque workspace"
        );
    }

    #[test]
    fn a_reused_buffer_is_redrawn_exactly_like_a_new_one() {
        let bounds = Rect::new(-40, 0, 120, 90);
        let style = OverviewConfig::default();
        let cards = [Rect::new(-20, 10, 50, 30), Rect::new(40, 50, 30, 30)];
        let mut reused = Vec::new();
        // A larger and a dirtier buffer first: both must be overwritten completely.
        background_into(
            &mut reused,
            Rect::new(0, 0, 200, 200),
            [Rect::new(5, 5, 100, 100)],
            style,
            1.0,
        );
        reused.iter_mut().step_by(7).for_each(|p| *p = 0x1234_5678);
        for zoom in [0.25, 0.5, 1.0] {
            background_into(&mut reused, bounds, cards, style, zoom);
            assert_eq!(
                reused,
                background(bounds, cards, style, zoom),
                "zoom {zoom}"
            );
        }
    }

    #[test]
    fn wallpaper_fills_each_workspace_and_keeps_its_scale_when_clipped() {
        let bounds = Rect::new(-4, -4, 4, 4);
        let wallpaper = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        let mut pixels = [0; 16];
        workspace_wallpaper(
            &mut pixels,
            &wallpaper,
            bounds,
            Rect::new(-4, -5, 2, 2),
            255,
        );
        workspace_wallpaper(
            &mut pixels,
            &wallpaper,
            bounds,
            Rect::new(-3, -2, 2, 2),
            255,
        );
        assert_eq!(pixels, [9, 11, 0, 0, 0, 0, 0, 0, 0, 1, 3, 0, 0, 9, 11, 0]);
    }

    /// `cargo test --release --lib overview_appearance -- --ignored --nocapture`
    #[test]
    #[ignore = "timing report, not a check"]
    fn bench_overview_background_frame() {
        use crate::overlay::decor::paint::tests::reference;
        use std::time::Instant;
        // The default style on a 1920x1080 output at the default zoom of 0.5: three
        // visible workspace cards, as the open animation and workspace moves redraw them.
        let bounds = Rect::new(0, 0, 1920, 1080);
        let cards = [
            Rect::new(480, -270, 960, 540),
            Rect::new(480, 300, 960, 540),
            Rect::new(480, 870, 960, 540),
        ];
        let style = OverviewConfig::default();
        let runs = 20;
        // Before: a new buffer per frame and the collected-then-applied shadow.
        let start = Instant::now();
        for _ in 0..runs {
            let [r, g, b, a] = style.backdrop_color.map(u32::from);
            let base = 0xff00_0000 | ((r * a / 255) << 16) | ((g * a / 255) << 8) | (b * a / 255);
            let mut pixels = vec![base; 1920 * 1080];
            let mut surface = Surface::new(1920, 1080, &mut pixels);
            let shadow = style.workspace_shadow;
            for rect in cards {
                let tile = RRect::of(rect, (0, 0), 0.0);
                let shape = tile
                    .outset(shadow.spread as f32 * 0.5)
                    .moved(0.0, shadow.offset_y as f32 * 0.5);
                reference::draw_shadow(
                    &mut surface,
                    &shape,
                    &tile,
                    shadow.softness as f32 * 0.5,
                    Rgba::from_array(shadow.color),
                    false,
                );
            }
            std::hint::black_box(&pixels);
        }
        let old = start.elapsed().as_secs_f64() * 1e3 / runs as f64;
        let mut reused = Vec::new();
        let start = Instant::now();
        for _ in 0..runs {
            background_into(&mut reused, bounds, cards, style, 0.5);
            std::hint::black_box(&reused);
        }
        let new = start.elapsed().as_secs_f64() * 1e3 / runs as f64;
        println!(
            "overview background 1920x1080, 3 cards: new buffer {old:.2} ms, reused {new:.2} ms ({:.2}x)",
            old / new
        );
    }
}
