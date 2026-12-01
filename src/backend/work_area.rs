//! Work-area changes that are not display changes.
//!
//! An app bar (wiri-shell's bars) registering, moving or going away, and the taskbar being
//! hidden, shown or set to auto-hide, change a monitor's work area (`rcWork`) without any
//! `WM_DISPLAYCHANGE`.  The shell then broadcasts `WM_SETTINGCHANGE` with
//! `SPI_SETWORKAREA` to the top-level windows, usually several times in a row.  The hotkey
//! window turns each into a [`super::BackendEvent::WorkAreaChanged`]; the backend task waits
//! for the burst to settle ([`WorkAreaDebounce`]), re-reads the monitors and lays out again
//! only the monitors whose work area really changed ([`plan`]).
//!
//! No feedback loop: wiri never sets a work area, and moving tiles does not change one; a
//! notification whose work areas match what the engine has does nothing at all.

use super::MonitorInfo;
use crate::utils::{OutputId, Rect};
use std::time::{Duration, Instant};

/// `SPI_SETWORKAREA`, the `wParam` of the `WM_SETTINGCHANGE` the shell broadcasts.
const SPI_SETWORKAREA: usize = 0x002F;

/// Whether a `WM_SETTINGCHANGE` with this `wParam` reports a work-area change.
pub fn is_work_area_change(wparam: usize) -> bool {
    wparam == SPI_SETWORKAREA
}

/// How long the notifications must stay quiet before the refresh runs.
pub const QUIET_PERIOD: Duration = Duration::from_millis(100);
/// The longest a steady stream of notifications can put the refresh off.
pub const MAX_DELAY: Duration = Duration::from_millis(500);

/// Coalesces a burst of work-area notifications into one refresh: due [`QUIET_PERIOD`] after
/// the last one, and never later than [`MAX_DELAY`] after the first.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WorkAreaDebounce {
    first: Option<Instant>,
    last: Option<Instant>,
}

impl WorkAreaDebounce {
    /// A notification arrived at `now`.
    pub fn note(&mut self, now: Instant) {
        self.first.get_or_insert(now);
        self.last = Some(now);
    }

    /// When the refresh is due, `None` while nothing is pending.
    pub fn deadline(&self) -> Option<Instant> {
        let (first, last) = (self.first?, self.last?);
        Some((last + QUIET_PERIOD).min(first + MAX_DELAY))
    }

    /// True (and the burst is forgotten) when the refresh is due at `now`.
    pub fn take_due(&mut self, now: Instant) -> bool {
        match self.deadline() {
            Some(due) if due <= now => {
                *self = Self::default();
                true
            }
            _ => false,
        }
    }
}

/// What a work-area refresh did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkAreaUpdate {
    /// Every work area is what the engine already had: nothing was laid out.
    Unchanged,
    /// These monitors got their new work area and were laid out again.
    Updated(Vec<OutputId>),
    /// A monitor the engine knows is gone or changed its bounds: that is a display change,
    /// for the full display-change path.
    NeedsDisplaySync,
}

/// What to do about the live monitors (`live`), given what the engine has (`known`: id,
/// bounds, work area of each monitor it manages).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkAreaPlan {
    /// Give these monitors these work areas (empty: nothing changed).
    Update(Vec<(OutputId, Rect)>),
    /// Not only work areas changed.
    DisplaySync,
}

