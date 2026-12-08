//! Brightness: the laptop's built-in panel and external monitors.
//!
//! - **Built-in panel**: WMI, namespace `root\WMI`. `WmiMonitorBrightness`
//!   gives each panel's `CurrentBrightness` (a percent) and the `Level` array
//!   of percents the panel supports; `WmiMonitorBrightnessMethods
//!   .WmiSetBrightness` sets it. Changes made elsewhere (brightness keys, the
//!   Windows slider, adaptive brightness) arrive as `WmiMonitorBrightnessEvent`
//!   through `ExecNotificationQueryAsync`; the sink only wakes the worker,
//!   which re-reads (a local WMI query, about a millisecond).
//! - **External monitors**: DDC/CI through dxva2 (`EnumDisplayMonitors`,
//!   `GetPhysicalMonitorsFromHMONITOR`, `Get/SetMonitorBrightness`), named
//!   from `DisplayConfigGetDeviceInfo`. DDC/CI calls go over the monitor
//!   cable and take tens of milliseconds, and monitors send no change events,
//!   so they are read only in `start`, on [`BrightnessCommand::Refresh`] (the
//!   panel sends it when it opens) and when a set fails. A monitor that does
//!   not answer DDC/CI is left out.
//!
//! What wakes it: the WMI brightness event and commands. Idle cost: one WMI
//! event subscription (held by the WMI service, not this process) and the
//! open physical-monitor handles; no timers, no polling.
//!
//! COM security: this module never calls `CoInitializeSecurity` (it is
//! process-wide, and the bar owns it). The `IWbemServices` proxy gets its own
//! blanket with `CoSetProxyBlanket`. WMI delivers events to a plain in-process
//! sink under the process's default COM security, which lets the local
//! `SYSTEM` WMI service call back, so no `IUnsecuredApartment` (and no extra
//! `unsecapp.exe` process) is needed. See `wmi_event_reaches_a_plain_sink`.

use std::collections::HashMap;

use anyhow::{anyhow, Context as _};
use windows::core::{BSTR, PCWSTR};
use windows::Win32::Devices::Display::{
    DestroyPhysicalMonitors, DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes,
    GetMonitorBrightness, GetNumberOfPhysicalMonitorsFromHMONITOR, GetPhysicalMonitorsFromHMONITOR,
    QueryDisplayConfig, SetMonitorBrightness, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
    DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
    DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED,
    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS,
    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME,
    DISPLAYCONFIG_VIDEO_OUTPUT_TECHNOLOGY, PHYSICAL_MONITOR, QDC_ONLY_ACTIVE_PATHS,
};
use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoSetProxyBlanket, CLSCTX_INPROC_SERVER, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL,
    RPC_C_IMP_LEVEL_IMPERSONATE,
};
use windows::Win32::System::Ole::{
    SafeArrayAccessData, SafeArrayGetLBound, SafeArrayGetUBound, SafeArrayUnaccessData,
};
use windows::Win32::System::Rpc::{RPC_C_AUTHN_WINNT, RPC_C_AUTHZ_NONE};
use windows::Win32::System::Variant::{VARENUM, VARIANT, VT_ARRAY, VT_NULL, VT_UI1};
use windows::Win32::System::Wmi::{
    IWbemClassObject, IWbemLocator, IWbemObjectSink, IWbemObjectSink_Impl, IWbemServices,
    WbemLocator, WBEM_FLAG_FORWARD_ONLY, WBEM_FLAG_RETURN_IMMEDIATELY,
    WBEM_FLAG_RETURN_WBEM_COMPLETE, WBEM_GENERIC_FLAG_TYPE, WBEM_INFINITE,
};
use windows_core::{implement, w, BOOL};

use super::{Context, Service, Waker};

/// Brightness of every display that can be controlled.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct BrightnessState {
    /// The built-in panel first, then external monitors left to right. Empty
    /// when nothing can be controlled (the bar hides the widget).
    pub displays: Vec<DisplayBrightness>,
}

/// One display's brightness.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DisplayBrightness {
    /// Stable while the display stays connected; pass it back in
    /// [`BrightnessCommand::Set`].
    pub id: String,
    /// "Built-in display", or the monitor's name ("DELL U2720Q").
    pub name: String,
    /// 0..=100.
    pub percent: u8,
    /// The laptop's own panel (WMI), as opposed to a DDC/CI monitor.
    pub internal: bool,
}

/// What the UI can ask the brightness provider.
#[derive(Debug, Clone, PartialEq)]
pub enum BrightnessCommand {
    /// Set one display, by [`DisplayBrightness::id`]. A panel that only
    /// supports some levels gets the nearest one.
    Set {
        /// The display.
        id: String,
        /// 0..=100 (larger values are clamped).
        percent: u8,
    },
    /// Change every display by `delta` percent, clamped to 0..=100. A step
    /// always moves a display by at least one of its own levels.
    Step {
        /// Percent to add (negative to dim).
        delta: i8,
    },
    /// Re-read external (DDC/CI) monitors: they send no change events and
    /// may have been plugged in or adjusted with their own buttons.
    Refresh,
}

