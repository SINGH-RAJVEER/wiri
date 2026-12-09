//! Network provider: connectivity (internet, local only, captive portal),
//! whether a wired connection is up, and the Wi-Fi radio, connection and
//! scanned networks.
//!
//! APIs:
//!
//! - Native Wifi (`wlanapi`): `WlanEnumInterfaces`, `WlanQueryInterface` (the
//!   current connection), `WlanGetAvailableNetworkList` (the last scan),
//!   `WlanScan`, `WlanConnect` (profile mode), `WlanDisconnect`.
//! - `Windows.Networking.Connectivity.NetworkInformation`: the internet
//!   profile's connectivity level, and the connected profiles' adapter types
//!   (IANA 6 is Ethernet).
//! - `Windows.Devices.Radios`: the Wi-Fi radio's on/off state, and turning it
//!   on or off.
//!
//! Wake sources: WLAN notifications (ACM and MSM: connection, disconnection,
//! scan complete/fail, signal quality, radio state, interface arrival and
//! removal, profile changes), `NetworkStatusChanged`, the radio's
//! `StateChanged`, and commands. WLAN events come in bursts (a connection
//! sends several), so they are debounced by a short one-shot timer. A scan is
//! started only by [`NetworkCommand::Scan`] (the panel opening), never on a
//! timer; `scanning` is cleared by the scan's completion or failure, or by a
//! 10 s one-shot timer in case neither arrives.
//!
//! Idle cost: nothing runs between events. While connected, Windows reports
//! signal quality changes every few seconds at most, and each costs a few
//! local RPCs to the WLAN service.
//!
//! No Wi-Fi adapter (or the WLAN service not running) is not an error: the
//! state has `wifi: None` and still reports connectivity and Ethernet. A
//! network status change retries opening the WLAN service, so an adapter that
//! appears later is picked up.
//!
//! Location consent: since Windows 11 24H2, Native Wifi denies anything that
//! reveals SSIDs (the network list, the connection's attributes, `WlanScan`,
//! MSM notifications) to desktop apps unless "Let desktop apps access your
//! location" is on. Without it this provider still reports the radio, the
//! connected network (SSID from its WinRT connection profile, signal from the
//! RSSI, which are not gated) and connectivity, but `networks` stays empty,
//! scans fail, and signal changes are only picked up on other events.

use std::ffi::c_void;
use std::time::Duration;

use anyhow::Context as _;
use windows::core::GUID;
use windows::Devices::Radios::{Radio, RadioAccessStatus, RadioKind, RadioState};
use windows::Foundation::TypedEventHandler;
use windows::Networking::Connectivity::{
    NetworkAuthenticationType, NetworkConnectivityLevel, NetworkInformation,
    NetworkStatusChangedEventHandler,
};
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_INVALID_STATE, ERROR_SUCCESS, HANDLE, WIN32_ERROR,
};
use windows::Win32::NetworkManagement::WiFi::{
    dot11_BSS_type_infrastructure, dot11_radio_state_on, wlan_connection_mode_profile,
    wlan_interface_state_connected, wlan_intf_opcode_current_connection,
    wlan_intf_opcode_radio_state, wlan_intf_opcode_rssi, wlan_notification_acm_connection_complete,
    wlan_notification_acm_disconnected, wlan_notification_acm_interface_arrival,
    wlan_notification_acm_interface_removal, wlan_notification_acm_profile_change,
    wlan_notification_acm_scan_complete, wlan_notification_acm_scan_fail,
    wlan_notification_msm_connected, wlan_notification_msm_disconnected,
    wlan_notification_msm_radio_state_change, wlan_notification_msm_signal_quality_change,
    WlanCloseHandle, WlanConnect, WlanDisconnect, WlanEnumInterfaces, WlanFreeMemory,
    WlanGetAvailableNetworkList, WlanOpenHandle, WlanQueryInterface, WlanRegisterNotification,
    WlanScan, DOT11_SSID, L2_NOTIFICATION_DATA, WLAN_API_VERSION_2_0, WLAN_AVAILABLE_NETWORK,
    WLAN_AVAILABLE_NETWORK_CONNECTED, WLAN_AVAILABLE_NETWORK_HAS_PROFILE,
    WLAN_AVAILABLE_NETWORK_LIST, WLAN_CONNECTION_ATTRIBUTES, WLAN_CONNECTION_PARAMETERS,
    WLAN_INTERFACE_INFO, WLAN_INTERFACE_INFO_LIST, WLAN_NOTIFICATION_SOURCES,
    WLAN_NOTIFICATION_SOURCE_ACM, WLAN_NOTIFICATION_SOURCE_MSM, WLAN_NOTIFICATION_SOURCE_NONE,
    WLAN_RADIO_STATE,
};

use super::{Context, Service, Waker};

/// Overall connectivity, from the internet connection profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Connectivity {
    /// No connection.
    #[default]
    None,
    /// Connected to a network without internet access.
    LocalOnly,
    /// Internet access is limited, usually by a captive portal.
    ConstrainedInternet,
    /// Full internet access.
    Internet,
}

/// One Wi-Fi network.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct WifiNetwork {
    /// The SSID: UTF-8 when it is valid UTF-8, otherwise each byte as Latin-1.
    pub ssid: String,
    /// Signal quality, 0..=100.
    pub signal: u8,
    /// The network needs a password or other credentials.
    pub secured: bool,
    /// Windows has a profile for it, so [`NetworkCommand::Connect`] works.
    pub known: bool,
    /// The adapter is connected to it.
    pub connected: bool,
}

