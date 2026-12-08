//! Audio: the default output device, its volume and mute, the active output
//! devices (for a device picker) and the per-app sessions on the default
//! output.
//!
//! OS APIs: Core Audio. `IMMDeviceEnumerator` lists render endpoints and finds
//! the default one (`eRender`, `eConsole`); names come from
//! `PKEY_Device_FriendlyName`. `IAudioEndpointVolume` reads and sets the
//! default output's master volume and mute. `IAudioSessionManager2` lists its
//! sessions, and `ISimpleAudioVolume` reads and sets each one's volume and
//! mute. Session names come from the session's display name, else the owning
//! process's file description (version resource) or executable stem.
//! Switching the default device uses the undocumented `IPolicyConfig`, kept in
//! [`set_default_endpoint`] and failing soft.
//!
//! Wake sources, all COM callbacks that only call [`Waker::wake`]:
//! `IMMNotificationClient` (default render device changed, device added,
//! removed, state or name changed), `IAudioEndpointVolumeCallback` on the
//! current default output (volume keys, other apps), `IAudioSessionNotification`
//! (a new session) and one `IAudioSessionEvents` per session (volume, mute,
//! state, name, disconnect). The endpoint volume and session subscriptions
//! follow the default output: they are dropped and re-made when it changes.
//!
//! Idle cost: none. The worker sleeps until a callback or a command; a wake
//! re-reads only what its tag covers (a volume key re-reads two values).
//! Volumes are quantised to 1 %, so float noise does not republish.

use std::collections::HashMap;

use anyhow::Context as _;
use windows::core::{w, Interface, PCWSTR, PWSTR};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, PROPERTYKEY, S_OK};
use windows::Win32::Media::Audio::Endpoints::{
    IAudioEndpointVolume, IAudioEndpointVolumeCallback, IAudioEndpointVolumeCallback_Impl,
};
use windows::Win32::Media::Audio::{
    eCommunications, eConsole, eMultimedia, eRender, AudioSessionDisconnectReason,
    AudioSessionState, AudioSessionStateActive, AudioSessionStateExpired, EDataFlow, ERole,
    IAudioSessionControl, IAudioSessionControl2, IAudioSessionEvents, IAudioSessionEvents_Impl,
    IAudioSessionManager2, IAudioSessionNotification, IAudioSessionNotification_Impl, IMMDevice,
    IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Impl, ISimpleAudioVolume,
    MMDeviceEnumerator, AUDIO_VOLUME_NOTIFICATION_DATA, DEVICE_STATE, DEVICE_STATE_ACTIVE,
};
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
};
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToStringAlloc};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL, STGM_READ};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Shell::SHLoadIndirectString;
use windows_core::{implement, Ref, BOOL, GUID};

use super::{Context, Service, Waker};

/// Wake tags. Each re-reads a different amount.
/// The default render device, the device list or a device name changed.
const WAKE_DEVICES: usize = 1;
/// The default output's volume or mute changed.
const WAKE_VOLUME: usize = 2;
/// A session appeared or disconnected: re-enumerate.
const WAKE_SESSIONS: usize = 3;
/// A session's volume, mute, state or name changed.
const WAKE_SESSION_VALUES: usize = 4;

/// The audio provider ([`Service::NAME`] `"audio"`).
pub struct Audio {
    enumerator: IMMDeviceEnumerator,
    device_events: IMMNotificationClient,
    waker: Waker,
    /// Subscriptions on the current default output; `None` with no output.
    output: Option<Output>,
    /// Active render devices, as last read.
    devices: Vec<RawDevice>,
}

/// What the audio widgets render.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AudioState {
    /// The default render (output) device; `None` if there is none.
    pub output: Option<Endpoint>,
    /// The active render devices, for the device picker, sorted by name.
    pub outputs: Vec<DeviceInfo>,
    /// Per-app sessions on the default output, sorted by name. Expired
    /// sessions are left out.
    pub sessions: Vec<AppSession>,
}

/// The default output device and its master volume.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Endpoint {
    /// The endpoint id (what [`AudioCommand::SetDefaultOutput`] takes).
    pub id: String,
    /// The friendly name ("Speakers (Realtek(R) Audio)").
    pub name: String,
    /// Master volume, a 0.0..=1.0 scalar quantised to 1 %.
    pub volume: f32,
    /// Whether the endpoint is muted.
    pub muted: bool,
}

/// An active render device, for the device picker.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DeviceInfo {
    /// The endpoint id.
    pub id: String,
    /// The friendly name.
    pub name: String,
    /// Whether this is the default output.
    pub is_default: bool,
}

/// An audio session on the default output (usually one per app process).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AppSession {
    /// The session instance identifier (what the session commands take).
    pub id: String,
    /// The session's display name, else the app's description or executable
    /// name; "System sounds" for the system sounds session.
    pub name: String,
    /// Session volume, a 0.0..=1.0 scalar quantised to 1 %.
    pub volume: f32,
    /// Whether the session is muted.
    pub muted: bool,
    /// Whether the session is playing (has an open stream that is running).
    pub active: bool,
}

