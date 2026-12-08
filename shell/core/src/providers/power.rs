//! Power: the battery's charge and charging state, whether the machine runs on
//! AC power, and whether battery/energy saver is on.
//!
//! Reads `GetSystemPowerStatus`. Wakes on window messages delivered to a hidden
//! window the service creates on its worker thread (the worker's `GetMessageW`
//! loop dispatches to it):
//!
//! - `RegisterPowerSettingNotification` for `GUID_ACDC_POWER_SOURCE`,
//!   `GUID_BATTERY_PERCENTAGE_REMAINING`, `GUID_POWER_SAVING_STATUS` and, on
//!   Windows 11 24H2 and later, `GUID_ENERGY_SAVER_STATUS` (an older build
//!   refuses or ignores it; that is logged and not an error). These arrive as
//!   `WM_POWERBROADCAST`/`PBT_POWERSETTINGCHANGE`, one right after registering
//!   with the current value and then on every change.
//! - `WM_POWERBROADCAST`/`PBT_APMPOWERSTATUSCHANGE`, which also covers what the
//!   settings above miss (charging stopping at a charge limit, a new estimate
//!   of the time left).
//!
//! The window is a hidden top-level tool window, not a message-only
//! (`HWND_MESSAGE`) one: `PBT_APMPOWERSTATUSCHANGE` is broadcast to top-level
//! windows, and message-only windows receive no broadcasts. It is never shown,
//! so it has no taskbar entry and window managers skip it.
//!
//! The window procedure only records the saver values the notifications carry
//! and calls [`Waker::wake`]; the service re-reads on the worker thread and
//! publishes (deduped). No timers, so an idle provider costs nothing. A desktop
//! without a battery publishes `battery: None`.

use std::cell::Cell;

use anyhow::Context as _;
use windows::core::{w, GUID};
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{
    GetSystemPowerStatus, RegisterPowerSettingNotification, UnregisterPowerSettingNotification,
    HPOWERNOTIFY, POWERBROADCAST_SETTING, SYSTEM_POWER_STATUS,
};
use windows::Win32::System::SystemServices::{
    GUID_ACDC_POWER_SOURCE, GUID_BATTERY_PERCENTAGE_REMAINING, GUID_POWER_SAVING_STATUS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetWindowLongPtrW, RegisterClassW,
    SetWindowLongPtrW, DEVICE_NOTIFY_WINDOW_HANDLE, GWLP_USERDATA, PBT_APMPOWERSTATUSCHANGE,
    PBT_POWERSETTINGCHANGE, WINDOW_EX_STYLE, WM_POWERBROADCAST, WNDCLASSW, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_POPUP,
};

use super::{Context, Service, Waker};

/// `GUID_ENERGY_SAVER_STATUS` (winnt.h, Windows SDK 10.0.26100): energy saver
/// off / standard / high savings, which replaces `GUID_POWER_SAVING_STATUS`
/// from 24H2 on. Not in the `windows` crate yet.
const GUID_ENERGY_SAVER_STATUS: GUID = GUID::from_u128(0x550e8400_e29b_41d4_a716_446655440000);

/// The one wake tag: something about power changed; re-read everything.
const WAKE_CHANGED: usize = 1;

/// The power provider (`provider-power`). Its command is `()`: nothing to ask.
pub struct Power {
    hwnd: HWND,
    /// Leaked in `start`, freed in `drop` after the window is gone.
    data: *mut WindowData,
    registrations: Vec<HPOWERNOTIFY>,
}

/// The machine's power state.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PowerState {
    /// The battery, or `None` when there is none (a desktop) or its state is
    /// unknown.
    pub battery: Option<Battery>,
    /// Running on AC power (plugged in).
    pub on_ac: bool,
    /// Battery saver (Windows 10/11) or energy saver (24H2+) is on.
    pub saver: bool,
}

