//! Bluetooth: whether the radio is on, and the paired devices (classic and
//! LE) with their connection state, kind and battery level.
//!
//! OS APIs (WinRT):
//!
//! - `Windows.Devices.Radios`: `Radio::RequestAccessAsync`, then the first
//!   radio of kind Bluetooth from `Radio::GetRadiosAsync`; its `State`,
//!   `StateChanged` and `SetStateAsync`.
//! - `Windows.Devices.Enumeration`: `DeviceWatcher`s over association
//!   endpoints from `BluetoothDevice::GetDeviceSelectorFromPairingState(true)`
//!   and `BluetoothLEDevice::GetDeviceSelectorFromPairingState(true)`, with
//!   the endpoint's connection state, container, Windows' device category,
//!   the classic class of device and the LE appearance as additional
//!   properties. A dual-mode device (one container, two endpoints) is one
//!   entry.
//! - Battery: Windows stores a Bluetooth device's battery level as the device
//!   node property `{104EA319-6EE2-4701-BD47-8DDBF425BBE5} 2` (set by the
//!   hands-free profile and the LE battery service), not on the endpoint or
//!   its container. A third watcher follows the Bluetooth device nodes
//!   (instance ids `BTHENUM\…`, `BTHLE…`) with their container id and that
//!   property, so a new level arrives as an `Updated` event. AQS cannot filter
//!   on that property (it has no canonical name), hence the instance-id
//!   filter. A device that never reports a level has `battery: None`.
//! - A fourth watcher follows radio device interfaces
//!   (`Radio::GetDeviceSelector`), so an adapter that is plugged in or removed
//!   is noticed; the radio is then looked up again.
//!
//! Wakes: the radio's `StateChanged`; the watchers' `Added`, `Updated`,
//! `Removed` (after their first enumeration completes) and
//! `EnumerationCompleted`. Watcher callbacks run on WinRT threads: they update
//! a map behind a mutex and call [`Waker::wake`]; the worker thread builds the
//! snapshot. The first snapshot is published once the device watchers have
//! enumerated (or after 5 s, should one never finish).
//! A watcher that aborted on its own (adapter removed) is restarted on the
//! next radio change.
//!
//! Idle cost: none. The worker sleeps until a radio or device changes.
//! `SetEnabled` and looking the radio up block the worker on WinRT calls for
//! as long as Windows takes to answer (milliseconds to about a second).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::Context as _;
use windows::core::{IInspectable, Interface, HSTRING};
use windows::Devices::Bluetooth as bt;
use windows::Devices::Enumeration::{
    DeviceInformation, DeviceInformationKind, DeviceInformationUpdate, DeviceWatcher,
    DeviceWatcherStatus,
};
use windows::Devices::Radios::{Radio, RadioAccessStatus, RadioKind, RadioState as WinRadioState};
use windows::Foundation::{IPropertyValue, PropertyType, TypedEventHandler};
use windows_collections::{IIterable, IMapView};

use super::{Context, Service, Waker};

/// The radio's state changed.
const TAG_RADIO: usize = 1;
/// A radio appeared or went away: look the Bluetooth radio up again.
const TAG_RADIOS: usize = 2;
/// A paired device or a battery level changed, or an enumeration completed.
const TAG_DEVICES: usize = 3;
/// [`ENUMERATION_TIMEOUT`] passed.
const TAG_ENUM_TIMEOUT: usize = 4;
/// The first snapshot waits for the watchers' initial enumeration, so the
/// list does not fill in device by device. Enumeration takes milliseconds; if
/// a watcher never completes (a broken driver), publish what there is after
/// this long rather than never.
const ENUMERATION_TIMEOUT: Duration = Duration::from_secs(5);

// Endpoint properties (association endpoints from the pairing selectors).
const P_CONNECTED: &str = "System.Devices.Aep.IsConnected";
const P_CONTAINER: &str = "System.Devices.Aep.ContainerId";
/// Windows' device category, e.g. `["Audio.Headphone"]`.
const P_CATEGORY: &str = "System.Devices.Aep.Category";
const P_COD_MAJOR: &str = "System.Devices.Aep.Bluetooth.Cod.Major";
const P_COD_MINOR: &str = "System.Devices.Aep.Bluetooth.Cod.Minor";
const P_APPEARANCE: &str = "System.Devices.Aep.Bluetooth.Le.Appearance";
/// The display name; only read from updates (a rename).
const P_NAME: &str = "System.ItemNameDisplay";
const ENDPOINT_PROPS: &[&str] = &[
    P_CONNECTED,
    P_CONTAINER,
    P_CATEGORY,
    P_COD_MAJOR,
    P_COD_MINOR,
    P_APPEARANCE,
    P_NAME,
];

// Device node properties (the battery watcher).
const P_NODE_CONTAINER: &str = "System.Devices.ContainerId";
/// The battery level, 0–100 (a byte). No canonical name.
const P_BATTERY: &str = "{104EA319-6EE2-4701-BD47-8DDBF425BBE5} 2";
const NODE_PROPS: &[&str] = &[P_NODE_CONTAINER, P_BATTERY];
/// Bluetooth device nodes: classic (`BTHENUM\`) and LE (`BTHLE\`,
/// `BTHLEDEVICE\`). `~<` is AQS "starts with".
const NODE_FILTER: &str =
    r#"System.Devices.DeviceInstanceId:~<"BTHENUM\" OR System.Devices.DeviceInstanceId:~<"BTHLE""#;