/// What the UI can ask the audio provider for.
#[derive(Debug, Clone, PartialEq)]
pub enum AudioCommand {
    /// Set the default output's volume (0.0..=1.0, clamped).
    SetVolume(f32),
    /// Change the default output's volume by a delta, clamped to 0.0..=1.0.
    /// A positive step also unmutes, as the volume keys do.
    StepVolume(f32),
    /// Mute or unmute the default output.
    SetMuted(bool),
    /// Toggle the default output's mute.
    ToggleMute,
    /// Make the device with this endpoint id the default output (all roles).
    /// Uses the undocumented `IPolicyConfig`; a failure is logged and ignored.
    SetDefaultOutput(String),
    /// Set a session's volume (0.0..=1.0, clamped).
    SetSessionVolume {
        /// The session instance id ([`AppSession::id`]).
        id: String,
        /// The new volume.
        volume: f32,
    },
    /// Mute or unmute a session.
    SetSessionMuted {
        /// The session instance id ([`AppSession::id`]).
        id: String,
        /// Whether to mute.
        muted: bool,
    },
}

impl Service for Audio {
    type State = AudioState;
    type Command = AudioCommand;
    const NAME: &'static str = "audio";

    fn start(cx: &Context<AudioState>) -> anyhow::Result<Self> {
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
                .context("creating the MMDeviceEnumerator")?;
        let waker = cx.waker();
        let device_events: IMMNotificationClient = DeviceEvents { waker }.into();
        // Subscribe before the first read, so no change falls in between.
        unsafe { enumerator.RegisterEndpointNotificationCallback(&device_events) }
            .context("registering the endpoint notification callback")?;
        let mut audio = Audio {
            enumerator,
            device_events,
            waker,
            output: None,
            devices: Vec::new(),
        };
        audio.refresh_devices();
        audio.publish(cx);
        Ok(audio)
    }

    fn wake(&mut self, tag: usize, cx: &Context<AudioState>) {
        tracing::trace!(tag, "audio wake");
        match tag {
            WAKE_DEVICES => self.refresh_devices(),
            WAKE_VOLUME => {
                if let Some(output) = &mut self.output {
                    output.read_volume();
                }
            }
            WAKE_SESSIONS => {
                if let Some(sessions) = self.output.as_mut().and_then(|o| o.sessions.as_mut()) {
                    sessions.sync(self.waker);
                }
            }
            WAKE_SESSION_VALUES => {
                if let Some(sessions) = self.output.as_mut().and_then(|o| o.sessions.as_mut()) {
                    sessions.read_values();
                }
            }
            _ => return,
        }
        self.publish(cx);
    }

    fn command(&mut self, command: AudioCommand, cx: &Context<AudioState>) {
        if let Err(e) = self.run(command) {
            tracing::warn!("audio command failed: {e:#}");
        }
        self.publish(cx);
    }
}

impl Audio {
    fn run(&mut self, command: AudioCommand) -> anyhow::Result<()> {
        match command {
            AudioCommand::SetDefaultOutput(id) => {
                // The notification client reports the change, which re-binds.
                set_default_endpoint(&id);
                return Ok(());
            }
            AudioCommand::SetSessionVolume { id, volume } => {
                let session = self.session(&id)?;
                unsafe {
                    session
                        .volume
                        .SetMasterVolume(volume.clamp(0.0, 1.0), std::ptr::null())
                }
                .context("ISimpleAudioVolume::SetMasterVolume")?;
                session.read();
                return Ok(());
            }
            AudioCommand::SetSessionMuted { id, muted } => {
                let session = self.session(&id)?;
                unsafe { session.volume.SetMute(muted, std::ptr::null()) }
                    .context("ISimpleAudioVolume::SetMute")?;
                session.read();
                return Ok(());
            }
            _ => {}
        }
        let output = self.output.as_mut().context("no default output")?;
        // Read the live values: the cached ones may lag a callback in flight.
        output.read_volume();
        let (volume, muted) = (output.raw.volume, output.raw.muted);
        let (new_volume, new_muted) = match command {
            AudioCommand::SetVolume(v) => (Some(v.clamp(0.0, 1.0)), None),
            AudioCommand::StepVolume(delta) => {
                let (v, m) = stepped(volume, muted, delta);
                (Some(v), (m != muted).then_some(m))
            }
            AudioCommand::SetMuted(m) => (None, Some(m)),
            AudioCommand::ToggleMute => (None, Some(!muted)),
            _ => unreachable!("handled above"),
        };
        if let Some(v) = new_volume {
            unsafe {
                output
                    .volume
                    .SetMasterVolumeLevelScalar(v, std::ptr::null())
            }
            .context("IAudioEndpointVolume::SetMasterVolumeLevelScalar")?;
        }
        if let Some(m) = new_muted {
            unsafe { output.volume.SetMute(m, std::ptr::null()) }
                .context("IAudioEndpointVolume::SetMute")?;
        }
        output.read_volume();
        Ok(())
    }

    fn session(&mut self, id: &str) -> anyhow::Result<&mut TrackedSession> {
        self.output
            .as_mut()
            .and_then(|o| o.sessions.as_mut())
            .and_then(|s| s.tracked.get_mut(id))
            .with_context(|| format!("no session {id}"))
    }

