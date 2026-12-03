use super::{native_clip, BackendHandle, TilingEngine};
use crate::utils::{OutputId, Rect, WindowId};
use native_clip::ViewportMask;
use std::time::{Duration, Instant};

const PLACEMENT_TIMEOUT: Duration = Duration::from_millis(250);

#[derive(Clone, Copy)]
struct Submission {
    frame: Rect,
    since: Instant,
    purpose: MovePurpose,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MovePurpose {
    Scroll,
    Fallback,
    Overview,
}

#[derive(Clone, Copy)]
pub(super) struct SharedScrollPlacement {
    pub(super) output: OutputId,
    pending: Option<Submission>,
    stopped: bool,
}

impl SharedScrollPlacement {
    /// A frame was submitted and has not been confirmed yet.
    pub(super) fn is_pending(&self) -> bool {
        self.pending.is_some()
    }
}

pub(super) enum Placement {
    Standard,
    Submitted(Rect),
    Waiting,
}

pub(super) fn fallback_rect(rect: Rect, view: Rect, park_y: i32, focused: bool) -> Rect {
    let visible_width = (rect.right().min(view.right()) - rect.loc.x.max(view.loc.x)).max(0);
    if !rect.intersects(view) || (!focused && visible_width < rect.size.w as i32 / 2) {
        return Rect::new(view.loc.x, park_y, rect.size.w, rect.size.h);
    }
    // An app which rejects clipping can still remain usable when selected.
    let last_x = view.right() - rect.size.w as i32;
    if last_x < view.loc.x || rect.size.h > view.size.h {
        return rect;
    }
    Rect::new(
        rect.loc.x.clamp(view.loc.x, last_x),
        rect.loc
            .y
            .clamp(view.loc.y, view.bottom() - rect.size.h as i32),
        rect.size.w,
        rect.size.h,
    )
}

/// Return the native-local pixels that remain on the owning output at every
/// supplied position. Empty is a valid mask, including at exact edge contact.
fn safe_mask(view: Rect, frames: &[Rect]) -> ViewportMask {
    let left = frames
        .iter()
        .map(|frame| (view.loc.x - frame.loc.x).max(0))
        .max();
    let top = frames
        .iter()
        .map(|frame| (view.loc.y - frame.loc.y).max(0))
        .max();
    let right = frames
        .iter()
        .map(|frame| (view.right() - frame.loc.x).min(frame.size.w as i32))
        .min();
    let bottom = frames
        .iter()
        .map(|frame| (view.bottom() - frame.loc.y).min(frame.size.h as i32))
        .min();
    match (left, top, right, bottom) {
        (Some(l), Some(t), Some(r), Some(b)) if l < r && t < b => {
            ViewportMask::Area(Rect::new(l, t, (r - l) as u32, (b - t) as u32))
        }
        _ => ViewportMask::Empty,
    }
}

impl TilingEngine {
    pub(super) fn pending_viewport_outputs(&self) -> impl Iterator<Item = OutputId> + '_ {
        let native_layout = !self.is_overview() || self.thumbnail_overview.is_none();
        self.shared_scroll.values().filter_map(move |placement| {
            (native_layout && placement.pending.is_some()).then_some(placement.output)
        })
    }

    pub(super) fn release_scroll_viewport(&mut self, window: WindowId) {
        if self.shared_scroll.remove(&window).is_some() {
            self.sync_native_clip(window);
        }
    }

    pub(super) fn release_scroll_output(&mut self, output: OutputId) {
        let windows: Vec<_> = self
            .shared_scroll
            .iter()
            .filter_map(|(&window, state)| (state.output == output).then_some(window))
            .collect();
        for window in windows {
            self.release_scroll_viewport(window);
        }
    }

    pub(super) fn scroll_focus_ready(&self, output: OutputId, window: WindowId) -> bool {
        if self
            .shared_scroll
            .get(&window)
            .is_some_and(|placement| placement.pending.is_some() || placement.stopped)
        {
            return false;
        }
        if self
            .animation
            .get_value(&crate::layout::AnimationTarget::ScrollX(output))
            .is_none()
        {
            return true;
        }
        let Some(monitor) = self.monitors.get(&output) else {
            return true;
        };
        native_clip::observe_frame(window)
            .or_else(|| self.applied_state.get(&window).map(|state| state.rect))
            .is_some_and(|frame| frame.intersects(monitor.bounds))
    }

