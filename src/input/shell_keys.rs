//! wiri-shell's key claims: which Windows keys the shell takes over while it runs.
//!
//! The shell names claims over IPC (`ShellClaims`, see `docs/IPC_PROTOCOL.md`); each claim is a
//! group of keys or wiri actions that would otherwise open a piece of the Windows shell:
//!
//! | Claim | Keys and actions | `shell_key` |
//! | --- | --- | --- |
//! | `volume-keys` | `VK_VOLUME_UP/DOWN/MUTE` | `volume_up`, `volume_down`, `volume_mute` |
//! | `quick-settings` | Win+A, Win+Ctrl+V | `quick_settings`, `volume_panel` |
//! | `taskbar-keys` | Win+T, Win+B | `show_bar` |
//! | `launcher` | the `toggle-start-menu` action | `launcher` |
//!
//! Claims belong to the IPC connection that sent them and end when it closes, so a shell that
//! exits or crashes gives every key back to Windows at once.  Several connections claim the union.
//!
//! The low-level keyboard hook reads the claims in effect from one [`AtomicU8`]: no lock and no
//! wait on the hook's path (Windows silently removes a `WH_KEYBOARD_LL` hook that overruns
//! `LowLevelHooksTimeout`).  The bitmask is recomputed, under the table's lock, only when a
//! connection changes its claims or closes.  Nothing here runs while nobody claims: no thread,
//! no timer; the cost is one atomic load per key event.
//!
//! The keyboard engine (`crate::input::keyboard`) decides which key becomes which event, after
//! the binds: a bind on the same chord wins.  The hook hands the event to the hotkey thread
//! (`dispatch::send_work`), which broadcasts it to the event stream.

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicU8, Ordering};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use super::{MOD_CTRL, MOD_WIN};

/// One claim, as a bit of the claim mask.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Claim {
    VolumeKeys = 1,
    QuickSettings = 2,
    TaskbarKeys = 4,
    Launcher = 8,
}

impl Claim {
    pub const ALL: [Claim; 4] = [
        Claim::VolumeKeys,
        Claim::QuickSettings,
        Claim::TaskbarKeys,
        Claim::Launcher,
    ];

    /// The name the shell sends.
    pub fn name(self) -> &'static str {
        match self {
            Claim::VolumeKeys => "volume-keys",
            Claim::QuickSettings => "quick-settings",
            Claim::TaskbarKeys => "taskbar-keys",
            Claim::Launcher => "launcher",
        }
    }

    pub fn bit(self) -> u8 {
        self as u8
    }

    fn from_name(name: &str) -> Option<Claim> {
        Claim::ALL.into_iter().find(|claim| claim.name() == name)
    }
}

/// What the shell is told in `shell_key`: `{"type":"shell_key","data":{"key":"volume_up"}}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShellKey {
    VolumeUp,
    VolumeDown,
    VolumeMute,
    /// Win+A: the shell's quick panel (Windows: Quick Settings).
    QuickSettings,
    /// Win+Ctrl+V: the shell's volume panel (Windows: Quick Settings' sound output page).
    VolumePanel,
    /// Win+T, Win+B: show the bar (Windows: focus the taskbar or its tray).
    ShowBar,
    /// The `toggle-start-menu` action: the shell's launcher instead of Start.
    Launcher,
}

const VK_VOLUME_MUTE: u32 = 0xAD;
const VK_VOLUME_DOWN: u32 = 0xAE;
const VK_VOLUME_UP: u32 = 0xAF;
const VK_A: u32 = 0x41;
const VK_B: u32 = 0x42;
const VK_T: u32 = 0x54;
const VK_V: u32 = 0x56;

impl ShellKey {
    /// A held key sends the event again on each auto-repeat (a held volume key keeps
    /// stepping).  Mute and the panels do not: holding them would flicker.
    pub fn repeats(self) -> bool {
        matches!(self, ShellKey::VolumeUp | ShellKey::VolumeDown)
    }

    /// The shell answers with a window that takes the keyboard (a panel, the launcher), or
    /// shows the bar.  Windows lets a process bring its window forward only when it received
    /// the last input; here wiri's hook did, so wiri hands that right on before telling it.
    pub fn opens_window(self) -> bool {
        matches!(
            self,
            ShellKey::QuickSettings
                | ShellKey::VolumePanel
                | ShellKey::ShowBar
                | ShellKey::Launcher
        )
    }
}