/// The system battery (all batteries combined, as Windows reports them).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Battery {
    /// Charge, 0..=100.
    pub percent: u8,
    /// Charging now (plugged in and not full or held at a charge limit).
    pub charging: bool,
    /// Windows' estimate of the time left on battery; `None` while on AC or
    /// while Windows is still estimating.
    pub minutes_left: Option<u32>,
}

/// What `GetSystemPowerStatus` reports, as plain numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RawStatus {
    /// 0 offline, 1 online, 255 unknown.
    ac_line: u8,
    /// Bit flags: 1 high, 2 low, 4 critical, 8 charging, 128 no battery;
    /// 255 unknown.
    battery_flag: u8,
    /// 0..=100, 255 unknown.
    percent: u8,
    /// 1 when battery saver is on.
    system_status: u8,
    /// Seconds left, `u32::MAX` unknown (or on AC).
    life_time: u32,
}

impl From<SYSTEM_POWER_STATUS> for RawStatus {
    fn from(s: SYSTEM_POWER_STATUS) -> Self {
        RawStatus {
            ac_line: s.ACLineStatus,
            battery_flag: s.BatteryFlag,
            percent: s.BatteryLifePercent,
            system_status: s.SystemStatusFlag,
            life_time: s.BatteryLifeTime,
        }
    }
}

const FLAG_CHARGING: u8 = 8;
const FLAG_NO_BATTERY: u8 = 128;
const UNKNOWN: u8 = 255;

/// The saver values the power-setting notifications carried, newest first in
/// priority: energy saver (24H2+), then the older power saving status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct SaverHints {
    /// `ENERGY_SAVER_STATUS`: 0 off, 1 standard, 2 high savings.
    energy_saver: Option<u32>,
    /// `GUID_POWER_SAVING_STATUS`: 0 off, 1 on.
    power_saving: Option<u32>,
}

/// Map a raw status (and the saver notifications seen) to a [`PowerState`].
fn map_status(raw: RawStatus, hints: SaverHints) -> PowerState {
    let on_ac = raw.ac_line == 1;
    let no_battery = raw.battery_flag == UNKNOWN && raw.percent == UNKNOWN
        || raw.battery_flag != UNKNOWN && raw.battery_flag & FLAG_NO_BATTERY != 0
        || raw.percent == UNKNOWN;
    let battery = (!no_battery).then(|| Battery {
        percent: raw.percent.min(100),
        charging: raw.battery_flag != UNKNOWN && raw.battery_flag & FLAG_CHARGING != 0,
        minutes_left: (!on_ac && raw.life_time != u32::MAX).then_some(raw.life_time / 60),
    });
    // Energy saver supersedes the older setting where both exist; the status
    // flag is the fallback when no notification has arrived.
    let saver = hints
        .energy_saver
        .or(hints.power_saving)
        .map(|v| v != 0)
        .unwrap_or(raw.system_status == 1);
    PowerState {
        battery,
        on_ac,
        saver,
    }
}

/// What the window procedure shares with the service (worker thread only).
struct WindowData {
    waker: Waker,
    hints: Cell<SaverHints>,
}

impl Service for Power {
    type State = PowerState;
    type Command = ();
    const NAME: &'static str = "power";