    pub(super) fn place_shared_scroll_tile(
        &mut self,
        backend: &BackendHandle,
        output: OutputId,
        window: WindowId,
        view: Rect,
        visible_target: Rect,
        spills: bool,
    ) -> Placement {
        if self
            .shared_scroll
            .get(&window)
            .is_some_and(|state| state.output != output)
        {
            self.release_scroll_viewport(window);
        }
        let previous = self.shared_scroll.get(&window).copied();
        if previous.is_none() && (!spills || self.rejected_scroll_regions.contains(&window)) {
            return Placement::Standard;
        }
        let Some(observed) = native_clip::observe_frame(window) else {
            self.release_scroll_viewport(window);
            return Placement::Standard;
        };
        if let Some(state) = previous {
            if state.stopped {
                return Placement::Waiting;
            }
            if let Some(pending) = state.pending {
                if observed != pending.frame {
                    if pending.since.elapsed() < PLACEMENT_TIMEOUT {
                        return Placement::Waiting;
                    }
                    if pending.purpose != MovePurpose::Scroll {
                        let state = self.shared_scroll.get_mut(&window).unwrap();
                        state.pending = None;
                        state.stopped = true;
                    } else {
                        self.park_shared_window(backend, window, view, observed);
                    }
                    return Placement::Waiting;
                }
                self.shared_scroll.get_mut(&window).unwrap().pending = None;
                if pending.purpose != MovePurpose::Scroll {
                    if pending.purpose == MovePurpose::Fallback {
                        self.rejected_scroll_regions.insert(window);
                    }
                    self.release_scroll_viewport(window);
                    if let Some(applied) = self.applied_state.get_mut(&window) {
                        applied.rect = observed;
                    }
                    // Recompute the standard placement in this same pass. The
                    // camera may already have delivered its last sample.
                    return Placement::Standard;
                }
            }
        }

        let target = backend.scroll_window_frame(window.as_isize(), visible_target);
        if !spills && target == observed {
            if self.sync_rule_clip(window) {
                self.shared_scroll.remove(&window);
                return Placement::Submitted(visible_target);
            }
            self.retry_shared_window(
                backend,
                window,
                view,
                observed,
                previous.and_then(|state| state.pending),
            );
            return Placement::Waiting;
        }
        // When both positions can spill, shrink to their common local pixels
        // before posting the move. Expand only after observing it on this HWND.
        let protect_observed = previous.is_some() || observed.intersects(view);
        let mask = match (protect_observed, spills) {
            (true, true) => safe_mask(view, &[observed, target]),
            (true, false) => safe_mask(view, &[observed]),
            (false, _) => safe_mask(view, &[target]),
        };
        let corners = self.native_corner_request(window);
        let visible = corners
            .and_then(|_| Self::live_window_rect(window))
            .unwrap_or(observed);
        if !self
            .native_clips
            .sync_viewport(window, observed, visible, corners, mask)
        {
            if let Some(state) = previous {
                self.retry_shared_window(backend, window, view, observed, state.pending);
                return Placement::Waiting;
            }
            self.rejected_scroll_regions.insert(window);
            return Placement::Standard;
        }
        let pending = if observed == target {
            None
        } else if backend
            .submit_scroll_window_frame(window.as_isize(), target, observed.size != target.size)
            .is_ok()
        {
            if let Some(wake) = &self.animation_wake {
                wake.notify_one();
            }
            Some(Submission {
                frame: target,
                since: Instant::now(),
                purpose: MovePurpose::Scroll,
            })
        } else if let Some(state) = previous {
            self.retry_shared_window(backend, window, view, observed, state.pending);
            return Placement::Waiting;
        } else {
            self.sync_native_clip(window);
            self.rejected_scroll_regions.insert(window);
            return Placement::Standard;
        };
        self.shared_scroll.insert(
            window,
            SharedScrollPlacement {
                output,
                pending,
                stopped: false,
            },
        );
        Placement::Submitted(visible_target)
    }

    fn retry_shared_window(
        &mut self,
        backend: &BackendHandle,
        window: WindowId,
        view: Rect,
        observed: Rect,
        previous: Option<Submission>,
    ) {
        let since = previous.map_or_else(Instant::now, |pending| pending.since);
        if since.elapsed() >= PLACEMENT_TIMEOUT {
            self.park_shared_window(backend, window, view, observed);
        } else {
            self.shared_scroll.get_mut(&window).unwrap().pending = Some(Submission {
                frame: observed,
                since,
                purpose: MovePurpose::Scroll,
            });
            if let Some(wake) = &self.animation_wake {
                wake.notify_one();
            }
        }
    }