/// The Wi-Fi adapter's state.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct WifiState {
    /// The Wi-Fi radio is on.
    pub enabled: bool,
    /// The network the adapter is connected to.
    pub connected: Option<WifiNetwork>,
    /// Networks from the last scan: one entry per SSID (the strongest),
    /// connected first, then known, then by signal. Hidden networks (empty
    /// SSID) are left out.
    pub networks: Vec<WifiNetwork>,
    /// A scan this provider started is running.
    pub scanning: bool,
    /// Windows denied the network names (the list or a scan): since 24H2 it
    /// does unless "Let desktop apps access your location" is on. `networks`
    /// is then empty; the panel says why and links to the location settings.
    pub names_hidden: bool,
}

/// The network provider's snapshot.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct NetworkState {
    /// Overall connectivity.
    pub connectivity: Connectivity,
    /// A wired (Ethernet) connection is up.
    pub ethernet: bool,
    /// The Wi-Fi adapter; `None` when there is none.
    pub wifi: Option<WifiState>,
}

/// What the UI can ask of the network provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkCommand {
    /// Scan for networks. The panel sends this when it opens; nothing scans
    /// on a timer.
    Scan,
    /// Connect to a known network (one with a profile). For an unknown one
    /// the UI opens `ms-settings:network-wifi` instead.
    Connect {
        /// The SSID, as in [`WifiNetwork::ssid`].
        ssid: String,
    },
    /// Disconnect from the current Wi-Fi network.
    Disconnect,
    /// Turn the Wi-Fi radio on or off.
    SetWifiEnabled(bool),
}

/// Wake tags.
mod tag {
    /// A WLAN or radio event: re-read Wi-Fi after the debounce.
    pub const WLAN: usize = 1;
    /// A scan completed or failed.
    pub const SCAN_DONE: usize = 2;
    /// `NetworkStatusChanged`.
    pub const STATUS: usize = 3;
    /// The debounce timer for [`WLAN`].
    pub const REFRESH: usize = 4;
    /// A scan neither completed nor failed in time.
    pub const SCAN_TIMEOUT: usize = 5;
}

/// Collapses a burst of WLAN events (a connection sends about five) into one
/// re-read.
const DEBOUNCE: Duration = Duration::from_millis(100);
/// Windows scans finish in about 4 s; this only covers a lost notification.
const SCAN_TIMEOUT: Duration = Duration::from_secs(10);
/// `IANA_IFTYPE_ETHERNET_CSMACD`.
const IANA_ETHERNET: u32 = 6;

/// The network provider (see the module docs).
pub struct Network {
    waker: Waker,
    // Field order is drop order: unsubscribe the radio and close the WLAN
    // handle before anything they might wake is gone.
    radio: Option<WifiRadio>,
    wlan: Option<Wlan>,
    status_token: Option<i64>,
    connectivity: Connectivity,
    ethernet: bool,
    /// The last Wi-Fi read; `None` without an adapter.
    wifi: Option<WifiRead>,
    scanning: bool,
    /// SSIDs were denied on the last read (warned once).
    location_denied: bool,
}

impl Service for Network {
    type State = NetworkState;
    type Command = NetworkCommand;
    const NAME: &'static str = "network";

    fn start(cx: &Context<NetworkState>) -> anyhow::Result<Self> {
        let waker = cx.waker();
        let status_token = NetworkInformation::NetworkStatusChanged(
            &NetworkStatusChangedEventHandler::new(move |_| {
                waker.wake(tag::STATUS);
                Ok(())
            }),
        )
        .context("NetworkInformation::NetworkStatusChanged")?;

        let mut this = Network {
            waker,
            radio: WifiRadio::open(waker),
            wlan: Wlan::open(waker),
            status_token: Some(status_token),
            connectivity: Connectivity::None,
            ethernet: false,
            wifi: None,
            scanning: false,
            location_denied: false,
        };
        this.read_status();
        this.read_wifi();
        cx.publish(this.snapshot());
        Ok(this)
    }

    fn wake(&mut self, tag: usize, cx: &Context<NetworkState>) {
        match tag {
            tag::WLAN => {
                cx.set_timer(tag::REFRESH, DEBOUNCE, false);
                return;
            }
            tag::REFRESH => self.read_wifi(),
            tag::SCAN_DONE => {
                cx.cancel_timer(tag::SCAN_TIMEOUT);
                cx.cancel_timer(tag::REFRESH);
                self.scanning = false;
                self.read_wifi();
            }
            tag::SCAN_TIMEOUT => {
                tracing::debug!("Wi-Fi scan timed out");
                self.scanning = false;
                self.read_wifi();
            }
            tag::STATUS => {
                self.read_status();
                if self.wlan.is_none() {
                    // An adapter may have arrived (the WLAN service starts
                    // with the first one).
                    self.wlan = Wlan::open(self.waker);
                }
                // Also the only signal refresh when MSM events are denied.
                self.read_wifi();
            }
            _ => return,
        }
        cx.publish(self.snapshot());
    }

    fn command(&mut self, command: NetworkCommand, cx: &Context<NetworkState>) {
        let result = match command {
            NetworkCommand::Scan => self.scan(cx),
            NetworkCommand::Connect { ssid } => self.connect(&ssid),
            NetworkCommand::Disconnect => self.disconnect(),
            NetworkCommand::SetWifiEnabled(on) => self.set_enabled(on),
        };
        if let Err(e) = result {
            tracing::warn!("network command failed: {e:#}");
        }
        cx.publish(self.snapshot());
    }
}

