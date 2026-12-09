//! Providers in the bar: one gpui entity ([`Feed`]) per provider, holding its
//! latest snapshot, and [`Services`], the global that owns them and starts or
//! stops each provider as the config asks.
//!
//! Resource rule ("pay only for what is shown"): a provider runs only while a
//! bar zone names a module that needs it, the `osd { }` config wants its OSD
//! ([`Needs::of`]), or an open panel needs it ([`set_panel_needs`]: the
//! battery panel's brightness sliders). The store's notifications and panels
//! opening and closing re-check that; starting is
//! `Provider::start` (a worker thread), stopping drops the `Provider` on a
//! background thread, because its drop joins the worker.
//!
//! A feed is fed by one foreground task parked on `Provider::updates`; it
//! notifies only when the snapshot changed (the provider dedupes too). When
//! the channel closes (the provider failed to start or died), the snapshot
//! becomes `None`: the widget hides and an open panel closes. A failed
//! provider is not restarted until the config stops and starts needing it
//! again, so a missing device does not cost a restart loop.
//!
//! OSD triggers live here too: the audio and brightness feeds are watched with
//! the previous snapshot at hand, and [`osd::volume_change`] /
//! [`osd::brightness_change`] decide whether a change shows the OSD.
//!
//! Idle cost: one parked task per running provider, nothing else.
//!
//! Adding a provider: enable its feature in `bar/Cargo.toml`, add a field to
//! [`Services`], create it in [`init`], and add one line each in [`sync`] and
//! [`Services::observe_all`].

use gpui::{App, AppContext, Context, Entity, Global, Subscription, Task};
use wiri_shell_core::config::{Module, ShellConfig};
use wiri_shell_core::providers::audio::{Audio, AudioState};
use wiri_shell_core::providers::bluetooth::Bluetooth;
use wiri_shell_core::providers::brightness::{Brightness, BrightnessState};
use wiri_shell_core::providers::media::Media;
use wiri_shell_core::providers::network::Network;
use wiri_shell_core::providers::notifications::Notifications;
use wiri_shell_core::providers::power::Power;
use wiri_shell_core::providers::{Commander, Provider, Service};

use crate::banner_guard::BannerSlot;
use crate::caffeine::Caffeine;
use crate::osd;
use crate::panel::{self, PanelKind};
use crate::popups;
use crate::state::Store;

/// One provider's latest snapshot, and the provider while it runs.
pub struct Feed<T: Service> {
    /// `None`: not running, not read yet, or unavailable.
    state: Option<T::State>,
    provider: Option<Provider<T>>,
    commander: Option<Commander<T>>,
    /// Receives snapshots; dropped (cancelled) on stop.
    _task: Option<Task<()>>,
}

impl<T: Service> Feed<T> {
    fn new() -> Self {
        Self {
            state: None,
            provider: None,
            commander: None,
            _task: None,
        }
    }

    /// The latest snapshot; `None` while the provider is stopped, starting or
    /// unavailable (widgets then draw nothing).
    pub fn state(&self) -> Option<&T::State> {
        self.state.as_ref()
    }

    /// Whether the provider is running (or failed to start and is wanted).
    pub fn is_running(&self) -> bool {
        self.provider.is_some()
    }

    /// Send a command to the provider; dropped when it is not running.
    pub fn send(&self, command: T::Command) {
        if let Some(commander) = &self.commander {
            commander.send(command);
        }
    }

