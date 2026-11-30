//! Overview background rasterization, reusing the decoration shadow renderer.
use crate::config::overview_config::OverviewConfig;
use crate::overlay::decor::paint::{draw_shadow, RRect, Rgba, Surface};
use crate::utils::Rect;

pub(super) fn backdrop_pixel(rgba: [u8; 4]) -> u32 {
    let [r, g, b, a] = rgba.map(u32::from);
    0xff00_0000 | ((r * a / 255) << 16) | ((g * a / 255) << 8) | (b * a / 255)
}

/// The host is opaque for DWM thumbnails. Workspace shadows are painted over
/// an already composited wallpaper or solid backdrop.
#[cfg(test)]
pub(super) fn background(
    bounds: Rect,
    workspaces: impl IntoIterator<Item = Rect>,
    style: OverviewConfig,
    zoom: f64,
    wallpaper: Option<&[u32]>,
) -> Vec<u32> {
    let mut pixels = Vec::new();
    background_into(&mut pixels, bounds, workspaces, style, zoom, wallpaper);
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
    wallpaper: Option<&[u32]>,
) {
    let len = bounds.size.w as usize * bounds.size.h as usize;
    pixels.clear();
    match wallpaper {
        Some(wallpaper) if wallpaper.len() == len => pixels.extend_from_slice(wallpaper),
        _ => pixels.resize(len, backdrop_pixel(style.backdrop_color)),
    }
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
                0.5,
                None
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
        let a = background(bounds, [tile], style, 0.5, None);
        style.workspace_shadow.spread = -8.0;
        style.workspace_shadow.softness = 0.0;
        let b = background(bounds, [tile], style, 0.5, None);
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
        let wallpaper: Vec<u32> = (0..120 * 90).map(|i| 0xff00_0000 | i * 977).collect();
        let short = vec![0xff11_2233; 10];
        let mut reused = Vec::new();
        // A larger and a dirtier buffer first: both must be overwritten completely.
        background_into(
            &mut reused,
            Rect::new(0, 0, 200, 200),
            [Rect::new(5, 5, 100, 100)],
            style,
            1.0,
            None,
        );
        reused.iter_mut().step_by(7).for_each(|p| *p = 0x1234_5678);
        for wall in [None, Some(&wallpaper[..]), Some(&short[..])] {
            for zoom in [0.25, 0.5, 1.0] {
                background_into(&mut reused, bounds, cards, style, zoom, wall);
                assert_eq!(
                    reused,
                    background(bounds, cards, style, zoom, wall),
                    "zoom {zoom}"
                );
            }
        }
        // The base under the shadows: the wallpaper when it fits the bounds, else the
        // backdrop colour (the rule of the one-shot construction this replaced).
        let mut off = style;
        off.workspace_shadow.off = true;
        background_into(&mut reused, bounds, cards, off, 0.5, Some(&wallpaper));
        assert_eq!(reused, wallpaper);
        background_into(&mut reused, bounds, cards, off, 0.5, Some(&short));
        assert_eq!(reused, vec![backdrop_pixel(off.backdrop_color); 120 * 90]);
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
            background_into(&mut reused, bounds, cards, style, 0.5, None);
            std::hint::black_box(&reused);
        }
        let new = start.elapsed().as_secs_f64() * 1e3 / runs as f64;
        println!(
            "overview background 1920x1080, 3 cards: new buffer {old:.2} ms, reused {new:.2} ms ({:.2}x)",
            old / new
        );
    }
}