impl Network {
    fn snapshot(&self) -> NetworkState {
        let wifi = self.wifi.as_ref().map(|read| {
            // The radio API knows about hardware switches and airplane mode;
            // WLAN's own radio state is the fallback.
            let enabled = self
                .radio
                .as_ref()
                .and_then(WifiRadio::is_on)
                .or(read.radio_on)
                .unwrap_or(read.connection.is_some());
            build_wifi(
                enabled,
                read.connection.as_ref(),
                &read.networks,
                self.scanning,
                self.location_denied,
            )
        });
        NetworkState {
            connectivity: self.connectivity,
            ethernet: self.ethernet,
            wifi,
        }
    }

    /// Re-read connectivity and Ethernet.
    fn read_status(&mut self) {
        self.connectivity = read_connectivity();
        self.ethernet = read_ethernet();
    }

    /// Re-read the Wi-Fi interface, connection and network list.
    fn read_wifi(&mut self) {
        let Some(wlan) = &self.wlan else {
            self.wifi = None;
            return;
        };
        let Some((iface, iface_connected)) = wlan.interface() else {
            self.wifi = None;
            self.scanning = false;
            return;
        };
        // Since Windows 11 24H2, SSIDs (the network list, the connection's
        // attributes) need the user's location consent for desktop apps.
        let mut denied = false;
        let networks = wlan.networks(&iface).unwrap_or_else(|e| {
            denied |= is_access_denied(&e);
            tracing::debug!("{e:#}");
            Vec::new()
        });
        let connection = match wlan.connection(&iface) {
            Ok(connection) => connection,
            Err(error) => {
                denied |= error == ERROR_ACCESS_DENIED;
                tracing::debug!("current connection: {error:?}");
                // WinRT still names the connected network.
                iface_connected
                    .then(|| connection_from_profile(&iface, wlan.rssi(&iface)))
                    .flatten()
            }
        };
        if denied && !self.location_denied {
            tracing::warn!(
                "Wi-Fi network names denied: turn on location access for desktop apps \
                 (Settings > Privacy & security > Location) to list networks"
            );
        }
        self.location_denied = denied;
        self.wifi = Some(WifiRead {
            radio_on: wlan.radio_on(&iface),
            connection,
            networks,
            iface,
        });
    }

    fn scan(&mut self, cx: &Context<NetworkState>) -> anyhow::Result<()> {
        let (wlan, iface) = self.interface()?;
        if let Err(e) = wlan.scan(&iface) {
            if is_access_denied(&e) {
                self.location_denied = true;
            }
            return Err(e);
        }
        self.scanning = true;
        cx.set_timer(tag::SCAN_TIMEOUT, SCAN_TIMEOUT, false);
        Ok(())
    }

    fn connect(&self, ssid: &str) -> anyhow::Result<()> {
        let (wlan, iface) = self.interface()?;
        let networks = self.wifi.as_ref().map_or(&[][..], |r| &r.networks);
        let network = networks
            .iter()
            .find(|n| !n.profile.is_empty() && decode_ssid(&n.ssid) == ssid)
            .with_context(|| format!("no known network {ssid:?} in the last scan"))?;
        wlan.connect(&iface, &network.profile, &network.ssid)
    }

    fn disconnect(&self) -> anyhow::Result<()> {
        let (wlan, iface) = self.interface()?;
        wlan.disconnect(&iface)
    }

    fn set_enabled(&self, on: bool) -> anyhow::Result<()> {
        self.radio
            .as_ref()
            .context("no Wi-Fi radio (or radio access denied)")?
            .set(on)
    }

    fn interface(&self) -> anyhow::Result<(&Wlan, GUID)> {
        let wlan = self.wlan.as_ref().context("no WLAN service")?;
        let iface = self.wifi.as_ref().context("no Wi-Fi adapter")?.iface;
        Ok((wlan, iface))
    }
}

impl Drop for Network {
    fn drop(&mut self) {
        if let Some(token) = self.status_token.take() {
            let _ = NetworkInformation::RemoveNetworkStatusChanged(token);
        }
    }
}

// ---------------------------------------------------------------------------
// Pure logic.

/// A network from `WlanGetAvailableNetworkList`, as plain data.
#[derive(Debug, Clone, PartialEq, Default)]
struct RawNetwork {
    /// The SSID's bytes (at most 32).
    ssid: Vec<u8>,
    /// The profile name, without a NUL; empty when there is no profile.
    profile: Vec<u16>,
    /// 0..=100.
    signal: u32,
    secured: bool,
    connected: bool,
}

/// The current connection, from `WlanQueryInterface`, as plain data.
#[derive(Debug, Clone, PartialEq, Default)]
struct RawConnection {
    ssid: Vec<u8>,
    signal: u32,
    secured: bool,
}

/// One Wi-Fi read.
struct WifiRead {
    iface: GUID,
    /// WLAN's view of the radio (software and hardware switch both on).
    radio_on: Option<bool>,
    connection: Option<RawConnection>,
    networks: Vec<RawNetwork>,
}

/// The SSID bytes of a `DOT11_SSID` (the length clamped to the buffer).
fn ssid_bytes(ssid: &DOT11_SSID) -> &[u8] {
    let len = (ssid.uSSIDLength as usize).min(ssid.ucSSID.len());
    &ssid.ucSSID[..len]
}

/// An SSID for display. SSIDs are bytes: UTF-8 when valid, otherwise Latin-1,
/// which keeps distinct SSIDs distinct (a lossy UTF-8 decode would not).
/// Trailing NULs (padding some access points send) are dropped.
fn decode_ssid(bytes: &[u8]) -> String {
    let end = bytes.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    let bytes = &bytes[..end];
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_owned(),
        Err(_) => bytes.iter().map(|&b| char::from(b)).collect(),
    }
}

