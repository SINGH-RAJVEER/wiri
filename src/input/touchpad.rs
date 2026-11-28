//! Precision Touchpad swipes on the existing hotkey pump.
//! HID descriptors, not a vendor-specific packed layout, identify each contact.
use crate::backend::BackendHandle;
use crate::layout::{TilingEngine, WorkspaceDirection};
use parking_lot::RwLock;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use windows::core::w;
use windows::Win32::Devices::HumanInterfaceDevice::*;
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Input::*;
use windows::Win32::UI::WindowsAndMessaging::*;

mod swipe_override;
use swipe_override::{NativeSwipe, SwipeOverride};

#[derive(Debug, Clone, Copy)]
pub struct Contact {
    pub id: u32,
    pub x: f64,
    pub y: f64,
}
#[derive(Debug, Clone, Copy, PartialEq)]
enum Swipe {
    Workspace(WorkspaceDirection),
    Window { next: bool },
    Overview,
    Start,
}

impl Swipe {
    fn native(self) -> NativeSwipe {
        match self {
            Self::Workspace(_) | Self::Window { .. } => NativeSwipe::ThreeFingers,
            Self::Overview => NativeSwipe::FourFingerUp,
            Self::Start => NativeSwipe::FourFingerDown,
        }
    }
}

const SWIPE_DISTANCE: f64 = 45.0;
const AXIS_DOMINANCE: f64 = 1.5;

#[derive(Default)]
struct Recognizer {
    last: BTreeMap<u32, (f64, f64)>,
    net: (f64, f64),
    blocked: bool,
}

impl Recognizer {
    fn frame(&mut self, contacts: &[Contact]) -> Option<Swipe> {
        let count = contacts.len();
        if count < self.last.len() {
            // Commit on the first lift. A fourth finger arriving before that
            // starts a new candidate and discards the three-finger movement.
            let swipe = self.completed_swipe();
            *self = Self {
                blocked: count > 0,
                ..Self::default()
            };
            return swipe;
        }
        if contacts.is_empty() {
            *self = Self::default();
        }
        if self.blocked || count < 3 {
            return None;
        }

        let points: BTreeMap<_, _> = contacts.iter().map(|c| (c.id, (c.x, c.y))).collect();
        if count > 4
            || points.len() != count
            || points
                .values()
                .any(|(x, y)| !x.is_finite() || !y.is_finite())
        {
            self.last.clear();
            self.blocked = true;
            return None;
        }
        if self.last.keys().eq(points.keys()) {
            let (dx, dy) = points.iter().fold((0.0, 0.0), |(dx, dy), (id, (x, y))| {
                let (px, py) = self.last[id];
                (dx + x - px, dy + y - py)
            });
            self.net.0 += dx / count as f64;
            self.net.1 += dy / count as f64;
        } else {
            self.net = (0.0, 0.0);
        }
        self.last = points;
        None
    }

    fn completed_swipe(&self) -> Option<Swipe> {
        let (dx, dy) = self.net;
        let vertical = dy.abs() >= SWIPE_DISTANCE && dy.abs() >= dx.abs() * AXIS_DOMINANCE;
        match self.last.len() {
            3 if vertical => Some(Swipe::Workspace(if dy < 0.0 {
                // Drag the current workspace up to bring the one below into view.
                WorkspaceDirection::Next
            } else {
                WorkspaceDirection::Previous
            })),
            3 if dx.abs() >= SWIPE_DISTANCE && dx.abs() >= dy.abs() * AXIS_DOMINANCE => {
                // Drag the current window left to bring the next one into view.
                Some(Swipe::Window { next: dx < 0.0 })
            }
            4 if vertical => Some(if dy < 0.0 {
                Swipe::Overview
            } else {
                Swipe::Start
            }),
            _ => None,
        }
    }
}