/// The Bluetooth provider (`provider-bluetooth`). Start it with
/// `Provider::<Bluetooth>::start()`.
pub struct Bluetooth {
    waker: Waker,
    /// The Bluetooth radio and its `StateChanged` subscription; `None` when
    /// there is no adapter or access was denied.
    radio: Option<RadioSub>,
    /// Paired classic devices.
    classic: Option<Watcher>,
    /// Paired LE devices.
    le: Option<Watcher>,
    /// Bluetooth device nodes, for battery levels.
    nodes: Option<Watcher>,
    /// Radio device interfaces, to notice an adapter coming or going.
    _radios: Option<Watcher>,
    /// [`ENUMERATION_TIMEOUT`] passed: publish even if a watcher has not
    /// completed its enumeration.
    timed_out: bool,
}

/// What the Bluetooth widget and panel show.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct BluetoothState {
    /// The radio: missing, off or on.
    pub radio: RadioState,
    /// Paired devices (classic and LE): connected first, then by name.
    pub devices: Vec<BluetoothDevice>,
}

/// The Bluetooth radio's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RadioState {
    /// No Bluetooth adapter, or access to the radio was denied.
    #[default]
    Unavailable,
    /// The radio is off (by the user, or disabled, e.g. by airplane mode).
    Off,
    /// The radio is on.
    On,
}

/// One paired device.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BluetoothDevice {
    /// The association endpoint id (`Bluetooth#Bluetooth<adapter>-<device>`
    /// or `BluetoothLE#…`); the classic endpoint for a dual-mode device.
    pub id: String,
    /// The name Windows shows.
    pub name: String,
    /// Whether the device is connected now.
    pub connected: bool,
    /// What kind of device it is, for the icon.
    pub kind: DeviceKind,
    /// Battery level in percent, when the device reports one.
    pub battery: Option<u8>,
}

/// What kind of device a paired device is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DeviceKind {
    /// Headphones, headsets, speakers, earbuds.
    Audio,
    /// Keyboard, mouse, gamepad, pen, remote.
    Input,
    /// A phone.
    Phone,
    /// A computer (desktop, laptop, tablet).
    Computer,
    /// A watch, glasses or another wearable.
    Wearable,
    /// Anything else, or unknown.
    #[default]
    Other,
}

/// What the UI can ask for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BluetoothCommand {
    /// Turn the radio on (`true`) or off (`false`).
    SetEnabled(bool),
}

impl Service for Bluetooth {
    type State = BluetoothState;
    type Command = BluetoothCommand;
    const NAME: &'static str = "bluetooth";

    fn start(cx: &Context<BluetoothState>) -> anyhow::Result<Self> {
        let waker = cx.waker();
        let mut this = Bluetooth {
            waker,
            radio: None,
            classic: None,
            le: None,
            nodes: None,
            _radios: None,
            timed_out: false,
        };
        this.radio = RadioSub::find(waker);
        this._radios = Radio::GetDeviceSelector()
            .and_then(|aqs| {
                Watcher::start(
                    &aqs,
                    &[],
                    DeviceInformationKind::DeviceInterface,
                    waker,
                    TAG_RADIOS,
                    false,
                )
            })
            .map_err(|e| tracing::warn!("bluetooth: cannot watch for radios: {e}"))
            .ok();
        this.ensure_watchers(cx);
        if this.classic.is_none() && this.le.is_none() && this.radio.is_none() {
            anyhow::bail!("no Bluetooth radio, and paired devices cannot be enumerated");
        }
        this.publish(cx);
        Ok(this)
    }

    fn wake(&mut self, tag: usize, cx: &Context<BluetoothState>) {
        match tag {
            TAG_RADIOS => {
                tracing::debug!("bluetooth: radios changed");
                self.radio = None; // unsubscribe before subscribing again
                self.radio = RadioSub::find(self.waker);
                self.ensure_watchers(cx);
            }
            TAG_RADIO => self.ensure_watchers(cx),
            TAG_ENUM_TIMEOUT => {
                if !self.enumerated() {
                    tracing::warn!("bluetooth: device enumeration did not complete in time");
                }
                self.timed_out = true;
            }
            _ => {}
        }
        self.publish(cx);
    }

    fn command(&mut self, command: BluetoothCommand, cx: &Context<BluetoothState>) {
        match command {
            BluetoothCommand::SetEnabled(on) => {
                let Some(radio) = &self.radio else {
                    tracing::debug!("bluetooth: SetEnabled({on}) without a radio");
                    return;
                };
                let state = if on {
                    WinRadioState::On
                } else {
                    WinRadioState::Off
                };
                match radio.radio.SetStateAsync(state).and_then(|op| op.get()) {
                    Ok(RadioAccessStatus::Allowed) => {
                        tracing::debug!("bluetooth: radio set {}", if on { "on" } else { "off" })
                    }
                    Ok(status) => tracing::warn!("bluetooth: SetStateAsync refused: {status:?}"),
                    Err(e) => tracing::warn!("bluetooth: SetStateAsync: {e}"),
                }
                // `StateChanged` follows; publishing now is harmless (deduped).
                self.publish(cx);
            }
        }
    }
}

