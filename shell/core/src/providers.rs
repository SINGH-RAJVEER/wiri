//! Providers: UI-free sources of system state (audio, network, Bluetooth,
//! power, media, brightness) for the bar's widgets, panels and OSD.
//!
//! Every provider has the same shape:
//!
//! - It is a [`Service`] that runs on its own worker thread, spawned by
//!   [`Provider::start`]. The thread has COM initialised (multithreaded, which
//!   is also what WinRT needs) and runs a Win32 message loop, so a service can
//!   own message-only windows, `SetTimer` timers and COM/WinRT subscriptions.
//! - It publishes immutable snapshots ([`Service::State`]) through a
//!   `bounded(1)` channel that always holds the latest one
//!   ([`Provider::updates`]). An unchanged snapshot is not sent.
//! - OS callbacks that arrive on other threads (COM and WinRT event handlers,
//!   WLAN notifications) do not touch the service. They call
//!   [`Waker::wake`], and the worker thread re-reads and publishes from
//!   [`Service::wake`].
//! - Commands ([`Provider::send`]) are queued and handled on the worker thread
//!   by [`Service::command`].
//! - Dropping the [`Provider`] stops the thread: the service is dropped there
//!   (unsubscribing), COM is uninitialised, and the drop waits for it.
//!
//! Resource rules (docs/design/wiri-shell.md): a worker sleeps in
//! `GetMessageW` until a message arrives, so an idle provider costs no CPU.
//! No polling: a service wakes only on an OS event, a command or a timer it
//! set for a reason (a scan timeout, a debounce). A provider runs only while a
//! configured widget needs it.
//!
//! If [`Service::start`] fails (no audio device, no Wi-Fi adapter, an API
//! missing on this Windows build), the error is logged and the thread exits;
//! the update channel then closes, which the bar reads as "unavailable" and
//! hides the widget.

use std::cell::RefCell;
use std::collections::HashMap;
use std::marker::PhantomData;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, KillTimer, PeekMessageW, PostThreadMessageW, SetTimer,
    TranslateMessage, MSG, PM_NOREMOVE, WM_APP, WM_QUIT, WM_TIMER, WM_USER,
};

#[cfg(feature = "provider-audio")]
pub mod audio;
#[cfg(feature = "provider-bluetooth")]
pub mod bluetooth;
#[cfg(feature = "provider-brightness")]
pub mod brightness;
#[cfg(feature = "provider-media")]
pub mod media;
#[cfg(feature = "provider-network")]
pub mod network;
#[cfg(feature = "provider-notifications")]
pub mod notifications;
#[cfg(feature = "provider-power")]
pub mod power;

/// Posted to the worker thread by [`Waker::wake`]; `lparam` is the tag.
const WM_PROVIDER_WAKE: u32 = WM_APP + 0x201;
/// Posted by [`Provider::send`] after queueing a command.
const WM_PROVIDER_COMMAND: u32 = WM_APP + 0x202;

/// A source of system state, run on a provider's worker thread.
pub trait Service: Sized + 'static {
    /// The snapshot widgets render. Compared with the last one sent, so an
    /// unchanged state is never published.
    type State: Clone + PartialEq + Send + 'static;
    /// What the UI can ask for (`()` when there is nothing to ask).
    type Command: Send + 'static;

    /// A short name for logs and the thread name (`"audio"`).
    const NAME: &'static str;

    /// Subscribe to the OS events this service follows and publish the first
    /// snapshot. Runs on the worker thread, with COM initialised.
    fn start(cx: &Context<Self::State>) -> anyhow::Result<Self>;

    /// A [`Waker::wake`] with `tag`, or a timer set with
    /// [`Context::set_timer`] fired. Usually: re-read and publish.
    fn wake(&mut self, tag: usize, cx: &Context<Self::State>);

    /// A command from the UI.
    fn command(&mut self, command: Self::Command, cx: &Context<Self::State>);
}