/// Serial/hybrid reports with Contact Count only in the first report of a frame.
#[derive(Default)]
struct Assembly {
    scan: Option<u32>,
    expected: usize,
    contacts: Vec<Contact>,
}
impl Assembly {
    fn push(&mut self, scan: u32, count: usize, contacts: Vec<Contact>) -> Option<Vec<Contact>> {
        if self.scan != Some(scan) || count > 0 {
            self.scan = Some(scan);
            self.expected = count;
            self.contacts.clear();
        }
        // The last report in a frame can have more slots than the count
        // announces. Padding must not be mistaken for extra fingers.
        let remaining = self.expected - self.contacts.len();
        self.contacts.extend(contacts.into_iter().take(remaining));
        if self.contacts.len() == self.expected {
            self.scan = None;
            Some(std::mem::take(&mut self.contacts))
        } else {
            None
        }
    }
}
struct Device {
    data: Vec<usize>,
    ids: Vec<HIDP_VALUE_CAPS>,
    assembly: Assembly,
}
impl Device {
    unsafe fn load(handle: HANDLE) -> Option<Self> {
        let mut len = 0;
        if GetRawInputDeviceInfoW(handle, RIDI_PREPARSEDDATA, None, &mut len) == u32::MAX
            || len == 0
            || len > 65536
        {
            return None;
        }
        let mut data = vec![0usize; (len as usize).div_ceil(std::mem::size_of::<usize>())];
        if GetRawInputDeviceInfoW(
            handle,
            RIDI_PREPARSEDDATA,
            Some(data.as_mut_ptr().cast()),
            &mut len,
        ) == u32::MAX
        {
            return None;
        }
        let ppd = PHIDP_PREPARSED_DATA(data.as_mut_ptr() as isize);
        let mut caps = HIDP_CAPS::default();
        if HidP_GetCaps(ppd, &mut caps) != HIDP_STATUS_SUCCESS
            || caps.UsagePage != 0x0d
            || caps.Usage != 0x05
        {
            return None;
        }
        let mut ids = vec![HIDP_VALUE_CAPS::default(); caps.NumberInputValueCaps as usize];
        let mut count = ids.len() as u16;
        if count == 0
            || HidP_GetValueCaps(HidP_Input, ids.as_mut_ptr(), &mut count, ppd)
                != HIDP_STATUS_SUCCESS
        {
            return None;
        }
        ids.truncate(count as usize);
        ids.retain(|c| {
            c.UsagePage == 0x0d && !c.IsRange.as_bool() && c.Anonymous.NotRange.Usage == 0x51
        });
        if ids.is_empty() {
            return None;
        }
        Some(Self {
            data,
            ids,
            assembly: Assembly::default(),
        })
    }
    unsafe fn value(&self, page: u16, link: u16, usage: u16, report: &[u8]) -> Option<u32> {
        let mut value = 0;
        (HidP_GetUsageValue(
            HidP_Input,
            page,
            link,
            usage,
            &mut value,
            PHIDP_PREPARSED_DATA(self.data.as_ptr() as isize),
            report,
        ) == HIDP_STATUS_SUCCESS)
            .then_some(value)
    }
    unsafe fn coordinate(&self, link: u16, usage: u16, report: &[u8]) -> Option<f64> {
        let mut cap = HIDP_VALUE_CAPS::default();
        let mut n = 1;
        let ppd = PHIDP_PREPARSED_DATA(self.data.as_ptr() as isize);
        if HidP_GetSpecificValueCaps(HidP_Input, 1, link, usage, &mut cap, &mut n, ppd)
            != HIDP_STATUS_SUCCESS
            || cap.LogicalMax <= cap.LogicalMin
        {
            return None;
        }
        let raw = self.value(1, link, usage, report)? as i64;
        Some(
            (raw - cap.LogicalMin as i64) as f64 * 300.0
                / (cap.LogicalMax as i64 - cap.LogicalMin as i64) as f64,
        )
    }
    unsafe fn report(&mut self, report: &[u8], tracking: bool) -> Option<Vec<Contact>> {
        let count = self.value(0x0d, 0, 0x54, report)? as usize;
        if count > 32 {
            return None;
        }
        let scan = self.value(0x0d, 0, 0x56, report).unwrap_or(0);
        let continuation = count == 0 && self.assembly.scan == Some(scan);
        if !tracking && count < 3 && !continuation {
            self.assembly = Assembly::default();
            return None;
        }
        let mut contacts = vec![];
        // Keep inactive entries until frame assembly is complete, then filter them.
        for cap in &self.ids {
            if cap.ReportID != 0 && report.first() != Some(&cap.ReportID) {
                continue;
            }
            let link = cap.LinkCollection;
            let Some(id) = self.value(0x0d, link, 0x51, report) else {
                continue;
            };
            let mut usages = [USAGE_AND_PAGE::default(); 16];
            let mut n = usages.len() as u32;
            let ppd = PHIDP_PREPARSED_DATA(self.data.as_ptr() as isize);
            if HidP_GetUsagesEx(HidP_Input, link, usages.as_mut_ptr(), &mut n, ppd, report)
                != HIDP_STATUS_SUCCESS
            {
                continue;
            }
            let has = |usage| {
                usages[..(n as usize).min(usages.len())]
                    .iter()
                    .any(|u| u.UsagePage == 0x0d && u.Usage == usage)
            };
            let mut confidence_cap = HIDP_BUTTON_CAPS::default();
            let mut confidence_count = 1;
            let has_confidence = HidP_GetSpecificButtonCaps(
                HidP_Input,
                0x0d,
                link,
                0x47,
                &mut confidence_cap,
                &mut confidence_count,
                ppd,
            ) == HIDP_STATUS_SUCCESS;
            let active = has(0x42) && (!has_confidence || has(0x47));
            let x = self.coordinate(link, 0x30, report)?;
            let y = self.coordinate(link, 0x31, report)?;
            contacts.push(Contact {
                id,
                x: if active { x } else { f64::NAN },
                y,
            });
        }
        self.assembly.push(scan, count, contacts).map(|mut c| {
            c.retain(|c| c.x.is_finite());
            c
        })
    }
}
struct Service {
    hwnd: HWND,
    engine: Arc<RwLock<TilingEngine>>,
    backend: BackendHandle,
    devices: HashMap<isize, Option<Device>>,
    recognizer: Recognizer,
    owner: Option<isize>,
    swipe_override: Option<SwipeOverride>,
}
thread_local! { static SERVICE: RefCell<Option<Service>> = const { RefCell::new(None) }; }