    /// Re-read the default output (re-binding if it changed), the device
    /// list, and the default output's volume and sessions.
    fn refresh_devices(&mut self) {
        let default = match unsafe { self.enumerator.GetDefaultAudioEndpoint(eRender, eConsole) } {
            Ok(device) => Some(device),
            Err(e) => {
                // E_NOTFOUND: no output device at all.
                tracing::debug!("no default render endpoint: {e}");
                None
            }
        };
        let default_id = default.as_ref().and_then(|d| device_id(d).ok());
        if self.output.as_ref().map(|o| &o.raw.id) != default_id.as_ref() {
            // Unsubscribe from the old device before subscribing to the new.
            self.output = None;
            if let (Some(device), Some(id)) = (default, default_id) {
                match Output::bind(device, id, self.waker) {
                    Ok(output) => self.output = Some(output),
                    Err(e) => tracing::warn!("default output unavailable: {e:#}"),
                }
            }
        } else if let Some(output) = &mut self.output {
            // Same device: its name may have changed, and a burst of device
            // events is when a stale value would otherwise stick.
            output.raw.name = device_name(&output.device);
            output.read_volume();
            if let Some(sessions) = &mut output.sessions {
                sessions.sync(self.waker);
            }
        }
        self.devices = match self.read_devices() {
            Ok(devices) => devices,
            Err(e) => {
                tracing::warn!("listing render devices: {e:#}");
                Vec::new()
            }
        };
    }

    fn read_devices(&self) -> anyhow::Result<Vec<RawDevice>> {
        let collection = unsafe {
            self.enumerator
                .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
        }
        .context("EnumAudioEndpoints")?;
        let count = unsafe { collection.GetCount() }.context("IMMDeviceCollection::GetCount")?;
        let mut devices = Vec::with_capacity(count as usize);
        for i in 0..count {
            let Ok(device) = (unsafe { collection.Item(i) }) else {
                continue;
            };
            let Ok(id) = device_id(&device) else {
                continue;
            };
            devices.push(RawDevice {
                id,
                name: device_name(&device),
            });
        }
        Ok(devices)
    }

    fn publish(&self, cx: &Context<AudioState>) {
        let output = self.output.as_ref();
        let sessions = output
            .and_then(|o| o.sessions.as_ref())
            .map(|s| s.tracked.values().map(|t| t.raw.clone()).collect())
            .unwrap_or_default();
        cx.publish(build_state(
            output.map(|o| o.raw.clone()),
            &self.devices,
            sessions,
        ));
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        self.output = None;
        if let Err(e) = unsafe {
            self.enumerator
                .UnregisterEndpointNotificationCallback(&self.device_events)
        } {
            tracing::debug!("UnregisterEndpointNotificationCallback: {e}");
        }
    }
}

/// The default output and its subscriptions. Dropping it unsubscribes.
struct Output {
    device: IMMDevice,
    volume: IAudioEndpointVolume,
    volume_events: IAudioEndpointVolumeCallback,
    /// `None` if the session manager could not be opened (the volume still works).
    sessions: Option<Sessions>,
    /// The last values read (unquantised).
    raw: Endpoint,
}

impl Output {
    fn bind(device: IMMDevice, id: String, waker: Waker) -> anyhow::Result<Self> {
        let volume: IAudioEndpointVolume = unsafe { device.Activate(CLSCTX_ALL, None) }
            .context("activating IAudioEndpointVolume")?;
        let volume_events: IAudioEndpointVolumeCallback = VolumeEvents { waker }.into();
        unsafe { volume.RegisterControlChangeNotify(&volume_events) }
            .context("RegisterControlChangeNotify")?;
        let sessions = match Sessions::bind(&device, waker) {
            Ok(s) => Some(s),
            Err(e) => {
                tracing::warn!("audio sessions unavailable: {e:#}");
                None
            }
        };
        let name = device_name(&device);
        tracing::debug!(%id, %name, "bound the default output");
        let mut output = Output {
            device,
            volume,
            volume_events,
            sessions,
            raw: Endpoint {
                id,
                name,
                ..Default::default()
            },
        };
        output.read_volume();
        Ok(output)
    }

    fn read_volume(&mut self) {
        match unsafe { self.volume.GetMasterVolumeLevelScalar() } {
            Ok(v) => self.raw.volume = v,
            Err(e) => tracing::debug!("GetMasterVolumeLevelScalar: {e}"),
        }
        match unsafe { self.volume.GetMute() } {
            Ok(m) => self.raw.muted = m.as_bool(),
            Err(e) => tracing::debug!("IAudioEndpointVolume::GetMute: {e}"),
        }
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        if let Err(e) = unsafe {
            self.volume
                .UnregisterControlChangeNotify(&self.volume_events)
        } {
            tracing::debug!("UnregisterControlChangeNotify: {e}");
        }
        // `sessions` drops after this, unregistering its callbacks.
    }
}

/// The default output's session manager, its notification, and the sessions
/// followed. Dropping it unsubscribes from all of them.
struct Sessions {
    manager: IAudioSessionManager2,
    events: IAudioSessionNotification,
    /// By session instance id.
    tracked: HashMap<String, TrackedSession>,
}

