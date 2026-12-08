//! Live overview sources: keep every previewed window producing frames.
//!
//! A DWM thumbnail mirrors whatever its source last drew, so the overview is only
//! live while the applications behind it keep rendering. Measured on Windows 11
//! (`scripts/probes/live-preview-probe.ps1`): Chromium stops animating a window
//! parked below the monitors (0 fps, before and during the overview), an `SW_HIDE`n
//! window renders nothing, while a window under the opaque overview host, or one
//! that is shell-cloaked on screen, keeps rendering at full rate.
//!
//! So while the overview is open, a previewed window that is not already live on its
//! monitor (parked off screen, hidden on an inactive workspace, or clipped at a monitor
//! edge) is *staged*: held cloaked ([`crate::backend::overview_hold`]), shown, unclipped
//! and moved onto its monitor at its own size, under the host. Cloaked, it covers
//! nothing, so staged windows never make each other look occluded. Windows already on
//! screen are left exactly where they are: a borderless-fullscreen game is never moved.
//!
//! Nothing is undone by hand. Staging writes the staged geometry into `applied_state`,
//! so the ordinary exit layout moves each window back where it belongs and hides what
//! it hides; each hold is then released once its window has landed (or after
//! [`RELEASE_TIMEOUT`]), so nothing shows for a frame in its staging place. A window
//! the exit layout hides with `SW_HIDE` is uncloaked just before, under the opaque
//! host: the shell cannot uncloak (or cloak) a hidden window, which is also why a
//! hidden window is only staged once the overview's show has landed.

use super::{native_clip, AppliedState, BackendHandle, TilingEngine};
use crate::backend::{cloak, overview_hold};
use crate::utils::{OutputId, Rect, WindowId};
use std::collections::HashSet;
use std::time::{Duration, Instant};

/// How long a released window may take to land before its cloak is dropped anyway.
const RELEASE_TIMEOUT: Duration = Duration::from_millis(400);

#[derive(Default)]
pub(super) struct OverviewStage {
    /// Windows held cloaked for the overview.
    held: HashSet<WindowId>,
    /// Windows this overview has already looked at. The publish runs every camera
    /// frame; the native state behind a thumbnail does not change while it is open.
    checked: HashSet<WindowId>,
    /// Windows found `SW_HIDE`n, staged once the overview's show has landed: the shell
    /// only has a view to cloak for a shown window.
    revealed: HashSet<WindowId>,
    /// Set when the overview has closed: the holds are being released.
    releasing: Option<Instant>,
}

/// Where a staged window goes: the same size, moved the least distance that puts it
/// inside `bounds` (at the top-left edge for a window larger than the monitor).
pub(super) fn onto_monitor(frame: Rect, bounds: Rect) -> Rect {
    let axis = |pos: i32, len: u32, start: i32, end: i32| {
        let last = end - len as i32;
        if last < start {
            start
        } else {
            pos.clamp(start, last)
        }
    };
    Rect::new(
        axis(frame.loc.x, frame.size.w, bounds.loc.x, bounds.right()),
        axis(frame.loc.y, frame.size.h, bounds.loc.y, bounds.bottom()),
        frame.size.w,
        frame.size.h,
    )
}

/// What a held window waits for before its cloak may go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Release {
    /// Still on its way: keep the cloak.
    Wait,
    /// Landed and shown: drop the cloak.
    Uncloak,
    /// Hidden by `hide-method "cloak"`: the cloak becomes the hide.
    Handover,
}

/// Decide one held window. `shown_where_wanted` is whether a window the layout shows
/// stands at its layout rectangle; `natively_hidden` whether a hidden one is `SW_HIDE`n.
pub(super) fn release_decision(
    wanted: bool,
    shown_where_wanted: bool,
    natively_hidden: bool,
    hide_by_cloak: bool,
    timed_out: bool,
) -> Release {
    match wanted {
        true if shown_where_wanted || timed_out => Release::Uncloak,
        false if hide_by_cloak => Release::Handover,
        false if natively_hidden || timed_out => Release::Uncloak,
        _ => Release::Wait,
    }
}