/// A hidden network broadcasts an empty (or all-NUL) SSID.
fn is_hidden(ssid: &[u8]) -> bool {
    ssid.iter().all(|&b| b == 0)
}

fn signal(quality: u32) -> u8 {
    quality.min(100) as u8
}

/// The scan list for the UI: hidden networks dropped, one entry per SSID
/// (the strongest, known if any entry has a profile, connected if any is),
/// sorted connected, known, signal, then SSID.
fn dedup_networks(raw: &[RawNetwork]) -> Vec<WifiNetwork> {
    let mut out: Vec<WifiNetwork> = Vec::new();
    for n in raw.iter().filter(|n| !is_hidden(&n.ssid)) {
        let entry = WifiNetwork {
            ssid: decode_ssid(&n.ssid),
            signal: signal(n.signal),
            secured: n.secured,
            known: !n.profile.is_empty(),
            connected: n.connected,
        };
        match out.iter_mut().find(|o| o.ssid == entry.ssid) {
            Some(o) => {
                if entry.signal > o.signal {
                    o.signal = entry.signal;
                    o.secured = entry.secured;
                }
                o.known |= entry.known;
                o.connected |= entry.connected;
            }
            None => out.push(entry),
        }
    }
    sort_networks(&mut out);
    out
}

fn sort_networks(networks: &mut [WifiNetwork]) {
    networks.sort_by(|a, b| {
        b.connected
            .cmp(&a.connected)
            .then(b.known.cmp(&a.known))
            .then(b.signal.cmp(&a.signal))
            .then_with(|| a.ssid.cmp(&b.ssid))
    });
}

/// The Wi-Fi snapshot from one read. The current connection is the truth for
/// what is connected: it is fresher than the scan list, so its entry in the
/// list takes the connection's signal, and is added if the list lacks it.
fn build_wifi(
    enabled: bool,
    connection: Option<&RawConnection>,
    raw: &[RawNetwork],
    scanning: bool,
    names_hidden: bool,
) -> WifiState {
    let mut networks = dedup_networks(raw);
    let connected = connection
        .filter(|c| !is_hidden(&c.ssid))
        .map(|c| WifiNetwork {
            ssid: decode_ssid(&c.ssid),
            signal: signal(c.signal),
            secured: c.secured,
            // A connection is made through a profile.
            known: true,
            connected: true,
        });
    for n in &mut networks {
        n.connected = connected.as_ref().is_some_and(|c| c.ssid == n.ssid);
    }
    if let Some(c) = &connected {
        match networks.iter_mut().find(|n| n.ssid == c.ssid) {
            Some(n) => *n = c.clone(),
            None => networks.push(c.clone()),
        }
    }
    sort_networks(&mut networks);
    WifiState {
        enabled,
        connected,
        networks,
        scanning,
        names_hidden,
    }
}

/// `NetworkConnectivityLevel` → [`Connectivity`].
fn connectivity_from_level(level: NetworkConnectivityLevel) -> Connectivity {
    match level {
        NetworkConnectivityLevel::LocalAccess => Connectivity::LocalOnly,
        NetworkConnectivityLevel::ConstrainedInternetAccess => Connectivity::ConstrainedInternet,
        NetworkConnectivityLevel::InternetAccess => Connectivity::Internet,
        _ => Connectivity::None,
    }
}

/// Whether any profile (adapter IANA type, connectivity) is a connected
/// Ethernet adapter.
fn ethernet_up(profiles: &[(u32, Connectivity)]) -> bool {
    profiles
        .iter()
        .any(|&(iana, c)| iana == IANA_ETHERNET && c != Connectivity::None)
}

/// RSSI (dBm) -> signal quality, Windows' mapping: -100 dBm or less is 0,
/// -50 dBm or more is 100, linear between.
fn quality_from_rssi(rssi: i32) -> u32 {
    (2 * (rssi.clamp(-100, -50) + 100)) as u32
}

/// Whether joining needs credentials (open and OWE networks do not).
fn is_secured(auth: NetworkAuthenticationType) -> bool {
    !matches!(
        auth,
        NetworkAuthenticationType::None
            | NetworkAuthenticationType::Unknown
            | NetworkAuthenticationType::Open80211
            | NetworkAuthenticationType::Owe
    )
}

/// The wake tag for a WLAN notification, or `None` to ignore it.
fn wake_tag(source: WLAN_NOTIFICATION_SOURCES, code: u32) -> Option<usize> {
    let code = code as i32;
    if source == WLAN_NOTIFICATION_SOURCE_ACM {
        if code == wlan_notification_acm_scan_complete.0
            || code == wlan_notification_acm_scan_fail.0
        {
            return Some(tag::SCAN_DONE);
        }
        let wanted = [
            wlan_notification_acm_connection_complete,
            wlan_notification_acm_disconnected,
            wlan_notification_acm_interface_arrival,
            wlan_notification_acm_interface_removal,
            wlan_notification_acm_profile_change,
        ];
        return wanted.iter().any(|w| w.0 == code).then_some(tag::WLAN);
    }
    if source == WLAN_NOTIFICATION_SOURCE_MSM {
        let wanted = [
            wlan_notification_msm_connected,
            wlan_notification_msm_disconnected,
            wlan_notification_msm_signal_quality_change,
            wlan_notification_msm_radio_state_change,
        ];
        return wanted.iter().any(|w| w.0 == code).then_some(tag::WLAN);
    }
    None
}

