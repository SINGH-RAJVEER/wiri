//! Turning Windows' own notification banners off while the bar draws its own
//! pop-ups, and back on afterwards.
//!
//! CONTRACT (the bar crate depends on exactly this surface):
//!
//! ```ignore
//! wiri_shell_core::banners::restore_after_crash()?;           // undo a previous run that died
//! let mut guard = wiri_shell_core::banners::BannerGuard::suppress_all()?;
//! guard.suppress("Contoso.App")?;                            // an app the provider saw first
//! drop(guard);                                               // every banner as it was
//! ```
//!
//! How it works: Windows keeps a per-app "Show notification banners" switch,
//! the DWORD `ShowBanner` under
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Notifications\Settings\<AUMID>`
//! (0 = off; absent = on). With it off, toasts still go to the notification
//! centre, where `providers::notifications` reads them. Windows reads the
//! value when a toast arrives, so a change applies to the next toast without
//! restarting anything.
//!
//! - Every change is recorded first, with the value it replaces (absent, or
//!   the old DWORD), in `%LOCALAPPDATA%\wiri\shell-banners-state.json`
//!   (written to a temporary file and renamed over).
//! - Dropping the guard puts back what was recorded and deletes the file:
//!   absent → the value is deleted, else the old DWORD is written. Only a
//!   value that is still the 0 we wrote is touched, so an app the user turned
//!   back on in Settings while we ran keeps the user's choice. An app whose
//!   banner was already off is recorded as 0 and stays 0.
//! - [`restore_after_crash`] does the same from a file a run that died left.
//!   A guard that finds such a file starts from its records instead (they hold
//!   the values from before that run).
//!
//! Left alone: key names that are not AppUserModelIDs (a `\` would address
//! another key), wiri's own ids (`wiri`, `wiri.*`, `wiri-*`, `wiri_*`), and
//! apps the user keeps out of the notification centre (`ShowInActionCenter`
//! = 0), whose toasts never reach the listener and so only ever appear as
//! banners. System senders (`Windows.SystemToast.*`, `Windows.Defender.*`)
//! are real toasts the listener lists, so they are suppressed like apps.
//!
//! Limitation: an app that never notified has no key yet, so its very first
//! toast shows Windows' banner; [`BannerGuard::suppress`] (called when the
//! provider first sees the app) covers the ones after it.
//!
//! No thread, no wake-ups: the guard is a record and a destructor.
//! `BannerGuard` is `Send`. At most one guard is alive per process.

mod registry;
mod state;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Context as _;

use registry::{BannerRegistry, Hkcu, SHOW_BANNER, SHOW_IN_ACTION_CENTER};
use state::{
    read_state, remove_state, restore_action, skip_reason, state_file_path, write_state, Record,
    RestoreAction, SavedState,
};

/// Whether a guard is alive in this process.
static ACTIVE: AtomicBool = AtomicBool::new(false);

/// Keeps Windows' notification banners off, for the apps it suppressed,
/// while alive.
pub struct BannerGuard {
    banners: Banners<Hkcu>,
}

impl BannerGuard {
    /// A guard that has turned nothing off yet (apart from finishing a
    /// leftover record from a run that died). Use [`BannerGuard::suppress`]
    /// to add apps one at a time.
    pub fn new() -> anyhow::Result<Self> {
        if ACTIVE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            anyhow::bail!("notification banners are already suppressed by this process");
        }
        match state_file_path().map(|path| Banners::open(Hkcu, path)) {
            Ok(banners) => Ok(Self { banners }),
            Err(e) => {
                ACTIVE.store(false, Ordering::Release);
                Err(e)
            }
        }
    }

    /// Turn off the banner of every app that has a `Settings` subkey (apps
    /// that ever notified), recording each previous value.
    pub fn suppress_all() -> anyhow::Result<Self> {
        let mut guard = Self::new()?;
        // On failure the guard drops and restores whatever was changed.
        guard.banners.suppress_all()?;
        Ok(guard)
    }

    /// Turn off one more app's banner (a new `app_id` seen by the provider).
    /// No-op if it is already recorded, or is an app left alone.
    pub fn suppress(&mut self, app_id: &str) -> anyhow::Result<()> {
        self.banners.suppress(app_id)
    }
}

impl Drop for BannerGuard {
    fn drop(&mut self) {
        if let Err(e) = self.banners.restore() {
            tracing::warn!("banners: restore: {e:#}");
        }
        ACTIVE.store(false, Ordering::Release);
    }
}

/// After a crash: restore from the state file, if any, then delete it.
///
/// No-op if there is no state file, or while a [`BannerGuard`] is alive in
/// this process. Call it from a single wiri-shell instance: it can't tell a
/// dead run from another live one.
pub fn restore_after_crash() -> anyhow::Result<()> {
    if ACTIVE.load(Ordering::Acquire) {
        return Ok(());
    }
    restore_leftover(&Hkcu, &state_file_path()?)
}

fn restore_leftover<R: BannerRegistry>(reg: &R, path: &Path) -> anyhow::Result<()> {
    match read_state(path) {
        Ok(None) => Ok(()),
        Ok(Some(saved)) => {
            tracing::info!(
                pid = saved.pid,
                apps = saved.apps.len(),
                "banners: restoring after a previous run"
            );
            let mut banners = Banners {
                reg,
                path: path.to_path_buf(),
                saved,
            };
            banners.restore()
        }
        Err(e) => {
            // Nothing to restore from; drop the file so this doesn't repeat.
            remove_state(path)?;
            Err(e.context(
                "the banner state file was unreadable; banners turned off by that run stay off",
            ))
        }
    }
}

/// The guard's logic, over any registry.
struct Banners<R: BannerRegistry> {
    reg: R,
    path: PathBuf,
    saved: SavedState,
}

impl<R: BannerRegistry> Banners<R> {
    /// Start from the state file a run that died left, if any: its records
    /// hold the values from before that run, while the registry now shows its
    /// zeros.
    fn open(reg: R, path: PathBuf) -> Self {
        let saved = match read_state(&path) {
            Ok(Some(saved)) => {
                tracing::info!(
                    pid = saved.pid,
                    apps = saved.apps.len(),
                    "banners: a previous run did not restore the banners; keeping its record"
                );
                SavedState {
                    pid: std::process::id(),
                    ..saved
                }
            }
            Ok(None) => SavedState::default(),
            Err(e) => {
                tracing::warn!("banners: ignoring unreadable state file: {e:#}");
                SavedState::default()
            }
        };
        Self { reg, path, saved }
    }

    /// The record for `app_id`, unless it is recorded already or left alone.
    fn plan(&self, app_id: &str) -> anyhow::Result<Option<Record>> {
        if self.saved.contains(app_id) {
            return Ok(None);
        }
        let in_centre = self.reg.get(app_id, SHOW_IN_ACTION_CENTER).unwrap_or(None);
        if let Some(reason) = skip_reason(app_id, in_centre) {
            tracing::debug!(app_id, ?reason, "banners: leaving the banner alone");
            return Ok(None);
        }
        let previous = self.reg.get(app_id, SHOW_BANNER)?;
        Ok(Some(Record {
            app_id: app_id.to_string(),
            previous,
        }))
    }

    /// Record `planned`, then turn their banners off. Returns how many writes
    /// failed.
    fn apply(&mut self, planned: Vec<Record>) -> anyhow::Result<usize> {
        if planned.is_empty() {
            return Ok(0);
        }
        let before = self.saved.apps.len();
        self.saved.apps.extend(planned.iter().cloned());
        if let Err(e) = write_state(&self.path, &self.saved) {
            self.saved.apps.truncate(before);
            return Err(e.context("saving the banner state"));
        }
        let mut failed = 0;
        for r in planned.iter().filter(|r| r.previous != Some(0)) {
            if let Err(e) = self.reg.set(&r.app_id, SHOW_BANNER, 0) {
                // Kept in the record: restoring finds no 0 and leaves it.
                tracing::warn!(app_id = %r.app_id, "banners: {e:#}");
                failed += 1;
            }
        }
        tracing::debug!(apps = planned.len(), failed, "banners: suppressed");
        Ok(failed)
    }

    fn suppress_all(&mut self) -> anyhow::Result<()> {
        let apps = self
            .reg
            .apps()
            .context("listing the notification settings")?;
        let mut planned = Vec::new();
        for app in apps {
            match self.plan(&app) {
                Ok(Some(r)) => planned.push(r),
                Ok(None) => {}
                Err(e) => tracing::warn!(app_id = %app, "banners: skipped: {e:#}"),
            }
        }
        self.apply(planned)?;
        Ok(())
    }

    fn suppress(&mut self, app_id: &str) -> anyhow::Result<()> {
        let Some(record) = self.plan(app_id)? else {
            return Ok(());
        };
        if self.apply(vec![record])? > 0 {
            anyhow::bail!("could not turn off the banner of {app_id}");
        }
        Ok(())
    }

    /// Put back every recorded value that is still our 0, then delete the
    /// state file. Records that could not be restored stay in the file for
    /// [`restore_after_crash`].
    fn restore(&mut self) -> anyhow::Result<()> {
        let mut failed = Vec::new();
        for r in std::mem::take(&mut self.saved.apps) {
            let result = self.reg.get(&r.app_id, SHOW_BANNER).and_then(|current| {
                match restore_action(r.previous, current) {
                    RestoreAction::Leave => {
                        if current != Some(0) && r.previous != current {
                            tracing::debug!(
                                app_id = %r.app_id,
                                ?current,
                                "banners: changed while we ran; keeping the user's value"
                            );
                        }
                        Ok(())
                    }
                    RestoreAction::Delete => self.reg.delete(&r.app_id, SHOW_BANNER),
                    RestoreAction::Set(v) => self.reg.set(&r.app_id, SHOW_BANNER, v),
                }
            });
            if let Err(e) = result {
                tracing::warn!(app_id = %r.app_id, "banners: restore failed: {e:#}");
                failed.push(r);
            }
        }
        if failed.is_empty() {
            return remove_state(&self.path);
        }
        let n = failed.len();
        self.saved.apps = failed;
        write_state(&self.path, &self.saved)?;
        anyhow::bail!("{n} app(s) could not be restored; kept in the state file")
    }
}

#[cfg(test)]
mod tests {
    use super::registry::fake::Fake;
    use super::state::state_file_in;
    use super::*;

    fn assert_send<T: Send>() {}

    #[test]
    fn guard_is_send() {
        assert_send::<BannerGuard>();
    }

    fn temp_path(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "wiri-shell-banners-test-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        state_file_in(&dir)
    }

    fn cleanup(path: &Path) {
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    /// A machine like the one this was written on.
    fn machine(path: &Path) -> Fake {
        let mut fake = Fake::with(&[
            ("com.squirrel.Discord.Discord", &[]),
            ("Helium", &[("ShowBanner", 1)]),
            ("com.nvidia.nvapp", &[("Enabled", 0)]),
            ("Contoso.Quiet", &[("ShowBanner", 0)]),
            ("Contoso.Hidden", &[("ShowInActionCenter", 0)]),
            ("Windows.SystemToast.AutoPlay", &[]),
            ("wiri.shell", &[]),
            ("not an app", &[]),
        ]);
        fake.state_file = Some(path.to_path_buf());
        fake
    }

    #[test]
    fn suppress_all_then_restore_exactly() {
        let path = temp_path("all");
        let fake = machine(&path);
        let mut b = Banners::open(&fake, path.clone());
        b.suppress_all().unwrap();

        // Off for every app but the skipped ones.
        for app in [
            "com.squirrel.Discord.Discord",
            "Helium",
            "com.nvidia.nvapp",
            "Contoso.Quiet",
            "Windows.SystemToast.AutoPlay",
        ] {
            assert_eq!(fake.value(app, "ShowBanner"), Some(0), "{app}");
        }
        assert_eq!(fake.value("Contoso.Hidden", "ShowBanner"), None);
        assert_eq!(fake.value("wiri.shell", "ShowBanner"), None);
        assert_eq!(fake.value("not an app", "ShowBanner"), None);
        // Already 0: recorded, not rewritten.
        assert!(!fake
            .writes
            .borrow()
            .iter()
            .any(|(app, _, _)| app == "Contoso.Quiet"));

        let saved = read_state(&path).unwrap().unwrap();
        assert_eq!(saved.apps.len(), 5);
        assert!(saved.apps.contains(&Record {
            app_id: "com.squirrel.Discord.Discord".into(),
            previous: None
        }));
        assert!(saved.apps.contains(&Record {
            app_id: "Helium".into(),
            previous: Some(1)
        }));

        b.restore().unwrap();
        assert_eq!(
            fake.value("com.squirrel.Discord.Discord", "ShowBanner"),
            None
        );
        assert_eq!(fake.value("Helium", "ShowBanner"), Some(1));
        assert_eq!(fake.value("com.nvidia.nvapp", "ShowBanner"), None);
        assert_eq!(fake.value("com.nvidia.nvapp", "Enabled"), Some(0));
        assert_eq!(fake.value("Contoso.Quiet", "ShowBanner"), Some(0));
        assert_eq!(
            fake.value("Windows.SystemToast.AutoPlay", "ShowBanner"),
            None
        );
        assert!(!path.exists());
        cleanup(&path);
    }

    #[test]
    fn user_changes_while_running_are_kept() {
        let path = temp_path("user");
        let fake = machine(&path);
        let mut b = Banners::open(&fake, path.clone());
        b.suppress_all().unwrap();

        // The user turns two apps back on in Settings (which writes 1, or
        // deletes the value).
        fake.keys
            .borrow_mut()
            .get_mut("com.squirrel.Discord.Discord")
            .unwrap()
            .insert("ShowBanner".into(), 1);
        fake.keys
            .borrow_mut()
            .get_mut("Helium")
            .unwrap()
            .remove("ShowBanner");
        // A later suppress of a recorded app does not fight it.
        b.suppress("com.squirrel.Discord.Discord").unwrap();
        assert_eq!(
            fake.value("com.squirrel.Discord.Discord", "ShowBanner"),
            Some(1)
        );

        b.restore().unwrap();
        assert_eq!(
            fake.value("com.squirrel.Discord.Discord", "ShowBanner"),
            Some(1)
        );
        assert_eq!(fake.value("Helium", "ShowBanner"), None);
        cleanup(&path);
    }

    #[test]
    fn suppress_one_app_at_a_time() {
        let path = temp_path("one");
        let fake = machine(&path);
        let mut b = Banners::open(&fake, path.clone());
        b.suppress("Helium").unwrap();
        b.suppress("Helium").unwrap(); // recorded: no-op
        b.suppress("HELIUM").unwrap(); // key names are case-insensitive
        assert_eq!(fake.writes.borrow().len(), 1);
        assert_eq!(fake.value("Helium", "ShowBanner"), Some(0));
        // A new app without a key yet.
        b.suppress("Contoso.New").unwrap();
        assert_eq!(fake.value("Contoso.New", "ShowBanner"), Some(0));
        // Skipped ones.
        b.suppress("wiri").unwrap();
        b.suppress("Contoso.Hidden").unwrap();
        b.suppress("").unwrap();
        assert_eq!(read_state(&path).unwrap().unwrap().apps.len(), 2);
        // Untouched apps stay untouched.
        assert_eq!(
            fake.value("com.squirrel.Discord.Discord", "ShowBanner"),
            None
        );

        b.restore().unwrap();
        assert_eq!(fake.value("Helium", "ShowBanner"), Some(1));
        assert_eq!(fake.value("Contoso.New", "ShowBanner"), None);
        assert!(!path.exists());
        cleanup(&path);
    }

    #[test]
    fn a_failed_write_is_reported_and_harmless() {
        let path = temp_path("fail");
        let fake = machine(&path);
        fake.fail.borrow_mut().insert("Helium".into());
        let mut b = Banners::open(&fake, path.clone());
        assert!(b.suppress("Helium").is_err());
        assert_eq!(fake.value("Helium", "ShowBanner"), Some(1));
        // suppress_all carries on past it.
        b.suppress_all().unwrap();
        assert_eq!(
            fake.value("com.squirrel.Discord.Discord", "ShowBanner"),
            Some(0)
        );
        fake.fail.borrow_mut().clear();
        b.restore().unwrap();
        assert_eq!(fake.value("Helium", "ShowBanner"), Some(1));
        assert_eq!(
            fake.value("com.squirrel.Discord.Discord", "ShowBanner"),
            None
        );
        cleanup(&path);
    }

    #[test]
    fn failed_restores_stay_in_the_file_for_next_time() {
        let path = temp_path("keep");
        let fake = machine(&path);
        let mut b = Banners::open(&fake, path.clone());
        b.suppress_all().unwrap();
        fake.fail.borrow_mut().insert("Helium".into());
        assert!(b.restore().is_err());
        let left = read_state(&path).unwrap().unwrap();
        assert_eq!(
            left.apps,
            vec![Record {
                app_id: "Helium".into(),
                previous: Some(1)
            }]
        );
        fake.fail.borrow_mut().clear();
        restore_leftover(&fake, &path).unwrap();
        assert_eq!(fake.value("Helium", "ShowBanner"), Some(1));
        assert!(!path.exists());
        cleanup(&path);
    }

    #[test]
    fn after_a_crash() {
        let path = temp_path("crash");
        let fake = machine(&path);
        {
            let mut b = Banners::open(&fake, path.clone());
            b.suppress_all().unwrap();
            // The process dies: no restore.
        }
        assert!(path.exists());

        // The next run's guard keeps the dead run's originals, even though
        // the registry now shows zeros.
        let mut b = Banners::open(&fake, path.clone());
        b.suppress_all().unwrap();
        assert_eq!(
            b.saved
                .apps
                .iter()
                .find(|r| r.app_id == "Helium")
                .unwrap()
                .previous,
            Some(1)
        );
        drop(b);

        // Or restore_after_crash undoes it.
        restore_leftover(&fake, &path).unwrap();
        assert_eq!(fake.value("Helium", "ShowBanner"), Some(1));
        assert_eq!(
            fake.value("com.squirrel.Discord.Discord", "ShowBanner"),
            None
        );
        assert!(!path.exists());
        // Nothing to do the second time.
        restore_leftover(&fake, &path).unwrap();

        // An unreadable file is dropped with an error.
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "garbage").unwrap();
        assert!(restore_leftover(&fake, &path).is_err());
        assert!(!path.exists());
        cleanup(&path);
    }

    #[test]
    fn nothing_to_suppress_writes_no_file() {
        let path = temp_path("empty");
        let fake = Fake::default();
        let mut b = Banners::open(&fake, path.clone());
        b.suppress_all().unwrap();
        assert!(!path.exists());
        b.restore().unwrap();
        cleanup(&path);
    }
}
