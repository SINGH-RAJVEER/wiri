//! The Win32 half of taskbar hiding: finding taskbar windows, hiding/showing
//! them, the auto-hide setting, and the keeper thread that re-hides them.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context as _};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::Shell::{SHAppBarMessage, ABM_GETSTATE, ABM_SETSTATE, APPBARDATA};
use windows::Win32::UI::WindowsAndMessaging::{
    ChangeWindowMessageFilterEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    FindWindowExW, GetClassNameW, GetMessageW, GetWindowThreadProcessId, IsWindowVisible,
    KillTimer, PostMessageW, PostQuitMessage, RegisterClassExW, RegisterWindowMessageW, SetTimer,
    ShowWindowAsync, CHILDID_SELF, EVENT_OBJECT_SHOW, MSG, MSGFLT_ALLOW, OBJID_WINDOW, SW_HIDE,
    SW_SHOWNA, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_APP, WM_DESTROY,
    WM_DISPLAYCHANGE, WM_ENDSESSION, WM_QUERYENDSESSION, WM_TIMER, WNDCLASSEXW, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_POPUP,
};

use super::state::{
    appbar_needs_set, hidden_appbar_state, plan_restore, remove_state, Admit, RateLimiter,
    SavedState, TaskbarWindow, PRIMARY_CLASS, SECONDARY_CLASS,
};

/// Re-hide budget: this many per window, then wait for a slot.
const REHIDE_BURST: usize = 6;
const REHIDE_WINDOW: Duration = Duration::from_secs(2);
/// Follow-up pass after a display change or Explorer restart, for taskbars
/// Explorer creates a little later.
const SETTLE_DELAY_MS: u32 = 1500;
/// Retry delay when a re-hide is requested re-entrantly.
const BUSY_RETRY_MS: u32 = 100;
/// How long `stop` waits for the keeper thread before detaching it.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
/// Sanity cap on taskbar windows per class.
const MAX_PER_CLASS: usize = 64;

const WM_KEEPER_STOP: u32 = WM_APP + 0x57;
const TIMER_RETRY: usize = 1;
const TIMER_SETTLE: usize = 2;

/// Defence for the "never touch the real taskbar from tests" rule: in this
/// crate's test build, nothing that changes the taskbar runs unless the manual
/// live test opts in.
fn mutations_allowed() -> bool {
    if cfg!(test) {
        std::env::var("WIRI_SHELL_LIVE_TASKBAR_TEST").as_deref() == Ok("1")
    } else {
        true
    }
}

fn hwnd_from(raw: u64) -> HWND {
    HWND(raw as usize as *mut c_void)
}

fn raw_from(hwnd: HWND) -> u64 {
    hwnd.0 as usize as u64
}

/// Every taskbar window, primary first.
pub fn find_taskbars() -> Vec<TaskbarWindow> {
    let mut out = Vec::new();
    for class in [PRIMARY_CLASS, SECONDARY_CLASS] {
        let wide = HSTRING::from(class);
        let mut after: Option<HWND> = None;
        for _ in 0..MAX_PER_CLASS {
            // SAFETY: plain window lookup; `wide` outlives the call.
            let found = unsafe { FindWindowExW(None, after, &wide, PCWSTR::null()) };
            match found {
                Ok(h) if !h.is_invalid() => {
                    out.push(TaskbarWindow {
                        hwnd: raw_from(h),
                        class: class.to_owned(),
                        // SAFETY: read-only query on a window handle.
                        visible: unsafe { IsWindowVisible(h) }.as_bool(),
                    });
                    after = Some(h);
                }
                _ => break,
            }
        }
    }
    out
}

fn primary_taskbar() -> Option<HWND> {
    // SAFETY: plain window lookup.
    unsafe { FindWindowExW(None, None, w!("Shell_TrayWnd"), PCWSTR::null()) }
        .ok()
        .filter(|h| !h.is_invalid())
}

fn is_taskbar_window(hwnd: HWND) -> bool {
    let mut buf = [0u16; 64];
    // SAFETY: `buf` is a valid output buffer.
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    if n <= 0 {
        return false;
    }
    let class = String::from_utf16_lossy(&buf[..n as usize]);
    super::state::is_taskbar_class(&class)
}

/// `SHAppBarMessage(ABM_GETSTATE)`.
pub fn appbar_state() -> u32 {
    let mut data = APPBARDATA {
        cbSize: std::mem::size_of::<APPBARDATA>() as u32,
        ..Default::default()
    };
    // SAFETY: `data` is a correctly sized APPBARDATA.
    unsafe { SHAppBarMessage(ABM_GETSTATE, &mut data) as u32 }
}

