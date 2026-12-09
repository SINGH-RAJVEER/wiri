//! Notifications: every toast in the Windows notification centre, so the bar
//! can draw its own pop-ups, and dismissing them.
//!
//! OS API: `Windows.UI.Notifications.Management.UserNotificationListener`
//! (works from an unpackaged process: `Current`, `RequestAccessAsync`,
//! `GetNotificationsAsync`, `RemoveNotification`, `ClearNotifications`). Text
//! comes from the toast's `ToastGeneric` binding; the app's name and logo from
//! `AppInfo.DisplayInfo` (`GetLogo` → `OpenReadAsync` → `DataReader`), else,
//! for an unpackaged app, the PNG its AppUserModelID registration names
//! (`HKCU|HKLM\Software\Classes\AppUserModelId\<AUMID>\IconUri`).
//!
//! Wakes: the listener's `NotificationChanged` when it can be subscribed. It
//! needs package identity, so for an unpackaged process it fails (`Element not
//! found`, `0x80070490`), and the provider falls back to a watcher thread of
//! its own that waits on two kernel notifications:
//!
//! - `RegNotifyChangeKeyValue` on
//!   `HKCU\Software\Microsoft\Windows\CurrentVersion\Notifications\Settings`
//!   (subtree, value writes): Windows stamps the sending app's
//!   `LastNotificationAddedTime` there for every toast, so this is the
//!   arrival signal.
//! - An overlapped `ReadDirectoryChangesW` of
//!   `%LOCALAPPDATA%\Microsoft\Windows\Notifications\`, for writes to
//!   `wpndatabase.db` / `wpndatabase.db-wal` (the `-shm` file is ignored):
//!   the removal signal (a toast dismissed in Windows' notification centre,
//!   or retracted by its app), which touches no registry value. Best effort:
//!   SQLite's writes do not always produce a change notification (measured:
//!   an app's `ToastNotificationHistory.Clear` produced none for 15 s), so
//!   such a removal shows at the next wake (a toast, a command).
//!
//! Listing is not free: every `GetNotificationsAsync` makes the notification
//! service write its database several times per toast (about 64 writes for
//! 10 toasts, over 0.6–8 s). Followed naively, those writes would wake the
//! provider to list again, forever. So database writes seen while a listing
//! (or a dismiss) is running, and for 300 ms after it, are ignored. A toast
//! that arrives in that window is still seen through the registry; only a
//! removal by someone else in that window waits for the next wake.
//!
//! Every wake starts a 150 ms one-shot debounce timer (a toast is several
//! writes), then the list is re-read once and published (publishing dedupes).
//!
//! Icons: loading a logo is a few cross-process calls, so it is done once per
//! app and kept for the provider's life (`None` included, so a failing app is
//! not retried on every refresh).
//!
//! Idle cost: none. The worker and the watcher thread sleep in kernel waits
//! until a toast arrives or goes, or a command arrives.

use std::collections::HashMap;
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context as _};
use windows::core::{HSTRING, PCWSTR};
use windows::ApplicationModel::AppInfo;
use windows::Foundation::{Size, TypedEventHandler};
use windows::Storage::Streams::{DataReader, RandomAccessStreamReference};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_SUCCESS, E_ACCESSDENIED, HANDLE, WAIT_OBJECT_0,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadDirectoryChangesW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED,
    FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
    FILE_NOTIFY_CHANGE_SIZE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegGetValueW, RegNotifyChangeKeyValue, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER,
    HKEY_LOCAL_MACHINE, KEY_NOTIFY, REG_NOTIFY_CHANGE_LAST_SET, RRF_RT_REG_EXPAND_SZ,
    RRF_RT_REG_SZ,
};
use windows::Win32::System::Threading::{
    CreateEventW, ResetEvent, SetEvent, WaitForMultipleObjects, INFINITE,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::UI::Notifications::Management::{
    UserNotificationListener, UserNotificationListenerAccessStatus as WinAccess,
};
use windows::UI::Notifications::{
    KnownNotificationBindings, Notification as WinNotification, NotificationBinding,
    NotificationKinds, UserNotification,
};

use super::{Context, Service, Waker};

/// The notification list may have changed: (re)start the debounce timer.
const TAG_EVENT: usize = 1;
/// The debounce timer fired: re-read and publish.
const TAG_REFRESH: usize = 2;
/// A toast is several database and registry writes; one listing after they
/// settle.
const DEBOUNCE: Duration = Duration::from_millis(150);
/// How long after a listing or dismiss its own database writes may still
/// arrive. Measured: they all land before `GetNotificationsAsync` returns,
/// and the watcher sees each within a few ms.
const OWN_WRITES_TAIL: Duration = Duration::from_millis(300);
/// The logo size asked for. Windows picks the nearest asset it has.
const ICON_SIZE: f32 = 48.0;
/// Logos bigger than this are not kept (a misbehaving app; the bar draws a
/// small square).
const MAX_ICON_BYTES: u64 = 1 << 20;
/// Per-app notification settings; Windows writes `LastNotificationAddedTime`
/// under the sending app's subkey for every toast.
const SETTINGS_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Notifications\Settings";

/// The notifications provider. Start it with `Provider::<Notifications>::start()`.
pub struct Notifications {
    listener: UserNotificationListener,
    /// The `NotificationChanged` token, when subscribing worked.
    changed: Option<i64>,
    /// The fallback watcher, when `NotificationChanged` could not be used.
    watcher: Option<Watcher>,
    /// Tells the watcher which database writes are our own.
    own_writes: Arc<OwnWrites>,
    /// `app_id` → logo bytes, for the provider's life.
    icons: HashMap<String, Option<Arc<[u8]>>>,
}

/// What the notification pop-ups show.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct NotificationsState {
    /// Whether this process may read notifications.
    pub access: Access,
    /// Every toast in Windows' list, newest first. Empty unless `access` is
    /// [`Access::Allowed`].
    pub items: Vec<Notification>,
}