/// The shell key that a key press with the modifiers `mods` (wiri's `MOD_*` mask) stands for
/// under the claim mask `claims`, or `None` when it is left to Windows.  The volume keys are
/// claimed whatever modifiers are held (Windows steps the volume with any of them); the Win
/// chords only with exactly their modifiers, so Win+Shift+A and the like stay with Windows.
pub fn classify(claims: u8, mods: u32, vk: u32) -> Option<ShellKey> {
    let has = |claim: Claim| claims & claim.bit() != 0;
    let key = match (mods, vk) {
        (_, VK_VOLUME_UP) if has(Claim::VolumeKeys) => ShellKey::VolumeUp,
        (_, VK_VOLUME_DOWN) if has(Claim::VolumeKeys) => ShellKey::VolumeDown,
        (_, VK_VOLUME_MUTE) if has(Claim::VolumeKeys) => ShellKey::VolumeMute,
        (MOD_WIN, VK_A) if has(Claim::QuickSettings) => ShellKey::QuickSettings,
        (m, VK_V) if m == MOD_WIN | MOD_CTRL && has(Claim::QuickSettings) => ShellKey::VolumePanel,
        (MOD_WIN, VK_T | VK_B) if has(Claim::TaskbarKeys) => ShellKey::ShowBar,
        _ => return None,
    };
    Some(key)
}

/// The claims in effect: the union over all connections.  The keyboard hook reads it.
pub static CLAIMS: AtomicU8 = AtomicU8::new(0);

/// Whether `claim` is in effect now.
pub fn claimed(claim: Claim) -> bool {
    CLAIMS.load(Ordering::Acquire) & claim.bit() != 0
}

/// The claim mask the names stand for, and the names it does not know (a newer shell may
/// claim more than this wiri handles; those are ignored).
pub fn parse_claims(names: &[String]) -> (u8, Vec<&str>) {
    let mut mask = 0;
    let mut unknown = Vec::new();
    for name in names {
        match Claim::from_name(name) {
            Some(claim) => mask |= claim.bit(),
            None => unknown.push(name.as_str()),
        }
    }
    (mask, unknown)
}

/// The claims of each open connection.
#[derive(Debug, Default)]
pub struct ClaimTable {
    by_connection: BTreeMap<u64, u8>,
}

impl ClaimTable {
    /// Replace what `connection` claims (an empty mask releases it); returns the union.
    pub fn set(&mut self, connection: u64, mask: u8) -> u8 {
        if mask == 0 {
            self.by_connection.remove(&connection);
        } else {
            self.by_connection.insert(connection, mask);
        }
        self.union()
    }

    /// `connection` closed: forget its claims; returns the union.
    pub fn release(&mut self, connection: u64) -> u8 {
        self.by_connection.remove(&connection);
        self.union()
    }

    pub fn union(&self) -> u8 {
        self.by_connection.values().fold(0, |all, mask| all | mask)
    }
}

/// A [`ClaimTable`] and the atomic the hook reads, kept in step.  The atomic is written while
/// the table is locked, so two connections changing their claims at once cannot leave an
/// older union in it.
pub struct ClaimRegistry {
    table: Mutex<ClaimTable>,
    effective: &'static AtomicU8,
    /// The process at the other end of each connection, when the pipe could tell
    /// (`GetNamedPipeClientProcessId`): who gets the foreground right with a key.
    client_pids: Mutex<BTreeMap<u64, u32>>,
}

impl ClaimRegistry {
    pub const fn new(effective: &'static AtomicU8) -> Self {
        Self {
            table: Mutex::new(ClaimTable {
                by_connection: BTreeMap::new(),
            }),
            effective,
            client_pids: Mutex::new(BTreeMap::new()),
        }
    }

    /// The process that opened `connection`.
    pub fn set_client_pid(&self, connection: u64, pid: u32) {
        self.client_pids.lock().insert(connection, pid);
    }

    /// The processes of the connections that claim something now.
    pub fn claiming_pids(&self) -> Vec<u32> {
        let table = self.table.lock();
        let pids = self.client_pids.lock();
        table
            .by_connection
            .keys()
            .filter_map(|connection| pids.get(connection).copied())
            .collect()
    }

    /// `ShellClaims` from `connection`: its claims become `names`.  Returns the union.
    pub fn set(&self, connection: u64, names: &[String]) -> u8 {
        let (mask, unknown) = parse_claims(names);
        for name in unknown {
            log_unknown_once(name);
        }
        let mut table = self.table.lock();
        let union = table.set(connection, mask);
        let before = self.effective.swap(union, Ordering::AcqRel);
        if before != union {
            tracing::info!("shell key claims now: {}", describe(union));
        }
        union
    }