fn near(a: Rect, b: Rect) -> bool {
    a.loc.x.abs_diff(b.loc.x) <= 2
        && a.loc.y.abs_diff(b.loc.y) <= 2
        && a.size.w.abs_diff(b.size.w) <= 2
        && a.size.h.abs_diff(b.size.h) <= 2
}

impl TilingEngine {
    /// Make `wid` a live thumbnail source on `output` (see the module docs). False
    /// when it cannot be staged (cloaking unavailable or refused): the caller then
    /// falls back to showing it where it is.
    pub(super) fn stage_overview_source(
        &mut self,
        output: OutputId,
        wid: WindowId,
        backend: &BackendHandle,
    ) -> bool {
        if self.overview_stage.held.contains(&wid) {
            return true;
        }
        if self.overview_stage.checked.contains(&wid) {
            return false;
        }
        let Some(bounds) = self.monitors.get(&output).map(|m| m.bounds) else {
            return false;
        };
        let hwnd = wid.as_isize();
        if !backend.is_window_shown(hwnd) {
            // Hidden on an inactive workspace: the caller shows it under the overview
            // host, and a later frame stages it once the shell knows the window.
            self.overview_stage.revealed.insert(wid);
            return false;
        }
        self.overview_stage.checked.insert(wid);
        let revealed = self.overview_stage.revealed.remove(&wid);
        let native = native_clip::observe_frame(wid);
        let visible = self.applied_state.get(&wid).is_some_and(|s| s.visible);
        let clipped = self.shared_scroll.contains_key(&wid);
        // A revealed window stands wherever its workspace left it, possibly under the
        // live windows: stage it like any other.
        let live = !revealed
            && visible
            && !cloak::is_cloaked(hwnd)
            && native.is_some_and(|frame| frame.intersects(bounds));
        if live && !clipped {
            return true;
        }
        if !overview_hold::hold(hwnd) {
            if revealed {
                // The shell may learn of a just-shown window a little later: try again.
                self.overview_stage.checked.remove(&wid);
                self.overview_stage.revealed.insert(wid);
            }
            return false;
        }
        self.overview_stage.held.insert(wid);
        if clipped {
            // Cloaked first, so the whole window may show in the thumbnail without
            // spilling onto the neighbouring monitor.
            self.release_scroll_viewport(wid);
        }
        if let Some(native) = native {
            let target = onto_monitor(native, bounds);
            if target != native
                && backend
                    .submit_scroll_window_frame(hwnd, target, false)
                    .is_ok()
            {
                // The exit layout diffs against this and moves the window back.
                let (dx, dy) = (target.loc.x - native.loc.x, target.loc.y - native.loc.y);
                let state = self
                    .applied_state
                    .entry(wid)
                    .or_insert_with(AppliedState::unset);
                state.rect.loc.x += dx;
                state.rect.loc.y += dy;
            }
        }
        true
    }

    /// The overview closed: release the holds as their windows land.
    pub(super) fn begin_overview_unstage(&mut self) {
        if self.overview_stage.held.is_empty() {
            return;
        }
        self.overview_stage.releasing = Some(Instant::now());
        match &self.animation_wake {
            Some(wake) => wake.notify_one(),
            // No frame driver ticks this engine: release now.
            None => self.release_overview_holds(true),
        }
    }

    /// The overview opens again: drop any hold left from the last close before staging
    /// afresh, so no window keeps a cloak for a place it has already left.
    pub(super) fn reset_overview_stage(&mut self) {
        self.overview_stage.checked.clear();
        self.overview_stage.revealed.clear();
        if self.overview_stage.releasing.is_some() {
            self.release_overview_holds(true);
        }
    }

    pub(super) fn overview_holds_pending(&self) -> bool {
        self.overview_stage.releasing.is_some()
    }

