//! Providers in the bar: one gpui entity ([`Feed`]) per provider, holding its
//! latest snapshot, and [`Services`], the global that owns them and starts or
//! stops each provider as the config asks.
//!
//! Resource rule ("pay only for what is shown"): a provider runs only while a
//! bar zone names a module that needs it, or the `osd { }` config wants its
//! OSD ([`Needs::of`]). The store's notifications re-check that; starting is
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
//! Idle cost: one parked task per running provider, nothing else.
//!
//! Adding a provider (e.g. audio): enable its feature in `bar/Cargo.toml`,
//! add a field `audio: Entity<Feed<Audio>>` to [`Services`], create it in
//! [`init`], and add one `want(...)` line in [`sync`] and one `observe` line
//! in [`Services::observe_all`].

use gpui::{App, AppContext, Context, Entity, Global, Subscription, Task};
use wiri_shell_core::config::{Module, ShellConfig};
use wiri_shell_core::providers::power::Power;
use wiri_shell_core::providers::{Commander, Provider, Service};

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

    /// Send a command to the provider; dropped when it is not running.
    #[allow(dead_code)] // The first provider with commands (audio) uses it.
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
        needs
    }

    pub fn wants(self, kind: ProviderKind) -> bool {
        self.0 & kind.bit() != 0
    }
}

/// Every provider feed. A gpui global: widgets, panels and the OSD read it
/// with `cx.global::<Services>()`.
pub struct Services {
    pub power: Entity<Feed<Power>>,
}

impl Global for Services {}

impl Services {
    /// Re-render `V` whenever any feed changes (bars use this; a widget's
    /// render then reads the feed it needs).
    pub fn observe_all<V: 'static>(cx: &mut Context<V>) -> Vec<Subscription> {
        let power = cx.global::<Services>().power.clone();
        vec![cx.observe(&power, |_, _, cx| cx.notify())]
    }
}

/// Create the feeds and follow the store's config from now on.
pub fn init(cx: &mut App, store: &Entity<Store>) {
    let services = Services {
        power: cx.new(|_| Feed::new()),
    };
    cx.set_global(services);
    sync(store, cx);
    cx.observe(store, |store, cx| sync(&store, cx)).detach();
}

/// Start what the config needs and stop what it no longer does. Runs on every
/// store notification; a no-op unless the needs changed.
fn sync(store: &Entity<Store>, cx: &mut App) {
    let needs = Needs::of(store.read(cx).shell.config());
    let power = cx.global::<Services>().power.clone();
    power.update(cx, |feed, cx| {
        feed.set_wanted(needs.wants(ProviderKind::Power), cx)
    });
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
    fn the_default_config_needs_nothing() {
        assert_eq!(Needs::of(&ShellConfig::default()), Needs::default());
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