pub fn configure(enabled: bool, engine: Arc<RwLock<TilingEngine>>, backend: BackendHandle) {
    if !enabled {
        shutdown();
        return;
    }
    if SERVICE.with(|slot| slot.borrow().is_some()) {
        return;
    }
    restore_swipes();
    unsafe {
        let class = w!("WiriTouchpadRawInput");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassW(&wc);
        let hwnd = match CreateWindowExW(
            Default::default(),
            class,
            class,
            Default::default(),
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            None,
            None,
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!("Precision touchpad HWND failed: {e}");
                return;
            }
        };
        let devices = [RAWINPUTDEVICE {
            usUsagePage: 0x0d,
            usUsage: 0x05,
            dwFlags: RIDEV_INPUTSINK | RIDEV_DEVNOTIFY,
            hwndTarget: hwnd,
        }];
        if let Err(e) =
            RegisterRawInputDevices(&devices, std::mem::size_of::<RAWINPUTDEVICE>() as u32)
        {
            let _ = DestroyWindow(hwnd);
            tracing::warn!("Precision touchpad registration failed: {e}");
            return;
        }
        SERVICE.with(|s| {
            *s.borrow_mut() = Some(Service {
                hwnd,
                engine,
                backend,
                devices: enumerate_devices(),
                recognizer: Recognizer::default(),
                owner: None,
                swipe_override: None,
            })
        });
        tracing::info!("Precision touchpad Raw Input registered");
    }
    refresh_override();
}

unsafe fn enumerate_devices() -> HashMap<isize, Option<Device>> {
    let mut devices = HashMap::new();
    let mut count = 0;
    let size = size_of::<RAWINPUTDEVICELIST>() as u32;
    if GetRawInputDeviceList(None, &mut count, size) == u32::MAX || count == 0 {
        return devices;
    }
    let mut list = vec![RAWINPUTDEVICELIST::default(); count as usize];
    let read = GetRawInputDeviceList(Some(list.as_mut_ptr()), &mut count, size);
    if read != u32::MAX {
        for entry in list
            .into_iter()
            .take(read as usize)
            .filter(|d| d.dwType == RIM_TYPEHID)
        {
            if let Some(device) = Device::load(entry.hDevice) {
                devices.insert(entry.hDevice.0 as isize, Some(device));
            }
        }
    }
    devices
}