/// Whether the user lets apps read their notifications (Settings › Privacy &
/// security › Notifications).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Access {
    /// Not asked yet, or Windows gave no answer.
    #[default]
    Unknown,
    /// Notifications can be read.
    Allowed,
    /// The user turned notification access off; there are no items.
    Denied,
}

/// One toast in the notification centre.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Notification {
    /// `UserNotification.Id`: what [`NotificationsCommand::Dismiss`] takes.
    pub id: u32,
    /// The app's AppUserModelID (`AppInfo.AppUserModelId`, else `AppInfo.Id`).
    /// Also the key of the app's banner setting (`crate::banners`).
    pub app_id: String,
    /// The app's display name, else `app_id`.
    pub app_name: String,
    /// The first text element of the toast.
    pub title: String,
    /// The other text elements, one per line.
    pub body: String,
    /// When Windows received the toast, in milliseconds since the Unix epoch.
    pub arrived_unix_ms: i64,
    /// The app's logo as encoded image bytes (PNG), about 48×48; `None` when
    /// the app has none Windows can hand out.
    pub icon: Option<Arc<[u8]>>,
}

/// What the UI can ask for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationsCommand {
    /// Remove one toast from the notification centre
    /// (`UserNotificationListener.RemoveNotification`).
    Dismiss(u32),
    /// Remove every toast (`UserNotificationListener.ClearNotifications`).
    DismissAll,
}

impl Service for Notifications {
    type State = NotificationsState;
    type Command = NotificationsCommand;
    const NAME: &'static str = "notifications";

    fn start(cx: &Context<NotificationsState>) -> anyhow::Result<Self> {
        let listener =
            UserNotificationListener::Current().context("UserNotificationListener::Current")?;
        let access = request_access(&listener);
        tracing::debug!(?access, "notifications: access");

        let waker = cx.waker();
        let mut this = Self {
            listener,
            changed: None,
            watcher: None,
            own_writes: Arc::new(OwnWrites::new()),
            icons: HashMap::new(),
        };
        let handler = TypedEventHandler::new(move |_, _| {
            waker.wake(TAG_EVENT);
            Ok(())
        });
        match this.listener.NotificationChanged(&handler) {
            Ok(token) => {
                tracing::debug!("notifications: following NotificationChanged");
                this.changed = Some(token);
            }
            Err(e) => {
                // Expected without package identity.
                tracing::debug!(
                    "notifications: NotificationChanged unavailable ({:#010x}: {}); \
                     watching the registry and the notification database",
                    e.code().0 as u32,
                    e.message()
                );
                this.watcher = Some(
                    Watcher::spawn(database_dir()?, waker, this.own_writes.clone())
                        .context("watching for notification changes")?,
                );
            }
        }
        this.refresh(cx);
        Ok(this)
    }

    fn wake(&mut self, tag: usize, cx: &Context<NotificationsState>) {
        match tag {
            TAG_EVENT => cx.set_timer(TAG_REFRESH, DEBOUNCE, false),
            _ => self.refresh(cx),
        }
    }