/// The brightness provider (see the module docs).
pub struct Brightness {
    /// `None` when WMI or its brightness classes are missing (desktops).
    wmi: Option<Wmi>,
    /// Built-in panels as last read.
    panels: Vec<Panel>,
    /// DDC/CI monitors, with their open handles.
    ddc: Ddc,
}

/// The one wake tag: a WMI brightness event.
const WAKE_WMI: usize = 1;

/// What we display for the laptop's panel.
const BUILT_IN_NAME: &str = "Built-in display";

impl Service for Brightness {
    type State = BrightnessState;
    type Command = BrightnessCommand;
    const NAME: &'static str = "brightness";

    fn start(cx: &Context<BrightnessState>) -> anyhow::Result<Self> {
        let mut wmi = match Wmi::connect("root\\WMI") {
            Ok(wmi) => Some(wmi),
            Err(e) => {
                tracing::debug!("brightness: WMI unavailable: {e:#}");
                None
            }
        };
        let panels = match &wmi {
            Some(w) => read_panels(w).unwrap_or_else(|e| {
                // No `WmiMonitorBrightness` instances: no built-in panel.
                tracing::debug!("brightness: no built-in panel: {e:#}");
                Vec::new()
            }),
            None => Vec::new(),
        };
        if panels.is_empty() {
            wmi = None;
        } else if let Some(w) = &mut wmi {
            // Without events the panel would still be read after our own
            // sets and on Refresh, so a failure only degrades it.
            if let Err(e) = w.subscribe(
                "SELECT * FROM WmiMonitorBrightnessEvent",
                cx.waker(),
                WAKE_WMI,
            ) {
                tracing::warn!("brightness: cannot follow panel changes: {e:#}");
            }
        }

        let mut this = Brightness {
            wmi,
            panels,
            ddc: Ddc::default(),
        };
        this.ddc.refresh();
        this.publish(cx);
        Ok(this)
    }

    fn wake(&mut self, tag: usize, cx: &Context<BrightnessState>) {
        if tag == WAKE_WMI {
            self.reread_panels();
            self.publish(cx);
        }
    }

    fn command(&mut self, command: BrightnessCommand, cx: &Context<BrightnessState>) {
        match command {
            BrightnessCommand::Set { id, percent } => {
                let percent = percent.min(100);
                if let Some(i) = self.panels.iter().position(|p| p.instance == id) {
                    let level = set_level(&self.panels[i].levels, self.panels[i].percent, percent);
                    self.set_panel(i, level);
                } else if self.ddc.monitors.iter().any(|m| m.id == id) {
                    self.ddc.set(&id, |m| set_raw(m.min, m.max, m.raw, percent));
                } else {
                    tracing::debug!(id, "brightness: no such display");
                }
            }
            BrightnessCommand::Step { delta } => {
                if delta == 0 {
                    return;
                }
                for i in 0..self.panels.len() {
                    // `set_panel` re-reads, which can drop a panel.
                    let Some(p) = self.panels.get(i) else { break };
                    let level = step_level(&p.levels, p.percent, delta);
                    if level != p.percent {
                        self.set_panel(i, level);
                    }
                }
                let ids: Vec<String> = self.ddc.monitors.iter().map(|m| m.id.clone()).collect();
                for id in ids {
                    self.ddc.set(&id, |m| step_raw(m.min, m.max, m.raw, delta));
                }
            }
            BrightnessCommand::Refresh => {
                self.reread_panels();
                self.ddc.refresh();
            }
        }
        self.publish(cx);
    }
}

impl Brightness {
    fn publish(&self, cx: &Context<BrightnessState>) {
        let panels: Vec<(String, u8)> = self
            .panels
            .iter()
            .map(|p| (p.instance.clone(), p.percent))
            .collect();
        let monitors: Vec<MonitorReading> = self
            .ddc
            .monitors
            .iter()
            .map(|m| MonitorReading {
                id: m.id.clone(),
                name: m.name.clone(),
                percent: raw_to_percent(m.min, m.max, m.raw),
                position: m.position,
            })
            .collect();
        cx.publish(build_state(&panels, &monitors));
    }

    fn reread_panels(&mut self) {
        let Some(wmi) = &self.wmi else { return };
        match read_panels(wmi) {
            Ok(panels) => self.panels = panels,
            Err(e) => tracing::warn!("brightness: reading the built-in panel: {e:#}"),
        }
    }

    /// Set panel `i` to `level` and re-read it (the driver may round).
    fn set_panel(&mut self, i: usize, level: u8) {
        let Some(wmi) = &self.wmi else { return };
        let instance = self.panels[i].instance.clone();
        match set_panel_brightness(wmi, &instance, level) {
            Ok(()) => {
                tracing::debug!(instance, level, "brightness: set the built-in panel");
                self.panels[i].percent = level;
            }
            Err(e) => tracing::warn!(instance, "brightness: setting the built-in panel: {e:#}"),
        }
        self.reread_panels();
    }
}