/// The worker thread's handle to its provider: publish snapshots, hand out
/// wakers, set timers. Lives on the worker thread only.
pub struct Context<S> {
    updates: async_channel::Sender<S>,
    last: RefCell<Option<S>>,
    thread_id: u32,
    /// `SetTimer` id → wake tag.
    timers: RefCell<HashMap<usize, (usize, bool)>>,
}

impl<S: Clone + PartialEq> Context<S> {
    /// Send `state` to the UI unless it equals the last one sent. Returns
    /// whether it was sent.
    pub fn publish(&self, state: S) -> bool {
        let mut last = self.last.borrow_mut();
        if last.as_ref() == Some(&state) {
            return false;
        }
        *last = Some(state.clone());
        // bounded(1): replaces a snapshot the UI has not taken yet.
        let _ = self.updates.force_send(state);
        true
    }

    /// The last snapshot published.
    pub fn last(&self) -> Option<S> {
        self.last.borrow().clone()
    }
}

impl<S> Context<S> {
    /// A handle other threads use to wake this worker.
    pub fn waker(&self) -> Waker {
        Waker {
            thread_id: self.thread_id,
        }
    }

    /// Call [`Service::wake`] with `tag` after `after`, once (`repeat` false)
    /// or every `after` until cancelled. Setting a timer for a tag that has
    /// one replaces it. Use sparingly: the rules forbid polling, so a timer
    /// needs a reason (a debounce, a scan timeout).
    pub fn set_timer(&self, tag: usize, after: Duration, repeat: bool) {
        self.cancel_timer(tag);
        let ms = after.as_millis().clamp(1, u32::MAX as u128) as u32;
        let id = unsafe { SetTimer(None, 0, ms, None) };
        if id == 0 {
            tracing::warn!(tag, "SetTimer failed");
            return;
        }
        self.timers.borrow_mut().insert(id, (tag, repeat));
    }

    /// Cancel the timer for `tag`, if any.
    pub fn cancel_timer(&self, tag: usize) {
        let mut timers = self.timers.borrow_mut();
        let ids: Vec<usize> = timers
            .iter()
            .filter(|(_, (t, _))| *t == tag)
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            timers.remove(&id);
            let _ = unsafe { KillTimer(None, id) };
        }
    }

    /// A fired timer: its tag, and forget it unless it repeats.
    fn timer_fired(&self, id: usize) -> Option<usize> {
        let mut timers = self.timers.borrow_mut();
        let (tag, repeat) = *timers.get(&id)?;
        if !repeat {
            timers.remove(&id);
            let _ = unsafe { KillTimer(None, id) };
        }
        Some(tag)
    }
}

/// Wakes a provider's worker thread from any thread. Cheap to clone; safe to
/// call after the provider stopped (the wake is dropped).
#[derive(Debug, Clone, Copy)]
pub struct Waker {
    thread_id: u32,
}

impl Waker {
    /// Have the worker call [`Service::wake`] with `tag`. Wakes are not
    /// merged, so a burst of callbacks should use one tag and let the service
    /// re-read once per wake (re-reading is cheap; publishing dedupes).
    pub fn wake(&self, tag: usize) {
        let _ = unsafe {
            PostThreadMessageW(self.thread_id, WM_PROVIDER_WAKE, WPARAM(0), LPARAM(tag as isize))
        };
    }
}

/// A running provider. Drop it to stop the provider.
pub struct Provider<T: Service> {
    /// The latest snapshot (`bounded(1)`). Closed when the provider stopped
    /// or failed to start.
    pub updates: async_channel::Receiver<T::State>,
    commands: async_channel::Sender<T::Command>,
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
    _service: PhantomData<fn() -> T>,
}

impl<T: Service> Provider<T> {
    /// Start `T` on its own thread. Returns at once; `T::start` runs on the
    /// new thread, and its first snapshot arrives on `updates`.
    pub fn start() -> std::io::Result<Self> {
        let (updates_tx, updates) = async_channel::bounded(1);
        let (commands, commands_rx) = async_channel::unbounded();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let thread = std::thread::Builder::new()
            .name(format!("provider-{}", T::NAME))
            .spawn(move || run::<T>(updates_tx, commands_rx, ready_tx))?;
        // The thread reports its id once its message queue exists, so
        // nothing posted to it is lost. Microseconds.
        let thread_id = ready_rx.recv().unwrap_or(0);
        Ok(Self {
            updates,
            commands,
            thread_id,
            thread: Some(thread),
            _service: PhantomData,
        })
    }

