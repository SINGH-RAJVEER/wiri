use std::{
    sync::{
        LazyLock,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use util::ResultExt;
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, HWND},
        Graphics::{
            Direct3D11::{ID3D11Device, ID3D11Device4},
            Dwm::{DWM_TIMING_INFO, DwmFlush, DwmGetCompositionTimingInfo},
        },
        System::{
            Performance::QueryPerformanceFrequency,
            Threading::{CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects},
        },
    },
    core::Interface,
};

static QPC_TICKS_PER_SECOND: LazyLock<u64> = LazyLock::new(|| {
    let mut frequency = 0;
    // On systems that run Windows XP or later, the function will always succeed and
    // will thus never return zero.
    unsafe { QueryPerformanceFrequency(&mut frequency).unwrap() };
    frequency as u64
});

const VSYNC_INTERVAL_THRESHOLD: Duration = Duration::from_millis(1);
const DEFAULT_VSYNC_INTERVAL: Duration = Duration::from_micros(16_666); // ~60Hz

pub(crate) struct VSyncProvider {
    interval: Duration,
    f: Box<dyn Fn() -> bool>,
}

impl VSyncProvider {
    pub(crate) fn new() -> Self {
        let interval = get_dwm_interval()
            .context("Failed to get DWM interval")
            .log_err()
            .unwrap_or(DEFAULT_VSYNC_INTERVAL);
        let f = Box::new(|| unsafe { DwmFlush().is_ok() });
        Self { interval, f }
    }

    pub(crate) fn wait_for_vsync(&self) {
        let vsync_start = Instant::now();
        let wait_succeeded = (self.f)();
        let elapsed = vsync_start.elapsed();
        // DwmFlush and DCompositionWaitForCompositorClock returns very early
        // instead of waiting until vblank when the monitor goes to sleep or is
        // unplugged (nothing to present due to desktop occlusion). We use 1ms as
        // a threshold for the duration of the wait functions and fallback to
        // Sleep() if it returns before that. This could happen during normal
        // operation for the first call after the vsync thread becomes non-idle,
        // but it shouldn't happen often.
        if !wait_succeeded || elapsed < VSYNC_INTERVAL_THRESHOLD {
            log::trace!("VSyncProvider::wait_for_vsync() took less time than expected");
            std::thread::sleep(self.interval);
        }
    }
}

fn get_dwm_interval() -> Result<Duration> {
    let mut timing_info = DWM_TIMING_INFO {
        cbSize: std::mem::size_of::<DWM_TIMING_INFO>() as u32,
        ..Default::default()
    };
    unsafe { DwmGetCompositionTimingInfo(HWND::default(), &mut timing_info) }?;
    let interval = retrieve_duration(timing_info.qpcRefreshPeriod, *QPC_TICKS_PER_SECOND);
    // Check for interval values that are impossibly low. A 29 microsecond
    // interval was seen (from a qpcRefreshPeriod of 60).
    if interval < VSYNC_INTERVAL_THRESHOLD {
        Ok(retrieve_duration(
            timing_info.rateRefresh.uiDenominator as u64,
            timing_info.rateRefresh.uiNumerator as u64,
        ))
    } else {
        Ok(interval)
    }
}

#[inline]
fn retrieve_duration(counts: u64, ticks_per_second: u64) -> Duration {
    let ticks_per_microsecond = ticks_per_second / 1_000_000;
    Duration::from_micros(counts / ticks_per_microsecond)
}

/// How long the vsync thread keeps ticking after a window asked for a frame. Covers a slow
/// frame and back-to-back animation frames, which re-request every frame.
const FRAME_GRACE: Duration = Duration::from_millis(100);
/// How long it keeps ticking after input. Longer than the 1 s for which gpui keeps presenting
/// an active window after input, so the display is not underclocked mid-interaction.
const INPUT_GRACE: Duration = Duration::from_millis(1250);

/// Why a frame is wanted; decides how long the vsync thread stays awake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum FrameRequest {
    /// A window was invalidated, drew, or queued a next-frame callback.
    Frame = 1,
    /// A window received input, or was shown, resized or moved between DPIs.
    Input = 2,
}

/// Lets the vsync thread sleep while no window wants a frame.
///
/// Without it, the thread wakes every window on every vblank (160-240 times a second on a
/// high refresh rate display) even when nothing has changed. Windows call [`Self::request`]
/// when they need a frame; the thread runs for a grace period after the last request and then
/// parks on an auto-reset event with no timeout.
pub(crate) struct VSyncGate {
    /// `FrameRequest` bits set since the vsync thread last looked.
    pending: AtomicU8,
    /// True while the vsync thread is parked, or about to park.
    parked: AtomicBool,
    /// Auto-reset event the parked thread waits on.
    event: HANDLE,
}

// SAFETY: `event` is a kernel event handle, usable from any thread; it is closed only on drop.
unsafe impl Send for VSyncGate {}
unsafe impl Sync for VSyncGate {}