// ---------------------------------------------------------------------------
// Pure logic: level mapping, steps, ordering, names.

/// A built-in panel's levels: the `Level` array, cleaned up. Empty means
/// "every percent" (a panel that reports no levels).
fn clean_levels(raw: &[u8]) -> Vec<u8> {
    let mut levels: Vec<u8> = raw.iter().map(|&l| l.min(100)).collect();
    levels.sort_unstable();
    levels.dedup();
    levels
}

/// The supported level nearest `percent` (ties go up).
fn nearest_level(levels: &[u8], percent: u8) -> u8 {
    levels
        .iter()
        .copied()
        .min_by_key(|&l| ((l as i16 - percent as i16).abs(), std::cmp::Reverse(l)))
        .unwrap_or(percent)
}

/// The level to set for a [`BrightnessCommand::Set`]: the current one when
/// asked for the current percent (so a no-op set never nudges the panel to
/// another level), else the nearest supported one.
fn set_level(levels: &[u8], current: u8, percent: u8) -> u8 {
    if percent == current {
        current
    } else {
        nearest_level(levels, percent)
    }
}

/// `current + delta`, clamped to 0..=100.
fn step_percent(current: u8, delta: i8) -> u8 {
    (current as i16 + delta as i16).clamp(0, 100) as u8
}

/// The level after a step. A step smaller than the gap between the panel's
/// levels still moves to the next level in its direction, so the keys never
/// get stuck on a panel with coarse levels.
fn step_level(levels: &[u8], current: u8, delta: i8) -> u8 {
    let target = nearest_level(levels, step_percent(current, delta));
    if delta == 0 || target != current {
        return target;
    }
    let next = if delta > 0 {
        levels.iter().copied().find(|&l| l > current)
    } else {
        levels.iter().rev().copied().find(|&l| l < current)
    };
    next.unwrap_or(current)
}

/// A DDC/CI value as a percent of the monitor's range.
fn raw_to_percent(min: u32, max: u32, raw: u32) -> u8 {
    if max <= min {
        return 100;
    }
    let raw = raw.clamp(min, max);
    ((u64::from(raw - min) * 100 + u64::from(max - min) / 2) / u64::from(max - min)) as u8
}

/// A percent as a DDC/CI value in the monitor's range.
fn percent_to_raw(min: u32, max: u32, percent: u8) -> u32 {
    if max <= min {
        return min;
    }
    let percent = u64::from(percent.min(100));
    min + ((u64::from(max - min) * percent + 50) / 100) as u32
}

/// The DDC/CI value for a [`BrightnessCommand::Set`]: the current value when
/// asked for the current percent (a monitor with a range other than 0..=100
/// does not round-trip exactly), else the percent mapped to the range.
fn set_raw(min: u32, max: u32, raw: u32, percent: u8) -> u32 {
    if raw_to_percent(min, max, raw) == percent.min(100) {
        raw
    } else {
        percent_to_raw(min, max, percent)
    }
}

/// The DDC/CI value after a step: at least one unit in the step's direction.
fn step_raw(min: u32, max: u32, raw: u32, delta: i8) -> u32 {
    let percent = step_percent(raw_to_percent(min, max, raw), delta);
    let target = percent_to_raw(min, max, percent);
    if delta > 0 && target <= raw {
        (raw + 1).min(max.max(min))
    } else if delta < 0 && target >= raw {
        raw.saturating_sub(1).max(min)
    } else {
        target
    }
}

/// A DDC/CI monitor as the snapshot needs it.
#[derive(Debug, Clone, PartialEq)]
struct MonitorReading {
    id: String,
    name: String,
    percent: u8,
    /// Top-left corner on the desktop, for left-to-right order.
    position: (i32, i32),
}

/// The snapshot: built-in panels (instance, percent) first, then monitors
/// left to right (top to bottom on a tie). Repeated names get " (2)", " (3)".
fn build_state(panels: &[(String, u8)], monitors: &[MonitorReading]) -> BrightnessState {
    let mut monitors: Vec<&MonitorReading> = monitors.iter().collect();
    monitors.sort_by_key(|m| (m.position.0, m.position.1));
    let mut displays: Vec<DisplayBrightness> = panels
        .iter()
        .map(|(id, percent)| DisplayBrightness {
            id: id.clone(),
            name: BUILT_IN_NAME.to_string(),
            percent: (*percent).min(100),
            internal: true,
        })
        .chain(monitors.into_iter().map(|m| DisplayBrightness {
            id: m.id.clone(),
            name: m.name.clone(),
            percent: m.percent.min(100),
            internal: false,
        }))
        .collect();
    number_duplicate_names(&mut displays);
    BrightnessState { displays }
}

/// "DELL U2720Q", "DELL U2720Q" → "DELL U2720Q", "DELL U2720Q (2)".
fn number_duplicate_names(displays: &mut [DisplayBrightness]) {
    let mut totals: HashMap<String, usize> = HashMap::new();
    for d in displays.iter() {
        *totals.entry(d.name.clone()).or_default() += 1;
    }
    let mut seen: HashMap<String, usize> = HashMap::new();
    for d in displays.iter_mut() {
        if totals[&d.name] < 2 {
            continue;
        }
        let n = seen.entry(d.name.clone()).or_default();
        *n += 1;
        if *n > 1 {
            d.name = format!("{} ({n})", d.name);
        }
    }
}