    /// Queue a command for the service.
    pub fn send(&self, command: T::Command) {
        if self.commands.try_send(command).is_ok() {
            let _ = unsafe {
                PostThreadMessageW(self.thread_id, WM_PROVIDER_COMMAND, WPARAM(0), LPARAM(0))
            };
        }
    }

    /// A clonable, `Send` handle for sending commands from elsewhere.
    pub fn commander(&self) -> Commander<T> {
        Commander {
            commands: self.commands.clone(),
            thread_id: self.thread_id,
        }
    }
}

impl<T: Service> Drop for Provider<T> {
    fn drop(&mut self) {
        let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        if let Some(thread) = self.thread.take() {
            if thread.join().is_err() {
                tracing::error!(provider = T::NAME, "provider thread panicked");
            }
        }
    }
}

/// Sends commands to a provider (see [`Provider::commander`]).
pub struct Commander<T: Service> {
    commands: async_channel::Sender<T::Command>,
    thread_id: u32,
}

impl<T: Service> Clone for Commander<T> {
    fn clone(&self) -> Self {
        Self {
            commands: self.commands.clone(),
            thread_id: self.thread_id,
        }
    }
}

impl<T: Service> Commander<T> {
    /// Queue a command; dropped if the provider has stopped.
    pub fn send(&self, command: T::Command) {
        if self.commands.try_send(command).is_ok() {
            let _ = unsafe {
                PostThreadMessageW(self.thread_id, WM_PROVIDER_COMMAND, WPARAM(0), LPARAM(0))
            };
        }
    }
}

fn run<T: Service>(
    updates: async_channel::Sender<T::State>,
    commands: async_channel::Receiver<T::Command>,
    ready: mpsc::SyncSender<u32>,
) {
    // Create the message queue before anyone can post to it.
    let mut msg = MSG::default();
    unsafe {
        let _ = PeekMessageW(&mut msg, None, WM_USER, WM_USER, PM_NOREMOVE);
    }
    let thread_id = unsafe { GetCurrentThreadId() };
    let _ = ready.send(thread_id);

    let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if com.is_err() {
        tracing::error!(provider = T::NAME, "CoInitializeEx: {com:?}");
        return;
    }

    let cx = Context {
        updates,
        last: RefCell::new(None),
        thread_id,
        timers: RefCell::new(HashMap::new()),
    };
    match T::start(&cx) {
        Ok(mut service) => {
            tracing::debug!(provider = T::NAME, "provider started");
            message_loop(&mut service, &cx, &commands);
            drop(service);
            tracing::debug!(provider = T::NAME, "provider stopped");
        }
        Err(e) => tracing::warn!(provider = T::NAME, "provider unavailable: {e:#}"),
    }
    let ids: Vec<usize> = cx.timers.borrow().keys().copied().collect();
    for id in ids {
        let _ = unsafe { KillTimer(None, id) };
    }
    drop(cx);
    unsafe { CoUninitialize() };
}