    /// Start or stop the provider. Does nothing when it already is as wanted
    /// (a failed provider counts as started).
    fn set_wanted(&mut self, want: bool, cx: &mut Context<Self>) {
        if want == self.provider.is_some() {
            return;
        }
        if !want {
            tracing::info!(provider = T::NAME, "stopping provider");
            self._task = None;
            self.commander = None;
            if let Some(provider) = self.provider.take() {
                // Its drop joins the worker thread; keep that off the UI thread.
                cx.background_executor()
                    .spawn(async move { drop(provider) })
                    .detach();
            }
            if self.state.take().is_some() {
                cx.notify();
            }
            return;
        }

        tracing::info!(provider = T::NAME, "starting provider");
        let provider = match Provider::<T>::start() {
            Ok(provider) => provider,
            Err(e) => {
                tracing::warn!(provider = T::NAME, "could not start provider: {e}");
                return;
            }
        };
        let updates = provider.updates.clone();
        self.commander = Some(provider.commander());
        self.provider = Some(provider);
        self._task = Some(cx.spawn(async move |this, cx| {
            while let Ok(state) = updates.recv().await {
                let alive = this.update(cx, |feed, cx| {
                    if feed.state.as_ref() != Some(&state) {
                        feed.state = Some(state);
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    return;
                }
            }
            tracing::info!(provider = T::NAME, "provider unavailable");
            let _ = this.update(cx, |feed, cx| {
                if feed.state.take().is_some() {
                    cx.notify();
                }
            });
        }));
    }
}

/// A provider the shell can run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    Audio,
    Network,
    Bluetooth,
    Power,
    Media,
    Brightness,
    Notifications,
}

impl ProviderKind {
    /// The provider a bar module draws from, if any.
    pub fn for_module(module: Module) -> Option<Self> {
        match module {
            Module::Volume => Some(Self::Audio),
            Module::Network => Some(Self::Network),
            Module::Bluetooth => Some(Self::Bluetooth),
            Module::Battery => Some(Self::Power),
            Module::Media => Some(Self::Media),
            Module::Workspaces
            | Module::Title
            | Module::KeyboardLayout
            | Module::Clock
            | Module::Tray
            | Module::Power
            | Module::Unknown => None,
        }
    }

    fn bit(self) -> u8 {
        1 << self as u8
    }
}

/// The providers a config needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Needs(u8);

impl Needs {
    /// Every provider a module in any bar zone draws from, plus audio for the
    /// volume OSD and brightness for the brightness OSD.
    pub fn of(config: &ShellConfig) -> Self {
        let bar = &config.bar;
        let mut needs = Needs::default();
        for &module in bar.left.iter().chain(&bar.center).chain(&bar.right) {
            if let Some(kind) = ProviderKind::for_module(module) {
                needs.0 |= kind.bit();
            }
        }
        if config.osd.volume {
            needs.0 |= ProviderKind::Audio.bit();
        }
        if config.osd.brightness {
            needs.0 |= ProviderKind::Brightness.bit();
        }
        if config.notifications.on {
            needs.0 |= ProviderKind::Notifications.bit();
        }
        needs
    }

    pub fn wants(self, kind: ProviderKind) -> bool {
        self.0 & kind.bit() != 0
    }

    /// These needs plus `kind`.
    pub fn with(self, kind: ProviderKind) -> Self {
        Needs(self.0 | kind.bit())
    }

    /// Both sets of needs.
    pub fn union(self, other: Needs) -> Self {
        Needs(self.0 | other.0)
    }
}

/// Every provider feed. A gpui global: widgets, panels and the OSD read it
/// with `cx.global::<Services>()`.
pub struct Services {
    pub power: Entity<Feed<Power>>,
    pub caffeine: Entity<Caffeine>,
    pub audio: Entity<Feed<Audio>>,
    pub network: Entity<Feed<Network>>,
    pub bluetooth: Entity<Feed<Bluetooth>>,
    pub media: Entity<Feed<Media>>,
    pub brightness: Entity<Feed<Brightness>>,
    pub notifications: Entity<Feed<Notifications>>,
    store: Entity<Store>,
    /// What the open panel needs on top of the config.
    panel_needs: Needs,
    /// No config from wiri yet and [`CONFIG_GRACE`] not over: start nothing
    /// for the default config, which wiri's usually replaces at once.
    awaiting_config: bool,
}

/// How long the shell waits for wiri's config before running the providers
/// the default config needs (wiri is not running, or is an old version).
/// Saves starting and stopping every provider at each start.
const CONFIG_GRACE: std::time::Duration = std::time::Duration::from_secs(3);

impl Global for Services {}

impl Services {
    /// The store whose config decides what runs.
    pub fn store(&self) -> &Entity<Store> {
        &self.store
    }