impl Bluetooth {
    /// Start the device watchers that are missing or that stopped on their
    /// own (an adapter removed aborts them).
    fn ensure_watchers(&mut self, cx: &Context<BluetoothState>) {
        let waker = self.waker;
        let mut restarted = false;
        let mut ensure = |slot: &mut Option<Watcher>,
                          what: &str,
                          aqs: windows::core::Result<HSTRING>,
                          props: &'static [&'static str],
                          kind: DeviceInformationKind| {
            if slot.as_ref().is_some_and(|w| w.alive()) {
                return;
            }
            if slot.take().is_some() {
                tracing::debug!("bluetooth: {what} watcher stopped; restarting it");
            }
            match aqs.and_then(|aqs| Watcher::start(&aqs, props, kind, waker, TAG_DEVICES, true)) {
                Ok(w) => {
                    *slot = Some(w);
                    restarted = true;
                }
                Err(e) => tracing::warn!("bluetooth: cannot watch {what}: {e}"),
            }
        };
        ensure(
            &mut self.classic,
            "paired classic devices",
            bt::BluetoothDevice::GetDeviceSelectorFromPairingState(true),
            ENDPOINT_PROPS,
            DeviceInformationKind::AssociationEndpoint,
        );
        ensure(
            &mut self.le,
            "paired LE devices",
            bt::BluetoothLEDevice::GetDeviceSelectorFromPairingState(true),
            ENDPOINT_PROPS,
            DeviceInformationKind::AssociationEndpoint,
        );
        ensure(
            &mut self.nodes,
            "Bluetooth device nodes",
            Ok(HSTRING::from(NODE_FILTER)),
            NODE_PROPS,
            DeviceInformationKind::Device,
        );
        if restarted {
            self.timed_out = false;
            cx.set_timer(TAG_ENUM_TIMEOUT, ENUMERATION_TIMEOUT, false);
        }
    }

    /// Every running device watcher has completed its first enumeration.
    fn enumerated(&self) -> bool {
        [&self.classic, &self.le, &self.nodes]
            .into_iter()
            .flatten()
            .all(|w| w.lock().complete)
    }

    fn publish(&self, cx: &Context<BluetoothState>) {
        if !self.timed_out {
            if !self.enumerated() {
                return;
            }
            cx.cancel_timer(TAG_ENUM_TIMEOUT);
        }
        let radio = self.radio.as_ref().map_or(RadioState::Unavailable, |r| {
            radio_state(r.radio.State().unwrap_or(WinRadioState::Unknown))
        });
        let empty = Watched::default();
        let classic = self.classic.as_ref().map(Watcher::lock);
        let le = self.le.as_ref().map(Watcher::lock);
        let nodes = self.nodes.as_ref().map(Watcher::lock);
        let devices = build_devices(
            &classic.as_deref().unwrap_or(&empty).entries,
            &le.as_deref().unwrap_or(&empty).entries,
            &nodes.as_deref().unwrap_or(&empty).entries,
        );
        cx.publish(BluetoothState { radio, devices });
    }
}

/// The Bluetooth radio with its `StateChanged` handler; unsubscribes on drop.
struct RadioSub {
    radio: Radio,
    token: i64,
}

impl RadioSub {
    /// The first Bluetooth radio, subscribed. `None` (logged) when access is
    /// denied, there is no Bluetooth radio, or the lookup fails.
    fn find(waker: Waker) -> Option<Self> {
        let found = (|| -> anyhow::Result<Option<Radio>> {
            let access = Radio::RequestAccessAsync()
                .and_then(|op| op.get())
                .context("Radio::RequestAccessAsync")?;
            if access != RadioAccessStatus::Allowed {
                anyhow::bail!("radio access denied ({access:?})");
            }
            let radios = Radio::GetRadiosAsync()
                .and_then(|op| op.get())
                .context("Radio::GetRadiosAsync")?;
            Ok(radios
                .into_iter()
                .find(|r| r.Kind().is_ok_and(|k| k == RadioKind::Bluetooth)))
        })();
        let radio = match found {
            Ok(Some(radio)) => radio,
            Ok(None) => {
                tracing::debug!("bluetooth: no Bluetooth radio");
                return None;
            }
            Err(e) => {
                tracing::warn!("bluetooth: radio unavailable: {e:#}");
                return None;
            }
        };
        let handler = TypedEventHandler::<Radio, IInspectable>::new(move |_, _| {
            waker.wake(TAG_RADIO);
            Ok(())
        });
        match radio.StateChanged(&handler) {
            Ok(token) => Some(RadioSub { radio, token }),
            Err(e) => {
                tracing::warn!("bluetooth: Radio::StateChanged: {e}");
                None
            }
        }
    }
}

impl Drop for RadioSub {
    fn drop(&mut self) {
        let _ = self.radio.RemoveStateChanged(self.token);
    }
}

/// What a watcher has seen: device id → properties.
#[derive(Debug, Default)]
struct Watched {
    entries: HashMap<String, Entry>,
    /// The first enumeration completed.
    complete: bool,
}