    fn park_shared_window(
        &mut self,
        backend: &BackendHandle,
        window: WindowId,
        view: Rect,
        observed: Rect,
    ) {
        // Retain the last conservative mask until the fallback has landed.
        let frame = Rect::new(
            view.loc.x,
            self.parking_y(),
            observed.size.w,
            observed.size.h,
        );
        let pending = backend
            .submit_scroll_window_frame(window.as_isize(), frame, false)
            .ok()
            .map(|_| Submission {
                frame,
                since: Instant::now(),
                purpose: MovePurpose::Fallback,
            });
        let state = self.shared_scroll.get_mut(&window).unwrap();
        state.pending = pending;
        state.stopped = pending.is_none();
    }

    pub(super) fn park_scroll_sources_for_overview(
        &mut self,
        output: OutputId,
        backend: &BackendHandle,
    ) {
        let park_y = self.parking_y();
        let Some(view) = self.monitors.get(&output).map(|monitor| monitor.bounds) else {
            return;
        };
        for (&window, state) in self
            .shared_scroll
            .iter_mut()
            .filter(|(_, state)| state.output == output)
        {
            let Some(observed) = native_clip::observe_frame(window) else {
                continue;
            };
            // Give this request a different origin from the current rectangle so
            // an older post cannot be mistaken for confirmation of the park.
            let mut x = view.loc.x;
            while x == observed.loc.x
                || state
                    .pending
                    .is_some_and(|pending| x == pending.frame.loc.x)
            {
                x += 1;
            }
            let frame = Rect::new(x, park_y, observed.size.w, observed.size.h);
            if backend
                .submit_scroll_window_frame(window.as_isize(), frame, false)
                .is_ok()
            {
                state.stopped = false;
                state.pending = Some(Submission {
                    frame,
                    since: Instant::now(),
                    purpose: MovePurpose::Overview,
                });
            }
        }
        if self.has_overview_scroll_sources() {
            if let Some(wake) = &self.animation_wake {
                wake.notify_one();
            }
        }
    }

    pub(super) fn has_overview_scroll_sources(&self) -> bool {
        self.shared_scroll.values().any(|state| {
            state
                .pending
                .is_some_and(|pending| pending.purpose == MovePurpose::Overview)
        })
    }

    pub(super) fn settle_overview_scroll_sources(&mut self) {
        let parking: Vec<_> = self
            .shared_scroll
            .iter()
            .filter_map(|(&window, state)| {
                state
                    .pending
                    .filter(|pending| pending.purpose == MovePurpose::Overview)
                    .map(|pending| (window, pending))
            })
            .collect();
        for (window, pending) in parking {
            if native_clip::observe_frame(window) == Some(pending.frame)
                && self.sync_rule_clip(window)
            {
                self.shared_scroll.remove(&window);
                if let Some(applied) = self.applied_state.get_mut(&window) {
                    applied.rect = pending.frame;
                }
            } else if pending.since.elapsed() >= PLACEMENT_TIMEOUT {
                // Keep the region if we cannot establish that the HWND is off
                // all displays. The next native layout can reconcile it.
                self.shared_scroll.get_mut(&window).unwrap().pending = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_edge_mask_is_safe_during_the_move_and_expands_after_observation() {
        let view = Rect::new(-1200, 40, 1200, 800);
        let outgoing = Rect::new(-80, 40, 400, 600);
        let incoming = Rect::new(-120, 40, 400, 600);
        assert_eq!(
            safe_mask(view, &[outgoing, incoming]),
            ViewportMask::Area(Rect::new(0, 0, 80, 600))
        );
        assert_eq!(
            safe_mask(view, &[incoming]),
            ViewportMask::Area(Rect::new(0, 0, 120, 600))
        );
        assert_eq!(
            safe_mask(view, &[Rect::new(0, 40, 400, 600)]),
            ViewportMask::Empty
        );
    }

    #[test]
    fn shared_edge_mask_crops_in_native_coordinates_at_negative_origins() {
        let view = Rect::new(-1200, -900, 1200, 800);
        let frame = Rect::new(-1280, -910, 400, 200);
        assert_eq!(
            safe_mask(view, &[frame]),
            ViewportMask::Area(Rect::new(80, 10, 320, 190))
        );
    }

    #[test]
    fn fallback_parks_a_sliver_and_keeps_a_focused_app_reachable() {
        let view = Rect::new(-1200, 0, 1200, 800);
        let sliver = Rect::new(-20, 20, 400, 500);
        assert_eq!(
            fallback_rect(sliver, view, 864, false),
            Rect::new(-1200, 864, 400, 500)
        );
        assert_eq!(
            fallback_rect(sliver, view, 864, true),
            Rect::new(-400, 20, 400, 500)
        );
    }
}