    /// Re-render `V` whenever any feed the bar draws changes (a widget's
    /// render then reads the feed it needs). Brightness has no bar module.
    pub fn observe_all<V: 'static>(cx: &mut Context<V>) -> Vec<Subscription> {
        let s = cx.global::<Services>();
        let (power, audio, network, bluetooth, media) = (
            s.power.clone(),
            s.audio.clone(),
            s.network.clone(),
            s.bluetooth.clone(),
            s.media.clone(),
        );
        vec![
            cx.observe(&power, |_, _, cx| cx.notify()),
            cx.observe(&audio, |_, _, cx| cx.notify()),
            cx.observe(&network, |_, _, cx| cx.notify()),
            cx.observe(&bluetooth, |_, _, cx| cx.notify()),
            cx.observe(&media, |_, _, cx| cx.notify()),
        ]
    }
}

/// Create the feeds and follow the store's config from now on.
pub fn init(cx: &mut App, store: &Entity<Store>, banners: BannerSlot) {
    let services = Services {
        power: cx.new(|_| Feed::new()),
        caffeine: cx.new(|_| Caffeine::default()),
        audio: cx.new(|_| Feed::new()),
        network: cx.new(|_| Feed::new()),
        bluetooth: cx.new(|_| Feed::new()),
        media: cx.new(|_| Feed::new()),
        brightness: cx.new(|_| Feed::new()),
        notifications: cx.new(|_| Feed::new()),
        store: store.clone(),
        panel_needs: Needs::default(),
        awaiting_config: true,
    };
    let (audio, brightness) = (services.audio.clone(), services.brightness.clone());
    let notifications = services.notifications.clone();
    cx.set_global(services);
    sync(cx);
    cx.observe(store, |_, cx| sync(cx)).detach();
    cx.spawn(async move |cx| {
        cx.background_executor().timer(CONFIG_GRACE).await;
        let _ = cx.update(|cx| {
            cx.global_mut::<Services>().awaiting_config = false;
            sync(cx);
        });
    })
    .detach();
    watch_for_osd(&audio, &brightness, cx);
    popups::init(&notifications, banners, cx);
}

/// What an open panel needs besides the config's providers; `Needs::default()`
/// when it closes. Starts or stops providers at once.
pub fn set_panel_needs(needs: Needs, cx: &mut App) {
    let services = cx.global_mut::<Services>();
    if services.panel_needs == needs {
        return;
    }
    services.panel_needs = needs;
    sync(cx);
}

/// Start what the config and the open panel need, and stop the rest. Runs on
/// every store notification; a no-op unless the needs changed.
fn sync(cx: &mut App) {
    let services = cx.global::<Services>();
    let shell = &services.store.read(cx).shell;
    let config_needs = match &shell.config {
        None if services.awaiting_config => Needs::default(),
        _ => Needs::of(shell.config()),
    };
    let needs = config_needs.union(services.panel_needs);
    let s = clone_handles(services);
    want(&s.power, needs.wants(ProviderKind::Power), cx);
    want(&s.audio, needs.wants(ProviderKind::Audio), cx);
    want(&s.network, needs.wants(ProviderKind::Network), cx);
    want(&s.bluetooth, needs.wants(ProviderKind::Bluetooth), cx);
    want(&s.media, needs.wants(ProviderKind::Media), cx);
    want(&s.brightness, needs.wants(ProviderKind::Brightness), cx);
    want(
        &s.notifications,
        needs.wants(ProviderKind::Notifications),
        cx,
    );
}

fn clone_handles(s: &Services) -> Services {
    Services {
        power: s.power.clone(),
        caffeine: s.caffeine.clone(),
        audio: s.audio.clone(),
        network: s.network.clone(),
        bluetooth: s.bluetooth.clone(),
        media: s.media.clone(),
        brightness: s.brightness.clone(),
        notifications: s.notifications.clone(),
        store: s.store.clone(),
        panel_needs: s.panel_needs,
        awaiting_config: s.awaiting_config,
    }
}

fn want<T: Service>(feed: &Entity<Feed<T>>, on: bool, cx: &mut App) {
    feed.update(cx, |feed, cx| feed.set_wanted(on, cx));
}