fn message_loop<T: Service>(
    service: &mut T,
    cx: &Context<T::State>,
    commands: &async_channel::Receiver<T::Command>,
) {
    let mut msg = MSG::default();
    loop {
        let got = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if got.0 == 0 || got.0 == -1 {
            // WM_QUIT, or an error (only for a bad window handle).
            break;
        }
        if msg.hwnd.is_invalid() {
            match msg.message {
                WM_PROVIDER_WAKE => {
                    service.wake(msg.lParam.0 as usize, cx);
                    continue;
                }
                WM_PROVIDER_COMMAND => {
                    while let Ok(command) = commands.try_recv() {
                        service.command(command, cx);
                    }
                    continue;
                }
                WM_TIMER => {
                    if let Some(tag) = cx.timer_fired(msg.wParam.0) {
                        service.wake(tag, cx);
                    }
                    continue;
                }
                WM_QUIT => break,
                _ => {}
            }
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    static DROPS: AtomicUsize = AtomicUsize::new(0);

    /// Counts; a wake with tag 7 re-publishes the same value (deduped).
    struct Counter {
        n: u32,
    }

    impl Drop for Counter {
        fn drop(&mut self) {
            DROPS.fetch_add(1, Ordering::SeqCst);
        }
    }

    enum Cmd {
        Add(u32),
        WakeMeLater,
        SpawnWaker(Arc<std::sync::Mutex<Option<Waker>>>),
    }

    impl Service for Counter {
        type State = u32;
        type Command = Cmd;
        const NAME: &'static str = "test-counter";

        fn start(cx: &Context<u32>) -> anyhow::Result<Self> {
            cx.publish(0);
            Ok(Counter { n: 0 })
        }

        fn wake(&mut self, tag: usize, cx: &Context<u32>) {
            if tag != 7 {
                self.n += tag as u32;
            }
            cx.publish(self.n);
        }

        fn command(&mut self, command: Cmd, cx: &Context<u32>) {
            match command {
                Cmd::Add(k) => {
                    self.n += k;
                    cx.publish(self.n);
                }
                Cmd::WakeMeLater => cx.set_timer(100, Duration::from_millis(20), false),
                Cmd::SpawnWaker(slot) => *slot.lock().unwrap() = Some(cx.waker()),
            }
        }
    }

    struct Fails;

    impl Service for Fails {
        type State = ();
        type Command = ();
        const NAME: &'static str = "test-fails";
        fn start(_: &Context<()>) -> anyhow::Result<Self> {
            anyhow::bail!("no such device")
        }
        fn wake(&mut self, _: usize, _: &Context<()>) {}
        fn command(&mut self, _: (), _: &Context<()>) {}
    }

    fn recv<S>(rx: &async_channel::Receiver<S>) -> Option<S> {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match rx.try_recv() {
                Ok(s) => return Some(s),
                Err(async_channel::TryRecvError::Closed) => return None,
                Err(async_channel::TryRecvError::Empty) => {}
            }
            if std::time::Instant::now() > deadline {
                panic!("no update within 5 s");
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn commands_wakes_timers_and_stop() {
        let drops_before = DROPS.load(Ordering::SeqCst);
        let p = Provider::<Counter>::start().unwrap();
        assert_eq!(recv(&p.updates), Some(0));

        p.send(Cmd::Add(2));
        assert_eq!(recv(&p.updates), Some(2));

        // A waker used from another thread.
        let slot = Arc::new(std::sync::Mutex::new(None));
        p.send(Cmd::SpawnWaker(slot.clone()));
        let waker = loop {
            if let Some(w) = *slot.lock().unwrap() {
                break w;
            }
            std::thread::sleep(Duration::from_millis(2));
        };
        std::thread::spawn(move || waker.wake(3)).join().unwrap();
        assert_eq!(recv(&p.updates), Some(5));

        // Unchanged state is not published: the next update is the timer's.
        waker.wake(7);
        p.send(Cmd::WakeMeLater);
        assert_eq!(recv(&p.updates), Some(105));

        // The commander works from another thread too.
        let c = p.commander();
        std::thread::spawn(move || c.send(Cmd::Add(1))).join().unwrap();
        assert_eq!(recv(&p.updates), Some(106));

        let updates = p.updates.clone();
        drop(p);
        assert_eq!(DROPS.load(Ordering::SeqCst), drops_before + 1);
        assert!(updates.is_closed());
        // A stale waker is harmless.
        waker.wake(1);
    }

    #[test]
    fn failed_start_closes_the_channel() {
        let p = Provider::<Fails>::start().unwrap();
        assert_eq!(recv(&p.updates), None);
        p.send(()); // ignored
    }
}