fn is_access_denied(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<windows::core::Error>()
            .is_some_and(|w| w.code() == ERROR_ACCESS_DENIED.to_hresult())
    })
}

// ---------------------------------------------------------------------------
// WinRT: connectivity and the radio.

fn read_connectivity() -> Connectivity {
    // No internet profile is an error from WinRT, and means no connection.
    NetworkInformation::GetInternetConnectionProfile()
        .and_then(|p| p.GetNetworkConnectivityLevel())
        .map_or(Connectivity::None, connectivity_from_level)
}

fn read_ethernet() -> bool {
    let profiles = match NetworkInformation::GetConnectionProfiles() {
        Ok(profiles) => profiles,
        Err(e) => {
            tracing::debug!("GetConnectionProfiles: {e}");
            return false;
        }
    };
    let profiles: Vec<(u32, Connectivity)> = profiles
        .into_iter()
        .filter_map(|p| {
            // Some profiles (VPNs, say) have no adapter.
            let iana = p
                .NetworkAdapter()
                .and_then(|a| a.IanaInterfaceType())
                .ok()?;
            let level = p.GetNetworkConnectivityLevel().ok()?;
            Some((iana, connectivity_from_level(level)))
        })
        .collect();
    ethernet_up(&profiles)
}

/// The connected network from its WinRT connection profile, for when WLAN
/// denies the connection's attributes (no location access): the SSID from
/// `GetConnectedSsid`, the signal from the RSSI (or the signal bars), security
/// from the authentication type. Prefers the profile on `iface`.
fn connection_from_profile(iface: &GUID, rssi: Option<i32>) -> Option<RawConnection> {
    let profiles = NetworkInformation::GetConnectionProfiles().ok()?;
    let mut other = None;
    for p in profiles {
        if !p.IsWlanConnectionProfile().unwrap_or(false)
            || p.GetNetworkConnectivityLevel()
                .map_or(true, |l| l == NetworkConnectivityLevel::None)
        {
            continue;
        }
        let Ok(ssid) = p
            .WlanConnectionProfileDetails()
            .and_then(|d| d.GetConnectedSsid())
        else {
            continue;
        };
        if ssid.is_empty() {
            continue;
        }
        let bars = p.GetSignalBars().and_then(|b| b.Value()).ok();
        let auth = p
            .NetworkSecuritySettings()
            .and_then(|s| s.NetworkAuthenticationType())
            .ok();
        let connection = RawConnection {
            ssid: ssid.to_string().into_bytes(),
            signal: rssi.map_or(bars.map_or(0, |b| u32::from(b) * 20), quality_from_rssi),
            secured: auth.is_none_or(is_secured),
        };
        let on_iface = p
            .NetworkAdapter()
            .and_then(|a| a.NetworkAdapterId())
            .is_ok_and(|id| id == *iface);
        if on_iface {
            return Some(connection);
        }
        other.get_or_insert(connection);
    }
    other
}

/// The Wi-Fi radio, subscribed to its state changes.
struct WifiRadio {
    radio: Radio,
    token: i64,
}

impl WifiRadio {
    /// The first Wi-Fi radio, or `None` (no radio, or access denied; the
    /// WLAN radio state is then the fallback and the radio cannot be set).
    fn open(waker: Waker) -> Option<Self> {
        match Self::try_open(waker) {
            Ok(radio) => radio,
            Err(e) => {
                tracing::warn!("Wi-Fi radio unavailable: {e:#}");
                None
            }
        }
    }

    fn try_open(waker: Waker) -> anyhow::Result<Option<Self>> {
        // Blocking on these is fine: this is the provider's own thread, and
        // they answer in milliseconds.
        let access = Radio::RequestAccessAsync()
            .and_then(|op| op.get())
            .context("Radio::RequestAccessAsync")?;
        if access != RadioAccessStatus::Allowed {
            anyhow::bail!("radio access {access:?}");
        }
        let radios = Radio::GetRadiosAsync()
            .and_then(|op| op.get())
            .context("Radio::GetRadiosAsync")?;
        let Some(radio) = radios
            .into_iter()
            .find(|r| r.Kind().is_ok_and(|k| k == RadioKind::WiFi))
        else {
            return Ok(None);
        };
        let token = radio
            .StateChanged(&TypedEventHandler::new(move |_, _| {
                waker.wake(tag::WLAN);
                Ok(())
            }))
            .context("Radio::StateChanged")?;
        Ok(Some(Self { radio, token }))
    }

    fn is_on(&self) -> Option<bool> {
        self.radio.State().ok().map(|s| s == RadioState::On)
    }

    fn set(&self, on: bool) -> anyhow::Result<()> {
        let state = if on { RadioState::On } else { RadioState::Off };
        // Blocks for well under a second; `StateChanged` reports the result.
        let access = self
            .radio
            .SetStateAsync(state)
            .and_then(|op| op.get())
            .context("Radio::SetStateAsync")?;
        if access != RadioAccessStatus::Allowed {
            anyhow::bail!("setting the Wi-Fi radio: {access:?}");
        }
        Ok(())
    }
}

impl Drop for WifiRadio {
    fn drop(&mut self) {
        let _ = self.radio.RemoveStateChanged(self.token);
    }
}

// ---------------------------------------------------------------------------
// Native Wifi.

/// A WLAN client handle registered for notifications.
struct Wlan {
    handle: HANDLE,
    /// The callback's context; freed after the handle is closed, which waits
    /// for a running callback.
    waker: *mut Waker,
}

/// Memory `wlanapi` allocated, freed on drop.
struct WlanMemory(*mut c_void);

impl Drop for WlanMemory {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { WlanFreeMemory(self.0) };
        }
    }
}

