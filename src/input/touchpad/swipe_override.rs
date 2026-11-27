//! Raw Input observes swipes in the background. Explorer owns the native action.
use anyhow::{bail, ensure, Context, Result};
use std::ffi::c_void;
use windows::core::{w, IUnknown, IUnknown_Vtbl, Interface, GUID, HRESULT, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_FILE_NOT_FOUND, HANDLE, RPC_E_CHANGED_MODE, WAIT_ABANDONED, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, IServiceProvider, CLSCTX_ALL,
    COINIT_MULTITHREADED,
};
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};

const THREE: PCWSTR = w!("ThreeFingerSlideEnabled");
const FOUR: PCWSTR = w!("FourFingerSlideEnabled");
// Save the original before changing the live value, so a subsequent launch can
// recover after an interrupted shutdown. Never store this in the user's config.
const BACKUP: PCWSTR = w!("WiriOriginalThreeFingerSlideEnabled");
// Wiri never backs up 0, which already means native swipes are off.
const ABSENT: u32 = 0;

pub(super) struct SwipeOverride {
    _lock: SessionLock,
}

impl SwipeOverride {
    pub(super) fn claim() -> Result<Option<Self>> {
        let Some(lock) = SessionLock::acquire()? else {
            return Ok(None);
        };
        if !dry_run() {
            restore()?;
        }
        claim().map(|enabled| enabled.then_some(Self { _lock: lock }))
    }
}

impl Drop for SwipeOverride {
    fn drop(&mut self) {
        if let Err(error) = restore() {
            tracing::warn!("Could not restore Windows three-finger swipes: {error:#}");
        }
    }
}

pub(super) fn recover() -> Result<()> {
    if let Some(_lock) = SessionLock::acquire()? {
        restore()?;
    }
    Ok(())
}

// Alternate IPC endpoints can run separate daemons in a Windows session, but
// Explorer's swipe setting is shared. Only the owner can recover or restore it.
struct SessionLock(HANDLE);

impl SessionLock {
    fn acquire() -> Result<Option<Self>> {
        unsafe {
            let handle = CreateMutexW(None, false, w!(r"Local\WiriPrecisionTouchpadSwipes"))?;
            let result = WaitForSingleObject(handle, 0);
            match result {
                WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(Some(Self(handle))),
                _ => {
                    let error = windows::core::Error::from_win32();
                    let _ = CloseHandle(handle);
                    if result == WAIT_TIMEOUT {
                        Ok(None)
                    } else {
                        Err(error.into())
                    }
                }
            }
        }
    }
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseMutex(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}

fn claim() -> Result<bool> {
    let Some(key) = TouchpadKey::open()? else {
        return Ok(false);
    };
    let original = key.read(THREE)?;
    if original == Some(0) {
        return Ok(true);
    }
    if dry_run() {
        return Ok(false);
    }
    let cache = ShellCache::connect()?;
    let current = cache.get(cache.three)?;
    ensure!(
        original.is_none_or(|value| value == current),
        "Explorer's swipe setting differs from the registry"
    );
    key.write(BACKUP, original.unwrap_or(ABSENT))?;
    let result = key.write(THREE, 0).and_then(|()| {
        cache.refresh()?;
        ensure!(
            cache.get(cache.three)? == 0,
            "Explorer kept its swipe setting"
        );
        Ok(true)
    });
    if result.is_err() {
        restore_with(&key, &cache, original.unwrap_or(ABSENT))?;
    }
    result
}

pub(super) fn swipes_off(four_fingers: bool) -> bool {
    let name = if four_fingers { FOUR } else { THREE };
    TouchpadKey::open()
        .ok()
        .flatten()
        .and_then(|key| key.read(name).ok().flatten())
        == Some(0)
}

fn restore() -> Result<()> {
    if dry_run() {
        return Ok(());
    }
    let Some(key) = TouchpadKey::open()? else {
        return Ok(());
    };
    if let Some(original) = key.read(BACKUP)? {
        // Restore the registry even if Explorer is temporarily unavailable.
        restore_registry(&key, original)?;
        ShellCache::connect()?.refresh()?;
        key.remove(BACKUP)?;
    }
    Ok(())
}

fn restore_with(key: &TouchpadKey, cache: &ShellCache, original: u32) -> Result<()> {
    restore_registry(key, original)?;
    cache.refresh()?;
    key.remove(BACKUP)
}

fn restore_registry(key: &TouchpadKey, original: u32) -> Result<()> {
    // A user who chose a different gesture in Settings during the session wins.
    if key.read(THREE)? == Some(0) {
        if original == ABSENT {
            key.remove(THREE)?;
        } else {
            key.write(THREE, original)?;
        }
    }
    Ok(())
}

fn dry_run() -> bool {
    cfg!(test)
        || std::env::var_os(crate::input::pointer_settings::DRY_RUN_ENV)
            .is_some_and(|path| !path.is_empty())
}

struct TouchpadKey(HKEY);

impl TouchpadKey {
    fn open() -> Result<Option<Self>> {
        let mut key = HKEY::default();
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                w!(r"Software\Microsoft\Windows\CurrentVersion\PrecisionTouchPad"),
                0,
                KEY_QUERY_VALUE | KEY_SET_VALUE,
                &mut key,
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        status
            .ok()
            .context("opening the Precision Touchpad settings")?;
        Ok(Some(Self(key)))
    }