    /// Release every held window that has landed; with `force`, all of them.
    pub(super) fn release_overview_holds(&mut self, force: bool) {
        let Some(since) = self.overview_stage.releasing else {
            return;
        };
        let timed_out = force || since.elapsed() >= RELEASE_TIMEOUT;
        let held: Vec<WindowId> = self.overview_stage.held.iter().copied().collect();
        for wid in held {
            let hwnd = wid.as_isize();
            let native = windows::Win32::Foundation::HWND(hwnd as *mut std::ffi::c_void);
            let Some(wanted) = overview_hold::wanted(hwnd) else {
                self.overview_stage.held.remove(&wid);
                continue;
            };
            if !unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindow(native).as_bool() } {
                overview_hold::release(hwnd, false);
                self.overview_stage.held.remove(&wid);
                continue;
            }
            let shown_where_wanted = wanted
                && match self.shared_scroll.get(&wid) {
                    // A scroll-clipped window is placed by the viewport driver.
                    Some(placement) => !placement.is_pending(),
                    None => self.applied_state.get(&wid).is_some_and(|state| {
                        crate::backend::get_dwm_window_bounds(native)
                            .is_some_and(|frame| near(frame, state.rect))
                    }),
                };
            let natively_hidden =
                !unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(native) }
                    .as_bool();
            match release_decision(
                wanted,
                shown_where_wanted,
                natively_hidden,
                cloak::wanted(),
                timed_out,
            ) {
                Release::Wait => continue,
                Release::Uncloak => overview_hold::release(hwnd, true),
                Release::Handover => overview_hold::release(hwnd, false),
            }
            self.overview_stage.held.remove(&wid);
        }
        if self.overview_stage.held.is_empty() {
            self.overview_stage.releasing = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_parked_window_is_staged_inside_its_monitor_at_its_own_size() {
        let monitor = Rect::new(0, 0, 2560, 1600);
        // Parked below every monitor, as `parked_rect` leaves it.
        let parked = Rect::new(-7, 1664, 514, 1591);
        assert_eq!(onto_monitor(parked, monitor), Rect::new(0, 9, 514, 1591));
        // Off the right edge of a second monitor at negative coordinates.
        let left = Rect::new(-1920, 0, 1920, 1080);
        assert_eq!(
            onto_monitor(Rect::new(40, 100, 800, 600), left),
            Rect::new(-800, 100, 800, 600)
        );
    }

    #[test]
    fn a_window_larger_than_its_monitor_is_staged_at_the_top_left() {
        let monitor = Rect::new(100, 50, 1000, 800);
        assert_eq!(
            onto_monitor(Rect::new(-3000, 4000, 1200, 900), monitor),
            Rect::new(100, 50, 1200, 900)
        );
    }

    #[test]
    fn a_window_already_inside_stays_where_it_is() {
        let monitor = Rect::new(0, 0, 1920, 1080);
        let inside = Rect::new(200, 100, 800, 600);
        assert_eq!(onto_monitor(inside, monitor), inside);
    }

    #[test]
    fn a_shown_window_keeps_its_cloak_until_it_lands() {
        assert_eq!(
            release_decision(true, false, false, false, false),
            Release::Wait
        );
        assert_eq!(
            release_decision(true, true, false, false, false),
            Release::Uncloak
        );
        // One that never reports its final place is uncloaked anyway.
        assert_eq!(
            release_decision(true, false, false, false, true),
            Release::Uncloak
        );
    }

    #[test]
    fn a_hidden_window_keeps_its_cloak_until_the_hide_lands() {
        assert_eq!(
            release_decision(false, false, false, false, false),
            Release::Wait
        );
        assert_eq!(
            release_decision(false, false, true, false, false),
            Release::Uncloak
        );
        assert_eq!(
            release_decision(false, false, false, false, true),
            Release::Uncloak
        );
    }

    #[test]
    fn hide_method_cloak_takes_the_cloak_over_instead_of_dropping_it() {
        assert_eq!(
            release_decision(false, false, false, true, false),
            Release::Handover
        );
        assert_eq!(
            release_decision(false, false, true, true, true),
            Release::Handover
        );
    }
}