/// An external monitor's name: the EDID friendly name from DisplayConfig,
/// else dxva2's physical monitor description, else a generic one.
fn external_name(friendly: &str, description: &str) -> String {
    [friendly, description]
        .iter()
        .map(|s| s.trim())
        .find(|s| !s.is_empty())
        .unwrap_or("External display")
        .to_string()
}

/// A NUL-terminated UTF-16 buffer as a string.
fn from_wide(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

// ---------------------------------------------------------------------------
// Built-in panel: WMI.

/// A built-in panel as last read.
#[derive(Debug, Clone, PartialEq)]
struct Panel {
    /// `InstanceName`, also the display id.
    instance: String,
    percent: u8,
    /// Supported percents, ascending (empty: any).
    levels: Vec<u8>,
}

/// A WMI namespace connection, and the event subscription to cancel on drop.
struct Wmi {
    services: IWbemServices,
    sink: Option<IWbemObjectSink>,
}

impl Wmi {
    fn connect(namespace: &str) -> anyhow::Result<Self> {
        unsafe {
            let locator: IWbemLocator = CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER)
                .context("creating the WMI locator")?;
            let services = locator
                .ConnectServer(
                    &BSTR::from(namespace),
                    &BSTR::new(),
                    &BSTR::new(),
                    &BSTR::new(),
                    0,
                    &BSTR::new(),
                    None,
                )
                .with_context(|| format!("connecting to WMI {namespace}"))?;
            // Our own blanket on this proxy, instead of the process-wide
            // CoInitializeSecurity (the bar's to set).
            CoSetProxyBlanket(
                &services,
                RPC_C_AUTHN_WINNT,
                RPC_C_AUTHZ_NONE,
                PCWSTR::null(),
                RPC_C_AUTHN_LEVEL_CALL,
                RPC_C_IMP_LEVEL_IMPERSONATE,
                None,
                EOAC_NONE,
            )
            .context("CoSetProxyBlanket on IWbemServices")?;
            Ok(Wmi {
                services,
                sink: None,
            })
        }
    }

    /// Run a WQL query and collect the objects.
    fn query(&self, wql: &str) -> anyhow::Result<Vec<IWbemClassObject>> {
        let mut out = Vec::new();
        unsafe {
            let rows = self
                .services
                .ExecQuery(
                    &BSTR::from("WQL"),
                    &BSTR::from(wql),
                    WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
                    None,
                )
                .with_context(|| format!("WMI query {wql:?}"))?;
            loop {
                let mut objects = [None];
                let mut returned = 0u32;
                rows.Next(WBEM_INFINITE, &mut objects, &mut returned)
                    .ok()
                    .with_context(|| format!("WMI query {wql:?}"))?;
                if returned == 0 {
                    break;
                }
                out.extend(objects[0].take());
            }
        }
        Ok(out)
    }

    /// Follow a WQL event query: each event wakes the worker with `tag`.
    /// Cancelled on drop.
    fn subscribe(&mut self, wql: &str, waker: Waker, tag: usize) -> anyhow::Result<()> {
        let sink: IWbemObjectSink = EventSink { waker, tag }.into();
        unsafe {
            self.services
                .ExecNotificationQueryAsync(
                    &BSTR::from("WQL"),
                    &BSTR::from(wql),
                    WBEM_GENERIC_FLAG_TYPE(0),
                    None,
                    &sink,
                )
                .with_context(|| format!("WMI event query {wql:?}"))?;
        }
        self.sink = Some(sink);
        Ok(())
    }
}

impl Drop for Wmi {
    fn drop(&mut self) {
        if let Some(sink) = self.sink.take() {
            if let Err(e) = unsafe { self.services.CancelAsyncCall(&sink) } {
                tracing::debug!("brightness: CancelAsyncCall: {e}");
            }
        }
    }
}

/// Receives WMI events on a COM (RPC) thread. Only wakes the worker.
#[implement(IWbemObjectSink)]
struct EventSink {
    waker: Waker,
    tag: usize,
}

impl IWbemObjectSink_Impl for EventSink_Impl {
    fn Indicate(
        &self,
        _count: i32,
        _objects: *const Option<IWbemClassObject>,
    ) -> windows_core::Result<()> {
        self.waker.wake(self.tag);
        Ok(())
    }

    fn SetStatus(
        &self,
        _flags: i32,
        _result: windows_core::HRESULT,
        _param: &BSTR,
        _object: windows_core::Ref<'_, IWbemClassObject>,
    ) -> windows_core::Result<()> {
        // Sent when the subscription ends (cancelled on drop, or the WMI
        // service stopped); nothing to do either way.
        Ok(())
    }
}