pub fn plan(known: &[(OutputId, Rect, Rect)], live: &[MonitorInfo]) -> WorkAreaPlan {
    let mut changes = Vec::new();
    for &(id, bounds, work_area) in known {
        let Some(monitor) = live.iter().find(|monitor| monitor.id == id) else {
            return WorkAreaPlan::DisplaySync;
        };
        if monitor.bounds != bounds {
            return WorkAreaPlan::DisplaySync;
        }
        // An empty work area is a transient reading, never one to lay tiles out in.
        if monitor.work_area != work_area
            && monitor.work_area.size.w > 0
            && monitor.work_area.size.h > 0
        {
            changes.push((id, monitor.work_area));
        }
    }
    // A live monitor the engine does not manage is left alone: it may be one the
    // configuration turns off, and a new monitor arrives with a display change.
    WorkAreaPlan::Update(changes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(base: Instant, ms: u64) -> Instant {
        base + Duration::from_millis(ms)
    }

    fn monitor(name: &str, bounds: Rect, work_area: Rect) -> MonitorInfo {
        MonitorInfo {
            id: OutputId::from_name(name),
            name: name.into(),
            bounds,
            work_area,
            is_primary: false,
            scale_factor: 1.0,
        }
    }

    #[test]
    fn only_spi_setworkarea_counts() {
        assert!(is_work_area_change(0x2F));
        assert!(!is_work_area_change(0));
        assert!(!is_work_area_change(0x2E));
    }

    #[test]
    fn nothing_is_due_until_a_notification_arrives() {
        let mut debounce = WorkAreaDebounce::default();
        assert_eq!(debounce.deadline(), None);
        assert!(!debounce.take_due(Instant::now()));
    }

    #[test]
    fn a_burst_becomes_one_refresh_after_it_settles() {
        let t0 = Instant::now();
        let mut debounce = WorkAreaDebounce::default();
        debounce.note(t0);
        debounce.note(at(t0, 20));
        debounce.note(at(t0, 50));
        assert_eq!(debounce.deadline(), Some(at(t0, 150)));
        assert!(!debounce.take_due(at(t0, 149)));
        assert!(debounce.take_due(at(t0, 150)));
        // The burst is forgotten: it does not fire again.
        assert_eq!(debounce.deadline(), None);
        assert!(!debounce.take_due(at(t0, 1000)));
    }

    #[test]
    fn a_steady_stream_cannot_put_the_refresh_off_forever() {
        let t0 = Instant::now();
        let mut debounce = WorkAreaDebounce::default();
        for ms in (0..=1000).step_by(50) {
            debounce.note(at(t0, ms));
            if debounce.take_due(at(t0, ms)) {
                assert_eq!(ms, 500, "due MAX_DELAY after the first notification");
                return;
            }
        }
        panic!("the refresh never became due");
    }

    #[test]
    fn only_monitors_whose_work_area_changed_are_updated() {
        let screen = Rect::new(0, 0, 1920, 1080);
        let other = Rect::new(1920, 0, 1920, 1080);
        let a = OutputId::from_name("A");
        let b = OutputId::from_name("B");
        let known = [
            (a, screen, Rect::new(0, 0, 1920, 1040)),
            (b, other, Rect::new(1920, 0, 1920, 1040)),
        ];
        // A bar on top of A, B unchanged.
        let live = [
            monitor("A", screen, Rect::new(0, 32, 1920, 1008)),
            monitor("B", other, Rect::new(1920, 0, 1920, 1040)),
        ];
        assert_eq!(
            plan(&known, &live),
            WorkAreaPlan::Update(vec![(a, Rect::new(0, 32, 1920, 1008))])
        );
        // Nothing changed: nothing to do (wiri's own notifications end here).
        let same = [
            monitor("A", screen, Rect::new(0, 0, 1920, 1040)),
            monitor("B", other, Rect::new(1920, 0, 1920, 1040)),
        ];
        assert_eq!(plan(&known, &same), WorkAreaPlan::Update(vec![]));
    }

    #[test]
    fn a_monitor_that_went_or_moved_is_a_display_change() {
        let screen = Rect::new(0, 0, 1920, 1080);
        let a = OutputId::from_name("A");
        let known = [(a, screen, screen)];
        assert_eq!(plan(&known, &[]), WorkAreaPlan::DisplaySync);
        let moved = [monitor("A", Rect::new(0, 0, 2560, 1440), screen)];
        assert_eq!(plan(&known, &moved), WorkAreaPlan::DisplaySync);
    }

    #[test]
    fn unmanaged_monitors_and_empty_work_areas_are_ignored() {
        let screen = Rect::new(0, 0, 1920, 1080);
        let a = OutputId::from_name("A");
        let known = [(a, screen, screen)];
        let live = [
            monitor("A", screen, Rect::new(0, 0, 0, 0)),
            monitor(
                "Off",
                Rect::new(1920, 0, 800, 600),
                Rect::new(1920, 0, 800, 560),
            ),
        ];
        assert_eq!(plan(&known, &live), WorkAreaPlan::Update(vec![]));
    }
}