fn win32(code: u32, what: &'static str) -> anyhow::Result<()> {
    WIN32_ERROR(code).ok().context(what)
}

/// Runs on a WLAN service thread: only wake the worker.
unsafe extern "system" fn on_wlan_notification(
    data: *mut L2_NOTIFICATION_DATA,
    context: *mut c_void,
) {
    if data.is_null() || context.is_null() {
        return;
    }
    let (data, waker) = unsafe { (&*data, &*(context as *const Waker)) };
    if let Some(tag) = wake_tag(data.NotificationSource, data.NotificationCode) {
        waker.wake(tag);
    }
}

impl Wlan {
    /// `None` when the WLAN service is not running (no Wi-Fi adapter).
    fn open(waker: Waker) -> Option<Self> {
        match Self::try_open(waker) {
            Ok(wlan) => Some(wlan),
            Err(e) => {
                tracing::debug!("no WLAN service: {e:#}");
                None
            }
        }
    }

    fn try_open(waker: Waker) -> anyhow::Result<Self> {
        let mut version = 0;
        let mut handle = HANDLE::default();
        win32(
            unsafe { WlanOpenHandle(WLAN_API_VERSION_2_0, None, &mut version, &mut handle) },
            "WlanOpenHandle",
        )?;
        let wlan = Self {
            handle,
            waker: Box::into_raw(Box::new(waker)),
        };
        let register = |sources| unsafe {
            WlanRegisterNotification(
                wlan.handle,
                sources,
                true,
                Some(on_wlan_notification),
                Some(wlan.waker as *const c_void),
                None,
                None,
            )
        };
        let mut code = register(WLAN_NOTIFICATION_SOURCE_ACM | WLAN_NOTIFICATION_SOURCE_MSM);
        if WIN32_ERROR(code) == ERROR_ACCESS_DENIED {
            // MSM notifications carry SSIDs, so they need location access.
            // ACM still reports connections, disconnections and scans; the
            // radio API reports the radio. Signal changes go unseen.
            tracing::debug!("MSM notifications denied (no location access); ACM only");
            code = register(WLAN_NOTIFICATION_SOURCE_ACM);
        }
        win32(code, "WlanRegisterNotification")?;
        Ok(wlan)
    }

    /// The interface to show (the connected one, else the first), and
    /// whether it is connected.
    fn interface(&self) -> Option<(GUID, bool)> {
        let mut list: *mut WLAN_INTERFACE_INFO_LIST = std::ptr::null_mut();
        let code = unsafe { WlanEnumInterfaces(self.handle, None, &mut list) };
        let _memory = WlanMemory(list.cast());
        if let Err(e) = win32(code, "WlanEnumInterfaces") {
            tracing::debug!("{e:#}");
            return None;
        }
        let interfaces = unsafe {
            std::slice::from_raw_parts(
                std::ptr::addr_of!((*list).InterfaceInfo).cast::<WLAN_INTERFACE_INFO>(),
                (*list).dwNumberOfItems as usize,
            )
        };
        interfaces
            .iter()
            .find(|i| i.isState == wlan_interface_state_connected)
            .or(interfaces.first())
            .map(|i| (i.InterfaceGuid, i.isState == wlan_interface_state_connected))
    }

    /// The current connection; `None` when not connected. Denied without
    /// location access.
    fn connection(&self, iface: &GUID) -> Result<Option<RawConnection>, WIN32_ERROR> {
        let mut size = 0;
        let mut data: *mut c_void = std::ptr::null_mut();
        let code = unsafe {
            WlanQueryInterface(
                self.handle,
                iface,
                wlan_intf_opcode_current_connection,
                None,
                &mut size,
                &mut data,
                None,
            )
        };
        let _memory = WlanMemory(data);
        match WIN32_ERROR(code) {
            ERROR_SUCCESS if !data.is_null() => {}
            // Not connected.
            ERROR_SUCCESS | ERROR_INVALID_STATE => return Ok(None),
            error => return Err(error),
        }
        let attrs = unsafe { &*(data as *const WLAN_CONNECTION_ATTRIBUTES) };
        if attrs.isState != wlan_interface_state_connected {
            return Ok(None);
        }
        let assoc = &attrs.wlanAssociationAttributes;
        Ok(Some(RawConnection {
            ssid: ssid_bytes(&assoc.dot11Ssid).to_vec(),
            signal: assoc.wlanSignalQuality,
            secured: attrs.wlanSecurityAttributes.bSecurityEnabled.as_bool(),
        }))
    }

    /// The connection's RSSI in dBm. Not gated by location access.
    fn rssi(&self, iface: &GUID) -> Option<i32> {
        let mut size = 0;
        let mut data: *mut c_void = std::ptr::null_mut();
        let code = unsafe {
            WlanQueryInterface(
                self.handle,
                iface,
                wlan_intf_opcode_rssi,
                None,
                &mut size,
                &mut data,
                None,
            )
        };
        let _memory = WlanMemory(data);
        (code == 0 && !data.is_null() && size as usize >= size_of::<i32>())
            .then(|| unsafe { *(data as *const i32) })
    }