impl VSyncGate {
    pub(crate) fn new() -> Result<Self> {
        let event = unsafe { CreateEventW(None, false, false, None) }
            .context("Creating the vsync wake event")?;
        Ok(Self {
            pending: AtomicU8::new(0),
            parked: AtomicBool::new(false),
            event,
        })
    }

    /// Asks for frame callbacks on the next vblank. Cheap when a request is already pending;
    /// callable from any thread.
    pub(crate) fn request(&self, kind: FrameRequest) {
        let bit = kind as u8;
        if self.pending.load(Ordering::Relaxed) & bit != 0 {
            return;
        }
        // SeqCst pairs with `park`: either it sees this bit, or this sees `parked` and wakes it.
        let previous = self.pending.fetch_or(bit, Ordering::SeqCst);
        if previous & bit == 0 && self.parked.load(Ordering::SeqCst) {
            unsafe { SetEvent(self.event) }.log_err();
        }
    }

    /// Takes the pending requests (`FrameRequest` bits).
    fn take(&self) -> u8 {
        self.pending.swap(0, Ordering::SeqCst)
    }

    /// Blocks until a request arrives or `device_removed` (if any) fires. May return
    /// spuriously; callers re-check.
    pub(crate) fn park(&self, device_removed: Option<&DeviceRemovedWatch>) {
        self.parked.store(true, Ordering::SeqCst);
        if self.pending.load(Ordering::SeqCst) == 0 {
            let handles = match device_removed {
                Some(watch) => [self.event, watch.event],
                None => [self.event, self.event],
            };
            let count = if device_removed.is_some() { 2 } else { 1 };
            unsafe { WaitForMultipleObjects(&handles[..count], false, INFINITE) };
        }
        self.parked.store(false, Ordering::SeqCst);
    }
}

impl Drop for VSyncGate {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.event) }.log_err();
    }
}

/// The vsync thread's run/park decision: tracks how long it must keep ticking.
pub(crate) struct VSyncSchedule {
    awake_until: Instant,
}

impl VSyncSchedule {
    pub(crate) fn new() -> Self {
        Self {
            awake_until: Instant::now(),
        }
    }

    /// Folds in the gate's pending requests; returns false once nothing has asked for a frame
    /// for the grace period, meaning the thread should park.
    pub(crate) fn should_tick(&mut self, gate: &VSyncGate) -> bool {
        let pending = gate.take();
        let now = Instant::now();
        if pending & FrameRequest::Input as u8 != 0 {
            self.awake_until = self.awake_until.max(now + INPUT_GRACE);
        }
        if pending & FrameRequest::Frame as u8 != 0 {
            self.awake_until = self.awake_until.max(now + FRAME_GRACE);
        }
        now < self.awake_until
    }
}

/// An event the D3D11 runtime signals when the device is removed, so a parked vsync thread
/// still notices device loss (driver update, TDR) instead of on the next requested frame.
pub(crate) struct DeviceRemovedWatch {
    device: ID3D11Device4,
    cookie: u32,
    event: HANDLE,
}

impl DeviceRemovedWatch {
    /// `None` when the runtime is too old for `ID3D11Device4` (before Windows 10 1703).
    pub(crate) fn new(device: &ID3D11Device) -> Option<Self> {
        let device = device.cast::<ID3D11Device4>().ok()?;
        let event = unsafe { CreateEventW(None, false, false, None) }.log_err()?;
        match unsafe { device.RegisterDeviceRemovedEvent(event) } {
            Ok(cookie) => Some(Self {
                device,
                cookie,
                event,
            }),
            Err(err) => {
                log::warn!("RegisterDeviceRemovedEvent failed: {err}");
                unsafe { CloseHandle(event) }.log_err();
                None
            }
        }
    }
}

impl Drop for DeviceRemovedWatch {
    fn drop(&mut self) {
        unsafe {
            self.device.UnregisterDeviceRemoved(self.cookie);
            CloseHandle(self.event).log_err();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_keep_the_thread_awake_for_their_grace_period() {
        let gate = VSyncGate::new().unwrap();
        let mut schedule = VSyncSchedule::new();
        assert!(!schedule.should_tick(&gate), "idle at start");

        gate.request(FrameRequest::Frame);
        assert!(schedule.should_tick(&gate));
        std::thread::sleep(FRAME_GRACE + Duration::from_millis(20));
        assert!(!schedule.should_tick(&gate), "frame grace elapsed");

        gate.request(FrameRequest::Input);
        assert!(schedule.should_tick(&gate));
        std::thread::sleep(FRAME_GRACE + Duration::from_millis(20));
        assert!(
            schedule.should_tick(&gate),
            "input grace outlasts frame grace"
        );
    }

    #[test]
    fn a_request_wakes_a_parked_thread() {
        let gate = std::sync::Arc::new(VSyncGate::new().unwrap());
        let parked = std::thread::spawn({
            let gate = gate.clone();
            move || {
                let mut schedule = VSyncSchedule::new();
                while !schedule.should_tick(&gate) {
                    gate.park(None);
                }
            }
        });
        std::thread::sleep(Duration::from_millis(50));
        gate.request(FrameRequest::Frame);
        parked.join().unwrap();
    }
}