impl Sessions {
    fn bind(device: &IMMDevice, waker: Waker) -> anyhow::Result<Self> {
        let manager: IAudioSessionManager2 = unsafe { device.Activate(CLSCTX_ALL, None) }
            .context("activating IAudioSessionManager2")?;
        let events: IAudioSessionNotification = SessionCreated { waker }.into();
        unsafe { manager.RegisterSessionNotification(&events) }
            .context("RegisterSessionNotification")?;
        let mut sessions = Sessions {
            manager,
            events,
            tracked: HashMap::new(),
        };
        // Also needed for the registration to take: session notifications
        // only arrive once the sessions have been enumerated.
        sessions.sync(waker);
        Ok(sessions)
    }

    /// Re-enumerate: follow new sessions, drop ones that are gone or expired,
    /// and read every session's values.
    fn sync(&mut self, waker: Waker) {
        let listed = match self.list() {
            Ok(listed) => listed,
            Err(e) => {
                tracing::warn!("enumerating audio sessions: {e:#}");
                return;
            }
        };
        let mut seen = Vec::with_capacity(listed.len());
        for control in listed {
            let Ok(id) = (unsafe { control.GetSessionInstanceIdentifier() }).map(take_pwstr) else {
                continue;
            };
            if unsafe { control.GetState() } == Ok(AudioSessionStateExpired) {
                continue;
            }
            if !self.tracked.contains_key(&id) {
                match TrackedSession::follow(control, id.clone(), waker) {
                    Ok(session) => {
                        self.tracked.insert(id.clone(), session);
                    }
                    Err(e) => {
                        tracing::debug!(%id, "skipping audio session: {e:#}");
                        continue;
                    }
                }
            }
            seen.push(id);
        }
        // Dropping a `TrackedSession` unregisters its events.
        self.tracked.retain(|id, _| seen.contains(id));
        self.read_values();
    }

    fn list(&self) -> anyhow::Result<Vec<IAudioSessionControl2>> {
        let sessions =
            unsafe { self.manager.GetSessionEnumerator() }.context("GetSessionEnumerator")?;
        let count = unsafe { sessions.GetCount() }.context("IAudioSessionEnumerator::GetCount")?;
        Ok((0..count)
            .filter_map(|i| unsafe { sessions.GetSession(i) }.ok())
            .filter_map(|c: IAudioSessionControl| c.cast::<IAudioSessionControl2>().ok())
            .collect())
    }

    /// Re-read every followed session; stop following expired ones.
    fn read_values(&mut self) {
        for session in self.tracked.values_mut() {
            session.read();
        }
        self.tracked
            .retain(|_, s| s.raw.state != SessionState::Expired);
    }
}

impl Drop for Sessions {
    fn drop(&mut self) {
        self.tracked.clear();
        if let Err(e) = unsafe { self.manager.UnregisterSessionNotification(&self.events) } {
            tracing::debug!("UnregisterSessionNotification: {e}");
        }
    }
}

/// A followed session. Dropping it unregisters its events.
struct TrackedSession {
    control: IAudioSessionControl2,
    volume: ISimpleAudioVolume,
    events: IAudioSessionEvents,
    /// The display name as last read and its resolved form (an indirect
    /// "@dll,-id" string is loaded once, not on every read).
    display_raw: String,
    raw: RawSession,
}

impl TrackedSession {
    fn follow(control: IAudioSessionControl2, id: String, waker: Waker) -> anyhow::Result<Self> {
        let volume: ISimpleAudioVolume = control.cast().context("ISimpleAudioVolume")?;
        let events: IAudioSessionEvents = SessionEvents { waker }.into();
        unsafe { control.RegisterAudioSessionNotification(&events) }
            .context("RegisterAudioSessionNotification")?;
        let is_system = unsafe { control.IsSystemSoundsSession() } == S_OK;
        let process_name = if is_system {
            None
        } else {
            unsafe { control.GetProcessId() }
                .ok()
                .and_then(process_name)
        };
        let mut session = TrackedSession {
            control,
            volume,
            events,
            display_raw: String::new(),
            raw: RawSession {
                id,
                is_system,
                process_name,
                ..Default::default()
            },
        };
        session.read();
        Ok(session)
    }

    fn read(&mut self) {
        let raw = &mut self.raw;
        if let Ok(state) = unsafe { self.control.GetState() } {
            raw.state = SessionState::from(state);
        }
        if let Ok(v) = unsafe { self.volume.GetMasterVolume() } {
            raw.volume = v;
        }
        if let Ok(m) = unsafe { self.volume.GetMute() } {
            raw.muted = m.as_bool();
        }
        if let Ok(display) = unsafe { self.control.GetDisplayName() }.map(take_pwstr) {
            if display != self.display_raw {
                raw.display_name = if raw.is_system {
                    String::new()
                } else {
                    resolve_indirect(&display)
                };
                self.display_raw = display;
            }
        }
    }
}

impl Drop for TrackedSession {
    fn drop(&mut self) {
        if let Err(e) = unsafe {
            self.control
                .UnregisterAudioSessionNotification(&self.events)
        } {
            tracing::debug!(id = %self.raw.id, "UnregisterAudioSessionNotification: {e}");
        }
    }
}