    /// The networks from the last scan.
    fn networks(&self, iface: &GUID) -> anyhow::Result<Vec<RawNetwork>> {
        let mut list: *mut WLAN_AVAILABLE_NETWORK_LIST = std::ptr::null_mut();
        let code = unsafe { WlanGetAvailableNetworkList(self.handle, iface, 0, None, &mut list) };
        let _memory = WlanMemory(list.cast());
        win32(code, "WlanGetAvailableNetworkList")?;
        let networks = unsafe {
            std::slice::from_raw_parts(
                std::ptr::addr_of!((*list).Network).cast::<WLAN_AVAILABLE_NETWORK>(),
                (*list).dwNumberOfItems as usize,
            )
        };
        Ok(networks
            .iter()
            .filter(|n| n.dot11BssType == dot11_BSS_type_infrastructure)
            .map(|n| {
                let profile = if n.dwFlags & WLAN_AVAILABLE_NETWORK_HAS_PROFILE != 0 {
                    let len = n.strProfileName.iter().position(|&c| c == 0).unwrap_or(0);
                    n.strProfileName[..len].to_vec()
                } else {
                    Vec::new()
                };
                RawNetwork {
                    ssid: ssid_bytes(&n.dot11Ssid).to_vec(),
                    profile,
                    signal: n.wlanSignalQuality,
                    secured: n.bSecurityEnabled.as_bool(),
                    connected: n.dwFlags & WLAN_AVAILABLE_NETWORK_CONNECTED != 0,
                }
            })
            .collect())
    }

    /// WLAN's radio state: on when every PHY's software and hardware switch
    /// is on.
    fn radio_on(&self, iface: &GUID) -> Option<bool> {
        let mut size = 0;
        let mut data: *mut c_void = std::ptr::null_mut();
        let code = unsafe {
            WlanQueryInterface(
                self.handle,
                iface,
                wlan_intf_opcode_radio_state,
                None,
                &mut size,
                &mut data,
                None,
            )
        };
        let _memory = WlanMemory(data);
        if code != 0 || data.is_null() {
            return None;
        }
        let state = unsafe { &*(data as *const WLAN_RADIO_STATE) };
        let count = (state.dwNumberOfPhys as usize).min(state.PhyRadioState.len());
        let phys = &state.PhyRadioState[..count];
        (!phys.is_empty()).then(|| {
            phys.iter().all(|p| {
                p.dot11SoftwareRadioState == dot11_radio_state_on
                    && p.dot11HardwareRadioState == dot11_radio_state_on
            })
        })
    }

    fn scan(&self, iface: &GUID) -> anyhow::Result<()> {
        win32(
            unsafe { WlanScan(self.handle, iface, None, None, None) },
            "WlanScan",
        )
    }

    fn connect(&self, iface: &GUID, profile: &[u16], ssid: &[u8]) -> anyhow::Result<()> {
        let profile: Vec<u16> = profile.iter().copied().chain([0]).collect();
        let mut dot11 = DOT11_SSID::default();
        let len = ssid.len().min(dot11.ucSSID.len());
        dot11.ucSSID[..len].copy_from_slice(&ssid[..len]);
        dot11.uSSIDLength = len as u32;
        let params = WLAN_CONNECTION_PARAMETERS {
            wlanConnectionMode: wlan_connection_mode_profile,
            strProfile: windows::core::PCWSTR(profile.as_ptr()),
            // A profile can list several SSIDs; ask for this one.
            pDot11Ssid: &mut dot11,
            pDesiredBssidList: std::ptr::null_mut(),
            dot11BssType: dot11_BSS_type_infrastructure,
            dwFlags: 0,
        };
        win32(
            unsafe { WlanConnect(self.handle, iface, &params, None) },
            "WlanConnect",
        )
    }

    fn disconnect(&self, iface: &GUID) -> anyhow::Result<()> {
        win32(
            unsafe { WlanDisconnect(self.handle, iface, None) },
            "WlanDisconnect",
        )
    }
}