/// `ABM_SETSTATE(target)` if the auto-hide bit differs from now.
fn ensure_appbar_state(target: u32) {
    if !appbar_needs_set(appbar_state(), target) || !mutations_allowed() {
        return;
    }
    let mut data = APPBARDATA {
        cbSize: std::mem::size_of::<APPBARDATA>() as u32,
        hWnd: primary_taskbar().unwrap_or_default(),
        lParam: LPARAM(target as isize),
        ..Default::default()
    };
    // SAFETY: `data` is a correctly sized APPBARDATA.
    unsafe { SHAppBarMessage(ABM_SETSTATE, &mut data) };
    tracing::debug!(target, "taskbar: ABM_SETSTATE");
}

/// Hide the visible ones.  Asynchronous, so a hung Explorer can't block us.
fn hide_visible(windows: &[TaskbarWindow]) -> usize {
    if !mutations_allowed() {
        return 0;
    }
    let mut n = 0;
    for w in windows.iter().filter(|w| w.visible) {
        // SAFETY: ShowWindowAsync on a possibly stale handle just fails.
        unsafe {
            let _ = ShowWindowAsync(hwnd_from(w.hwnd), SW_HIDE);
        }
        n += 1;
    }
    n
}

fn show(hwnd: u64) {
    if !mutations_allowed() {
        return;
    }
    // SW_SHOWNA: show without activating.
    // SAFETY: ShowWindowAsync on a possibly stale handle just fails.
    unsafe {
        let _ = ShowWindowAsync(hwnd_from(hwnd), SW_SHOWNA);
    }
}

/// Put the taskbar back as `saved` describes it.
pub fn restore_from(saved: &SavedState) {
    let current = find_taskbars();
    let plan = plan_restore(saved, &current);
    for &h in &plan.show {
        show(h);
    }
    if let Some(target) = plan.appbar_state {
        ensure_appbar_state(target);
    }
    tracing::info!(shown = plan.show.len(), appbar = ?plan.appbar_state, "taskbar: restored");
}

/// State shared by the guard and the keeper thread.  `saved` is `Some` while
/// the taskbar should be hidden; restoring takes it, which also stops re-hiding.
pub struct Shared {
    saved: Mutex<Option<SavedState>>,
    path: PathBuf,
}

impl Shared {
    pub fn new(saved: SavedState, path: PathBuf) -> Self {
        Self {
            saved: Mutex::new(Some(saved)),
            path,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Option<SavedState>> {
        self.saved.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Hide every taskbar window; with `reapply_appbar`, also make sure
    /// auto-hide is on.  No-op once restored.  Returns how many were hidden.
    pub fn rehide(&self, reapply_appbar: bool) -> usize {
        let guard = self.lock();
        let Some(saved) = guard.as_ref() else {
            return 0;
        };
        if reapply_appbar {
            ensure_appbar_state(hidden_appbar_state(saved.appbar_state));
        }
        hide_visible(&find_taskbars())
    }

    /// Restore and delete the state file.  Idempotent.
    pub fn restore(&self) -> anyhow::Result<()> {
        let taken = self.lock().take();
        let Some(saved) = taken else {
            return Ok(());
        };
        restore_from(&saved);
        remove_state(&self.path)
    }
}

// ---------------------------------------------------------------------------
// The keeper thread.

/// The thread that keeps the taskbar hidden.
pub struct Keeper {
    /// The keeper window's `HWND`, as an integer so `Keeper` is `Send`.
    hwnd: usize,
    thread: JoinHandle<()>,
    done: mpsc::Receiver<()>,
}

impl Keeper {
    pub fn spawn(shared: Arc<Shared>) -> anyhow::Result<Self> {
        let (ready_tx, ready_rx) = mpsc::channel::<Result<usize, String>>();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let thread = std::thread::Builder::new()
            .name("wiri-shell-taskbar".into())
            .spawn(move || {
                keeper_main(shared, ready_tx);
                let _ = done_tx.send(());
            })
            .context("spawning the taskbar keeper thread")?;
        match ready_rx.recv() {
            Ok(Ok(hwnd)) => Ok(Self {
                hwnd,
                thread,
                done: done_rx,
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(anyhow!(e))
            }
            Err(_) => {
                let _ = thread.join();
                Err(anyhow!("the taskbar keeper thread exited during start-up"))
            }
        }
    }

    /// Ask the thread to quit and wait for it (bounded: a hung Explorer can
    /// hold it in a synchronous shell call, in which case it is detached; it
    /// can't re-hide after the guard restores, because restoring clears the
    /// shared state first).
    pub fn stop(self) {
        // SAFETY: posting to a window that may already be gone just fails.
        let posted = unsafe {
            PostMessageW(
                Some(HWND(self.hwnd as *mut c_void)),
                WM_KEEPER_STOP,
                WPARAM(0),
                LPARAM(0),
            )
        };
        if posted.is_err() && !self.thread.is_finished() {
            tracing::warn!("taskbar: could not signal the keeper thread");
        }
        match self.done.recv_timeout(STOP_TIMEOUT) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = self.thread.join();
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                tracing::warn!("taskbar: keeper thread did not stop in time; detaching it");
            }
        }
    }
}

struct Ctx {
    shared: Arc<Shared>,
    hwnd: HWND,
    limiter: RateLimiter,
    hook: HWINEVENTHOOK,
    hooked_pid: Option<u32>,
}

thread_local! {
    static CTX: RefCell<Option<Ctx>> = const { RefCell::new(None) };
    /// Set while a re-hide is running, to catch re-entry from messages
    /// dispatched during a synchronous shell call.
    static BUSY: Cell<bool> = const { Cell::new(false) };
}

/// The registered `"TaskbarCreated"` message (system-wide, so a global is fine).
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

/// Run `f` on the thread context, unless it is absent or already borrowed.
fn with_ctx<R>(f: impl FnOnce(&mut Ctx) -> R) -> Option<R> {
    CTX.with(|c| c.try_borrow_mut().ok().and_then(|mut c| c.as_mut().map(f)))
}

fn keeper_main(shared: Arc<Shared>, ready: mpsc::Sender<Result<usize, String>>) {
    let hwnd = match create_keeper_window() {
        Ok(h) => h,
        Err(e) => {
            let _ = ready.send(Err(format!("{e:#}")));
            return;
        }
    };
    CTX.with(|c| {
        *c.borrow_mut() = Some(Ctx {
            shared,
            hwnd,
            limiter: RateLimiter::new(REHIDE_BURST, REHIDE_WINDOW),
            hook: HWINEVENTHOOK::default(),
            hooked_pid: None,
        })
    });
    if let Err(e) = with_ctx(rehook).unwrap_or(Ok(())) {
        // SAFETY: our own window, on its own thread.
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        CTX.with(|c| c.borrow_mut().take());
        let _ = ready.send(Err(format!("{e:#}")));
        return;
    }
    let _ = ready.send(Ok(hwnd.0 as usize));

    let mut msg = MSG::default();
    // SAFETY: standard message loop on the thread that owns the window.
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            DispatchMessageW(&msg);
        }
    }