fn refresh_override() {
    let (claim, released) = SERVICE.with(|slot| {
        let mut slot = slot.borrow_mut();
        let Some(s) = slot.as_mut() else {
            return (false, None);
        };
        if s.devices.values().any(Option::is_some) {
            (s.swipe_override.is_none(), None)
        } else {
            (false, s.swipe_override.take())
        }
    });
    drop(released);
    if !claim {
        return;
    }
    match SwipeOverride::claim() {
        Ok(Some(swipe_override)) => {
            for swipe in NativeSwipe::ALL {
                if swipe_override.claimed(swipe) {
                    tracing::info!(?swipe, "Wiri touchpad swipe enabled");
                }
            }
            SERVICE.with(|slot| {
                if let Some(s) = slot.borrow_mut().as_mut() {
                    s.swipe_override = Some(swipe_override);
                }
            });
        }
        Ok(None) => {}
        Err(error) => {
            tracing::warn!("Could not override Windows swipes: {error:#}");
        }
    }
}

fn restore_swipes() {
    if let Err(error) = swipe_override::recover() {
        tracing::warn!("Could not restore Windows swipes: {error:#}");
    }
}

fn perform_swipe(
    engine: &RwLock<TilingEngine>,
    backend: &BackendHandle,
    swipe: Swipe,
    open_start: impl FnOnce(),
) {
    let _state_changed = crate::ipc::StateChangeGuard;
    let mut engine = engine.write();
    match swipe {
        Swipe::Overview => {
            engine.enter_overview(backend);
            return;
        }
        Swipe::Start => {
            engine.dismiss_overview(backend);
            drop(engine);
            open_start();
            return;
        }
        _ => {}
    }
    if engine.is_overview() || engine.is_resize_mode() {
        return;
    }
    engine.cancel_composited_transitions(backend);
    let target = engine.resolve_action_target(backend);
    match swipe {
        Swipe::Workspace(direction) => engine.focus_workspace_relative(direction, backend),
        Swipe::Window { next } => {
            engine.focus_workspace_window(next, target.map(|target| target.window), backend);
        }
        Swipe::Overview | Swipe::Start => unreachable!(),
    }
}