    /// `connection` closed.
    pub fn release(&self, connection: u64) {
        self.client_pids.lock().remove(&connection);
        let mut table = self.table.lock();
        let union = table.release(connection);
        let before = self.effective.swap(union, Ordering::AcqRel);
        if before != union {
            tracing::info!(
                "shell key claims now: {} (a claiming connection closed)",
                describe(union)
            );
        }
    }

    pub fn effective(&self) -> u8 {
        self.effective.load(Ordering::Acquire)
    }
}

/// The registry the IPC server uses; it drives [`CLAIMS`].
pub static REGISTRY: ClaimRegistry = ClaimRegistry::new(&CLAIMS);

fn describe(mask: u8) -> String {
    let names: Vec<_> = Claim::ALL
        .into_iter()
        .filter(|claim| mask & claim.bit() != 0)
        .map(Claim::name)
        .collect();
    if names.is_empty() {
        "none".into()
    } else {
        names.join(", ")
    }
}

/// A name this wiri does not know is logged the first time only: the shell re-sends its claims
/// on every reconnect and config change.
fn log_unknown_once(name: &str) {
    static LOGGED: Mutex<Option<HashSet<String>>> = Mutex::new(None);
    let mut logged = LOGGED.lock();
    if logged
        .get_or_insert_with(HashSet::new)
        .insert(name.to_string())
    {
        tracing::warn!("ShellClaims: unknown claim {name:?} ignored");
    }
}

/// Let the claiming shells take the foreground for the window they are about to open.  It
/// succeeds only while wiri itself may set the foreground (it just handled the key), and only
/// until the next input; a failure leaves the shell's window open without the keyboard.
fn allow_foreground(pids: &[u32]) {
    for &pid in pids {
        // SAFETY: plain Win32 call with a process id; no pointers.
        if let Err(e) =
            unsafe { windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(pid) }
        {
            tracing::debug!(pid, "AllowSetForegroundWindow: {e}");
        }
    }
}

static EVENT_TX: Mutex<Option<tokio::sync::broadcast::Sender<crate::ipc::IpcEvent>>> =
    Mutex::new(None);

pub(crate) fn set_event_sender(tx: tokio::sync::broadcast::Sender<crate::ipc::IpcEvent>) {
    *EVENT_TX.lock() = Some(tx);
}