/// Show the volume and brightness OSDs on changes the user made elsewhere
/// (keys, other apps), when the config asks for them.
fn watch_for_osd(audio: &Entity<Feed<Audio>>, brightness: &Entity<Feed<Brightness>>, cx: &mut App) {
    let mut last: Option<AudioState> = None;
    cx.observe(audio, move |feed, cx| {
        let next = feed.read(cx).state().cloned();
        let wanted = osd_config(cx).volume && !panel::is_open(PanelKind::Volume, cx);
        if let (true, Some(next)) = (wanted, &next) {
            if let Some(kind) = osd::volume_change(last.as_ref(), next) {
                osd::show(kind, cx);
            }
        }
        last = next;
    })
    .detach();

    let mut last: Option<BrightnessState> = None;
    cx.observe(brightness, move |feed, cx| {
        let next = feed.read(cx).state().cloned();
        // The battery panel's sliders are feedback enough.
        let wanted = osd_config(cx).brightness && !panel::is_open(PanelKind::Battery, cx);
        if let (true, Some(next)) = (wanted, &next) {
            if let Some(kind) = osd::brightness_change(last.as_ref(), next) {
                osd::show(kind, cx);
            }
        }
        last = next;
    })
    .detach();
}

fn osd_config(cx: &App) -> wiri_shell_core::config::OsdConfig {
    let store = cx.global::<Services>().store.clone();
    store.read(cx).shell.config().osd
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiri_shell_core::config::{BarConfig, OsdConfig};

    fn config(left: &[Module], right: &[Module], osd: OsdConfig) -> ShellConfig {
        ShellConfig {
            bar: BarConfig {
                left: left.to_vec(),
                center: vec![],
                right: right.to_vec(),
                ..BarConfig::default()
            },
            osd,
            ..ShellConfig::default()
        }
    }

    #[test]
    fn the_default_config_needs_every_module_provider_but_brightness() {
        let n = Needs::of(&ShellConfig::default());
        for kind in [
            ProviderKind::Audio,
            ProviderKind::Network,
            ProviderKind::Bluetooth,
            ProviderKind::Power,
            ProviderKind::Media,
        ] {
            assert!(n.wants(kind), "{kind:?}");
        }
        assert!(!n.wants(ProviderKind::Brightness));
    }

    #[test]
    fn a_panel_adds_its_needs() {
        let n = Needs::default().union(Needs::default().with(ProviderKind::Brightness));
        assert!(n.wants(ProviderKind::Brightness));
        assert!(!n.wants(ProviderKind::Power));
    }

    #[test]
    fn modules_in_any_zone_start_their_provider() {
        let c = config(&[Module::Battery], &[Module::Clock], OsdConfig::default());
        let n = Needs::of(&c);
        assert!(n.wants(ProviderKind::Power));
        assert!(!n.wants(ProviderKind::Audio));

        let mut c = config(
            &[],
            &[Module::Volume, Module::Network],
            OsdConfig::default(),
        );
        c.bar.center = vec![Module::Media, Module::Bluetooth];
        let n = Needs::of(&c);
        for kind in [
            ProviderKind::Audio,
            ProviderKind::Network,
            ProviderKind::Media,
            ProviderKind::Bluetooth,
        ] {
            assert!(n.wants(kind), "{kind:?}");
        }
        assert!(!n.wants(ProviderKind::Power));
        assert!(!n.wants(ProviderKind::Brightness));
    }

    #[test]
    fn osds_start_their_provider_without_a_module() {
        let osd = OsdConfig {
            volume: true,
            brightness: true,
        };
        let n = Needs::of(&config(&[], &[], osd));
        assert!(n.wants(ProviderKind::Audio));
        assert!(n.wants(ProviderKind::Brightness));
        assert!(!n.wants(ProviderKind::Power));
    }

    #[test]
    fn modules_without_providers() {
        for m in [
            Module::Workspaces,
            Module::Title,
            Module::KeyboardLayout,
            Module::Clock,
            Module::Tray,
            Module::Unknown,
        ] {
            assert_eq!(ProviderKind::for_module(m), None, "{m:?}");
        }
    }
}
