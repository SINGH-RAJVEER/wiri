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

const CUSTOM_SWIPE_MODE: u32 = 0xffff;
// Wiri never backs up 0, which already means native swipes are off.
const ABSENT: u32 = 0;

#[derive(Clone, Copy, Debug)]
pub(super) enum NativeSwipe {
    ThreeFingers,
    FourFingerUp,
    FourFingerDown,
}

impl NativeSwipe {
    pub(super) const ALL: [Self; 3] =
        [Self::ThreeFingers, Self::FourFingerUp, Self::FourFingerDown];

    fn is_off(self, key: &TouchpadKey) -> Result<bool> {
        let direction = match self {
            Self::ThreeFingers => return Setting::ThreeFingers.is_overridden(key),
            Self::FourFingerUp => Setting::FourFingerUp,
            Self::FourFingerDown => Setting::FourFingerDown,
        };
        Ok(match key.read(Setting::FourFingerMode.names().0)? {
            Some(0) => true,
            Some(CUSTOM_SWIPE_MODE) => direction.is_overridden(key)?,
            _ => false,
        })
    }
}

#[derive(Clone, Copy, Debug)]
enum Setting {
    ThreeFingers,
    FourFingerMode,
    FourFingerUp,
    FourFingerDown,
}

impl Setting {
    // Restore the preset before undoing the direction overrides.
    const FOUR_FINGER: [Self; 3] = [
        Self::FourFingerMode,
        Self::FourFingerUp,
        Self::FourFingerDown,
    ];

    fn names(self) -> (PCWSTR, PCWSTR) {
        match self {
            Self::ThreeFingers => (
                w!("ThreeFingerSlideEnabled"),
                w!("WiriOriginalThreeFingerSlideEnabled"),
            ),
            Self::FourFingerMode => (
                w!("FourFingerSlideEnabled"),
                w!("WiriOriginalFourFingerSlideEnabled"),
            ),
            Self::FourFingerUp => (w!("FourFingerUp"), w!("WiriOriginalFourFingerUp")),
            Self::FourFingerDown => (w!("FourFingerDown"), w!("WiriOriginalFourFingerDown")),
        }
    }

    fn cache_id(self) -> Result<u32> {
        let build = crate::backend::osversion::windows_build();
        match (build, self) {
            (22000, Self::ThreeFingers) => Ok(0x10),
            (22621..=26300, Self::ThreeFingers) => Ok(0x11),
            (22621..=26300, Self::FourFingerMode) => Ok(0x12),
            (22621..=26300, Self::FourFingerUp) => Ok(0x20),
            (22621..=26300, Self::FourFingerDown) => Ok(0x22),
            _ => bail!("Explorer's {self:?} setting is unsupported on Windows build {build}"),
        }
    }

    fn override_value(self) -> u32 {
        match self {
            Self::FourFingerMode => CUSTOM_SWIPE_MODE,
            _ => 0,
        }
    }

    fn is_overridden(self, key: &TouchpadKey) -> Result<bool> {
        Ok(key.read(self.names().0)? == Some(self.override_value()))
    }
}

pub(super) struct SwipeOverride {
    claimed: [bool; NativeSwipe::ALL.len()],
    _lock: SessionLock,
}

impl SwipeOverride {
    pub(super) fn claim() -> Result<Option<Self>> {
        let Some(lock) = SessionLock::acquire()? else {
            return Ok(None);
        };
        let Some(key) = TouchpadKey::open()? else {
            return Ok(None);
        };
        let mut owner = Self {
            claimed: [false; NativeSwipe::ALL.len()],
            _lock: lock,
        };
        match claim_three_fingers(&key) {
            Ok(claimed) => owner.claimed[NativeSwipe::ThreeFingers as usize] = claimed,
            Err(error) => {
                tracing::warn!("Could not override Windows three-finger swipes: {error:#}")
            }
        }
        match claim_four_fingers(&key) {
            Ok(claimed) => {
                owner.claimed[NativeSwipe::FourFingerUp as usize] = claimed;
                owner.claimed[NativeSwipe::FourFingerDown as usize] = claimed;
            }
            Err(error) => {
                tracing::warn!("Could not override Windows four-finger swipes: {error:#}")
            }
        }
        Ok(owner
            .claimed
            .iter()
            .any(|&claimed| claimed)
            .then_some(owner))
    }

    pub(super) fn claimed(&self, swipe: NativeSwipe) -> bool {
        self.claimed[swipe as usize]
    }

    pub(super) fn allows(&self, swipe: NativeSwipe) -> bool {
        self.claimed(swipe)
            && TouchpadKey::open()
                .ok()
                .flatten()
                .is_some_and(|key| swipe.is_off(&key).unwrap_or(false))
    }
}

