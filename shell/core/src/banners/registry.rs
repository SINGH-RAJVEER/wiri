//! The per-app notification settings in the registry, behind a small trait so
//! the guard's logic can be tested against a fake.
//!
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Notifications\Settings\<AUMID>`
//! holds one key per app that ever notified, with DWORDs such as `ShowBanner`
//! (0 = no banner; absent = the default, on), `ShowInActionCenter` and
//! `Enabled`.

use anyhow::{anyhow, bail};
use windows::core::{HSTRING, PWSTR};
use windows::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, WIN32_ERROR,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteKeyValueW, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW, RegSetKeyValueW,
    HKEY, HKEY_CURRENT_USER, KEY_READ, REG_DWORD, RRF_RT_REG_DWORD,
};

/// The key under `HKEY_CURRENT_USER` that holds one subkey per app.
pub const SETTINGS_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Notifications\Settings";
/// 0 turns the app's banners off.
pub const SHOW_BANNER: &str = "ShowBanner";
/// 0 keeps the app's toasts out of the notification centre.
pub const SHOW_IN_ACTION_CENTER: &str = "ShowInActionCenter";

/// DWORD values of the apps' keys under [`SETTINGS_KEY`].
pub trait BannerRegistry {
    /// The names of the apps' keys.
    fn apps(&self) -> anyhow::Result<Vec<String>>;
    /// A DWORD value of `app`'s key; `None` when the value or the key is absent.
    fn get(&self, app: &str, value: &str) -> anyhow::Result<Option<u32>>;
    /// Write a DWORD value of `app`'s key (creating the key if needed).
    fn set(&self, app: &str, value: &str, data: u32) -> anyhow::Result<()>;
    /// Delete a value of `app`'s key; an absent value or key is fine.
    fn delete(&self, app: &str, value: &str) -> anyhow::Result<()>;
}

impl<T: BannerRegistry + ?Sized> BannerRegistry for &T {
    fn apps(&self) -> anyhow::Result<Vec<String>> {
        (**self).apps()
    }
    fn get(&self, app: &str, value: &str) -> anyhow::Result<Option<u32>> {
        (**self).get(app, value)
    }
    fn set(&self, app: &str, value: &str, data: u32) -> anyhow::Result<()> {
        (**self).set(app, value, data)
    }
    fn delete(&self, app: &str, value: &str) -> anyhow::Result<()> {
        (**self).delete(app, value)
    }
}

/// The real registry of the current user.
#[derive(Debug, Clone, Copy, Default)]
pub struct Hkcu;

/// `Settings\<app>`, refusing names that would address another key (an empty
/// name is `Settings` itself; a `\` a nested key).
fn app_key(app: &str) -> anyhow::Result<HSTRING> {
    if !super::state::is_aumid_shaped(app) {
        bail!("{app:?} is not an AppUserModelID");
    }
    Ok(HSTRING::from(format!(r"{SETTINGS_KEY}\{app}")))
}

fn check(e: WIN32_ERROR, what: &str) -> anyhow::Result<()> {
    if e == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(anyhow!(
            "{what}: {}",
            windows::core::Error::from(e.to_hresult())
        ))
    }
}

impl BannerRegistry for Hkcu {
    fn apps(&self) -> anyhow::Result<Vec<String>> {
        let mut key = HKEY::default();
        // SAFETY: plain registry calls; the key is closed below.
        let opened = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                &HSTRING::from(SETTINGS_KEY),
                None,
                KEY_READ,
                &mut key,
            )
        };
        if opened == ERROR_FILE_NOT_FOUND {
            return Ok(Vec::new());
        }
        check(opened, "opening the notification settings")?;
        let mut names = Vec::new();
        let mut result = Ok(());
        for index in 0.. {
            // Key names are at most 255 characters.
            let mut buf = [0u16; 256];
            let mut len = buf.len() as u32;
            let e = unsafe {
                RegEnumKeyExW(
                    key,
                    index,
                    Some(PWSTR(buf.as_mut_ptr())),
                    &mut len,
                    None,
                    None,
                    None,
                    None,
                )
            };
            if e == ERROR_NO_MORE_ITEMS {
                break;
            }
            if let Err(e) = check(e, "listing the notification settings") {
                result = Err(e);
                break;
            }
            names.push(String::from_utf16_lossy(&buf[..len as usize]));
        }
        unsafe {
            let _ = RegCloseKey(key);
        }
        result.map(|()| names)
    }

    fn get(&self, app: &str, value: &str) -> anyhow::Result<Option<u32>> {
        let key = app_key(app)?;
        let mut data = 0u32;
        let mut size = std::mem::size_of::<u32>() as u32;
        let e = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                &key,
                &HSTRING::from(value),
                RRF_RT_REG_DWORD,
                None,
                Some((&mut data as *mut u32).cast()),
                Some(&mut size),
            )
        };
        if e == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        check(e, &format!("reading {app}\\{value}"))?;
        Ok(Some(data))
    }

    fn set(&self, app: &str, value: &str, data: u32) -> anyhow::Result<()> {
        let key = app_key(app)?;
        let e = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                &key,
                &HSTRING::from(value),
                REG_DWORD.0,
                Some((&data as *const u32).cast()),
                std::mem::size_of::<u32>() as u32,
            )
        };
        check(e, &format!("writing {app}\\{value}"))
    }

    fn delete(&self, app: &str, value: &str) -> anyhow::Result<()> {
        let key = app_key(app)?;
        let e = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, &key, &HSTRING::from(value)) };
        if e == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        check(e, &format!("deleting {app}\\{value}"))
    }
}

#[cfg(test)]
pub mod fake {
    //! An in-memory registry for tests.

    use std::cell::RefCell;
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::PathBuf;

    use super::*;

    #[derive(Debug, Default)]
    pub struct Fake {
        /// app → value → DWORD.
        pub keys: RefCell<BTreeMap<String, BTreeMap<String, u32>>>,
        /// Apps whose writes fail.
        pub fail: RefCell<BTreeSet<String>>,
        /// Checked on every write: the state file must already record the app.
        pub state_file: Option<PathBuf>,
        /// Every write, in order: (app, value, Some(data) or None for a delete).
        pub writes: RefCell<Vec<(String, String, Option<u32>)>>,
    }

    impl Fake {
        pub fn with(apps: &[(&str, &[(&str, u32)])]) -> Self {
            let fake = Self::default();
            for (app, values) in apps {
                let mut map = BTreeMap::new();
                for (name, data) in *values {
                    map.insert(name.to_string(), *data);
                }
                fake.keys.borrow_mut().insert(app.to_string(), map);
            }
            fake
        }

        pub fn value(&self, app: &str, value: &str) -> Option<u32> {
            self.keys.borrow().get(app)?.get(value).copied()
        }

        fn written(&self, app: &str, value: &str, data: Option<u32>) -> anyhow::Result<()> {
            if self.fail.borrow().contains(app) {
                bail!("access denied");
            }
            if let Some(path) = &self.state_file {
                let saved = super::super::state::read_state(path)?;
                assert!(
                    saved.is_some_and(|s| s.contains(app)),
                    "{app} changed before the state file recorded it"
                );
            }
            self.writes
                .borrow_mut()
                .push((app.into(), value.into(), data));
            Ok(())
        }
    }

    impl BannerRegistry for Fake {
        fn apps(&self) -> anyhow::Result<Vec<String>> {
            Ok(self.keys.borrow().keys().cloned().collect())
        }

        fn get(&self, app: &str, value: &str) -> anyhow::Result<Option<u32>> {
            Ok(self.value(app, value))
        }

        fn set(&self, app: &str, value: &str, data: u32) -> anyhow::Result<()> {
            self.written(app, value, Some(data))?;
            self.keys
                .borrow_mut()
                .entry(app.into())
                .or_default()
                .insert(value.into(), data);
            Ok(())
        }

        fn delete(&self, app: &str, value: &str) -> anyhow::Result<()> {
            self.written(app, value, None)?;
            if let Some(values) = self.keys.borrow_mut().get_mut(app) {
                values.remove(value);
            }
            Ok(())
        }
    }
}