    fn start(cx: &Context<PowerState>) -> anyhow::Result<Self> {
        let hinstance = unsafe { GetModuleHandleW(None) }.context("GetModuleHandleW")?;
        let class = w!("WiriShellPowerWatcher");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance.into(),
            lpszClassName: class,
            ..Default::default()
        };
        // Fails harmlessly when a previous start registered it already.
        unsafe { RegisterClassW(&wc) };

        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0),
                class,
                w!("wiri-shell power"),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(hinstance.into()),
                None,
            )
        }
        .context("creating the power notification window")?;

        let data = Box::into_raw(Box::new(WindowData {
            waker: cx.waker(),
            hints: Cell::new(SaverHints::default()),
        }));
        unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, data as isize) };

        let mut registrations = Vec::new();
        for (name, guid) in [
            ("GUID_ACDC_POWER_SOURCE", GUID_ACDC_POWER_SOURCE),
            (
                "GUID_BATTERY_PERCENTAGE_REMAINING",
                GUID_BATTERY_PERCENTAGE_REMAINING,
            ),
            ("GUID_POWER_SAVING_STATUS", GUID_POWER_SAVING_STATUS),
            ("GUID_ENERGY_SAVER_STATUS", GUID_ENERGY_SAVER_STATUS),
        ] {
            match unsafe {
                RegisterPowerSettingNotification(HANDLE(hwnd.0), &guid, DEVICE_NOTIFY_WINDOW_HANDLE)
            } {
                Ok(h) => registrations.push(h),
                // GUID_ENERGY_SAVER_STATUS before 24H2.
                Err(e) => tracing::debug!(setting = name, "power setting not available: {e}"),
            }
        }

        let power = Power {
            hwnd,
            data,
            registrations,
        };
        cx.publish(power.read()?);
        Ok(power)
    }

    fn wake(&mut self, _tag: usize, cx: &Context<PowerState>) {
        match self.read() {
            Ok(state) => {
                if cx.publish(state.clone()) {
                    tracing::debug!(?state, "power changed");
                }
            }
            Err(e) => tracing::warn!("reading the power status: {e:#}"),
        }
    }

    fn command(&mut self, _: (), _: &Context<PowerState>) {}
}

impl Power {
    fn read(&self) -> anyhow::Result<PowerState> {
        let mut status = SYSTEM_POWER_STATUS::default();
        unsafe { GetSystemPowerStatus(&mut status) }.context("GetSystemPowerStatus")?;
        // SAFETY: `data` lives until `drop`, and only this thread touches it.
        let hints = unsafe { &*self.data }.hints.get();
        Ok(map_status(status.into(), hints))
    }
}

impl Drop for Power {
    fn drop(&mut self) {
        for h in self.registrations.drain(..) {
            let _ = unsafe { UnregisterPowerSettingNotification(h) };
        }
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(self.hwnd);
            drop(Box::from_raw(self.data));
        }
    }
}