    fn command(&mut self, command: NotificationsCommand, cx: &Context<NotificationsState>) {
        let result = {
            let _own = self.own_writes.hold();
            match command {
                NotificationsCommand::Dismiss(id) => self.listener.RemoveNotification(id),
                NotificationsCommand::DismissAll => self.listener.ClearNotifications(),
            }
        };
        match result {
            Ok(()) => tracing::debug!(?command, "notifications: dismissed"),
            Err(e) => tracing::warn!(?command, "notifications: dismiss failed: {e}"),
        }
        // Re-read now so the pop-up goes at once.
        cx.cancel_timer(TAG_REFRESH);
        self.refresh(cx);
    }
}

impl Notifications {
    /// Re-read the list and publish.
    fn refresh(&mut self, cx: &Context<NotificationsState>) {
        let access = self
            .listener
            .GetAccessStatus()
            .map(access_from)
            .unwrap_or(Access::Unknown);
        if access == Access::Denied {
            cx.publish(NotificationsState {
                access,
                items: Vec::new(),
            });
            return;
        }
        let started = Instant::now();
        let own_writes = self.own_writes.clone();
        let own = own_writes.hold();
        let list = match self
            .listener
            .GetNotificationsAsync(NotificationKinds::Toast)
            .and_then(|op| op.get())
        {
            Ok(list) => list,
            Err(e) => {
                tracing::warn!("notifications: listing failed: {e}");
                // Access revoked between the two calls.
                if e.code() == E_ACCESSDENIED {
                    cx.publish(NotificationsState {
                        access: Access::Denied,
                        items: Vec::new(),
                    });
                }
                return;
            }
        };
        let mut items = Vec::new();
        for n in &list {
            match self.read(&n) {
                Ok(item) => items.push(item),
                // A toast removed between the listing and the read.
                Err(e) => tracing::debug!("notifications: reading a toast failed: {e:#}"),
            }
        }
        drop(own);
        tracing::debug!(
            items = items.len(),
            took = ?started.elapsed(),
            "notifications: listed"
        );
        sort_newest_first(&mut items);
        cx.publish(NotificationsState {
            // Listing worked, so access is granted whatever the status said.
            access: Access::Allowed,
            items,
        });
    }

    fn read(&mut self, n: &UserNotification) -> anyhow::Result<Notification> {
        let id = n.Id()?;
        let app = n.AppInfo().ok();
        let aumid = app
            .as_ref()
            .and_then(|a| a.AppUserModelId().ok())
            .map(|s| s.to_string())
            .unwrap_or_default();
        let info_id = app
            .as_ref()
            .and_then(|a| a.Id().ok())
            .map(|s| s.to_string())
            .unwrap_or_default();
        let app_id = pick_app_id(&aumid, &info_id);
        let display = app
            .as_ref()
            .and_then(|a| a.DisplayInfo().ok())
            .and_then(|d| d.DisplayName().ok())
            .map(|s| s.to_string())
            .unwrap_or_default();
        let texts = n
            .Notification()
            .map(|t| toast_texts(&t))
            .unwrap_or_default();
        let (title, body) = split_texts(texts);
        let arrived_unix_ms = n
            .CreationTime()
            .map(|t| unix_ms_from_ticks(t.UniversalTime))
            .unwrap_or(0);
        let icon = match self.icons.get(&app_id) {
            Some(icon) => icon.clone(),
            None => {
                let icon = app_icon(app.as_ref(), &app_id);
                self.icons.insert(app_id.clone(), icon.clone());
                icon
            }
        };
        Ok(Notification {
            id,
            app_name: app_name(&display, &app_id),
            app_id,
            title,
            body,
            arrived_unix_ms,
            icon,
        })
    }
}

impl Drop for Notifications {
    fn drop(&mut self) {
        if let Some(token) = self.changed.take() {
            let _ = self.listener.RemoveNotificationChanged(token);
        }
        if let Some(watcher) = self.watcher.take() {
            watcher.stop();
        }
    }
}

/// Ask for notification access (no prompt for an unpackaged process; Windows
/// answers from the privacy setting). If asking fails, the current status.
fn request_access(listener: &UserNotificationListener) -> Access {
    match listener.RequestAccessAsync().and_then(|op| op.get()) {
        Ok(status) => access_from(status),
        Err(e) => {
            tracing::debug!("notifications: RequestAccessAsync: {e}");
            listener
                .GetAccessStatus()
                .map(access_from)
                .unwrap_or(Access::Unknown)
        }
    }
}

fn access_from(status: WinAccess) -> Access {
    match status {
        WinAccess::Allowed => Access::Allowed,
        WinAccess::Denied => Access::Denied,
        _ => Access::Unknown,
    }
}