// ---------------------------------------------------------------------------
// COM callbacks. They run on Core Audio's threads, so they only wake the
// worker; the worker re-reads.

#[implement(IMMNotificationClient)]
struct DeviceEvents {
    waker: Waker,
}

impl IMMNotificationClient_Impl for DeviceEvents_Impl {
    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> windows_core::Result<()> {
        self.waker.wake(WAKE_DEVICES);
        Ok(())
    }

    fn OnDeviceAdded(&self, _: &PCWSTR) -> windows_core::Result<()> {
        self.waker.wake(WAKE_DEVICES);
        Ok(())
    }

    fn OnDeviceRemoved(&self, _: &PCWSTR) -> windows_core::Result<()> {
        self.waker.wake(WAKE_DEVICES);
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        _: ERole,
        _: &PCWSTR,
    ) -> windows_core::Result<()> {
        // Capture devices are not followed.
        if flow == eRender {
            self.waker.wake(WAKE_DEVICES);
        }
        Ok(())
    }

    fn OnPropertyValueChanged(&self, _: &PCWSTR, key: &PROPERTYKEY) -> windows_core::Result<()> {
        // Some drivers change other properties often; only the name is shown.
        if *key == PKEY_Device_FriendlyName {
            self.waker.wake(WAKE_DEVICES);
        }
        Ok(())
    }
}

#[implement(IAudioEndpointVolumeCallback)]
struct VolumeEvents {
    waker: Waker,
}

impl IAudioEndpointVolumeCallback_Impl for VolumeEvents_Impl {
    fn OnNotify(&self, _: *mut AUDIO_VOLUME_NOTIFICATION_DATA) -> windows_core::Result<()> {
        self.waker.wake(WAKE_VOLUME);
        Ok(())
    }
}

#[implement(IAudioSessionNotification)]
struct SessionCreated {
    waker: Waker,
}

impl IAudioSessionNotification_Impl for SessionCreated_Impl {
    fn OnSessionCreated(&self, _: Ref<'_, IAudioSessionControl>) -> windows_core::Result<()> {
        self.waker.wake(WAKE_SESSIONS);
        Ok(())
    }
}

#[implement(IAudioSessionEvents)]
struct SessionEvents {
    waker: Waker,
}

impl IAudioSessionEvents_Impl for SessionEvents_Impl {
    fn OnDisplayNameChanged(&self, _: &PCWSTR, _: *const GUID) -> windows_core::Result<()> {
        self.waker.wake(WAKE_SESSION_VALUES);
        Ok(())
    }

    fn OnIconPathChanged(&self, _: &PCWSTR, _: *const GUID) -> windows_core::Result<()> {
        Ok(())
    }

    fn OnSimpleVolumeChanged(&self, _: f32, _: BOOL, _: *const GUID) -> windows_core::Result<()> {
        self.waker.wake(WAKE_SESSION_VALUES);
        Ok(())
    }

    fn OnChannelVolumeChanged(
        &self,
        _: u32,
        _: *const f32,
        _: u32,
        _: *const GUID,
    ) -> windows_core::Result<()> {
        Ok(())
    }

    fn OnGroupingParamChanged(&self, _: *const GUID, _: *const GUID) -> windows_core::Result<()> {
        Ok(())
    }

    fn OnStateChanged(&self, _: AudioSessionState) -> windows_core::Result<()> {
        self.waker.wake(WAKE_SESSION_VALUES);
        Ok(())
    }