    fn read(&self, name: PCWSTR) -> Result<Option<u32>> {
        let mut value = 0u32;
        let mut size = size_of::<u32>() as u32;
        let status = unsafe {
            RegGetValueW(
                self.0,
                None,
                name,
                RRF_RT_REG_DWORD,
                None,
                Some((&mut value as *mut u32).cast()),
                Some(&mut size),
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        status
            .ok()
            .context("reading Precision Touchpad swipe settings")?;
        Ok(Some(value))
    }

    fn write(&self, name: PCWSTR, value: u32) -> Result<()> {
        unsafe { RegSetValueExW(self.0, name, 0, REG_DWORD, Some(&value.to_ne_bytes())) }
            .ok()
            .context("writing Precision Touchpad swipe settings")
    }

    fn remove(&self, name: PCWSTR) -> Result<()> {
        let status = unsafe { RegDeleteValueW(self.0, name) };
        if status != ERROR_FILE_NOT_FOUND {
            status
                .ok()
                .context("removing a Precision Touchpad swipe setting")?;
        }
        Ok(())
    }
}

impl Drop for TouchpadKey {
    fn drop(&mut self) {
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

// Windows exposes gesture ownership to foreground apps only. Explorer caches
// its global swipe settings, so a registry write needs a cache notification.
// IImmersiveSettingsCache is private and its setting IDs are build-specific.
// https://github.com/nvaccess/nvda/discussions/19841
#[repr(transparent)]
#[derive(Clone)]
struct ImmersiveSettingsCache(IUnknown);

unsafe impl Interface for ImmersiveSettingsCache {
    type Vtable = ImmersiveSettingsCacheVtable;
    const IID: GUID = GUID::from_u128(0x4214F6FA_EB36_4E2F_9CA2_23FDC1832DF7);
}

#[repr(C)]
struct ImmersiveSettingsCacheVtable {
    base: IUnknown_Vtbl,
    on_setting_changed: unsafe extern "system" fn(*mut c_void, u32) -> HRESULT,
    get_bool: unsafe extern "system" fn(*mut c_void, u32, *mut i32) -> HRESULT,
    get_dword: unsafe extern "system" fn(*mut c_void, u32, *mut u32) -> HRESULT,
}

struct ComApartment(bool);

impl Drop for ComApartment {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

struct ShellCache {
    cache: ImmersiveSettingsCache,
    three: u32,
    _apartment: ComApartment,
}

impl ShellCache {
    fn connect() -> Result<Self> {
        let three = match crate::backend::osversion::windows_build() {
            22000 => 0x10,
            22621..=26300 => 0x11,
            build => bail!("Explorer swipe settings are unsupported on Windows build {build}"),
        };
        const SHELL: GUID = GUID::from_u128(0xC2F03A33_21F5_47FA_B4BB_156362A2F239);
        const SERVICE: GUID = GUID::from_u128(0x53660488_8855_460B_A9AB_5CFC6B5012CA);
        unsafe {
            let status = CoInitializeEx(None, COINIT_MULTITHREADED);
            if status != RPC_E_CHANGED_MODE {
                status.ok()?;
            }
            let apartment = ComApartment(status.is_ok());
            let shell: IServiceProvider = CoCreateInstance(&SHELL, None, CLSCTX_ALL)?;
            Ok(Self {
                cache: shell.QueryService(&SERVICE)?,
                three,
                _apartment: apartment,
            })
        }
    }

    fn get(&self, setting: u32) -> Result<u32> {
        let mut value = 0;
        unsafe { (self.cache.vtable().get_dword)(self.cache.as_raw(), setting, &mut value).ok()? };
        Ok(value)
    }

    fn refresh(&self) -> Result<()> {
        unsafe { (self.cache.vtable().on_setting_changed)(self.cache.as_raw(), self.three).ok()? };
        Ok(())
    }
}