/// The text elements of the toast's `ToastGeneric` binding, else of its first
/// binding (a legacy `ToastText02`-style template).
fn toast_texts(toast: &WinNotification) -> Vec<String> {
    let Ok(visual) = toast.Visual() else {
        return Vec::new();
    };
    let binding: Option<NotificationBinding> = KnownNotificationBindings::ToastGeneric()
        .and_then(|name| visual.GetBinding(&name))
        .ok()
        .or_else(|| visual.Bindings().ok().and_then(|b| b.GetAt(0).ok()));
    let Some(elements) = binding.and_then(|b| b.GetTextElements().ok()) else {
        return Vec::new();
    };
    elements
        .into_iter()
        .filter_map(|t| t.Text().ok())
        .map(|t| t.to_string())
        .collect()
}

/// The app's logo: its package's, else its registration's. Fails soft.
fn app_icon(app: Option<&AppInfo>, app_id: &str) -> Option<Arc<[u8]>> {
    let packaged = match app.map(load_logo) {
        Some(Ok(bytes)) => return Some(bytes),
        Some(Err(e)) => e,
        None => anyhow!("no AppInfo"),
    };
    match registered_icon(app_id) {
        Ok(bytes) => Some(bytes),
        Err(e) => {
            tracing::debug!(app_id, "notifications: no logo: {packaged:#}; {e:#}");
            None
        }
    }
}

/// `AppInfo.DisplayInfo.GetLogo` (packaged apps; null for most others).
fn load_logo(app: &AppInfo) -> anyhow::Result<Arc<[u8]>> {
    let reference: RandomAccessStreamReference = app.DisplayInfo()?.GetLogo(Size {
        Width: ICON_SIZE,
        Height: ICON_SIZE,
    })?;
    let stream = reference.OpenReadAsync()?.get()?;
    let kind = stream
        .ContentType()
        .map(|s| s.to_string())
        .unwrap_or_default();
    if !kind.is_empty() && !kind.starts_with("image/") {
        return Err(anyhow!("the logo is {kind}, not an image"));
    }
    let len = stream.Size()?;
    if len == 0 || len > MAX_ICON_BYTES {
        return Err(anyhow!("the logo is {len} bytes"));
    }
    let reader = DataReader::CreateDataReader(&stream)?;
    let got = reader.LoadAsync(len as u32)?.get()?;
    let mut bytes = vec![0u8; got as usize];
    reader.ReadBytes(&mut bytes)?;
    let _ = stream.Close();
    Ok(bytes.into())
}

/// The PNG an unpackaged app's AppUserModelID registration names
/// (`Software\Classes\AppUserModelId\<AUMID>\IconUri`, current user first).
fn registered_icon(app_id: &str) -> anyhow::Result<Arc<[u8]>> {
    if app_id.is_empty() || app_id.contains('\\') {
        return Err(anyhow!("no registration key for {app_id:?}"));
    }
    let key = format!(r"Software\Classes\AppUserModelId\{app_id}");
    let uri = [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE]
        .into_iter()
        .find_map(|root| reg_string(root, &key, "IconUri"))
        .context("no IconUri registered")?;
    let path = icon_path(&uri).with_context(|| format!("IconUri {uri:?} is not a PNG file"))?;
    let len = std::fs::metadata(&path)?.len();
    if len > MAX_ICON_BYTES {
        return Err(anyhow!("{} is {len} bytes", path.display()));
    }
    let bytes = std::fs::read(&path)?;
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err(anyhow!("{} is not a PNG", path.display()));
    }
    Ok(bytes.into())
}