    fn OnSessionDisconnected(&self, _: AudioSessionDisconnectReason) -> windows_core::Result<()> {
        self.waker.wake(WAKE_SESSIONS);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Thin OS helpers.

/// A COM-allocated string, freed after copying.
fn take_pwstr(p: PWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    let s = unsafe { p.to_string() }.unwrap_or_default();
    unsafe { CoTaskMemFree(Some(p.0 as *const _)) };
    s
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn device_id(device: &IMMDevice) -> windows_core::Result<String> {
    unsafe { device.GetId() }.map(take_pwstr)
}

/// The device's friendly name, or "" if it cannot be read.
fn device_name(device: &IMMDevice) -> String {
    let read = || -> windows_core::Result<String> {
        let store = unsafe { device.OpenPropertyStore(STGM_READ) }?;
        let mut value = unsafe { store.GetValue(&PKEY_Device_FriendlyName) }?;
        let name = unsafe { PropVariantToStringAlloc(&value) }.map(take_pwstr);
        let _ = unsafe { PropVariantClear(&mut value) };
        name
    };
    read().unwrap_or_else(|e| {
        tracing::debug!("reading a device name: {e}");
        String::new()
    })
}

/// Load an indirect "@file,-id" display name; other names pass through. An
/// unloadable one becomes "" so the process name is used instead.
fn resolve_indirect(display: &str) -> String {
    if !display.starts_with('@') {
        return display.to_owned();
    }
    let source = wide(display);
    let mut buf = [0u16; 512];
    match unsafe { SHLoadIndirectString(PCWSTR(source.as_ptr()), &mut buf, None) } {
        Ok(()) => {
            let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            String::from_utf16_lossy(&buf[..len])
        }
        Err(_) => String::new(),
    }
}

/// The process's file description, else its executable stem. `None` if the
/// process cannot be opened (protected, or already gone).
fn process_name(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    let path = unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    }
    .ok()
    .map(|()| String::from_utf16_lossy(&buf[..len as usize]));
    let _ = unsafe { CloseHandle(process) };
    let path = path?;
    process_label(file_description(&path).as_deref(), &path)
}

/// The `FileDescription` from an executable's version resource.
fn file_description(path: &str) -> Option<String> {
    let path = wide(path);
    let size = unsafe { GetFileVersionInfoSizeW(PCWSTR(path.as_ptr()), None) };
    if size == 0 {
        return None;
    }
    let mut data = vec![0u8; size as usize];
    unsafe { GetFileVersionInfoW(PCWSTR(path.as_ptr()), None, size, data.as_mut_ptr().cast()) }
        .ok()?;
    // A value's pointer into `data` and its length: bytes for the binary
    // translation table, UTF-16 units for strings.
    let query = |key: PCWSTR| -> Option<(*const u16, usize)> {
        let mut ptr = std::ptr::null_mut();
        let mut len = 0u32;
        let ok = unsafe { VerQueryValueW(data.as_ptr().cast(), key, &mut ptr, &mut len) };
        (ok.as_bool() && !ptr.is_null() && len > 0).then_some((ptr as *const u16, len as usize))
    };
    // The file's own language/code-page pairs first, then US English.
    let mut languages: Vec<(u16, u16)> = query(w!("\\VarFileInfo\\Translation"))
        .map(|(ptr, bytes)| {
            let pairs = unsafe { std::slice::from_raw_parts(ptr, bytes / 2) };
            pairs
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&[l, c]| (l, c))
                .collect()
        })
        .unwrap_or_default();
    languages.extend([(0x0409, 0x04b0), (0x0409, 0x04e4)]);
    languages.into_iter().find_map(|(lang, code_page)| {
        let key = wide(&format!(
            "\\StringFileInfo\\{lang:04x}{code_page:04x}\\FileDescription"
        ));
        let (ptr, units) = query(PCWSTR(key.as_ptr()))?;
        let text = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(ptr, units) });
        let text = text.trim_end_matches('\0').trim();
        (!text.is_empty()).then(|| text.to_owned())
    })
}

/// Make `id` the default output for every role, through the undocumented
/// `IPolicyConfig` (what the Sound settings use). Fails soft: a missing or
/// changed interface is logged, and nothing happens.
fn set_default_endpoint(id: &str) {
    #[windows_core::interface("f8679f50-850a-41cf-9c72-430f290290c8")]
    unsafe trait IPolicyConfig: windows_core::IUnknown {
        // Slots before SetDefaultEndpoint, never called: only their count
        // matters.
        fn get_mix_format(&self) -> windows_core::HRESULT;
        fn get_device_format(&self) -> windows_core::HRESULT;
        fn reset_device_format(&self) -> windows_core::HRESULT;
        fn set_device_format(&self) -> windows_core::HRESULT;
        fn get_processing_period(&self) -> windows_core::HRESULT;
        fn set_processing_period(&self) -> windows_core::HRESULT;
        fn get_share_mode(&self) -> windows_core::HRESULT;
        fn set_share_mode(&self) -> windows_core::HRESULT;
        fn get_property_value(&self) -> windows_core::HRESULT;
        fn set_property_value(&self) -> windows_core::HRESULT;
        fn set_default_endpoint(&self, device_id: PCWSTR, role: ERole) -> windows_core::HRESULT;
    }
    const CLSID_POLICY_CONFIG_CLIENT: GUID =
        GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);

    let policy: IPolicyConfig =
        match unsafe { CoCreateInstance(&CLSID_POLICY_CONFIG_CLIENT, None, CLSCTX_ALL) } {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!("IPolicyConfig unavailable, cannot switch the output: {e}");
                return;
            }
        };
    let id_w = wide(id);
    for role in [eConsole, eMultimedia, eCommunications] {
        let hr = unsafe { policy.set_default_endpoint(PCWSTR(id_w.as_ptr()), role) };
        if hr.is_err() {
            tracing::warn!(%id, role = role.0, "IPolicyConfig::SetDefaultEndpoint: {hr:?}");
            return;
        }
    }
    tracing::debug!(%id, "set the default output");
}

// ---------------------------------------------------------------------------
// Pure logic.