/// Tell the event stream.  Never called from the hook callback itself: the hook queues it to
/// the hotkey thread.  The broadcast does not wait for subscribers.
pub fn emit(key: ShellKey) {
    if key.opens_window() {
        allow_foreground(&REGISTRY.claiming_pids());
    }
    if let Some(tx) = EVENT_TX.lock().as_ref() {
        // Nobody listening is not an error.
        let _ = tx.send(crate::ipc::IpcEvent::ShellKey { key });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::{MOD_ALT, MOD_SHIFT};

    const ALL: u8 = 1 | 2 | 4 | 8;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn claim_names_and_bits_are_the_contract() {
        let all = names(&["volume-keys", "quick-settings", "taskbar-keys", "launcher"]);
        let (mask, unknown) = parse_claims(&all);
        assert_eq!(mask, ALL);
        assert!(unknown.is_empty());
        let some = names(&["volume-keys", "brightness-keys", ""]);
        let (mask, unknown) = parse_claims(&some);
        assert_eq!(mask, Claim::VolumeKeys.bit());
        assert_eq!(unknown, ["brightness-keys", ""]);
        assert_eq!(parse_claims(&[]).0, 0);
    }

    #[test]
    fn claims_are_a_union_replaced_per_connection_and_dropped_on_close() {
        let mut table = ClaimTable::default();
        assert_eq!(table.set(1, Claim::VolumeKeys.bit()), 1);
        assert_eq!(table.set(2, Claim::TaskbarKeys.bit()), 1 | 4);
        // A new set replaces the connection's previous one, it does not add to it.
        assert_eq!(table.set(1, Claim::QuickSettings.bit()), 2 | 4);
        // An empty set releases.
        assert_eq!(table.set(2, 0), 2);
        assert_eq!(table.set(2, Claim::QuickSettings.bit()), 2);
        assert_eq!(table.release(1), 2, "the other connection still claims it");
        assert_eq!(table.release(2), 0);
        assert_eq!(
            table.release(7),
            0,
            "closing a connection that never claimed"
        );
    }

    #[test]
    fn the_registry_keeps_the_hook_mask_in_step() {
        static EFFECTIVE: AtomicU8 = AtomicU8::new(0);
        let registry = ClaimRegistry::new(&EFFECTIVE);
        assert_eq!(registry.set(1, &names(&["volume-keys", "future-claim"])), 1);
        assert_eq!(EFFECTIVE.load(Ordering::Acquire), 1);
        registry.set(2, &names(&["launcher"]));
        assert_eq!(registry.effective(), 1 | 8);
        registry.set(1, &[]);
        assert_eq!(registry.effective(), 8);
        registry.release(2);
        assert_eq!(
            registry.effective(),
            0,
            "the shell exited: every key is Windows' again"
        );
    }

    #[test]
    fn keys_map_to_events_only_under_their_claim() {
        let volume = Claim::VolumeKeys.bit();
        let quick = Claim::QuickSettings.bit();
        let taskbar = Claim::TaskbarKeys.bit();
        let cases = [
            (volume, 0, VK_VOLUME_UP, Some(ShellKey::VolumeUp)),
            (volume, 0, VK_VOLUME_DOWN, Some(ShellKey::VolumeDown)),
            (volume, 0, VK_VOLUME_MUTE, Some(ShellKey::VolumeMute)),
            // Windows steps the volume with modifiers held too.
            (
                volume,
                MOD_SHIFT | MOD_CTRL,
                VK_VOLUME_UP,
                Some(ShellKey::VolumeUp),
            ),
            (quick, MOD_WIN, VK_A, Some(ShellKey::QuickSettings)),
            (quick, MOD_WIN | MOD_CTRL, VK_V, Some(ShellKey::VolumePanel)),
            (taskbar, MOD_WIN, VK_T, Some(ShellKey::ShowBar)),
            (taskbar, MOD_WIN, VK_B, Some(ShellKey::ShowBar)),
            // Exact modifiers for the Win chords.
            (quick, MOD_WIN | MOD_SHIFT, VK_A, None),
            (quick, 0, VK_A, None),
            (quick, MOD_WIN, VK_V, None), // Win+V is clipboard history
            (quick, MOD_WIN | MOD_CTRL | MOD_ALT, VK_V, None),
            (taskbar, MOD_WIN | MOD_CTRL, VK_T, None),
            // Media keys are never claimed.
            (ALL, 0, 0xB3, None),
            (ALL, 0, 0xB0, None),
            (ALL, 0, 0xB1, None),
            (ALL, 0, 0xB2, None),
            // Brightness and other Win chords are left alone.
            (ALL, MOD_WIN, 0x4E, None), // Win+N
            (ALL, MOD_WIN, 0x4B, None), // Win+K
            (ALL, MOD_WIN, 0x4C, None), // Win+L
        ];
        for (claims, mods, vk, expected) in cases {
            assert_eq!(
                classify(claims, mods, vk),
                expected,
                "{claims} {mods} {vk:#x}"
            );
        }
        // Each key needs its own claim.
        assert_eq!(classify(ALL & !volume, 0, VK_VOLUME_UP), None);
        assert_eq!(classify(ALL & !quick, MOD_WIN, VK_A), None);
        assert_eq!(classify(ALL & !taskbar, MOD_WIN, VK_T), None);
    }

    #[test]
    fn foreground_goes_only_to_claiming_connections() {
        static EFFECTIVE: AtomicU8 = AtomicU8::new(0);
        let registry = ClaimRegistry::new(&EFFECTIVE);
        registry.set_client_pid(1, 100);
        registry.set_client_pid(2, 200);
        assert!(registry.claiming_pids().is_empty());
        registry.set(1, &names(&["launcher"]));
        assert_eq!(registry.claiming_pids(), vec![100]);
        registry.release(1);
        assert!(registry.claiming_pids().is_empty());
        assert!(ShellKey::Launcher.opens_window() && ShellKey::QuickSettings.opens_window());
        assert!(!ShellKey::VolumeUp.opens_window() && !ShellKey::VolumeMute.opens_window());
    }

    #[test]
    fn no_claim_no_key() {
        for mods in 0..16 {
            for vk in 0..256 {
                assert_eq!(classify(0, mods, vk), None);
            }
        }
    }

    #[test]
    fn the_event_names_are_the_contract() {
        for (key, name) in [
            (ShellKey::VolumeUp, "volume_up"),
            (ShellKey::VolumeDown, "volume_down"),
            (ShellKey::VolumeMute, "volume_mute"),
            (ShellKey::QuickSettings, "quick_settings"),
            (ShellKey::VolumePanel, "volume_panel"),
            (ShellKey::ShowBar, "show_bar"),
            (ShellKey::Launcher, "launcher"),
        ] {
            assert_eq!(serde_json::to_value(key).unwrap(), name);
        }
    }
}