/// A REG_SZ / REG_EXPAND_SZ value (expanded), if present.
fn reg_string(root: HKEY, key: &str, value: &str) -> Option<String> {
    let key = HSTRING::from(key);
    let value = HSTRING::from(value);
    let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ;
    let mut size = 0u32;
    // SAFETY: a size query, then a read into a buffer of that size.
    let e = unsafe { RegGetValueW(root, &key, &value, flags, None, None, Some(&mut size)) };
    if e != ERROR_SUCCESS || size == 0 {
        return None;
    }
    let mut buf = vec![0u16; (size as usize).div_ceil(2)];
    let e = unsafe {
        RegGetValueW(
            root,
            &key,
            &value,
            flags,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if e != ERROR_SUCCESS {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

/// `%LOCALAPPDATA%\Microsoft\Windows\Notifications`.
fn database_dir() -> anyhow::Result<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is not set")?;
    Ok(PathBuf::from(base)
        .join("Microsoft")
        .join("Windows")
        .join("Notifications"))
}

// ---------------------------------------------------------------------------
// The fallback watcher.

/// When the database writes the watcher sees are our own: from the start of a
/// listing or dismiss until [`OWN_WRITES_TAIL`] after it ends.
struct OwnWrites {
    base: Instant,
    /// Milliseconds since `base` until which writes are ours; `u64::MAX`
    /// while a call is running.
    until_ms: AtomicU64,
}

impl OwnWrites {
    fn new() -> Self {
        Self {
            base: Instant::now(),
            until_ms: AtomicU64::new(0),
        }
    }

    fn now_ms(&self) -> u64 {
        self.base.elapsed().as_millis() as u64
    }

    /// Mark writes as ours until the returned guard drops, plus the tail.
    fn hold(&self) -> OwnWritesHold<'_> {
        self.until_ms.store(u64::MAX, Ordering::Release);
        OwnWritesHold(self)
    }

    fn are_ours_now(&self) -> bool {
        self.now_ms() < self.until_ms.load(Ordering::Acquire)
    }
}

struct OwnWritesHold<'a>(&'a OwnWrites);

impl Drop for OwnWritesHold<'_> {
    fn drop(&mut self) {
        let until = self.0.now_ms() + OWN_WRITES_TAIL.as_millis() as u64;
        self.0.until_ms.store(until, Ordering::Release);
    }
}

/// A thread waiting on the registry and the notification database.
struct Watcher {
    /// The stop event, as an integer so `Watcher` is `Send`.
    stop: isize,
    thread: JoinHandle<()>,
}

impl Watcher {
    fn spawn(dir: PathBuf, waker: Waker, own: Arc<OwnWrites>) -> anyhow::Result<Self> {
        // SAFETY: plain event creation; closed in `stop`.
        let stop =
            unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.context("CreateEventW")?;
        let stop_raw = stop.0 as isize;
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
        let thread = std::thread::Builder::new()
            .name("provider-notifications-watch".into())
            .spawn(move || {
                let stop = HANDLE(stop_raw as *mut c_void);
                match WatchHandles::open(&dir) {
                    Ok(handles) => {
                        watch(&handles, stop, waker, &own, ready_tx);
                        handles.close();
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(format!("{e:#}")));
                    }
                }
            })
            .context("spawning the watcher thread")?;
        let started = ready_rx
            .recv()
            .unwrap_or_else(|_| Err("the watcher thread exited".into()));
        let watcher = Self {
            stop: stop_raw,
            thread,
        };
        match started {
            Ok(()) => Ok(watcher),
            Err(e) => {
                watcher.stop();
                Err(anyhow!(e))
            }
        }
    }

    fn stop(self) {
        let stop = HANDLE(self.stop as *mut c_void);
        // SAFETY: the event lives until it is closed below, after the join.
        unsafe {
            let _ = SetEvent(stop);
        }
        if self.thread.join().is_err() {
            tracing::error!("notifications: the watcher thread panicked");
        }
        unsafe {
            let _ = CloseHandle(stop);
        }
    }
}

/// The watcher thread's kernel objects.
struct WatchHandles {
    dir: HANDLE,
    dir_event: HANDLE,
    /// The `Settings` key and its event; `None` if the key can't be opened
    /// (then only the database is watched).
    settings: Option<(HKEY, HANDLE)>,
}

impl WatchHandles {
    fn open(dir: &std::path::Path) -> anyhow::Result<Self> {
        // SAFETY: plain Win32 calls; every handle is closed in `close`.
        let dir_handle = unsafe {
            CreateFileW(
                &HSTRING::from(dir.as_os_str()),
                FILE_LIST_DIRECTORY.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                None,
            )
        }
        .with_context(|| format!("opening {}", dir.display()))?;
        let dir_event = match unsafe { CreateEventW(None, true, false, PCWSTR::null()) } {
            Ok(h) => h,
            Err(e) => {
                unsafe {
                    let _ = CloseHandle(dir_handle);
                }
                return Err(anyhow!("CreateEventW: {e}"));
            }
        };
        let settings = open_settings_key().map_err(|e| {
            tracing::warn!(
                "notifications: not watching the registry (arrivals are seen late): {e:#}"
            );
        });
        Ok(Self {
            dir: dir_handle,
            dir_event,
            settings: settings.ok(),
        })
    }

    fn close(self) {
        unsafe {
            let _ = CloseHandle(self.dir_event);
            let _ = CloseHandle(self.dir);
            if let Some((key, event)) = self.settings {
                let _ = RegCloseKey(key);
                let _ = CloseHandle(event);
            }
        }
    }
}