    if let Some(ctx) = CTX.with(|c| c.borrow_mut().take()) {
        if !ctx.hook.is_invalid() {
            // SAFETY: a hook we installed on this thread.
            unsafe {
                let _ = UnhookWinEvent(ctx.hook);
            }
        }
    }
}

fn create_keeper_window() -> anyhow::Result<HWND> {
    // SAFETY: standard window class registration and creation on this thread.
    unsafe {
        let module = GetModuleHandleW(PCWSTR::null()).context("GetModuleHandleW")?;
        let class = w!("WiriShellTaskbarKeeper");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: module.into(),
            lpszClassName: class,
            ..Default::default()
        };
        // Fails harmlessly with ERROR_CLASS_ALREADY_EXISTS on a second guard.
        RegisterClassExW(&wc);

        let msg = RegisterWindowMessageW(w!("TaskbarCreated"));
        TASKBAR_CREATED.store(msg, Ordering::Relaxed);

        // A hidden *top-level* window: message-only windows don't get
        // broadcasts such as TaskbarCreated and WM_DISPLAYCHANGE.
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class,
            w!("wiri-shell taskbar keeper"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(module.into()),
            None,
        )
        .context("creating the taskbar keeper window")?;

        if msg != 0 {
            // Let Explorer's broadcast through if we run elevated.
            if let Err(e) = ChangeWindowMessageFilterEx(hwnd, msg, MSGFLT_ALLOW, None) {
                tracing::debug!("taskbar: ChangeWindowMessageFilterEx: {e}");
            }
        }
        Ok(hwnd)
    }
}

