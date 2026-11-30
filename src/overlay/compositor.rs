//! Part-time compositor. The existing input pump owns the only HWND; the existing
//! animation driver supplies frames. No resident window, worker, timer or device.
mod snapshot;
mod win;

use crate::layout::animation::{Animation, AnimationKind};
use crate::utils::Rect;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

pub(crate) use snapshot::capture;
pub(crate) use snapshot::frame as source_frame;
pub use snapshot::Snapshot;
pub use win::{
    attach_message_thread, detach_message_thread, handle_message, preserve_cloak, ready,
};

static INPUT_EPOCH: AtomicU64 = AtomicU64::new(0);
/// [`Timeline`]s alive right now. Only a timeline reads the input epoch, so the mouse hook
/// asks this before scanning the buttons for a drag on every bare move.
static LIVE_TIMELINES: AtomicUsize = AtomicUsize::new(0);

/// Hooks only record activity: never wait for an application or acquire the engine lock.
pub fn input_activity() {
    INPUT_EPOCH.fetch_add(1, Ordering::Relaxed);
}
pub fn input_epoch() -> u64 {
    INPUT_EPOCH.load(Ordering::Relaxed)
}
/// Whether input could end an animation now. With no timeline alive an epoch bump is
/// observed by nobody: a timeline starts from the epoch current when it is made.
pub fn timelines_live() -> bool {
    LIVE_TIMELINES.load(Ordering::Acquire) != 0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Effect {
    Open = 1,
    Close = 2,
    Workspace = 3,
    Resize = 4,
}

pub struct Tile {
    pub source: isize,
    pub from: Rect,
    pub to: Rect,
    pub clip: Rect,
    /// Outgoing workspaces must remain hidden when the layer releases its cloak.
    pub outgoing: bool,
    pub snapshot: Option<Snapshot>,
}

pub struct Scene {
    pub id: u64,
    pub effect: Effect,
    pub tiles: Vec<Tile>,
    /// `depth { motion }`: windows sink back (smaller, dimmer) while a workspace slides.
    pub depth: bool,
}

pub fn start(scene: Scene) -> bool {
    win::start(scene)
}
pub fn frame(id: u64, progress: f64) {
    win::frame(id, progress);
}
pub fn finish(id: u64) {
    win::finish(id);
}

/// The same scalar timeline as movement, including springs, slowdown and instant axes.
pub struct Timeline {
    value: Animation,
    epoch: u64,
}
impl Timeline {
    pub fn new(kind: AnimationKind, slowdown: f64) -> Self {
        // Counted before the epoch is read: input the hook skipped as unobserved came
        // before this timeline began.
        LIVE_TIMELINES.fetch_add(1, Ordering::AcqRel);
        Self {
            value: Animation::with_kind(0.0, 1.0, kind, slowdown),
            epoch: input_epoch(),
        }
    }
    pub fn tick(&mut self, delta_ms: u32) -> f64 {
        self.value.tick(delta_ms)
    }
    pub fn finished(&self) -> bool {
        self.value.is_finished() || self.epoch != input_epoch()
    }
    pub fn interrupted(&self) -> bool {
        self.epoch != input_epoch()
    }
}
impl Drop for Timeline {
    fn drop(&mut self) {
        LIVE_TIMELINES.fetch_sub(1, Ordering::AcqRel);
    }
}

/// niri's default open scales 0.5 -> 1; close scales 1 -> 0.8. Workspace
/// coordinates may overshoot with springs; alpha must always stay representable.
pub(super) fn geometry(effect: Effect, from: Rect, to: Rect, p: f64) -> (Rect, u8) {
    let lerp = |a: f64, b: f64| a + (b - a) * p;
    let rect = Rect::new(
        lerp(from.loc.x as f64, to.loc.x as f64).round() as i32,
        lerp(from.loc.y as f64, to.loc.y as f64).round() as i32,
        lerp(from.size.w as f64, to.size.w as f64)
            .round()
            .clamp(1.0, 32768.0) as u32,
        lerp(from.size.h as f64, to.size.h as f64)
            .round()
            .clamp(1.0, 32768.0) as u32,
    );
    let scale = match effect {
        Effect::Open => 0.5 + p * 0.5,
        Effect::Close => 1.0 - p * 0.2,
        _ => 1.0,
    }
    .clamp(0.01, 4.0);
    let w = (rect.size.w as f64 * scale).round().max(1.0) as u32;
    let h = (rect.size.h as f64 * scale).round().max(1.0) as u32;
    let alpha = match effect {
        Effect::Open | Effect::Resize => p,
        Effect::Close => 1.0 - p,
        Effect::Workspace => 1.0,
    };
    (
        Rect::new(
            rect.loc
                .x
                .saturating_add((rect.size.w as i64 - w as i64) as i32 / 2),
            rect.loc
                .y
                .saturating_add((rect.size.h as i64 - h as i64) as i32 / 2),
            w,
            h,
        ),
        (alpha.clamp(0.0, 1.0) * 255.0).round() as u8,
    )
}

/// How far windows sink at the middle of a workspace slide with `depth { motion }`: the
/// share they shrink by (toward the monitor centre) and the share of opacity they lose.
const SINK_SCALE: f64 = 0.12;
const SINK_FADE: f64 = 0.28;

/// Depth while a workspace slides: the tile sinks back toward the centre of `clip` (its
/// monitor) and dims, deepest halfway through, and comes forward again as it lands.
/// Exactly flat at the start and the end.
pub(super) fn sink_back(dst: Rect, alpha: u8, clip: Rect, p: f64) -> (Rect, u8) {
    let depth = (std::f64::consts::PI * p.clamp(0.0, 1.0)).sin();
    if depth <= 0.0 {
        return (dst, alpha);
    }
    let s = 1.0 - SINK_SCALE * depth;
    let cx = clip.loc.x as f64 + clip.size.w as f64 / 2.0;
    let cy = clip.loc.y as f64 + clip.size.h as f64 / 2.0;
    let x = cx + (dst.loc.x as f64 - cx) * s;
    let y = cy + (dst.loc.y as f64 - cy) * s;
    let w = (dst.size.w as f64 * s).round().max(1.0) as u32;
    let h = (dst.size.h as f64 * s).round().max(1.0) as u32;
    let a = (alpha as f64 * (1.0 - SINK_FADE * depth))
        .round()
        .clamp(0.0, 255.0) as u8;
    (Rect::new(x.round() as i32, y.round() as i32, w, h), a)
}

/// Clip destination and crop source proportionally, rather than squashing at an output edge.
pub(super) fn crop(dst: Rect, clip: Rect, width: u32, height: u32) -> Option<(Rect, Rect)> {
    if dst.size.w == 0 || dst.size.h == 0 || width == 0 || height == 0 {
        return None;
    }
    let l = (dst.loc.x as i64).max(clip.loc.x as i64);
    let t = (dst.loc.y as i64).max(clip.loc.y as i64);
    let r = (dst.loc.x as i64 + dst.size.w as i64).min(clip.loc.x as i64 + clip.size.w as i64);
    let b = (dst.loc.y as i64 + dst.size.h as i64).min(clip.loc.y as i64 + clip.size.h as i64);
    if l >= r || t >= b {
        return None;
    }
    let x = |x: i64| ((x - dst.loc.x as i64) * width as i64 / dst.size.w as i64) as i32;
    let y = |y: i64| ((y - dst.loc.y as i64) * height as i64 / dst.size.h as i64) as i32;
    Some((
        Rect::new(l as i32, t as i32, (r - l) as u32, (b - t) as u32),
        Rect::new(
            x(l),
            y(t),
            (x(r) - x(l)).max(1) as u32,
            (y(b) - y(t)).max(1) as u32,
        ),
    ))
}

/// Draw `image`, scaled (nearest neighbour) into `dst` and clipped to `clip`, onto a
/// canvas `width` pixels wide that shows the screen rectangle `origin`, blending it at
/// `alpha` over what is there. Returns the screen rectangle that was written, so the
/// caller can clear just that for the next frame.
///
/// The arithmetic is the one the per-pixel loop always used; source columns are worked out
/// once per call rather than with a 64-bit division per pixel, and an opaque image is
/// copied (at `alpha` 255 the blend of every channel is the source byte itself).
pub(super) fn blit(
    pixels: &mut [u32],
    width: usize,
    image: &Snapshot,
    dst: Rect,
    clip: Rect,
    origin: Rect,
    alpha: u8,
) -> Option<Rect> {
    if alpha == 0 {
        return None;
    }
    let (visible, _) = crop(dst, clip, image.width, image.height)?;
    let (visible, _) = crop(visible, origin, visible.size.w, visible.size.h)?;
    let iw = image.width as usize;
    let columns: Vec<usize> = (0..visible.size.w)
        .map(|x| {
            ((visible.loc.x as i64 + x as i64 - dst.loc.x as i64) * image.width as i64
                / dst.size.w as i64) as usize
        })
        .collect();
    // Unscaled (or merely clipped) rows map to consecutive source columns.
    let consecutive = columns.windows(2).all(|pair| pair[1] == pair[0] + 1);
    let tx = (visible.loc.x - origin.loc.x) as usize;
    let w = columns.len();
    for y in 0..visible.size.h {
        let sy = ((visible.loc.y as i64 + y as i64 - dst.loc.y as i64) * image.height as i64
            / dst.size.h as i64) as usize;
        let ty = (visible.loc.y - origin.loc.y) as usize + y as usize;
        let row = &image.pixels[sy * iw..];
        let target = &mut pixels[ty * width + tx..ty * width + tx + w];
        if alpha == 255 {
            if consecutive {
                target.copy_from_slice(&row[columns[0]..columns[0] + w]);
            } else {
                for (t, &sx) in target.iter_mut().zip(&columns) {
                    *t = row[sx];
                }
            }
            continue;
        }
        let a = alpha as u32;
        for (t, &sx) in target.iter_mut().zip(&columns) {
            let src = row[sx];
            let blend = |shift: u32| {
                (((src >> shift) & 255) * a / 255) + (((*t >> shift) & 255) * (255 - a) / 255)
            };
            *t = (blend(24) << 24) | (blend(16) << 16) | (blend(8) << 8) | blend(0);
        }
    }
    Some(visible)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::animation::{Easing, Spring};

    /// The per-pixel loop the canvas used before `blit`: the oracle for exactness.
    fn reference_blit(
        pixels: &mut [u32],
        width: usize,
        image: &Snapshot,
        dst: Rect,
        clip: Rect,
        origin: Rect,
        alpha: u8,
    ) {
        if alpha == 0 {
            return;
        }
        let Some((visible, _)) = crop(dst, clip, image.width, image.height) else {
            return;
        };
        let Some((visible, _)) = crop(visible, origin, visible.size.w, visible.size.h) else {
            return;
        };
        for y in 0..visible.size.h {
            let sy = ((visible.loc.y as i64 + y as i64 - dst.loc.y as i64) * image.height as i64
                / dst.size.h as i64) as usize;
            let ty = (visible.loc.y - origin.loc.y) as usize + y as usize;
            for x in 0..visible.size.w {
                let sx = ((visible.loc.x as i64 + x as i64 - dst.loc.x as i64) * image.width as i64
                    / dst.size.w as i64) as usize;
                let tx = (visible.loc.x - origin.loc.x) as usize + x as usize;
                let src = image.pixels[sy * image.width as usize + sx];
                let target = &mut pixels[ty * width + tx];
                let blend = |shift: u32| {
                    (((src >> shift) & 255) * alpha as u32 / 255)
                        + (((*target >> shift) & 255) * (255 - alpha as u32) / 255)
                };
                *target = (blend(24) << 24) | (blend(16) << 16) | (blend(8) << 8) | blend(0);
            }
        }
    }

    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u32 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 33) as u32
        }
        fn range(&mut self, lo: i32, hi: i32) -> i32 {
            lo + (self.next() % (hi - lo + 1) as u32) as i32
        }
    }

    #[test]
    fn blit_matches_the_per_pixel_loop_and_reports_what_it_wrote() {
        let mut g = Lcg(5);
        for case in 0..3_000 {
            let origin = Rect::new(g.range(-60, 20), g.range(-60, 20), 97, 71);
            let (iw, ih) = (g.range(1, 40) as u32, g.range(1, 40) as u32);
            let image = Snapshot {
                width: iw,
                height: ih,
                pixels: (0..iw * ih).map(|_| g.next()).collect(),
            };
            // Half of the cases are unscaled, as a workspace slide is.
            let (dw, dh) = if g.range(0, 1) == 0 {
                (iw, ih)
            } else {
                (g.range(1, 90) as u32, g.range(1, 90) as u32)
            };
            let dst = Rect::new(g.range(-90, 120), g.range(-90, 120), dw, dh);
            let clip = Rect::new(
                g.range(-80, 60),
                g.range(-80, 60),
                g.range(0, 150) as u32,
                g.range(0, 150) as u32,
            );
            let alpha = [0, 1, 128, 254, 255, 255][g.range(0, 5) as usize];
            let backdrop: Vec<u32> = (0..97 * 71).map(|_| g.next()).collect();
            let mut expected = backdrop.clone();
            let mut actual = backdrop.clone();
            reference_blit(&mut expected, 97, &image, dst, clip, origin, alpha);
            let written = blit(&mut actual, 97, &image, dst, clip, origin, alpha);
            assert!(expected == actual, "case {case} differs");
            // Nothing outside the reported rectangle changed.
            for (i, (&before, &after)) in backdrop.iter().zip(&actual).enumerate() {
                if before != after {
                    let p = (
                        origin.loc.x + (i % 97) as i32,
                        origin.loc.y + (i / 97) as i32,
                    );
                    let r = written.expect("a change without a written rectangle");
                    assert!(
                        p.0 >= r.loc.x && p.0 < r.right() && p.1 >= r.loc.y && p.1 < r.bottom(),
                        "case {case}: {p:?} outside {r:?}"
                    );
                }
            }
        }
    }

    /// `cargo test --release --lib overlay::compositor::tests::bench_ -- --ignored --nocapture`
    #[test]
    #[ignore = "timing report, not a check"]
    fn bench_workspace_slide_frame() {
        use std::time::Instant;
        // One 1920x1080 output, two half-width windows sliding vertically at mid-way: the
        // canvas spans the output and the tiles together cover it, unscaled and opaque.
        let origin = Rect::new(0, 0, 1920, 1080);
        let (w, h) = (1920usize, 1080usize);
        let image = Snapshot {
            width: 960,
            height: 1080,
            pixels: vec![0xff20_4060; 960 * 1080],
        };
        let tiles = [
            Rect::new(0, -540, 960, 1080),
            Rect::new(960, -540, 960, 1080),
            Rect::new(0, 540, 960, 1080),
            Rect::new(960, 540, 960, 1080),
        ];
        let mut canvas = vec![0u32; w * h];
        let runs = 30;
        let start = Instant::now();
        for _ in 0..runs {
            canvas.fill(0);
            for t in tiles {
                reference_blit(&mut canvas, w, &image, t, origin, origin, 255);
            }
        }
        let old = start.elapsed().as_secs_f64() * 1e3 / runs as f64;
        let start = Instant::now();
        let mut drawn: Vec<Rect> = Vec::new();
        for _ in 0..runs {
            for r in drawn.drain(..) {
                for y in r.loc.y..r.bottom() {
                    let row = y as usize * w;
                    canvas[row + r.loc.x as usize..row + r.right() as usize].fill(0);
                }
            }
            for t in tiles {
                drawn.extend(blit(&mut canvas, w, &image, t, origin, origin, 255));
            }
        }
        let new = start.elapsed().as_secs_f64() * 1e3 / runs as f64;
        println!("workspace frame 1920x1080: full clear + per-pixel {old:.2} ms, dirty clear + blit {new:.2} ms ({:.1}x)", old / new);
        // An open/close fade of one 960x1080 window at half opacity and 0.75 scale.
        let dst = Rect::new(120, 135, 720, 810);
        let start = Instant::now();
        for _ in 0..runs {
            canvas.fill(0);
            reference_blit(&mut canvas, w, &image, dst, origin, origin, 128);
        }
        let old = start.elapsed().as_secs_f64() * 1e3 / runs as f64;
        let start = Instant::now();
        for _ in 0..runs {
            for r in drawn.drain(..) {
                for y in r.loc.y..r.bottom() {
                    let row = y as usize * w;
                    canvas[row + r.loc.x as usize..row + r.right() as usize].fill(0);
                }
            }
            drawn.extend(blit(&mut canvas, w, &image, dst, origin, origin, 128));
        }
        let new = start.elapsed().as_secs_f64() * 1e3 / runs as f64;
        println!("open fade 720x810 on 1920x1080: full clear + per-pixel {old:.2} ms, dirty clear + blit {new:.2} ms ({:.1}x)", old / new);
    }
    #[test]
    fn niri_open_and_close_are_centred_and_fade() {
        let r = Rect::new(-800, 20, 400, 600);
        assert_eq!(
            geometry(Effect::Open, r, r, 0.0),
            (Rect::new(-700, 170, 200, 300), 0)
        );
        assert_eq!(geometry(Effect::Open, r, r, 1.0), (r, 255));
        assert_eq!(
            geometry(Effect::Close, r, r, 1.0),
            (Rect::new(-760, 80, 320, 480), 0)
        );
        assert_eq!(geometry(Effect::Resize, r, r, 0.5).1, 128);
    }
    #[test]
    fn vertical_slide_keeps_size_and_crop_does_not_squash() {
        let a = Rect::new(-1000, 600, 400, 600);
        let b = Rect::new(-1000, 0, 400, 600);
        let mid = geometry(Effect::Workspace, a, b, 0.5).0;
        assert_eq!(mid, Rect::new(-1000, 300, 400, 600));
        assert_eq!(
            crop(mid, Rect::new(-1366, 0, 1366, 728), 400, 600),
            Some((Rect::new(-1000, 300, 400, 428), Rect::new(0, 0, 400, 428)))
        );
        assert!(crop(a, Rect::new(0, 0, 1, 1), 400, 600).is_none());
        assert!(crop(a, b, 0, 600).is_none());
    }
    #[test]
    fn a_sliding_workspace_sinks_back_halfway_and_lands_flat() {
        let clip = Rect::new(0, 0, 1366, 768);
        let tile = Rect::new(100, 300, 400, 600);
        assert_eq!(sink_back(tile, 255, clip, 0.0), (tile, 255));
        assert_eq!(sink_back(tile, 255, clip, 1.0).1, 255);
        assert_eq!(sink_back(tile, 255, clip, 1.0).0, tile);
        let (mid, alpha) = sink_back(tile, 255, clip, 0.5);
        assert_eq!(mid.size.w, (400.0 * (1.0 - SINK_SCALE)).round() as u32);
        assert_eq!(alpha, (255.0 * (1.0 - SINK_FADE)).round() as u8);
        // Toward the monitor centre (683, 384): left of centre moves right.
        assert!(mid.loc.x > tile.loc.x && mid.loc.y > tile.loc.y);
        // A quarter of the way it has sunk less than halfway.
        let (quarter, qa) = sink_back(tile, 255, clip, 0.25);
        assert!(quarter.size.w > mid.size.w && qa > alpha);
        // Overshooting springs stay valid.
        assert_eq!(sink_back(tile, 255, clip, 1.2), (tile, 255));
    }

    #[test]
    fn compositor_uses_configured_timeline_and_stops() {
        let kind = AnimationKind::Easing {
            duration_ms: 150,
            curve: Easing::Linear,
        };
        let mut a = Timeline::new(kind, 10.0);
        assert_eq!(a.tick(750), 0.5);
        assert!(!a.finished());
        assert_eq!(a.tick(750), 1.0);
        assert!(a.finished());
        assert!(Timeline::new(AnimationKind::Off, 1.0).finished());
        let mut spring = Timeline::new(AnimationKind::Spring(Spring::default()), 1.0);
        spring.tick(60_000);
        assert!(spring.finished());
    }
    #[test]
    fn a_living_timeline_keeps_pointer_input_observed() {
        // Other tests make timelines in parallel, so only the held one can be asserted on.
        let held = Timeline::new(AnimationKind::Off, 1.0);
        assert!(timelines_live());
        // Dropping another timeline releases only its own count.
        drop(Timeline::new(AnimationKind::Off, 1.0));
        assert!(timelines_live());
        input_activity();
        assert!(held.interrupted() && held.finished());
    }
    #[test]
    fn overshoot_cannot_produce_invalid_alpha_or_size() {
        let r = Rect::new(0, 0, 100, 100);
        assert_eq!(geometry(Effect::Open, r, r, 1.1).1, 255);
        assert_eq!(geometry(Effect::Close, r, r, 1.1).1, 0);
        assert!(
            geometry(Effect::Resize, r, Rect::new(0, 0, 1, 1), 2.0)
                .0
                .size
                .w
                > 0
        );
    }
}