fn open_settings_key() -> anyhow::Result<(HKEY, HANDLE)> {
    let mut key = HKEY::default();
    let e = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            &HSTRING::from(SETTINGS_KEY),
            None,
            KEY_NOTIFY,
            &mut key,
        )
    };
    if e != ERROR_SUCCESS {
        return Err(anyhow!("opening {SETTINGS_KEY}: {e:?}"));
    }
    match unsafe { CreateEventW(None, true, false, PCWSTR::null()) } {
        Ok(event) => Ok((key, event)),
        Err(e) => {
            unsafe {
                let _ = RegCloseKey(key);
            }
            Err(anyhow!("CreateEventW: {e}"))
        }
    }
}

/// Arm the registry notification (it fires once per arming).
fn arm_settings(key: HKEY, event: HANDLE) -> bool {
    unsafe {
        let _ = ResetEvent(event);
        RegNotifyChangeKeyValue(key, true, REG_NOTIFY_CHANGE_LAST_SET, Some(event), true)
            == ERROR_SUCCESS
    }
}

/// The watcher thread: wait for a registry change, a database write or
/// `stop`, and wake the worker for the ones that are not our own.
fn watch(
    h: &WatchHandles,
    stop: HANDLE,
    waker: Waker,
    own: &OwnWrites,
    ready: mpsc::Sender<Result<(), String>>,
) {
    let mut ready = Some(ready);
    let mut settings = h.settings;
    if let Some((key, event)) = settings {
        if !arm_settings(key, event) {
            tracing::warn!(
                "notifications: RegNotifyChangeKeyValue failed; not watching the registry"
            );
            settings = None;
        }
    }
    // DWORD-aligned, as ReadDirectoryChangesW requires.
    let mut buf = vec![0u32; 4096];
    let filter =
        FILE_NOTIFY_CHANGE_LAST_WRITE | FILE_NOTIFY_CHANGE_SIZE | FILE_NOTIFY_CHANGE_FILE_NAME;
    let mut ov = OVERLAPPED {
        hEvent: h.dir_event,
        ..Default::default()
    };
    let mut dir_armed = false;
    loop {
        if !dir_armed {
            ov = OVERLAPPED {
                hEvent: h.dir_event,
                ..Default::default()
            };
            // SAFETY: `buf` and `ov` outlive the read: it completes or is
            // cancelled and waited for before they go away.
            let armed = unsafe {
                let _ = ResetEvent(h.dir_event);
                ReadDirectoryChangesW(
                    h.dir,
                    buf.as_mut_ptr().cast(),
                    (buf.len() * 4) as u32,
                    false,
                    filter,
                    None,
                    Some(&mut ov),
                    None,
                )
            };
            if let Err(e) = armed {
                match ready.take() {
                    Some(r) => {
                        let _ = r.send(Err(format!("ReadDirectoryChangesW: {e}")));
                    }
                    None => tracing::warn!("notifications: the database watch stopped: {e}"),
                }
                return;
            }
            dir_armed = true;
        }
        if let Some(r) = ready.take() {
            let _ = r.send(Ok(()));
        }

        let mut handles = vec![stop, h.dir_event];
        if let Some((_, event)) = settings {
            handles.push(event);
        }
        let woke = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
        match woke.0.wrapping_sub(WAIT_OBJECT_0.0) {
            1 => {
                dir_armed = false;
                let mut bytes = 0u32;
                if unsafe { GetOverlappedResult(h.dir, &ov, &mut bytes, false) }.is_err() {
                    continue;
                }
                // SAFETY: the kernel wrote `bytes` bytes of
                // FILE_NOTIFY_INFORMATION records into `buf`.
                let data = unsafe {
                    std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), bytes as usize)
                };
                // Zero bytes: the buffer overflowed and the names are lost.
                let names = changed_names(data);
                if bytes != 0 && !names.iter().any(|n| is_database_file(n)) {
                    continue;
                }
                if own.are_ours_now() {
                    tracing::trace!(?names, "notifications: own database write");
                    continue;
                }
                tracing::debug!(?names, "notifications: database changed");
                waker.wake(TAG_EVENT);
            }
            2 => {
                tracing::debug!("notifications: notification settings changed");
                waker.wake(TAG_EVENT);
                if let Some((key, event)) = settings {
                    if !arm_settings(key, event) {
                        tracing::warn!("notifications: re-arming the registry watch failed");
                        settings = None;
                    }
                }
            }
            // Stop, or a failed wait.
            _ => break,
        }
    }
    if dir_armed {
        // Let the cancelled read finish before `buf` and `ov` go away.
        let mut bytes = 0u32;
        unsafe {
            let _ = CancelIoEx(h.dir, Some(&ov));
            let _ = GetOverlappedResult(h.dir, &ov, &mut bytes, true);
        }
    }
}