/// A running `DeviceWatcher` whose callbacks keep a [`Watched`] map. Stops
/// and unsubscribes on drop.
struct Watcher {
    watcher: DeviceWatcher,
    tokens: [i64; 4],
    watched: Arc<Mutex<Watched>>,
}

impl Watcher {
    /// Watch `aqs` (of `kind`) with `props` read into each entry. Callbacks
    /// wake `tag` once the first enumeration completed, and at completion if
    /// `wake_on_complete`.
    fn start(
        aqs: &HSTRING,
        props: &'static [&'static str],
        kind: DeviceInformationKind,
        waker: Waker,
        tag: usize,
        wake_on_complete: bool,
    ) -> windows::core::Result<Self> {
        let requested: Vec<HSTRING> = props.iter().map(|p| HSTRING::from(*p)).collect();
        let watcher = DeviceInformation::CreateWatcherWithKindAqsFilterAndAdditionalProperties(
            aqs,
            &IIterable::<HSTRING>::from(requested),
            kind,
        )?;
        let watched = Arc::new(Mutex::new(Watched::default()));

        // Each handler updates the map, then wakes unless still enumerating.
        let added = {
            let watched = watched.clone();
            TypedEventHandler::<DeviceWatcher, DeviceInformation>::new(move |_, info| {
                if let Some(info) = info.as_ref() {
                    let id = info.Id()?.to_string();
                    let mut entry = Entry {
                        name: info.Name().map(|n| n.to_string()).unwrap_or_default(),
                        props: HashMap::new(),
                    };
                    if let Ok(map) = info.Properties() {
                        read_props(&map, props, &mut entry);
                    }
                    let mut w = lock(&watched);
                    w.entries.insert(id, entry);
                    if w.complete {
                        waker.wake(tag);
                    }
                }
                Ok(())
            })
        };
        let updated = {
            let watched = watched.clone();
            TypedEventHandler::<DeviceWatcher, DeviceInformationUpdate>::new(move |_, update| {
                if let Some(update) = update.as_ref() {
                    let id = update.Id()?.to_string();
                    let map = update.Properties()?;
                    let mut w = lock(&watched);
                    if let Some(entry) = w.entries.get_mut(&id) {
                        read_props(&map, props, entry);
                    }
                    if w.complete {
                        waker.wake(tag);
                    }
                }
                Ok(())
            })
        };
        let removed = {
            let watched = watched.clone();
            TypedEventHandler::<DeviceWatcher, DeviceInformationUpdate>::new(move |_, update| {
                if let Some(update) = update.as_ref() {
                    let id = update.Id()?.to_string();
                    let mut w = lock(&watched);
                    w.entries.remove(&id);
                    if w.complete {
                        waker.wake(tag);
                    }
                }
                Ok(())
            })
        };
        let completed = {
            let watched = watched.clone();
            TypedEventHandler::<DeviceWatcher, IInspectable>::new(move |_, _| {
                lock(&watched).complete = true;
                if wake_on_complete {
                    waker.wake(tag);
                }
                Ok(())
            })
        };

        // Subscribe to all four before starting: a watcher without `Updated`
        // and `Removed` handlers does not report changes.
        let mut tokens = [0; 4];
        let subscribed = (|| -> windows::core::Result<()> {
            tokens[0] = watcher.Added(&added)?;
            tokens[1] = watcher.Updated(&updated)?;
            tokens[2] = watcher.Removed(&removed)?;
            tokens[3] = watcher.EnumerationCompleted(&completed)?;
            Ok(())
        })();
        let this = Watcher {
            watcher,
            tokens,
            watched,
        };
        subscribed?; // `this` unsubscribes what succeeded
        this.watcher.Start()?;
        Ok(this)
    }

    /// Still running: not stopped or aborted.
    fn alive(&self) -> bool {
        !matches!(
            self.watcher.Status(),
            Ok(DeviceWatcherStatus::Aborted | DeviceWatcherStatus::Stopped) | Err(_)
        )
    }

    fn lock(&self) -> MutexGuard<'_, Watched> {
        lock(&self.watched)
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        let w = &self.watcher;
        let [added, updated, removed, completed] = self.tokens;
        if added != 0 {
            let _ = w.RemoveAdded(added);
        }
        if updated != 0 {
            let _ = w.RemoveUpdated(updated);
        }
        if removed != 0 {
            let _ = w.RemoveRemoved(removed);
        }
        if completed != 0 {
            let _ = w.RemoveEnumerationCompleted(completed);
        }
        if matches!(
            w.Status(),
            Ok(DeviceWatcherStatus::Started | DeviceWatcherStatus::EnumerationCompleted)
        ) {
            let _ = w.Stop();
        }
    }
}