impl Drop for SwipeOverride {
    fn drop(&mut self) {
        if let Err(error) = restore() {
            tracing::warn!("Could not restore Windows swipes: {error:#}");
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

fn claim_three_fingers(key: &TouchpadKey) -> Result<bool> {
    let setting = Setting::ThreeFingers;
    if !dry_run() {
        restore_settings(key, [setting])?;
    }
    if setting.is_overridden(key)? {
        return Ok(true);
    }
    if dry_run() {
        return Ok(false);
    }
    claim_setting(key, &ShellCache::connect()?, setting)?;
    Ok(true)
}

fn claim_four_fingers(key: &TouchpadKey) -> Result<bool> {
    if dry_run() {
        return Ok(
            NativeSwipe::FourFingerUp.is_off(key)? && NativeSwipe::FourFingerDown.is_off(key)?
        );
    }
    restore_settings(key, Setting::FOUR_FINGER)?;
    if key.read(Setting::FourFingerMode.names().0)? == Some(0) {
        return Ok(true);
    }
    // Presets can override the direction assignments. Stage both vertical
    // assignments before switching Explorer to its per-direction custom mode.
    let cache = ShellCache::connect()?;
    let result = (|| {
        for setting in [
            Setting::FourFingerUp,
            Setting::FourFingerDown,
            Setting::FourFingerMode,
        ] {
            claim_setting(key, &cache, setting)?;
        }
        Ok(true)
    })();
    if result.is_err() {
        restore_settings(key, Setting::FOUR_FINGER).context("undoing the four-finger override")?;
    }
    result
}

fn claim_setting(key: &TouchpadKey, cache: &ShellCache, setting: Setting) -> Result<()> {
    let (name, backup) = setting.names();
    let original = key.read(name)?;
    let id = setting.cache_id()?;
    let current = cache.get(id)?;
    ensure!(
        original.is_none_or(|value| value == current),
        "Explorer's {setting:?} differs from the registry"
    );
    let value = setting.override_value();
    if original == Some(value) {
        return Ok(());
    }
    // Save the original before changing the live setting, for crash recovery.
    key.write(backup, original.unwrap_or(ABSENT))?;
    let result = key.write(name, value).and_then(|()| {
        cache.refresh(id)?;
        ensure!(
            cache.get(id)? == value,
            "Explorer kept its {setting:?} setting"
        );
        Ok(())
    });
    if result.is_err() {
        restore_registry(key, setting, original.unwrap_or(ABSENT))?;
        cache.refresh(id)?;
        key.remove(backup)?;
    }
    result
}

fn restore() -> Result<()> {
    if dry_run() {
        return Ok(());
    }
    let Some(key) = TouchpadKey::open()? else {
        return Ok(());
    };
    restore_settings(
        &key,
        [Setting::ThreeFingers]
            .into_iter()
            .chain(Setting::FOUR_FINGER),
    )
}

fn restore_settings(key: &TouchpadKey, settings: impl IntoIterator<Item = Setting>) -> Result<()> {
    let mut result = Ok(());
    for setting in settings {
        let restored =
            restore_setting(key, setting).with_context(|| format!("restoring {setting:?}"));
        result = result.and(restored);
    }
    result
}

fn restore_setting(key: &TouchpadKey, setting: Setting) -> Result<()> {
    let (_, backup) = setting.names();
    if let Some(original) = key.read(backup)? {
        // Restore the registry even if Explorer is temporarily unavailable.
        restore_registry(key, setting, original)?;
        ShellCache::connect()?.refresh(setting.cache_id()?)?;
        key.remove(backup)?;
    }
    Ok(())
}

fn restore_registry(key: &TouchpadKey, setting: Setting, original: u32) -> Result<()> {
    // A user who chose a different gesture in Settings during the session wins.
    if setting.is_overridden(key)? {
        let (name, _) = setting.names();
        if original == ABSENT {
            key.remove(name)?;
        } else {
            key.write(name, original)?;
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
    _apartment: ComApartment,
}

impl ShellCache {
    fn connect() -> Result<Self> {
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
                _apartment: apartment,
            })
        }
    }

    fn get(&self, setting: u32) -> Result<u32> {
        let mut value = 0;
        unsafe { (self.cache.vtable().get_dword)(self.cache.as_raw(), setting, &mut value).ok()? };
        Ok(value)
    }

    fn refresh(&self, id: u32) -> Result<()> {
        unsafe { (self.cache.vtable().on_setting_changed)(self.cache.as_raw(), id).ok()? };
        Ok(())
    }
}