// ---------------------------------------------------------------------------
// Pure logic.

/// The file names in a `ReadDirectoryChangesW` buffer (a chain of
/// `FILE_NOTIFY_INFORMATION`: `NextEntryOffset`, `Action`, `FileNameLength`
/// in bytes, then the UTF-16 name).
fn changed_names(data: &[u8]) -> Vec<String> {
    let u32_at = |at: usize| -> Option<u32> {
        data.get(at..at + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    let mut names = Vec::new();
    let mut at = 0usize;
    while let (Some(next), Some(len)) = (u32_at(at), u32_at(at + 8)) {
        let start = at + 12;
        let Some(raw) = data.get(start..start + len as usize) else {
            break;
        };
        let wide: Vec<u16> = raw
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        names.push(String::from_utf16_lossy(&wide));
        if next == 0 {
            break;
        }
        at += next as usize;
    }
    names
}

/// Whether a change to `name` can mean the toast list changed: the database
/// or its write-ahead log, not the shared-memory index SQLite also touches on
/// reads.
fn is_database_file(name: &str) -> bool {
    name.eq_ignore_ascii_case("wpndatabase.db") || name.eq_ignore_ascii_case("wpndatabase.db-wal")
}

/// The AppUserModelID when Windows has one, else `AppInfo.Id`.
fn pick_app_id(aumid: &str, id: &str) -> String {
    let aumid = aumid.trim();
    if aumid.is_empty() {
        id.trim().to_string()
    } else {
        aumid.to_string()
    }
}

fn app_name(display: &str, app_id: &str) -> String {
    let display = display.trim();
    if display.is_empty() {
        app_id.to_string()
    } else {
        display.to_string()
    }
}

/// Title = the first non-empty text element; body = the others, one per line.
fn split_texts(texts: Vec<String>) -> (String, String) {
    let mut texts = texts
        .into_iter()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    let title = texts.next().unwrap_or_default();
    let body = texts.collect::<Vec<_>>().join("\n");
    (title, body)
}

/// The file an `IconUri` names, if it is a local PNG: a plain path or a
/// `file:///` URI (`ms-appx:` and web URIs are not files of ours to read).
fn icon_path(uri: &str) -> Option<PathBuf> {
    let uri = uri.trim().trim_matches('"');
    let path = match uri.get(..8) {
        Some(scheme) if scheme.eq_ignore_ascii_case("file:///") => uri[8..].replace("%20", " "),
        // Another scheme (`ms-appx:`, `https:`); a drive letter is one character.
        _ if uri
            .split_once(':')
            .is_some_and(|(scheme, _)| scheme.len() > 1) =>
        {
            return None
        }
        _ => uri.to_string(),
    };
    let is_png = path
        .rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("png"));
    (is_png && !path.is_empty()).then(|| PathBuf::from(path))
}

/// `DateTime.UniversalTime` (100 ns ticks since 1601-01-01 UTC) → Unix ms.
fn unix_ms_from_ticks(ticks: i64) -> i64 {
    const TICKS_TO_UNIX_EPOCH: i64 = 116_444_736_000_000_000;
    (ticks - TICKS_TO_UNIX_EPOCH).div_euclid(10_000)
}

/// Newest first; ids (which Windows hands out in order) break ties.
fn sort_newest_first(items: &mut [Notification]) {
    items.sort_by(|a, b| {
        b.arrived_unix_ms
            .cmp(&a.arrived_unix_ms)
            .then(b.id.cmp(&a.id))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(next: u32, action: u32, name: &str) -> Vec<u8> {
        let wide: Vec<u16> = name.encode_utf16().collect();
        let mut out = Vec::new();
        out.extend(next.to_le_bytes());
        out.extend(action.to_le_bytes());
        out.extend(((wide.len() * 2) as u32).to_le_bytes());
        for w in wide {
            out.extend(w.to_le_bytes());
        }
        out
    }

    #[test]
    fn parses_change_records() {
        let mut first = record(0, 3, "wpndatabase.db-shm");
        // Records are DWORD-aligned: pad, then point at the next one.
        while !first.len().is_multiple_of(4) {
            first.push(0);
        }
        let next = first.len() as u32;
        first[0..4].copy_from_slice(&next.to_le_bytes());
        let mut data = first;
        data.extend(record(0, 3, "wpndatabase.db-wal"));
        assert_eq!(
            changed_names(&data),
            vec!["wpndatabase.db-shm", "wpndatabase.db-wal"]
        );
        assert!(changed_names(&[]).is_empty());
        // A truncated record is ignored, not read past.
        let mut cut = record(0, 3, "wpndatabase.db");
        cut.truncate(16);
        assert!(changed_names(&cut).is_empty());
    }

    #[test]
    fn only_the_database_and_its_log_matter() {
        assert!(is_database_file("wpndatabase.db"));
        assert!(is_database_file("WPNDATABASE.DB-WAL"));
        assert!(!is_database_file("wpndatabase.db-shm"));
        assert!(!is_database_file("WPNPRMRY.tmp"));
        assert!(!is_database_file("wpnidm"));
    }

    #[test]
    fn app_id_prefers_the_aumid() {
        assert_eq!(pick_app_id("Contoso.App", "App"), "Contoso.App");
        assert_eq!(pick_app_id("  ", "App"), "App");
        assert_eq!(pick_app_id("", ""), "");
        assert_eq!(
            app_name(" Discord ", "com.squirrel.Discord.Discord"),
            "Discord"
        );
        assert_eq!(app_name("", "Helium"), "Helium");
    }

    #[test]
    fn title_then_body_lines() {
        let s = |v: &[&str]| v.iter().map(|t| t.to_string()).collect::<Vec<_>>();
        assert_eq!(
            split_texts(s(&["Alice", "Hi", "there "])),
            ("Alice".into(), "Hi\nthere".into())
        );
        assert_eq!(split_texts(s(&["Only"])), ("Only".into(), String::new()));
        assert_eq!(
            split_texts(s(&["", " Title", "", "Body"])),
            ("Title".into(), "Body".into())
        );
        assert_eq!(split_texts(Vec::new()), (String::new(), String::new()));
    }

    #[test]
    fn icon_paths_from_icon_uris() {
        let p = |s: &str| icon_path(s).map(|p| p.display().to_string());
        assert_eq!(
            p(r"C:\Windows\System32\@WLOGO_96x96.png").as_deref(),
            Some(r"C:\Windows\System32\@WLOGO_96x96.png")
        );
        assert_eq!(
            p("file:///C:/Program%20Files/App/logo.PNG").as_deref(),
            Some("C:/Program Files/App/logo.PNG")
        );
        assert_eq!(p(r#""C:\a\b.png""#).as_deref(), Some(r"C:\a\b.png"));
        assert_eq!(p("C:/a/b.png").as_deref(), Some("C:/a/b.png"));
        assert_eq!(p(r"C:\a\b.ico"), None);
        assert_eq!(p("ms-appx:///Assets/logo.png"), None);
        assert_eq!(p("https://example.com/logo.png"), None);
        assert_eq!(p(""), None);
    }

    #[test]
    fn own_writes_window() {
        let own = OwnWrites::new();
        assert!(!own.are_ours_now());
        {
            let _hold = own.hold();
            assert!(own.are_ours_now());
        }
        // The tail after the call.
        assert!(own.are_ours_now());
        own.until_ms.store(0, Ordering::Release);
        assert!(!own.are_ours_now());
    }

    #[test]
    fn ticks_to_unix_ms() {
        assert_eq!(unix_ms_from_ticks(116_444_736_000_000_000), 0);
        // 2026-12-09T00:00:00Z.
        assert_eq!(
            unix_ms_from_ticks(116_444_736_000_000_000 + 1_796_774_400_000 * 10_000),
            1_796_774_400_000
        );
        // Before the epoch rounds down.
        assert_eq!(unix_ms_from_ticks(116_444_736_000_000_000 - 1), -1);
    }

    #[test]
    fn newest_first() {
        let n = |id, t| Notification {
            id,
            arrived_unix_ms: t,
            ..Default::default()
        };
        let mut v = vec![n(1, 100), n(3, 300), n(2, 300), n(4, 50)];
        sort_newest_first(&mut v);
        assert_eq!(v.iter().map(|n| n.id).collect::<Vec<_>>(), vec![3, 2, 1, 4]);
    }

    #[test]
    fn access_maps() {
        assert_eq!(access_from(WinAccess::Allowed), Access::Allowed);
        assert_eq!(access_from(WinAccess::Denied), Access::Denied);
        assert_eq!(access_from(WinAccess::Unspecified), Access::Unknown);
        assert_eq!(NotificationsState::default().access, Access::Unknown);
        assert!(NotificationsState::default().items.is_empty());
    }
}