fn open_start_menu() {
    if let Err(error) = super::windows_start::open() {
        tracing::warn!("{error}");
    }
}
pub fn shutdown() {
    if let Some(s) = SERVICE.with(|s| s.borrow_mut().take()) {
        unsafe {
            let devices = [RAWINPUTDEVICE {
                usUsagePage: 0x0d,
                usUsage: 0x05,
                dwFlags: RIDEV_REMOVE,
                hwndTarget: HWND::default(),
            }];
            if let Err(e) =
                RegisterRawInputDevices(&devices, std::mem::size_of::<RAWINPUTDEVICE>() as u32)
            {
                tracing::warn!("Precision touchpad unregister failed: {e}");
            }
            let _ = DestroyWindow(s.hwnd);
        }
        tracing::info!("Precision touchpad Raw Input removed");
    } else {
        restore_swipes();
    }
}
unsafe extern "system" fn window_proc(hwnd: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if message == WM_INPUT {
        receive(HRAWINPUT(lp.0 as *mut _));
    } else if message == WM_INPUT_DEVICE_CHANGE {
        SERVICE.with(|slot| {
            if let Some(s) = slot.borrow_mut().as_mut() {
                if wp.0 == GIDC_ARRIVAL as usize {
                    s.devices.insert(lp.0, Device::load(HANDLE(lp.0 as *mut _)));
                } else {
                    s.devices.remove(&lp.0);
                    if s.owner == Some(lp.0) {
                        s.recognizer = Recognizer::default();
                        s.owner = None;
                    }
                }
                super::dispatch::send_work(Box::new(refresh_override));
            }
        });
    }
    // Required for RIM_INPUT cleanup, also harmless for background RIM_INPUTSINK.
    DefWindowProcW(hwnd, message, wp, lp)
}
unsafe fn receive(raw: HRAWINPUT) {
    let header_size = std::mem::size_of::<RAWINPUTHEADER>();
    let mut len = 0;
    if GetRawInputData(raw, RID_INPUT, None, &mut len, header_size as u32) == u32::MAX
        || len < (header_size + 8) as u32
        || len > 1_048_576
    {
        return;
    }
    let mut words = vec![0usize; (len as usize).div_ceil(std::mem::size_of::<usize>())];
    let got = GetRawInputData(
        raw,
        RID_INPUT,
        Some(words.as_mut_ptr().cast()),
        &mut len,
        header_size as u32,
    );
    if got == u32::MAX || got < (header_size + 8) as u32 || got > len {
        return;
    }
    let bytes = std::slice::from_raw_parts(words.as_ptr().cast::<u8>(), got as usize);
    let header = std::ptr::read_unaligned(bytes.as_ptr().cast::<RAWINPUTHEADER>());
    if header.dwType != RIM_TYPEHID.0 {
        return;
    }
    let size = u32::from_ne_bytes(bytes[header_size..header_size + 4].try_into().unwrap()) as usize;
    let count =
        u32::from_ne_bytes(bytes[header_size + 4..header_size + 8].try_into().unwrap()) as usize;
    let Some(end) = size
        .checked_mul(count)
        .and_then(|n| n.checked_add(header_size + 8))
    else {
        return;
    };
    if size == 0 || end > bytes.len() {
        return;
    }
    SERVICE.with(|slot| {
        if let Some(s) = slot.borrow_mut().as_mut() {
            let key = header.hDevice.0 as isize;
            if s.owner.is_some_and(|o| o != key) {
                return;
            }
            if !s.devices.contains_key(&key) {
                // Bounded descriptor cache, including unsupported devices.
                if s.devices.len() >= 16 {
                    return;
                }
                let device = Device::load(header.hDevice);
                if device.is_some() {
                    super::dispatch::send_work(Box::new(refresh_override));
                }
                s.devices.insert(key, device);
            }
            for report in bytes[header_size + 8..end].chunks_exact(size) {
                let tracking = s.owner == Some(key);
                let frame = s
                    .devices
                    .get_mut(&key)
                    .and_then(|d| d.as_mut())
                    .and_then(|d| d.report(report, tracking));
                let Some(frame) = frame else {
                    continue;
                };
                if frame.len() >= 3 {
                    s.owner = Some(key);
                } else if frame.is_empty() {
                    s.owner = None;
                }
                if let Some(swipe) = s.recognizer.frame(&frame) {
                    super::dispatch::send_work(Box::new(move || {
                        // This work may run after a reload or toggle closed the service.
                        let service = SERVICE.with(|slot| {
                            let slot = slot.borrow();
                            let s = slot.as_ref()?;
                            let enabled = s.swipe_override.as_ref()?.allows(swipe.native());
                            enabled.then(|| (s.engine.clone(), s.backend.clone()))
                        });
                        if let Some((engine, backend)) = service {
                            tracing::debug!(?swipe, "Precision touchpad swipe recognized");
                            perform_swipe(&engine, &backend, swipe, open_start_menu);
                        }
                    }));
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    fn frame(x: f64, y: f64, n: u32) -> Vec<Contact> {
        (0..n)
            .map(|id| Contact {
                id,
                x: x + id as f64,
                y,
            })
            .collect()
    }
    #[test]
    fn three_fingers_navigate_one_step_in_each_direction() {
        for (x, y, expected) in [
            (60.0, 12.0, Swipe::Window { next: false }),
            (-60.0, 12.0, Swipe::Window { next: true }),
            (12.0, -60.0, Swipe::Workspace(WorkspaceDirection::Next)),
            (12.0, 60.0, Swipe::Workspace(WorkspaceDirection::Previous)),
        ] {
            let mut r = Recognizer::default();
            for _ in 0..2 {
                assert_eq!(r.frame(&frame(100.0, 100.0, 3)), None);
                assert_eq!(r.frame(&frame(100.0 + x, 100.0 + y, 3)), None);
                assert_eq!(r.frame(&frame(100.0 + x, 100.0 + y, 2)), Some(expected));
                assert_eq!(r.frame(&frame(100.0, 100.0, 3)), None);
                assert_eq!(r.frame(&frame(100.0 + x, 100.0 + y, 3)), None);
                assert_eq!(r.frame(&[]), None);
            }
        }
    }

    #[test]
    fn short_diagonal_and_replaced_contacts_do_not_navigate() {
        for (x, y) in [(30.0, 0.0), (90.0, 80.0)] {
            let mut r = Recognizer::default();
            r.frame(&frame(0.0, 0.0, 3));
            r.frame(&frame(x, y, 3));
            assert_eq!(r.frame(&[]), None);
        }
        let mut r = Recognizer::default();
        r.frame(&frame(0.0, 0.0, 3));
        r.frame(&frame(50.0, 0.0, 3));
        let mut replaced = frame(150.0, 0.0, 3);
        replaced[0].id = 8;
        r.frame(&replaced);
        assert_eq!(r.frame(&[]), None);
    }

    #[test]
    fn four_fingers_cancel_navigation_and_vertical_travel_opens_overview_or_start() {
        for (x, y, expected) in [
            (0.0, -60.0, Some(Swipe::Overview)),
            (0.0, 60.0, Some(Swipe::Start)),
            (60.0, 0.0, None),
        ] {
            let mut r = Recognizer::default();
            r.frame(&frame(40.0, 100.0, 3));
            r.frame(&frame(100.0, 100.0, 3));
            r.frame(&frame(100.0, 100.0, 4));
            r.frame(&frame(100.0 + x, 100.0 + y, 4));
            assert_eq!(r.frame(&frame(100.0 + x, 100.0 + y, 3)), expected);
            assert_eq!(r.frame(&frame(40.0, 100.0, 3)), None);
            assert_eq!(r.frame(&[]), None);
        }
    }

    #[test]
    fn raw_swipes_are_on_by_default_and_can_be_disabled() {
        let decode = |text| crate::config::decode::decode_text(text, "", None);
        assert!(decode("").config.input.touchpad_enabled);
        let disabled = decode("input { touchpad { off; } }");
        assert!(!disabled.has_errors());
        assert!(!disabled.config.input.touchpad_enabled);
    }

    #[test]
    fn overview_swipe_opens_and_start_swipe_dismisses_overview_before_opening_start() {
        use crate::layout::Monitor;
        use crate::overlay::MockThumbnailOverview;
        use crate::utils::{OutputId, Rect};
        let output = OutputId::from_name("touchpad-overview");
        let mut e = TilingEngine::new(Default::default());
        e.monitors_mut().insert(
            output,
            Monitor::new(
                output,
                Rect::new(0, 0, 1366, 768),
                Rect::new(0, 0, 1366, 728),
            ),
        );
        e.monitors_mut().set_focused(output);
        let sink = MockThumbnailOverview::new();
        e.install_thumbnail_overview(sink.clone());
        e.set_animation_notifier(Arc::new(tokio::sync::Notify::new()));
        let engine = RwLock::new(e);
        let backend = BackendHandle::default_for_test();
        let mut start_opens = 0;
        let mut open_start = || {
            assert!(!engine.read().is_overview());
            start_opens += 1;
        };
        perform_swipe(&engine, &backend, Swipe::Start, &mut open_start);
        assert_eq!((sink.enter_calls(), sink.exit_calls()), (0, 0));
        perform_swipe(&engine, &backend, Swipe::Overview, || unreachable!());
        perform_swipe(&engine, &backend, Swipe::Overview, || unreachable!());
        assert_eq!(sink.enter_calls(), 1);
        engine
            .write()
            .tick_animations_with_backend(60_000, &backend);
        assert!(engine.read().is_overview());
        perform_swipe(&engine, &backend, Swipe::Start, &mut open_start);
        assert!(!engine.read().is_overview());
        assert_eq!(sink.exit_calls(), 1);
        assert_eq!(start_opens, 2);
    }
    #[test]
    fn serial_reports_assemble_before_recognition_and_abandon_incomplete_frame() {
        let mut a = Assembly::default();
        assert!(a.push(1, 3, frame(0.0, 0.0, 1)).is_none());
        assert_eq!(a.push(1, 0, frame(0.0, 0.0, 2)).unwrap().len(), 3);
        assert!(a.push(2, 3, frame(0.0, 0.0, 1)).is_none());
        assert_eq!(a.push(3, 1, frame(0.0, 0.0, 1)).unwrap().len(), 1);
        assert!(a.push(4, 0, vec![]).unwrap().is_empty());
    }

    #[test]
    fn padding_in_a_hybrid_report_does_not_cancel_a_four_finger_swipe() {
        let mut assembly = Assembly::default();
        let mut recognizer = Recognizer::default();
        for (scan, y) in [(1, 100.0), (2, 40.0)] {
            let contacts = frame(0.0, y, 6);
            assert!(assembly.push(scan, 4, contacts[..3].to_vec()).is_none());
            let frame = assembly.push(scan, 0, contacts[3..].to_vec()).unwrap();
            assert_eq!(recognizer.frame(&frame), None);
        }
        assert_eq!(recognizer.frame(&[]), Some(Swipe::Overview));
    }
}