/// Reads the value of a power-setting notification as a `u32`, if it has one.
///
/// # Safety
/// `setting` must point to the `POWERBROADCAST_SETTING` of a
/// `PBT_POWERSETTINGCHANGE`, which is followed by `DataLength` bytes.
unsafe fn setting_value(setting: *const POWERBROADCAST_SETTING) -> Option<(GUID, u32)> {
    let s = unsafe { &*setting };
    if (s.DataLength as usize) < std::mem::size_of::<u32>() {
        return None;
    }
    let value = unsafe { std::ptr::read_unaligned(s.Data.as_ptr() as *const u32) };
    Some((s.PowerSetting, value))
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_POWERBROADCAST {
        let data = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const WindowData;
        // SAFETY: set in `start`, cleared before the box is freed in `drop`.
        if let Some(data) = unsafe { data.as_ref() } {
            match wparam.0 as u32 {
                PBT_APMPOWERSTATUSCHANGE => data.waker.wake(WAKE_CHANGED),
                PBT_POWERSETTINGCHANGE if lparam.0 != 0 => {
                    let setting = lparam.0 as *const POWERBROADCAST_SETTING;
                    if let Some((guid, value)) = unsafe { setting_value(setting) } {
                        tracing::trace!(?guid, value, "power setting notification");
                        let mut hints = data.hints.get();
                        if guid == GUID_ENERGY_SAVER_STATUS {
                            hints.energy_saver = Some(value);
                        } else if guid == GUID_POWER_SAVING_STATUS {
                            hints.power_saving = Some(value);
                        }
                        data.hints.set(hints);
                    }
                    data.waker.wake(WAKE_CHANGED);
                }
                _ => {}
            }
        }
        return LRESULT(1);
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(ac_line: u8, battery_flag: u8, percent: u8) -> RawStatus {
        RawStatus {
            ac_line,
            battery_flag,
            percent,
            system_status: 0,
            life_time: u32::MAX,
        }
    }

    #[test]
    fn desktop_has_no_battery() {
        let s = map_status(raw(1, FLAG_NO_BATTERY, UNKNOWN), SaverHints::default());
        assert_eq!(
            s,
            PowerState {
                battery: None,
                on_ac: true,
                saver: false
            }
        );
        assert_eq!(
            map_status(raw(1, UNKNOWN, UNKNOWN), SaverHints::default()).battery,
            None
        );
        // A "no battery" flag wins over a bogus percent.
        assert_eq!(
            map_status(raw(1, FLAG_NO_BATTERY, 100), SaverHints::default()).battery,
            None
        );
    }

    #[test]
    fn charging_on_ac() {
        let s = map_status(raw(1, 1 | FLAG_CHARGING, 64), SaverHints::default());
        assert_eq!(
            s.battery,
            Some(Battery {
                percent: 64,
                charging: true,
                minutes_left: None
            })
        );
        assert!(s.on_ac);
    }

    #[test]
    fn full_on_ac_is_plugged_in_not_charging() {
        let s = map_status(raw(1, 1, 100), SaverHints::default());
        assert!(s.on_ac);
        assert!(!s.battery.unwrap().charging);
    }

    #[test]
    fn on_battery_with_estimate() {
        let mut r = raw(0, 2, 23);
        r.life_time = 95 * 60 + 59;
        let b = map_status(r, SaverHints::default()).battery.unwrap();
        assert_eq!(b.minutes_left, Some(95));
        assert!(!b.charging);
        // Still estimating.
        assert_eq!(
            map_status(raw(0, 2, 23), SaverHints::default())
                .battery
                .unwrap()
                .minutes_left,
            None
        );
        // Windows keeps a stale estimate on AC; it is not shown.
        let mut r = raw(1, FLAG_CHARGING, 23);
        r.life_time = 3600;
        assert_eq!(
            map_status(r, SaverHints::default())
                .battery
                .unwrap()
                .minutes_left,
            None
        );
    }

    #[test]
    fn unknown_charge_flag_and_odd_percent() {
        let b = map_status(raw(255, UNKNOWN, 140), SaverHints::default())
            .battery
            .unwrap();
        assert_eq!(b.percent, 100);
        assert!(!b.charging);
        assert!(!map_status(raw(255, UNKNOWN, 50), SaverHints::default()).on_ac);
    }

    #[test]
    fn saver_prefers_energy_saver_then_power_saving_then_flag() {
        let mut r = raw(0, 1, 50);
        r.system_status = 1;
        assert!(map_status(r, SaverHints::default()).saver);
        let off = SaverHints {
            energy_saver: None,
            power_saving: Some(0),
        };
        assert!(!map_status(r, off).saver);
        let high = SaverHints {
            energy_saver: Some(2),
            power_saving: Some(0),
        };
        assert!(map_status(raw(1, 1, 50), high).saver);
        let es_off = SaverHints {
            energy_saver: Some(0),
            power_saving: Some(1),
        };
        assert!(!map_status(raw(1, 1, 50), es_off).saver);
    }

    #[test]
    fn energy_saver_guid_matches_the_sdk() {
        assert_eq!(
            format!("{GUID_ENERGY_SAVER_STATUS:?}").to_ascii_uppercase(),
            "550E8400-E29B-41D4-A716-446655440000"
        );
    }

    /// Runs against the real machine: whatever it has, the provider starts,
    /// publishes once and stops cleanly.
    #[test]
    fn starts_publishes_and_stops() {
        let p = crate::providers::Provider::<Power>::start().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let state = loop {
            match p.updates.try_recv() {
                Ok(s) => break s,
                Err(async_channel::TryRecvError::Empty) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(5))
                }
                Err(e) => panic!("no power state: {e:?}"),
            }
        };
        if let Some(b) = &state.battery {
            assert!(b.percent <= 100);
        }
        let updates = p.updates.clone();
        drop(p);
        assert!(updates.is_closed());
    }
}