/// A poisoned map is still usable: callbacks only insert and remove.
fn lock(m: &Mutex<Watched>) -> MutexGuard<'_, Watched> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Copy `keys` present in `map` into `entry`: a key with a value sets it, a
/// key with a null value clears it, a missing key (not in this update) is
/// left alone. A new name ([`P_NAME`]) renames the entry.
fn read_props(map: &IMapView<HSTRING, IInspectable>, keys: &[&'static str], entry: &mut Entry) {
    for &key in keys {
        let k = HSTRING::from(key);
        if !map.HasKey(&k).unwrap_or(false) {
            continue;
        }
        // A null value reads as an error (S_OK with no object).
        match map.Lookup(&k).ok().as_ref().and_then(value_of) {
            Some(Value::Str(name)) if key == P_NAME => entry.name = name,
            Some(value) => {
                entry.props.insert(key, value);
            }
            None => {
                entry.props.remove(key);
            }
        }
    }
}

/// A WinRT property value as plain data (the types these properties use).
fn value_of(v: &IInspectable) -> Option<Value> {
    let pv = v.cast::<IPropertyValue>().ok()?;
    Some(match pv.Type().ok()? {
        PropertyType::Boolean => Value::Bool(pv.GetBoolean().ok()?),
        PropertyType::UInt8 => Value::Int(pv.GetUInt8().ok()?.into()),
        PropertyType::Int16 => Value::Int(pv.GetInt16().ok()?.into()),
        PropertyType::UInt16 => Value::Int(pv.GetUInt16().ok()?.into()),
        PropertyType::Int32 => Value::Int(pv.GetInt32().ok()?.into()),
        PropertyType::UInt32 => Value::Int(pv.GetUInt32().ok()?.into()),
        PropertyType::Int64 => Value::Int(pv.GetInt64().ok()?),
        PropertyType::String => Value::Str(pv.GetString().ok()?.to_string()),
        PropertyType::Guid => Value::Str(format!("{:?}", pv.GetGuid().ok()?)),
        PropertyType::StringArray => {
            let mut a = windows::core::Array::<HSTRING>::new();
            pv.GetStringArray(&mut a).ok()?;
            Value::Strs(a.iter().map(|s| s.to_string()).collect())
        }
        _ => return None,
    })
}

// ---- Pure logic: everything below works on plain data. ----

/// A property value.
#[derive(Debug, Clone, PartialEq)]
enum Value {
    Bool(bool),
    Int(i64),
    Str(String),
    Strs(Vec<String>),
}

/// One watched device: its name and the requested properties it has.
#[derive(Debug, Clone, Default, PartialEq)]
struct Entry {
    name: String,
    props: HashMap<&'static str, Value>,
}

impl Entry {
    fn int(&self, key: &str) -> Option<i64> {
        match self.props.get(key)? {
            Value::Int(n) => Some(*n),
            _ => None,
        }
    }

    fn container(&self, key: &str) -> Option<String> {
        match self.props.get(key)? {
            Value::Str(s) => container_key(s),
            _ => None,
        }
    }
}

/// WinRT's radio state as ours. `Disabled` (airplane mode, a hardware switch)
/// reads as off; `Unknown` as unavailable.
fn radio_state(state: WinRadioState) -> RadioState {
    match state {
        WinRadioState::On => RadioState::On,
        WinRadioState::Off | WinRadioState::Disabled => RadioState::Off,
        _ => RadioState::Unavailable,
    }
}

/// A container id normalised for comparing (lowercase, no braces). The null
/// GUID means "no container".
fn container_key(s: &str) -> Option<String> {
    let k = s
        .trim()
        .trim_matches(|c| c == '{' || c == '}')
        .to_ascii_lowercase();
    (!k.is_empty() && k.chars().any(|c| c != '0' && c != '-')).then_some(k)
}

/// A battery property value as a percentage; anything outside 0–100 is not
/// a level.
fn battery_level(v: &Value) -> Option<u8> {
    match v {
        Value::Int(n) => u8::try_from(*n).ok().filter(|n| *n <= 100),
        _ => None,
    }
}

/// From Windows' device category ids (`Audio.Headphone`, `Input.Keyboard`,
/// `Communication.Phone`, `Computer.Laptop`, …). The first id that maps wins.
fn kind_from_category(ids: &[String]) -> Option<DeviceKind> {
    ids.iter().find_map(|id| {
        let parts: Vec<String> = id.split('.').map(|p| p.to_ascii_lowercase()).collect();
        let first = parts.first()?.as_str();
        let any = |f: &dyn Fn(&str) -> bool| parts.iter().any(|p| f(p));
        if first == "audio" || any(&|p| matches!(p, "headset" | "headphone" | "speaker")) {
            Some(DeviceKind::Audio)
        } else if first == "input" {
            Some(DeviceKind::Input)
        } else if first.starts_with("computer") {
            Some(DeviceKind::Computer)
        } else if any(&|p| p.contains("phone")) {
            Some(DeviceKind::Phone)
        } else if any(&|p| matches!(p, "watch" | "wearable" | "glasses")) {
            Some(DeviceKind::Wearable)
        } else {
            None
        }
    })
}

/// From a classic device's class of device: the major class and the 6-bit
/// minor class (Bluetooth Assigned Numbers, "Class of Device").
fn kind_from_cod(major: i64, minor: i64) -> Option<DeviceKind> {
    match major {
        1 => Some(DeviceKind::Computer),
        2 => Some(DeviceKind::Phone),
        // Audio/video: headset, hands-free, microphone, loudspeaker,
        // headphones, portable audio, car audio, hi-fi. Not cameras, set-top
        // boxes, monitors or toys.
        4 => matches!(minor, 1 | 2 | 4 | 5 | 6 | 7 | 8 | 10).then_some(DeviceKind::Audio),
        // Peripheral: bits 4–5 are keyboard / pointing device; bits 0–3 the
        // type (joystick, gamepad, remote, digitizer tablet, digital pen,
        // gesture input). Card readers, sensors and scanners are not input.
        5 => {
            let pointing_or_keys = minor & 0x30 != 0;
            let input_type = matches!(minor & 0x0F, 1 | 2 | 3 | 5 | 7 | 9);
            (pointing_or_keys || input_type).then_some(DeviceKind::Input)
        }
        7 => Some(DeviceKind::Wearable),
        _ => None,
    }
}

/// From an LE device's GAP appearance: the category is the top 10 bits
/// (Bluetooth Assigned Numbers, "Appearance Values").
fn kind_from_appearance(appearance: i64) -> Option<DeviceKind> {
    match appearance >> 6 {
        0x001 => Some(DeviceKind::Phone),
        0x002 => Some(DeviceKind::Computer),
        // Watch, eyeglasses.
        0x003 | 0x007 => Some(DeviceKind::Wearable),
        // Remote control, HID (keyboard, mouse, gamepad, pen, …), gaming.
        0x006 | 0x00F | 0x02A => Some(DeviceKind::Input),
        // Media player, audio sink, audio source, wearable audio (earbuds,
        // headphones), hearing aid.
        0x00A | 0x021 | 0x022 | 0x025 | 0x029 => Some(DeviceKind::Audio),
        _ => None,
    }
}

/// An endpoint's kind: Windows' own category first (it covers both classic
/// and LE), then the class of device, then the LE appearance.
fn device_kind(e: &Entry) -> DeviceKind {
    let category = match e.props.get(P_CATEGORY) {
        Some(Value::Strs(ids)) => kind_from_category(ids),
        Some(Value::Str(id)) => kind_from_category(std::slice::from_ref(id)),
        _ => None,
    };
    category
        .or_else(|| kind_from_cod(e.int(P_COD_MAJOR)?, e.int(P_COD_MINOR).unwrap_or(0)))
        .or_else(|| kind_from_appearance(e.int(P_APPEARANCE)?))
        .unwrap_or_default()
}

/// Battery level per container, from the device nodes. A device with several
/// reporting nodes (hands-free and LE battery service) reports the lowest.
fn batteries(nodes: &HashMap<String, Entry>) -> HashMap<String, u8> {
    let mut out: HashMap<String, u8> = HashMap::new();
    for node in nodes.values() {
        let (Some(container), Some(level)) = (
            node.container(P_NODE_CONTAINER),
            node.props.get(P_BATTERY).and_then(battery_level),
        ) else {
            continue;
        };
        out.entry(container)
            .and_modify(|l| *l = (*l).min(level))
            .or_insert(level);
    }
    out
}

/// The device list: classic and LE endpoints merged by container (a
/// dual-mode device is one entry, named and identified by its classic
/// endpoint), with battery levels from the device nodes, sorted.
fn build_devices(
    classic: &HashMap<String, Entry>,
    le: &HashMap<String, Entry>,
    nodes: &HashMap<String, Entry>,
) -> Vec<BluetoothDevice> {
    let batteries = batteries(nodes);
    // Classic first, each map in id order, so merging is deterministic.
    let mut endpoints: Vec<(&String, &Entry)> = Vec::new();
    for map in [classic, le] {
        let mut sorted: Vec<_> = map.iter().collect();
        sorted.sort_by(|a, b| a.0.cmp(b.0));
        endpoints.extend(sorted);
    }
    let mut devices: Vec<BluetoothDevice> = Vec::new();
    let mut by_container: HashMap<String, usize> = HashMap::new();
    for (id, e) in endpoints {
        let container = e.container(P_CONTAINER);
        let connected = matches!(e.props.get(P_CONNECTED), Some(Value::Bool(true)));
        let kind = device_kind(e);
        if let Some(&i) = container.as_ref().and_then(|c| by_container.get(c)) {
            let d: &mut BluetoothDevice = &mut devices[i];
            d.connected |= connected;
            if d.name.is_empty() {
                d.name = e.name.clone();
            }
            if d.kind == DeviceKind::Other {
                d.kind = kind;
            }
            continue;
        }
        let battery = container.as_ref().and_then(|c| batteries.get(c).copied());
        if let Some(c) = container {
            by_container.insert(c, devices.len());
        }
        devices.push(BluetoothDevice {
            id: id.clone(),
            name: e.name.clone(),
            connected,
            kind,
            battery,
        });
    }
    sort_devices(&mut devices);
    devices
}

/// Connected first, then by name (case-insensitive), then by id.
fn sort_devices(devices: &mut [BluetoothDevice]) {
    devices.sort_by(|a, b| {
        b.connected
            .cmp(&a.connected)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.id.cmp(&b.id))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, props: &[(&'static str, Value)]) -> Entry {
        Entry {
            name: name.into(),
            props: props.iter().cloned().collect(),
        }
    }

    fn strs(v: &[&str]) -> Value {
        Value::Strs(v.iter().map(|s| s.to_string()).collect())
    }

    fn map(entries: &[(&str, Entry)]) -> HashMap<String, Entry> {
        entries
            .iter()
            .map(|(id, e)| (id.to_string(), e.clone()))
            .collect()
    }

    #[test]
    fn kind_from_category_ids() {
        let k = |ids: &[&str]| {
            kind_from_category(&ids.iter().map(|s| s.to_string()).collect::<Vec<_>>())
        };
        assert_eq!(k(&["Audio.Headphone"]), Some(DeviceKind::Audio));
        assert_eq!(k(&["Audio.Speaker"]), Some(DeviceKind::Audio));
        assert_eq!(k(&["Communication.Headset"]), Some(DeviceKind::Audio));
        assert_eq!(k(&["Input.Keyboard"]), Some(DeviceKind::Input));
        assert_eq!(k(&["Input.Gaming"]), Some(DeviceKind::Input));
        assert_eq!(k(&["Communication.Phone"]), Some(DeviceKind::Phone));
        assert_eq!(k(&["Phone.SmartPhone"]), Some(DeviceKind::Phone));
        assert_eq!(k(&["Computer.Laptop"]), Some(DeviceKind::Computer));
        assert_eq!(k(&["Other.Watch"]), Some(DeviceKind::Wearable));
        assert_eq!(k(&["Unknown"]), None);
        assert_eq!(k(&[]), None);
        // The first id that maps wins.
        assert_eq!(k(&["Unknown", "Input.Mouse"]), Some(DeviceKind::Input));
    }

    #[test]
    fn kind_from_class_of_device() {
        assert_eq!(kind_from_cod(4, 6), Some(DeviceKind::Audio)); // headphones
        assert_eq!(kind_from_cod(4, 1), Some(DeviceKind::Audio)); // headset
        assert_eq!(kind_from_cod(4, 5), Some(DeviceKind::Audio)); // loudspeaker
        assert_eq!(kind_from_cod(4, 13), None); // camcorder
        assert_eq!(kind_from_cod(5, 0x10), Some(DeviceKind::Input)); // keyboard
        assert_eq!(kind_from_cod(5, 0x20), Some(DeviceKind::Input)); // mouse
        assert_eq!(kind_from_cod(5, 0x02), Some(DeviceKind::Input)); // gamepad
        assert_eq!(kind_from_cod(5, 0x07), Some(DeviceKind::Input)); // pen
        assert_eq!(kind_from_cod(5, 0x06), None); // card reader
        assert_eq!(kind_from_cod(1, 3), Some(DeviceKind::Computer));
        assert_eq!(kind_from_cod(2, 3), Some(DeviceKind::Phone));
        assert_eq!(kind_from_cod(7, 1), Some(DeviceKind::Wearable));
        assert_eq!(kind_from_cod(0, 0), None);
        assert_eq!(kind_from_cod(8, 1), None); // toy
    }

    #[test]
    fn kind_from_le_appearance() {
        assert_eq!(kind_from_appearance(0x03C1), Some(DeviceKind::Input)); // keyboard
        assert_eq!(kind_from_appearance(0x03C2), Some(DeviceKind::Input)); // mouse
        assert_eq!(kind_from_appearance(0x0040), Some(DeviceKind::Phone));
        assert_eq!(kind_from_appearance(0x0080), Some(DeviceKind::Computer));
        assert_eq!(kind_from_appearance(0x00C1), Some(DeviceKind::Wearable)); // sports watch
        assert_eq!(kind_from_appearance(0x0941), Some(DeviceKind::Audio)); // earbud
        assert_eq!(kind_from_appearance(0x0841), Some(DeviceKind::Audio)); // speaker
        assert_eq!(kind_from_appearance(0x0000), None);
        assert_eq!(kind_from_appearance(0x0D40), None); // sensor
    }

    #[test]
    fn kind_prefers_category_then_cod_then_appearance() {
        let e = entry(
            "x",
            &[
                (P_CATEGORY, strs(&["Input.Mouse"])),
                (P_COD_MAJOR, Value::Int(4)),
                (P_COD_MINOR, Value::Int(6)),
            ],
        );
        assert_eq!(device_kind(&e), DeviceKind::Input);
        let e = entry(
            "x",
            &[
                (P_CATEGORY, strs(&["Unknown"])),
                (P_COD_MAJOR, Value::Int(4)),
                (P_COD_MINOR, Value::Int(6)),
                (P_APPEARANCE, Value::Int(0x03C1)),
            ],
        );
        assert_eq!(device_kind(&e), DeviceKind::Audio);
        let e = entry("x", &[(P_APPEARANCE, Value::Int(0x03C1))]);
        assert_eq!(device_kind(&e), DeviceKind::Input);
        assert_eq!(device_kind(&entry("x", &[])), DeviceKind::Other);
    }

    #[test]
    fn battery_property_parsing() {
        assert_eq!(battery_level(&Value::Int(0)), Some(0));
        assert_eq!(battery_level(&Value::Int(85)), Some(85));
        assert_eq!(battery_level(&Value::Int(100)), Some(100));
        assert_eq!(battery_level(&Value::Int(101)), None);
        assert_eq!(battery_level(&Value::Int(255)), None);
        assert_eq!(battery_level(&Value::Int(-1)), None);
        assert_eq!(battery_level(&Value::Str("50".into())), None);
        assert_eq!(battery_level(&Value::Bool(true)), None);
    }

    #[test]
    fn container_ids_normalise() {
        assert_eq!(
            container_key("{39393DFD-D12D-5B54-9FD1-9471600D0D4B}").as_deref(),
            Some("39393dfd-d12d-5b54-9fd1-9471600d0d4b")
        );
        assert_eq!(
            container_key("39393DFD-D12D-5B54-9FD1-9471600D0D4B"),
            container_key("{39393dfd-d12d-5b54-9fd1-9471600d0d4b}")
        );
        assert_eq!(container_key("00000000-0000-0000-0000-000000000000"), None);
        assert_eq!(container_key(""), None);
    }

    #[test]
    fn radio_states() {
        assert_eq!(radio_state(WinRadioState::On), RadioState::On);
        assert_eq!(radio_state(WinRadioState::Off), RadioState::Off);
        assert_eq!(radio_state(WinRadioState::Disabled), RadioState::Off);
        assert_eq!(radio_state(WinRadioState::Unknown), RadioState::Unavailable);
    }

    #[test]
    fn sorting_connected_first_then_name() {
        let d = |id: &str, name: &str, connected: bool| BluetoothDevice {
            id: id.into(),
            name: name.into(),
            connected,
            ..Default::default()
        };
        let mut v = vec![
            d("1", "zebra", false),
            d("2", "Apple", false),
            d("3", "mouse", true),
            d("4", "Keyboard", true),
            d("6", "apple", false),
            d("5", "apple", false),
        ];
        sort_devices(&mut v);
        let ids: Vec<&str> = v.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, ["4", "3", "2", "5", "6", "1"]);
    }

    #[test]
    fn snapshot_from_plain_data() {
        const AIRPODS: &str = "{39393DFD-D12D-5B54-9FD1-9471600D0D4B}";
        let classic = map(&[
            (
                "Bluetooth#Bluetooth44:fa-28:2d",
                entry(
                    "AirPods Pro",
                    &[
                        (P_CONNECTED, Value::Bool(false)),
                        (
                            P_CONTAINER,
                            Value::Str(AIRPODS.trim_matches(['{', '}']).into()),
                        ),
                        (P_CATEGORY, strs(&["Audio.Headphone"])),
                        (P_COD_MAJOR, Value::Int(4)),
                        (P_COD_MINOR, Value::Int(6)),
                    ],
                ),
            ),
            (
                "Bluetooth#Bluetooth44:fa-aa:bb",
                entry(
                    "Pixel",
                    &[
                        (P_CONNECTED, Value::Bool(false)),
                        (P_COD_MAJOR, Value::Int(2)),
                        (P_COD_MINOR, Value::Int(3)),
                    ],
                ),
            ),
        ]);
        let le = map(&[
            // The AirPods' LE endpoint: same container, connected.
            (
                "BluetoothLE#BluetoothLE44:fa-11:22",
                entry(
                    "LE-AirPods",
                    &[
                        (P_CONNECTED, Value::Bool(true)),
                        (P_CONTAINER, Value::Str(AIRPODS.into())),
                    ],
                ),
            ),
            (
                "BluetoothLE#BluetoothLE44:fa-33:44",
                entry(
                    "MX Keys",
                    &[
                        (P_CONNECTED, Value::Bool(true)),
                        (
                            P_CONTAINER,
                            Value::Str("AAAAAAAA-0000-0000-0000-000000000001".into()),
                        ),
                        (P_APPEARANCE, Value::Int(0x03C1)),
                    ],
                ),
            ),
        ]);
        let nodes = map(&[
            (
                r"BTHENUM\{0000111E}\HF",
                entry(
                    "Hands-Free AG",
                    &[
                        (P_NODE_CONTAINER, Value::Str(AIRPODS.into())),
                        (P_BATTERY, Value::Int(80)),
                    ],
                ),
            ),
            (
                r"BTHLE\Dev_aaaa",
                entry(
                    "LE node",
                    &[
                        (P_NODE_CONTAINER, Value::Str(AIRPODS.into())),
                        (P_BATTERY, Value::Int(70)),
                    ],
                ),
            ),
            (
                r"BTHENUM\other",
                entry(
                    "no battery",
                    &[(P_NODE_CONTAINER, Value::Str(AIRPODS.into()))],
                ),
            ),
        ]);
        let devices = build_devices(&classic, &le, &nodes);
        assert_eq!(
            devices,
            vec![
                BluetoothDevice {
                    id: "Bluetooth#Bluetooth44:fa-28:2d".into(),
                    name: "AirPods Pro".into(),
                    connected: true,
                    kind: DeviceKind::Audio,
                    battery: Some(70),
                },
                BluetoothDevice {
                    id: "BluetoothLE#BluetoothLE44:fa-33:44".into(),
                    name: "MX Keys".into(),
                    connected: true,
                    kind: DeviceKind::Input,
                    battery: None,
                },
                BluetoothDevice {
                    id: "Bluetooth#Bluetooth44:fa-aa:bb".into(),
                    name: "Pixel".into(),
                    connected: false,
                    kind: DeviceKind::Phone,
                    battery: None,
                },
            ]
        );
        assert!(build_devices(&HashMap::new(), &HashMap::new(), &nodes).is_empty());
    }
}