impl Drop for Wlan {
    fn drop(&mut self) {
        unsafe {
            let _ = WlanRegisterNotification(
                self.handle,
                WLAN_NOTIFICATION_SOURCE_NONE,
                true,
                None,
                None,
                None,
                None,
            );
            // Waits for a callback in progress, so the context can go after.
            let _ = WlanCloseHandle(self.handle, None);
            drop(Box::from_raw(self.waker));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(ssid: &str, signal: u32, known: bool) -> RawNetwork {
        RawNetwork {
            ssid: ssid.as_bytes().to_vec(),
            profile: if known {
                ssid.encode_utf16().collect()
            } else {
                Vec::new()
            },
            signal,
            secured: true,
            connected: false,
        }
    }

    fn ssids(networks: &[WifiNetwork]) -> Vec<&str> {
        networks.iter().map(|n| n.ssid.as_str()).collect()
    }

    #[test]
    fn ssid_decoding() {
        let mut d = DOT11_SSID::default();
        d.ucSSID[..4].copy_from_slice(b"home");
        d.uSSIDLength = 4;
        assert_eq!(decode_ssid(ssid_bytes(&d)), "home");

        // A bad length is clamped to the buffer.
        d.uSSIDLength = 99;
        assert_eq!(ssid_bytes(&d).len(), 32);
        // ... and the NUL padding dropped.
        assert_eq!(decode_ssid(ssid_bytes(&d)), "home");

        // UTF-8.
        assert_eq!(decode_ssid("café ☕".as_bytes()), "café ☕");
        // Not UTF-8: Latin-1, so distinct byte strings stay distinct.
        assert_eq!(decode_ssid(&[b'c', b'a', b'f', 0xE9]), "café");
        assert_ne!(decode_ssid(&[0xFF, 0xFE]), decode_ssid(&[0xFE, 0xFF]));

        assert!(is_hidden(&[]));
        assert!(is_hidden(&[0, 0, 0]));
        assert!(!is_hidden(b"x"));
    }

    #[test]
    fn dedup_and_sort() {
        let mut list = vec![
            raw("weak", 20, false),
            raw("strong", 90, false),
            raw("home", 40, true),
            // The same SSID again, stronger and without a profile: one entry,
            // the stronger signal, still known.
            raw("home", 70, false),
            raw("", 99, false),
            RawNetwork {
                ssid: vec![0; 8],
                ..raw("", 99, false)
            },
            raw("cafe", 50, false),
        ];
        list[6].secured = false;
        list[6].connected = true;
        let out = dedup_networks(&list);
        assert_eq!(ssids(&out), ["cafe", "home", "strong", "weak"]);
        assert!(out[0].connected && !out[0].secured);
        assert_eq!((out[1].signal, out[1].known), (70, true));
        assert!(!out[2].known);
        // Signal is clamped to 100.
        assert_eq!(dedup_networks(&[raw("x", 250, false)])[0].signal, 100);
    }

    #[test]
    fn snapshot_from_plain_data() {
        let list = vec![
            raw("open", 95, false),
            raw("home", 60, true),
            raw("office", 80, true),
        ];
        let conn = RawConnection {
            ssid: b"home".to_vec(),
            signal: 66,
            secured: true,
        };
        let wifi = build_wifi(true, Some(&conn), &list, true, false);
        let expected = WifiNetwork {
            ssid: "home".into(),
            signal: 66,
            secured: true,
            known: true,
            connected: true,
        };
        assert_eq!(wifi.connected.as_ref(), Some(&expected));
        assert_eq!(ssids(&wifi.networks), ["home", "office", "open"]);
        assert_eq!(wifi.networks[0], expected);
        assert!(wifi.enabled && wifi.scanning && !wifi.names_hidden);
        assert_eq!(wifi.networks.iter().filter(|n| n.connected).count(), 1);

        // Connected to a network the list does not have yet: added first.
        let conn = RawConnection {
            ssid: b"new".to_vec(),
            signal: 30,
            secured: false,
        };
        let wifi = build_wifi(true, Some(&conn), &list, false, false);
        assert_eq!(ssids(&wifi.networks), ["new", "office", "home", "open"]);

        // A stale CONNECTED flag in the list loses to the connection query.
        let mut stale = list.clone();
        stale[2].connected = true;
        let wifi = build_wifi(true, None, &stale, false, false);
        assert_eq!(wifi.connected, None);
        assert!(wifi.networks.iter().all(|n| !n.connected));

        // Radio off, nothing scanned.
        assert_eq!(
            build_wifi(false, None, &[], false, false),
            WifiState::default()
        );

        // Names denied (no location consent): the connection, named through
        // WinRT, is still there; the list is empty and says why.
        let wifi = build_wifi(true, Some(&conn), &[], false, true);
        assert!(wifi.names_hidden);
        assert_eq!(ssids(&wifi.networks), ["new"]);
    }

    #[test]
    fn connectivity_mapping() {
        use NetworkConnectivityLevel as L;
        assert_eq!(connectivity_from_level(L::None), Connectivity::None);
        assert_eq!(
            connectivity_from_level(L::LocalAccess),
            Connectivity::LocalOnly
        );
        assert_eq!(
            connectivity_from_level(L::ConstrainedInternetAccess),
            Connectivity::ConstrainedInternet
        );
        assert_eq!(
            connectivity_from_level(L::InternetAccess),
            Connectivity::Internet
        );
        assert_eq!(connectivity_from_level(L(42)), Connectivity::None);

        assert!(ethernet_up(&[
            (71, Connectivity::Internet),
            (6, Connectivity::LocalOnly)
        ]));
        assert!(!ethernet_up(&[
            (6, Connectivity::None),
            (71, Connectivity::Internet)
        ]));
        assert!(!ethernet_up(&[]));
    }

    #[test]
    fn rssi_and_security() {
        assert_eq!(quality_from_rssi(-120), 0);
        assert_eq!(quality_from_rssi(-100), 0);
        assert_eq!(quality_from_rssi(-75), 50);
        assert_eq!(quality_from_rssi(-50), 100);
        assert_eq!(quality_from_rssi(-20), 100);

        use NetworkAuthenticationType as A;
        assert!(!is_secured(A::Open80211));
        assert!(!is_secured(A::Owe));
        assert!(is_secured(A::RsnaPsk));
        assert!(is_secured(A::Wpa3Sae));
    }

    #[test]
    fn notification_filter() {
        let acm = WLAN_NOTIFICATION_SOURCE_ACM;
        let msm = WLAN_NOTIFICATION_SOURCE_MSM;
        let code = |c: i32| c as u32;
        assert_eq!(
            wake_tag(acm, code(wlan_notification_acm_scan_complete.0)),
            Some(tag::SCAN_DONE)
        );
        assert_eq!(
            wake_tag(acm, code(wlan_notification_acm_scan_fail.0)),
            Some(tag::SCAN_DONE)
        );
        assert_eq!(
            wake_tag(acm, code(wlan_notification_acm_disconnected.0)),
            Some(tag::WLAN)
        );
        assert_eq!(
            wake_tag(msm, code(wlan_notification_msm_signal_quality_change.0)),
            Some(tag::WLAN)
        );
        // MSM's codes overlap ACM's numbers (7 is MSM's radio state): the
        // source decides.
        assert_eq!(
            wake_tag(msm, code(wlan_notification_acm_scan_complete.0)),
            Some(tag::WLAN)
        );
        // Uninteresting: ACM connection start (9), other sources.
        assert_eq!(wake_tag(acm, 9), None);
        assert_eq!(wake_tag(WLAN_NOTIFICATION_SOURCE_NONE, 7), None);
    }
}