/// Every active built-in panel.
fn read_panels(wmi: &Wmi) -> anyhow::Result<Vec<Panel>> {
    let rows = wmi
        .query("SELECT InstanceName, CurrentBrightness, Level, Active FROM WmiMonitorBrightness")?;
    let mut panels = Vec::new();
    for row in rows {
        unsafe {
            if !get(&row, w!("Active"))
                .and_then(|v| bool::try_from(&v).ok())
                .unwrap_or(true)
            {
                continue;
            }
            let Some(instance) = get(&row, w!("InstanceName"))
                .and_then(|v| BSTR::try_from(&v).ok())
                .map(|s| s.to_string())
            else {
                continue;
            };
            let Some(current) =
                get(&row, w!("CurrentBrightness")).and_then(|v| u32::try_from(&v).ok())
            else {
                continue;
            };
            let levels = get(&row, w!("Level"))
                .map(|v| u8_array(&v))
                .unwrap_or_default();
            panels.push(Panel {
                instance,
                percent: current.min(100) as u8,
                levels: clean_levels(&levels),
            });
        }
    }
    Ok(panels)
}

/// `WmiMonitorBrightnessMethods.WmiSetBrightness(Timeout = 0, Brightness)`
/// on the panel `instance`.
fn set_panel_brightness(wmi: &Wmi, instance: &str, percent: u8) -> anyhow::Result<()> {
    unsafe {
        let methods = wmi.query("SELECT __PATH, InstanceName FROM WmiMonitorBrightnessMethods")?;
        let path = methods
            .iter()
            .find(|m| {
                get(m, w!("InstanceName"))
                    .and_then(|v| BSTR::try_from(&v).ok())
                    .is_some_and(|s| s == instance)
            })
            .and_then(|m| get(m, w!("__PATH")))
            .and_then(|v| BSTR::try_from(&v).ok())
            .ok_or_else(|| anyhow!("no WmiMonitorBrightnessMethods for {instance}"))?;

        let mut class = None;
        wmi.services
            .GetObject(
                &BSTR::from("WmiMonitorBrightnessMethods"),
                WBEM_FLAG_RETURN_WBEM_COMPLETE,
                None,
                Some(&mut class),
                None,
            )
            .context("WmiMonitorBrightnessMethods class")?;
        let class: IWbemClassObject = class.context("WmiMonitorBrightnessMethods class")?;
        let mut signature = None;
        class
            .GetMethod(
                w!("WmiSetBrightness"),
                0,
                &mut signature,
                std::ptr::null_mut(),
            )
            .context("WmiSetBrightness signature")?;
        let signature: IWbemClassObject = signature.context("WmiSetBrightness signature")?;
        let params = signature.SpawnInstance(0)?;
        // CIM uint32 travels as VT_I4, uint8 as VT_UI1. Timeout 0: no
        // transition time.
        params.Put(w!("Timeout"), 0, &VARIANT::from(0i32), 0)?;
        params.Put(w!("Brightness"), 0, &VARIANT::from(percent.min(100)), 0)?;
        wmi.services
            .ExecMethod(
                &path,
                &BSTR::from("WmiSetBrightness"),
                WBEM_GENERIC_FLAG_TYPE(0),
                None,
                &params,
                None,
                None,
            )
            .context("WmiSetBrightness")?;
    }
    Ok(())
}

/// A property of a WMI object; `None` when missing or null.
unsafe fn get(object: &IWbemClassObject, name: PCWSTR) -> Option<VARIANT> {
    let mut value = VARIANT::default();
    object.Get(name, 0, &mut value, None, None).ok()?;
    (!value.is_empty() && value.vt() != VT_NULL).then_some(value)
}

/// A `uint8[]` property (`VT_ARRAY | VT_UI1`).
unsafe fn u8_array(value: &VARIANT) -> Vec<u8> {
    if value.vt() != VARENUM(VT_ARRAY.0 | VT_UI1.0) {
        return Vec::new();
    }
    let array = value.Anonymous.Anonymous.Anonymous.parray;
    if array.is_null() {
        return Vec::new();
    }
    let (Ok(lower), Ok(upper)) = (SafeArrayGetLBound(array, 1), SafeArrayGetUBound(array, 1))
    else {
        return Vec::new();
    };
    let len = (upper - lower + 1).max(0) as usize;
    let mut data = std::ptr::null_mut();
    if len == 0 || SafeArrayAccessData(array, &mut data).is_err() {
        return Vec::new();
    }
    let out = std::slice::from_raw_parts(data as *const u8, len).to_vec();
    let _ = SafeArrayUnaccessData(array);
    out
}

// ---------------------------------------------------------------------------
// External monitors: DDC/CI.

/// The DDC/CI monitors that answered, and every physical-monitor handle
/// opened for them (destroyed on refresh and drop).
#[derive(Default)]
struct Ddc {
    monitors: Vec<DdcMonitor>,
    handles: Vec<PHYSICAL_MONITOR>,
}