/// (Re)install the show hook on the process that owns the taskbar (Explorer).
/// Without a taskbar, hook every process until one appears.
fn rehook(ctx: &mut Ctx) -> anyhow::Result<()> {
    let pid = primary_taskbar().map(|h| {
        let mut pid = 0u32;
        // SAFETY: `pid` is a valid out-pointer.
        unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
        pid
    });
    let pid = pid.filter(|&p| p != 0).unwrap_or(0);
    if ctx.hooked_pid == Some(pid) && !ctx.hook.is_invalid() {
        return Ok(());
    }
    // SAFETY: the callback is a plain `extern "system"` fn; hooks are
    // out-of-context, so it runs on this thread from the message loop.
    let hook = unsafe {
        SetWinEventHook(
            EVENT_OBJECT_SHOW,
            EVENT_OBJECT_SHOW,
            None,
            Some(on_win_event),
            pid,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };
    if hook.is_invalid() {
        return Err(anyhow!(
            "SetWinEventHook(EVENT_OBJECT_SHOW, pid {pid}) failed"
        ));
    }
    if !ctx.hook.is_invalid() {
        // SAFETY: the previous hook, installed on this thread.
        unsafe {
            let _ = UnhookWinEvent(ctx.hook);
        }
    }
    ctx.hook = hook;
    ctx.hooked_pid = Some(pid);
    tracing::debug!(pid, "taskbar: show hook installed");
    Ok(())
}

fn rehook_logged() {
    if let Some(Err(e)) = with_ctx(rehook) {
        tracing::warn!("taskbar: {e:#}");
    }
}

fn schedule(hwnd: HWND, id: usize, ms: u32) {
    // Re-using an id replaces the pending timer, which coalesces requests.
    // SAFETY: timer on our own window.
    unsafe { SetTimer(Some(hwnd), id, ms.max(1), None) };
}

/// Re-hide now if the rate limit allows, otherwise schedule a retry.
fn request_rehide(reapply_appbar: bool, why: &'static str) {
    if BUSY.with(Cell::get) {
        if let Some(hwnd) = with_ctx(|c| c.hwnd) {
            schedule(hwnd, TIMER_RETRY, BUSY_RETRY_MS);
        }
        return;
    }
    let Some((shared, hwnd, admit)) =
        with_ctx(|c| (c.shared.clone(), c.hwnd, c.limiter.admit(Instant::now())))
    else {
        return;
    };
    match admit {
        Admit::Now => {
            BUSY.with(|b| b.set(true));
            let n = shared.rehide(reapply_appbar);
            BUSY.with(|b| b.set(false));
            if n > 0 {
                tracing::debug!(n, why, "taskbar: re-hid");
            }
        }
        Admit::RetryIn(d) => {
            tracing::debug!(why, ?d, "taskbar: re-hide rate-limited");
            let ms = u32::try_from(d.as_millis()).unwrap_or(u32::MAX);
            schedule(hwnd, TIMER_RETRY, ms);
        }
    }
}

unsafe extern "system" fn on_win_event(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _thread: u32,
    _time: u32,
) {
    if event != EVENT_OBJECT_SHOW
        || id_object != OBJID_WINDOW.0
        || id_child != CHILDID_SELF as i32
        || hwnd.is_invalid()
        || !is_taskbar_window(hwnd)
    {
        return;
    }
    request_rehide(false, "taskbar shown");
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let taskbar_created = TASKBAR_CREATED.load(Ordering::Relaxed);
    match msg {
        WM_KEEPER_STOP => {
            // SAFETY: our own window, on its own thread.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: called on the window's thread.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        WM_DISPLAYCHANGE => {
            request_rehide(false, "display change");
            schedule(hwnd, TIMER_SETTLE, SETTLE_DELAY_MS);
            LRESULT(0)
        }
        WM_TIMER => {
            // One-shot timers.
            // SAFETY: timer on our own window.
            unsafe {
                let _ = KillTimer(Some(hwnd), wparam.0);
            }
            match wparam.0 {
                TIMER_RETRY => request_rehide(false, "retry"),
                TIMER_SETTLE => {
                    rehook_logged();
                    request_rehide(true, "settle");
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_QUERYENDSESSION => LRESULT(1),
        WM_ENDSESSION => {
            // Logging off / shutting down: the process may be killed without
            // the guard dropping, so restore now (auto-hide is persisted).
            if wparam.0 != 0 {
                if let Some(shared) = with_ctx(|c| c.shared.clone()) {
                    if let Err(e) = shared.restore() {
                        tracing::warn!("taskbar: restore at session end: {e:#}");
                    }
                }
            }
            LRESULT(0)
        }
        m if m != 0 && m == taskbar_created => {
            // Explorer (re)started: new taskbar windows, maybe a new pid.
            rehook_logged();
            request_rehide(true, "TaskbarCreated");
            schedule(hwnd, TIMER_SETTLE, SETTLE_DELAY_MS);
            LRESULT(0)
        }
        // SAFETY: default handling.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Read-only: enumerating taskbars and reading ABM_GETSTATE change nothing.
    #[test]
    fn read_only_queries_work() {
        let bars = find_taskbars();
        let state = appbar_state();
        eprintln!("taskbars: {bars:?}, ABM_GETSTATE = {state}");
        if let Some(first) = bars.first() {
            assert_eq!(first.class, PRIMARY_CLASS);
            assert!(is_taskbar_window(hwnd_from(first.hwnd)));
        }
        assert!(bars.iter().filter(|b| b.class == PRIMARY_CLASS).count() <= 1);
    }

    #[test]
    fn mutations_are_off_in_tests_by_default() {
        if std::env::var("WIRI_SHELL_LIVE_TASKBAR_TEST").is_err() {
            assert!(!mutations_allowed());
        }
    }
}
