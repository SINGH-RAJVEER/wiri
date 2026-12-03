use std::sync::{mpsc, Arc};

use anyhow::Result;
use parking_lot::Mutex;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;

use super::{activation_with_completion, BackendEvent, BackendHandle};

#[derive(Debug)]
struct Request {
    hwnd: isize,
    owner: (u32, u32),
}

fn window_owner(hwnd: isize) -> (u32, u32) {
    let mut pid = 0;
    let thread = unsafe { GetWindowThreadProcessId(HWND(hwnd as *mut _), Some(&mut pid)) };
    (thread, pid)
}

#[derive(Debug, Clone)]
pub(super) struct Worker {
    pending: Arc<Mutex<Option<Request>>>,
    wake: mpsc::SyncSender<()>,
}

impl Worker {
    pub(super) fn start(events: tokio::sync::mpsc::UnboundedSender<BackendEvent>) -> Result<Self> {
        let worker = Self::channel(move |request, superseded| {
            let hwnd = request.hwnd;
            if window_owner(hwnd) != request.owner || superseded() {
                return;
            }
            let result = activation_with_completion(hwnd, || {
                BackendHandle::activate_window_native(hwnd, superseded)
            });
            match result {
                Ok(()) if !superseded() => {
                    let _ = events.send(BackendEvent::WindowActivationCompleted { hwnd });
                }
                Err(error) if !superseded() => {
                    tracing::warn!(hwnd, %error, "Could not bring window to the foreground");
                }
                _ => {}
            }
        })?;
        Ok(worker)
    }

    fn channel(run: impl Fn(Request, &dyn Fn() -> bool) + Send + 'static) -> std::io::Result<Self> {
        let (wake, receiver) = mpsc::sync_channel(1);
        let pending = Arc::new(Mutex::new(None));
        let inbox = Arc::clone(&pending);
        std::thread::Builder::new()
            .name("wiri-foreground".into())
            .spawn(move || {
                while receiver.recv().is_ok() {
                    // Release the mailbox before Win32 calls another process.
                    let request = inbox.lock().take();
                    if let Some(request) = request {
                        run(request, &|| inbox.lock().is_some());
                    }
                }
            })?;
        Ok(Self { pending, wake })
    }

    pub(super) fn request(&self, hwnd: isize) -> Result<()> {
        let owner = window_owner(hwnd);
        anyhow::ensure!(owner.0 != 0, "invalid foreground window {hwnd}");
        self.submit(Request { hwnd, owner })
    }

    fn submit(&self, request: Request) -> Result<()> {
        // Only the latest queued request matters while a native call is busy.
        *self.pending.lock() = Some(request);
        match self.wake.try_send(()) {
            Ok(()) | Err(mpsc::TrySendError::Full(())) => Ok(()),
            Err(mpsc::TrySendError::Disconnected(())) => {
                anyhow::bail!("foreground activation worker stopped")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn busy_activation_leaves_only_the_latest_request_pending() {
        let (started, observed) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let worker = Worker::channel(move |request, superseded| {
            started.send(request.hwnd).unwrap();
            if request.hwnd == 1 {
                resume.recv_timeout(Duration::from_secs(2)).unwrap();
                assert!(superseded());
            }
        })
        .unwrap();
        let submit = |hwnd| {
            worker
                .submit(Request {
                    hwnd,
                    owner: (1, 1),
                })
                .unwrap()
        };
        submit(1);
        let timeout = Duration::from_secs(2);
        assert_eq!(observed.recv_timeout(timeout).unwrap(), 1);
        submit(2);
        submit(3);
        release.send(()).unwrap();
        assert_eq!(observed.recv_timeout(timeout).unwrap(), 3);
    }
}