struct DdcMonitor {
    id: String,
    name: String,
    handle: windows::Win32::Foundation::HANDLE,
    min: u32,
    max: u32,
    /// The last value read or successfully set.
    raw: u32,
    position: (i32, i32),
}

/// A display path's target, keyed in [`display_targets`] by GDI device name.
#[derive(Debug, Clone)]
struct Target {
    friendly: String,
    device_path: String,
    internal: bool,
}

impl Ddc {
    /// Re-enumerate monitors and read each over DDC/CI (slow).
    fn refresh(&mut self) {
        self.close();
        let targets = display_targets();
        for monitor in enum_monitors() {
            let Some((device, position)) = monitor_device(monitor) else {
                continue;
            };
            let targets = targets.get(&device).map(Vec::as_slice).unwrap_or(&[]);
            if !targets.is_empty() && targets.iter().all(|t| t.internal) {
                // The built-in panel: WMI's, and it does not speak DDC/CI.
                tracing::debug!(device, "brightness: built-in panel, not DDC/CI");
                continue;
            }
            let physical = physical_monitors(monitor);
            // Clone mode puts several targets on one HMONITOR; pair them
            // with physical monitors only when the counts agree.
            let paired = targets.len() == physical.len();
            for (i, pm) in physical.iter().enumerate() {
                let target = paired.then(|| &targets[i]);
                if target.is_some_and(|t| t.internal) {
                    continue;
                }
                let description = from_wide(&{ pm.szPhysicalMonitorDescription });
                let name = external_name(target.map_or("", |t| &t.friendly), &description);
                let id = match target {
                    Some(t) if !t.device_path.is_empty() => t.device_path.clone(),
                    _ => format!("{device}#{i}"),
                };
                let (mut min, mut cur, mut max) = (0u32, 0u32, 0u32);
                if unsafe {
                    GetMonitorBrightness(pm.hPhysicalMonitor, &mut min, &mut cur, &mut max)
                } == 0
                {
                    tracing::debug!(name, "brightness: no DDC/CI brightness");
                    continue;
                }
                tracing::debug!(name, min, cur, max, "brightness: DDC/CI monitor");
                self.monitors.push(DdcMonitor {
                    id,
                    name,
                    handle: pm.hPhysicalMonitor,
                    min,
                    max,
                    raw: cur,
                    position,
                });
            }
            self.handles.extend(physical);
        }
    }

    /// Set monitor `id` to `value(monitor)`. On failure (a stale handle after
    /// a display change, a busy monitor) re-enumerate and try once more.
    fn set(&mut self, id: &str, value: impl Fn(&DdcMonitor) -> u32) {
        for attempt in 0..2 {
            let Some(m) = self.monitors.iter_mut().find(|m| m.id == id) else {
                return;
            };
            let raw = value(m);
            if raw == m.raw && attempt == 0 {
                // Already there; DDC/CI writes are slow, skip it. (Exactly
                // the current value is the only set a no-op ever sends.)
                return;
            }
            if unsafe { SetMonitorBrightness(m.handle, raw) } != 0 {
                // Monitors often answer a read right after a write with the
                // old value, so keep what we wrote.
                m.raw = raw;
                return;
            }
            tracing::debug!(id, attempt, "brightness: SetMonitorBrightness failed");
            if attempt == 0 {
                self.refresh();
            }
        }
    }

    fn close(&mut self) {
        self.monitors.clear();
        if !self.handles.is_empty() {
            let _ = unsafe { DestroyPhysicalMonitors(&self.handles) };
            self.handles.clear();
        }
    }
}

impl Drop for Ddc {
    fn drop(&mut self) {
        self.close();
    }
}

fn enum_monitors() -> Vec<HMONITOR> {
    unsafe extern "system" fn collect(
        monitor: HMONITOR,
        _: HDC,
        _: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let monitors = unsafe { &mut *(data.0 as *mut Vec<HMONITOR>) };
        monitors.push(monitor);
        true.into()
    }
    let mut monitors: Vec<HMONITOR> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(&mut monitors as *mut Vec<HMONITOR> as isize),
        );
    }
    monitors
}

/// A monitor's GDI device name (`\\.\DISPLAY1`) and top-left corner.
fn monitor_device(monitor: HMONITOR) -> Option<(String, (i32, i32))> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    unsafe { GetMonitorInfoW(monitor, &mut info.monitorInfo) }
        .as_bool()
        .then(|| {
            let r = info.monitorInfo.rcMonitor;
            (from_wide(&info.szDevice), (r.left, r.top))
        })
}

/// The physical monitors behind an `HMONITOR` (handles the caller destroys).
fn physical_monitors(monitor: HMONITOR) -> Vec<PHYSICAL_MONITOR> {
    let mut count = 0u32;
    if unsafe { GetNumberOfPhysicalMonitorsFromHMONITOR(monitor, &mut count) }.is_err()
        || count == 0
    {
        return Vec::new();
    }
    let mut physical = vec![PHYSICAL_MONITOR::default(); count as usize];
    match unsafe { GetPhysicalMonitorsFromHMONITOR(monitor, &mut physical) } {
        Ok(()) => physical,
        Err(e) => {
            tracing::debug!("brightness: GetPhysicalMonitorsFromHMONITOR: {e}");
            Vec::new()
        }
    }
}