/// A render device as read.
#[derive(Debug, Clone, PartialEq, Default)]
struct RawDevice {
    id: String,
    name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum SessionState {
    #[default]
    Inactive,
    Active,
    Expired,
}

impl From<AudioSessionState> for SessionState {
    fn from(state: AudioSessionState) -> Self {
        if state == AudioSessionStateActive {
            SessionState::Active
        } else if state == AudioSessionStateExpired {
            SessionState::Expired
        } else {
            SessionState::Inactive
        }
    }
}

/// A session as read, before naming and quantising.
#[derive(Debug, Clone, PartialEq, Default)]
struct RawSession {
    /// The session instance id.
    id: String,
    /// The display name, resolved; "" if the app set none.
    display_name: String,
    is_system: bool,
    /// The owning process's description or executable stem.
    process_name: Option<String>,
    volume: f32,
    muted: bool,
    state: SessionState,
}

/// Round a volume scalar to 1 %, within 0.0..=1.0.
fn quantise(volume: f32) -> f32 {
    if volume.is_nan() {
        return 0.0;
    }
    (volume.clamp(0.0, 1.0) * 100.0).round() / 100.0
}

/// The volume and mute after stepping by `delta`: clamped and quantised, and
/// a step up unmutes (as the volume keys do).
fn stepped(volume: f32, muted: bool, delta: f32) -> (f32, bool) {
    let volume = quantise(quantise(volume) + delta);
    let muted = muted && delta <= 0.0;
    (volume, muted)
}

/// A file description if it says something, else the executable's stem.
fn process_label(description: Option<&str>, exe_path: &str) -> Option<String> {
    if let Some(d) = description.map(str::trim).filter(|d| !d.is_empty()) {
        return Some(d.to_owned());
    }
    exe_stem(exe_path)
}

/// "C:\\x\\Spotify.exe" → "Spotify".
fn exe_stem(path: &str) -> Option<String> {
    let file = path.rsplit(['\\', '/']).next()?;
    let stem = match file.rfind('.') {
        Some(dot) if dot > 0 => &file[..dot],
        _ => file,
    };
    (!stem.is_empty()).then(|| stem.to_owned())
}

/// The executable stem from a session instance id, which looks like
/// `{0.0.0.00000000}.{guid}|\Device\HarddiskVolume3\...\app.exe%b{guid}|1%b1234`.
/// The fallback when the process cannot be opened.
fn exe_stem_from_instance_id(id: &str) -> Option<String> {
    let path = id.split('|').nth(1)?;
    let path = path.split("%b").next()?;
    if path.is_empty() || path.starts_with('#') {
        return None;
    }
    exe_stem(path)
}

/// What a session is called in the mixer.
fn session_name(session: &RawSession) -> String {
    if session.is_system {
        return "System sounds".to_owned();
    }
    let display = session.display_name.trim();
    if !display.is_empty() {
        return display.to_owned();
    }
    session
        .process_name
        .clone()
        .or_else(|| exe_stem_from_instance_id(&session.id))
        .unwrap_or_else(|| "Unknown app".to_owned())
}

/// The snapshot: quantised, expired sessions left out, devices and sessions
/// sorted by name (case-insensitively, then by id so the order is stable).
fn build_state(
    output: Option<Endpoint>,
    devices: &[RawDevice],
    sessions: Vec<RawSession>,
) -> AudioState {
    let default_id = output.as_ref().map(|o| o.id.as_str());
    let mut outputs: Vec<DeviceInfo> = devices
        .iter()
        .map(|d| DeviceInfo {
            id: d.id.clone(),
            name: d.name.clone(),
            is_default: Some(d.id.as_str()) == default_id,
        })
        .collect();
    outputs.sort_by_cached_key(|d| (d.name.to_lowercase(), d.id.clone()));

    let output = output.map(|o| Endpoint {
        // A name missing from the property store: use the picker's, if any.
        name: if o.name.is_empty() {
            devices
                .iter()
                .find(|d| d.id == o.id)
                .map(|d| d.name.clone())
                .unwrap_or_default()
        } else {
            o.name
        },
        volume: quantise(o.volume),
        ..o
    });

    let mut sessions: Vec<AppSession> = sessions
        .into_iter()
        .filter(|s| s.state != SessionState::Expired)
        .map(|s| AppSession {
            name: session_name(&s),
            volume: quantise(s.volume),
            muted: s.muted,
            active: s.state == SessionState::Active,
            id: s.id,
        })
        .collect();
    sessions.sort_by_cached_key(|s| (s.name.to_lowercase(), s.id.clone()));

    AudioState {
        output,
        outputs,
        sessions,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantise_rounds_to_a_percent_and_clamps() {
        assert_eq!(quantise(0.499_999_97), 0.5);
        assert_eq!(quantise(0.504), 0.5);
        assert_eq!(quantise(0.506), 0.51);
        assert_eq!(quantise(-0.2), 0.0);
        assert_eq!(quantise(1.3), 1.0);
        assert_eq!(quantise(f32::NAN), 0.0);
        // Float noise below half a percent does not change the snapshot.
        assert_eq!(quantise(0.3), quantise(0.300_001));
    }

    #[test]
    fn stepping_clamps_and_unmutes_upwards() {
        assert_eq!(stepped(0.5, false, 0.02), (0.52, false));
        assert_eq!(stepped(0.499_999_97, false, 0.02), (0.52, false));
        assert_eq!(stepped(0.99, false, 0.02), (1.0, false));
        assert_eq!(stepped(0.01, false, -0.02), (0.0, false));
        assert_eq!(stepped(0.3, true, 0.02), (0.32, false));
        assert_eq!(stepped(0.3, true, -0.02), (0.28, true));
        assert_eq!(stepped(0.3, true, 0.0), (0.3, true));
    }

    #[test]
    fn exe_stems() {
        assert_eq!(
            exe_stem(r"C:\Program Files\Spotify\Spotify.exe").as_deref(),
            Some("Spotify")
        );
        assert_eq!(exe_stem("app").as_deref(), Some("app"));
        assert_eq!(exe_stem(r"C:\x\.hidden").as_deref(), Some(".hidden"));
        assert_eq!(exe_stem(r"C:\x\"), None);
        assert_eq!(
            process_label(Some("  Microsoft Edge "), r"C:\x\msedge.exe").as_deref(),
            Some("Microsoft Edge")
        );
        assert_eq!(
            process_label(Some(""), r"C:\x\msedge.exe").as_deref(),
            Some("msedge")
        );
        assert_eq!(
            process_label(None, r"C:\x\msedge.exe").as_deref(),
            Some("msedge")
        );
    }

    #[test]
    fn stem_from_a_session_instance_id() {
        let id = r"{0.0.0.00000000}.{5b1c8b9a-0000-4b38-9d5c-7d1e2d6e9f00}|\Device\HarddiskVolume3\Program Files\Mozilla Firefox\firefox.exe%b{00000000-0000-0000-0000-000000000000}|1%b17436";
        assert_eq!(exe_stem_from_instance_id(id).as_deref(), Some("firefox"));
        // The system sounds session has no executable path.
        let system = r"{0.0.0.00000000}.{5b1c8b9a-0000-4b38-9d5c-7d1e2d6e9f00}|#%b{A9EF3FD9-4240-455E-A4D5-F2B3301887B2}|1%b#";
        assert_eq!(exe_stem_from_instance_id(system), None);
        assert_eq!(exe_stem_from_instance_id("garbage"), None);
    }

    fn session(id: &str) -> RawSession {
        RawSession {
            id: id.to_owned(),
            volume: 1.0,
            ..Default::default()
        }
    }

    #[test]
    fn session_names() {
        let system = RawSession {
            is_system: true,
            display_name: "ignored".into(),
            ..session("s")
        };
        assert_eq!(session_name(&system), "System sounds");

        let named = RawSession {
            display_name: " Discord ".into(),
            process_name: Some("Discord.exe desc".into()),
            ..session("a")
        };
        assert_eq!(session_name(&named), "Discord");

        let process = RawSession {
            process_name: Some("Spotify".into()),
            ..session("b")
        };
        assert_eq!(session_name(&process), "Spotify");

        let from_id = session(r"x|\Device\HarddiskVolume3\Apps\vlc.exe%b{0}|1%b5");
        assert_eq!(session_name(&from_id), "vlc");

        assert_eq!(session_name(&session("opaque")), "Unknown app");
    }

    #[test]
    fn building_the_snapshot() {
        let devices = vec![
            RawDevice {
                id: "spk".into(),
                name: "speakers".into(),
            },
            RawDevice {
                id: "hp".into(),
                name: "Headphones".into(),
            },
            RawDevice {
                id: "tv".into(),
                name: "TV".into(),
            },
        ];
        let output = Endpoint {
            id: "spk".into(),
            name: String::new(),
            volume: 0.429_999_9,
            muted: true,
        };
        let sessions = vec![
            RawSession {
                process_name: Some("zoom".into()),
                volume: 0.333,
                state: SessionState::Active,
                ..session("z")
            },
            RawSession {
                process_name: Some("Old".into()),
                state: SessionState::Expired,
                ..session("o")
            },
            RawSession {
                is_system: true,
                muted: true,
                ..session("sys")
            },
            RawSession {
                process_name: Some("Arc".into()),
                ..session("a")
            },
        ];
        let state = build_state(Some(output), &devices, sessions);
        assert_eq!(
            state.output,
            Some(Endpoint {
                id: "spk".into(),
                name: "speakers".into(),
                volume: 0.43,
                muted: true,
            })
        );
        let outputs: Vec<(&str, bool)> = state
            .outputs
            .iter()
            .map(|d| (d.name.as_str(), d.is_default))
            .collect();
        assert_eq!(
            outputs,
            [("Headphones", false), ("speakers", true), ("TV", false)]
        );
        assert_eq!(
            state.sessions,
            [
                AppSession {
                    id: "a".into(),
                    name: "Arc".into(),
                    volume: 1.0,
                    muted: false,
                    active: false,
                },
                AppSession {
                    id: "sys".into(),
                    name: "System sounds".into(),
                    volume: 1.0,
                    muted: true,
                    active: false,
                },
                AppSession {
                    id: "z".into(),
                    name: "zoom".into(),
                    volume: 0.33,
                    muted: false,
                    active: true,
                },
            ]
        );
    }

    #[test]
    fn no_output_means_nothing_is_default() {
        let devices = vec![RawDevice {
            id: "hp".into(),
            name: "Headphones".into(),
        }];
        let state = build_state(None, &devices, Vec::new());
        assert_eq!(state.output, None);
        assert!(!state.outputs[0].is_default);
        assert_eq!(build_state(None, &[], Vec::new()), AudioState::default());
    }

    #[test]
    fn tiny_volume_noise_builds_an_equal_snapshot() {
        let at = |v: f32| {
            build_state(
                Some(Endpoint {
                    id: "spk".into(),
                    name: "S".into(),
                    volume: v,
                    muted: false,
                }),
                &[],
                Vec::new(),
            )
        };
        assert_eq!(at(0.5), at(0.500_02));
        assert_ne!(at(0.5), at(0.51));
    }
}