fn is_internal(technology: DISPLAYCONFIG_VIDEO_OUTPUT_TECHNOLOGY) -> bool {
    [
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS,
    ]
    .contains(&technology)
}

/// Active display paths' targets (name, device path, built-in or not),
/// grouped by their source's GDI device name, in path order.
fn display_targets() -> HashMap<String, Vec<Target>> {
    let mut out: HashMap<String, Vec<Target>> = HashMap::new();
    let mut paths: Vec<DISPLAYCONFIG_PATH_INFO> = Vec::new();
    let mut modes: Vec<DISPLAYCONFIG_MODE_INFO> = Vec::new();
    // The topology can change between sizing and querying; retry a few times.
    for _ in 0..3 {
        let (mut np, mut nm) = (0u32, 0u32);
        if unsafe { GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm) }
            != ERROR_SUCCESS
        {
            return out;
        }
        paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
        modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
        let status = unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut np,
                paths.as_mut_ptr(),
                &mut nm,
                modes.as_mut_ptr(),
                None,
            )
        };
        if status == ERROR_SUCCESS {
            paths.truncate(np as usize);
            break;
        }
        paths.clear();
        if status != ERROR_INSUFFICIENT_BUFFER {
            break;
        }
    }
    drop(modes);

    for path in &paths {
        let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: path.sourceInfo.adapterId,
                id: path.sourceInfo.id,
            },
            ..Default::default()
        };
        if unsafe { DisplayConfigGetDeviceInfo(&mut source.header) } != 0 {
            continue;
        }
        let mut target = DISPLAYCONFIG_TARGET_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                size: std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
                adapterId: path.targetInfo.adapterId,
                id: path.targetInfo.id,
            },
            ..Default::default()
        };
        let named = unsafe { DisplayConfigGetDeviceInfo(&mut target.header) } == 0;
        out.entry(from_wide(&source.viewGdiDeviceName))
            .or_default()
            .push(Target {
                friendly: if named {
                    from_wide(&target.monitorFriendlyDeviceName)
                } else {
                    String::new()
                },
                device_path: if named {
                    from_wide(&target.monitorDevicePath)
                } else {
                    String::new()
                },
                internal: is_internal(path.targetInfo.outputTechnology),
            });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_are_sorted_deduped_and_capped() {
        assert_eq!(clean_levels(&[50, 0, 100, 50, 120]), vec![0, 50, 100]);
        assert_eq!(clean_levels(&[]), Vec::<u8>::new());
    }

    #[test]
    fn nearest_level_snaps_and_ties_go_up() {
        let levels = [0, 10, 20, 40, 100];
        assert_eq!(nearest_level(&levels, 12), 10);
        assert_eq!(nearest_level(&levels, 15), 20);
        assert_eq!(nearest_level(&levels, 30), 40);
        assert_eq!(nearest_level(&levels, 71), 100);
        // No levels: any percent.
        assert_eq!(nearest_level(&[], 37), 37);
    }

    #[test]
    fn setting_the_current_percent_keeps_the_level() {
        // A panel stuck between levels (a driver can report one) is not
        // nudged by a no-op set.
        assert_eq!(set_level(&[0, 50, 100], 37, 37), 37);
        assert_eq!(set_level(&[0, 50, 100], 37, 60), 50);
        assert_eq!(set_raw(0, 255, 128, raw_to_percent(0, 255, 128)), 128);
        assert_eq!(set_raw(0, 100, 40, 70), 70);
    }

    #[test]
    fn steps_clamp_and_always_move() {
        assert_eq!(step_percent(95, 10), 100);
        assert_eq!(step_percent(3, -10), 0);
        assert_eq!(step_percent(50, 0), 50);

        let fine: Vec<u8> = (0..=100).collect();
        assert_eq!(step_level(&fine, 50, 5), 55);
        assert_eq!(step_level(&fine, 98, 5), 100);
        assert_eq!(step_level(&fine, 2, -5), 0);
        assert_eq!(step_level(&fine, 100, 5), 100);

        // Coarse levels: a 5% step still reaches the next level.
        let coarse = [0, 25, 50, 75, 100];
        assert_eq!(step_level(&coarse, 50, 5), 75);
        assert_eq!(step_level(&coarse, 50, -5), 25);
        assert_eq!(step_level(&coarse, 100, 5), 100);
        assert_eq!(step_level(&coarse, 0, -5), 0);
        assert_eq!(step_level(&coarse, 50, 0), 50);
        // No levels reported: plain clamped arithmetic.
        assert_eq!(step_level(&[], 50, -7), 43);
    }

    #[test]
    fn ddc_values_map_to_percents_and_back() {
        assert_eq!(raw_to_percent(0, 100, 42), 42);
        assert_eq!(raw_to_percent(0, 255, 255), 100);
        assert_eq!(raw_to_percent(0, 255, 128), 50);
        assert_eq!(raw_to_percent(10, 20, 15), 50);
        assert_eq!(raw_to_percent(10, 20, 5), 0); // out of range: clamped
        assert_eq!(raw_to_percent(5, 5, 5), 100); // degenerate range
        assert_eq!(percent_to_raw(0, 100, 42), 42);
        assert_eq!(percent_to_raw(0, 255, 50), 128);
        assert_eq!(percent_to_raw(10, 20, 100), 20);
        assert_eq!(percent_to_raw(0, 100, 200), 100);
        for p in 0..=100 {
            assert_eq!(raw_to_percent(0, 100, percent_to_raw(0, 100, p)), p);
        }
    }

    #[test]
    fn ddc_steps_move_at_least_one_unit() {
        assert_eq!(step_raw(0, 100, 50, 5), 55);
        assert_eq!(step_raw(0, 100, 98, 5), 100);
        assert_eq!(step_raw(0, 100, 100, 5), 100);
        assert_eq!(step_raw(0, 100, 0, -5), 0);
        // A 0..=10 monitor: 5% would round back to the same unit.
        assert_eq!(step_raw(0, 10, 5, 4), 6);
        assert_eq!(step_raw(0, 10, 5, -4), 4);
        assert_eq!(step_raw(0, 10, 10, 4), 10);
    }

    fn monitor(id: &str, name: &str, percent: u8, x: i32) -> MonitorReading {
        MonitorReading {
            id: id.into(),
            name: name.into(),
            percent,
            position: (x, 0),
        }
    }

    #[test]
    fn snapshot_puts_the_panel_first_then_monitors_left_to_right() {
        let state = build_state(
            &[("DISPLAY\\BOE0C19\\1_0".into(), 80)],
            &[
                monitor("right", "LG UltraFine", 30, 1920),
                monitor("left", "DELL U2720Q", 60, -2560),
            ],
        );
        let summary: Vec<(&str, &str, u8, bool)> = state
            .displays
            .iter()
            .map(|d| (d.id.as_str(), d.name.as_str(), d.percent, d.internal))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("DISPLAY\\BOE0C19\\1_0", "Built-in display", 80, true),
                ("left", "DELL U2720Q", 60, false),
                ("right", "LG UltraFine", 30, false),
            ]
        );
        assert_eq!(build_state(&[], &[]), BrightnessState::default());
    }

    #[test]
    fn duplicate_names_are_numbered() {
        let state = build_state(
            &[],
            &[
                monitor("a", "DELL U2720Q", 50, 0),
                monitor("b", "DELL U2720Q", 50, 2560),
                monitor("c", "LG", 50, 5120),
            ],
        );
        let names: Vec<&str> = state.displays.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["DELL U2720Q", "DELL U2720Q (2)", "LG"]);
    }

    #[test]
    fn external_names_fall_back() {
        assert_eq!(
            external_name("DELL U2720Q", "Generic PnP Monitor"),
            "DELL U2720Q"
        );
        assert_eq!(
            external_name("  ", "Generic PnP Monitor"),
            "Generic PnP Monitor"
        );
        assert_eq!(external_name("", ""), "External display");
    }

    #[test]
    fn wide_strings_stop_at_nul() {
        let mut buf = [0u16; 8];
        for (i, c) in "AB".encode_utf16().enumerate() {
            buf[i] = c;
        }
        assert_eq!(from_wide(&buf), "AB");
        assert_eq!(from_wide(&[0x43, 0x44]), "CD");
    }

    /// The event path the panel relies on, checked with an event anyone can
    /// cause: WMI calls a plain in-process sink back without this process
    /// calling `CoInitializeSecurity`. Ignored by default: it needs the WMI
    /// service and polls it for a second. Run with `-- --ignored`.
    #[test]
    #[ignore]
    fn wmi_event_reaches_a_plain_sink() {
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};
        use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
        use windows::Win32::System::Threading::GetCurrentThreadId;
        use windows::Win32::UI::WindowsAndMessaging::{PeekMessageW, MSG, PM_REMOVE};

        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let woken = Arc::new(Mutex::new(false));
        {
            let mut wmi = Wmi::connect("root\\cimv2").unwrap();
            let waker = Waker {
                thread_id: unsafe { GetCurrentThreadId() },
            };
            // Create this thread's message queue before anything posts to it.
            let mut msg = MSG::default();
            let _ = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) };
            wmi.subscribe(
                "SELECT * FROM __InstanceCreationEvent WITHIN 0.5 \
                 WHERE TargetInstance ISA 'Win32_Process'",
                waker,
                42,
            )
            .unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                let _ = std::process::Command::new("cmd")
                    .args(["/c", "exit"])
                    .status();
                std::thread::sleep(Duration::from_millis(300));
                while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                    if msg.lParam.0 == 42 {
                        *woken.lock().unwrap() = true;
                    }
                }
                if *woken.lock().unwrap() {
                    break;
                }
            }
        }
        unsafe { CoUninitialize() };
        assert!(*woken.lock().unwrap(), "no WMI event reached the sink");
    }
}
