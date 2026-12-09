//! `volume-up`, `volume-down` and `toggle-volume-mute`.
//!
//! A single press moves the output volume by [`BASE_STEP`] percent. Pressing again soon after
//! makes each press larger, and holding the key down speeds up from a slow, fine crawl to a fast
//! sweep, the way the Windows volume keys feel. Every change lands on a whole percent.
//!
//! The Windows volume flyout is shown for each change. Setting the level through
//! `IAudioEndpointVolume` alone does not show it, and a synthesized volume key would come back to
//! wiri as its own hotkey. So the worker posts the matching `WM_APPCOMMAND` to the taskbar: the
//! shell then steps the volume by its own amount and shows the flyout, and the worker waits for
//! that step before setting the level wiri chose. The flyout follows the final level.
//!
//! While wiri-shell claims the volume keys (`shell_keys`, `osd { volume }`), the shell's OSD
//! replaces the flyout: the taskbar is not asked, the level is set directly, and the shell shows
//! the change it observes.
//!
//! The waiting happens on a worker thread, never on the hotkey thread that runs binds. Requests
//! that arrive while it works are merged into one change.

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use super::system_actions::VolumeAction;

/// Percent for a single press.
const BASE_STEP: f32 = 5.0;
/// A press this soon after the previous one in the same direction continues its streak. Longer
/// than the usual delay before a held key starts repeating (500 ms).
const STREAK_GAP: Duration = Duration::from_millis(550);
/// Presses closer together than this are a held key's auto-repeat rather than separate presses.
const REPEAT_GAP: Duration = Duration::from_millis(120);
/// Separate presses in a streak grow by this fraction of [`BASE_STEP`] each, up to
/// [`MAX_PRESS_SCALE`] times it.
const PRESS_GROWTH: f32 = 0.25;
const MAX_PRESS_SCALE: f32 = 2.0;
/// Percent per second while a key is held: it starts at the first rate and reaches the second
/// over [`HOLD_RAMP`] after [`HOLD_RAMP_START`].
const HOLD_RATE_START: f32 = 25.0;
const HOLD_RATE_END: f32 = 100.0;
const HOLD_RAMP_START: f32 = 0.5;
const HOLD_RAMP: f32 = 1.5;

/// The streak of volume presses in one direction, used to size the next one.
#[derive(Debug)]
struct Acceleration {
    last: Option<(Instant, i8)>,
    started: Instant,
    presses: u32,
    /// The fraction of a percent the held-key rate has built up but not yet applied.
    carry: f32,
}

impl Acceleration {
    fn new(now: Instant) -> Self {
        Self {
            last: None,
            started: now,
            presses: 0,
            carry: 0.0,
        }
    }

    /// The signed change in whole percent for a press in `direction` (+1 or -1) at `now`.
    fn press(&mut self, direction: i8, now: Instant) -> i32 {
        let gap = match self.last {
            Some((at, last_direction)) if last_direction == direction => {
                Some(now.saturating_duration_since(at)).filter(|gap| *gap < STREAK_GAP)
            }
            _ => None,
        };
        let amount = match gap {
            None => {
                self.started = now;
                self.presses = 0;
                self.carry = 0.0;
                BASE_STEP
            }
            Some(gap) if gap >= REPEAT_GAP => {
                self.presses += 1;
                BASE_STEP * (1.0 + PRESS_GROWTH * self.presses as f32).min(MAX_PRESS_SCALE)
            }
            Some(gap) => {
                let held = now.saturating_duration_since(self.started).as_secs_f32();
                let t = ((held - HOLD_RAMP_START) / HOLD_RAMP).clamp(0.0, 1.0);
                let ease = t * t * (3.0 - 2.0 * t);
                let rate = HOLD_RATE_START + (HOLD_RATE_END - HOLD_RATE_START) * ease;
                rate * gap.as_secs_f32()
            }
        };
        self.last = Some((now, direction));
        let total = self.carry + amount;
        let whole = total.floor();
        self.carry = total - whole;
        i32::from(direction) * whole as i32
    }
}

#[derive(Debug, Clone, Copy)]
enum Request {
    /// Signed whole percent.
    Change(i32),
    ToggleMute,
}

/// Queue a volume action. Its size is decided now, from when the press arrived; the worker
/// applies it.
pub fn request(action: VolumeAction) -> Result<(), String> {
    static ACCELERATION: OnceLock<Mutex<Acceleration>> = OnceLock::new();
    let request = match action {
        VolumeAction::ToggleMute => Request::ToggleMute,
        VolumeAction::Up | VolumeAction::Down => {
            let direction = if action == VolumeAction::Up { 1 } else { -1 };
            let change = ACCELERATION
                .get_or_init(|| Mutex::new(Acceleration::new(Instant::now())))
                .lock()
                .press(direction, Instant::now());
            if change == 0 {
                // A held key's rate has not yet built up a whole percent.
                return Ok(());
            }
            Request::Change(change)
        }
    };
    if cfg!(test) {
        return Ok(());
    }
    static WORKER: OnceLock<Mutex<Option<Sender<Request>>>> = OnceLock::new();
    let worker = WORKER.get_or_init(|| Mutex::new(None));
    let mut sender = worker.lock();
    if let Some(tx) = sender.as_ref() {
        if tx.send(request).is_ok() {
            return Ok(());
        }
    }
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("wiri-volume".into())
        .spawn(move || run_worker(rx))
        .map_err(|error| format!("cannot start the volume worker: {error}"))?;
    tx.send(request).map_err(|error| error.to_string())?;
    *sender = Some(tx);
    Ok(())
}

fn run_worker(rx: Receiver<Request>) {
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
    // The thread keeps COM for its whole life.
    if let Err(error) = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok() {
        tracing::warn!("volume: COM initialization failed: {error}");
        return;
    }
    while let Ok(first) = rx.recv() {
        let mut change = 0;
        let mut toggle_mute = false;
        for request in std::iter::once(first).chain(rx.try_iter()) {
            match request {
                Request::Change(delta) => change += delta,
                Request::ToggleMute => toggle_mute = !toggle_mute,
            }
        }
        if let Err(error) = apply(change, toggle_mute) {
            tracing::warn!("volume: {error}");
        }
    }
}

/// How long to wait for the shell's own step before setting the level anyway.
const SHELL_STEP_TIMEOUT: Duration = Duration::from_millis(200);

fn apply(change: i32, toggle_mute: bool) -> windows::core::Result<()> {
    use windows::Win32::Media::Audio::{
        eMultimedia, eRender, Endpoints::IAudioEndpointVolume, IMMDeviceEnumerator,
        MMDeviceEnumerator,
    };
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL, CLSCTX_INPROC_SERVER};

    // Looked up each time so a change of default output device is followed.
    let volume: IAudioEndpointVolume = unsafe {
        let devices: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER)?;
        devices
            .GetDefaultAudioEndpoint(eRender, eMultimedia)?
            .Activate(CLSCTX_ALL, None)?
    };
    let context = std::ptr::null();
    // Read once per change: a claim that starts or ends meanwhile applies to the next one.
    let windows_flyout = !super::shell_keys::claimed(super::shell_keys::Claim::VolumeKeys);
    if toggle_mute {
        let muted = unsafe { volume.GetMute()? }.as_bool();
        let shell_toggled = windows_flyout
            && shell_command(APPCOMMAND_VOLUME_MUTE)
            && wait_for(|| unsafe { volume.GetMute() }.is_ok_and(|now| now.as_bool() != muted));
        if !shell_toggled {
            unsafe { volume.SetMute(!muted, context)? };
        }
    }
    if change != 0 {
        let level = unsafe { volume.GetMasterVolumeLevelScalar()? };
        let target = ((level * 100.0).round() as i32 + change).clamp(0, 100);
        let can_move = if change > 0 { level < 1.0 } else { level > 0.0 };
        let command = if change > 0 {
            APPCOMMAND_VOLUME_UP
        } else {
            APPCOMMAND_VOLUME_DOWN
        };
        if windows_flyout && shell_command(command) && can_move {
            wait_for(|| {
                unsafe { volume.GetMasterVolumeLevelScalar() }.is_ok_and(|now| now != level)
            });
        }
        unsafe { volume.SetMasterVolumeLevelScalar(target as f32 / 100.0, context)? };
    }
    Ok(())
}

fn wait_for(mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + SHELL_STEP_TIMEOUT;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(3));
    }
}

const WM_APPCOMMAND: u32 = 0x0319;
const APPCOMMAND_VOLUME_MUTE: u32 = 8;
const APPCOMMAND_VOLUME_DOWN: u32 = 9;
const APPCOMMAND_VOLUME_UP: u32 = 10;

/// Ask the shell to run a volume command, which also shows its flyout. False when there is no
/// taskbar to ask (Explorer is not running).
fn shell_command(command: u32) -> bool {
    use windows::core::w;
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW};
    let Ok(taskbar) = (unsafe { FindWindowW(w!("Shell_TrayWnd"), None) }) else {
        return false;
    };
    if taskbar.is_invalid() {
        return false;
    }
    unsafe {
        PostMessageW(
            taskbar,
            WM_APPCOMMAND,
            WPARAM(taskbar.0 as usize),
            LPARAM((command << 16) as isize),
        )
    }
    .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn a_single_press_is_the_base_step() {
        let t = Instant::now();
        let mut a = Acceleration::new(t);
        assert_eq!(a.press(1, t), 5);
        assert_eq!(a.press(-1, t + ms(1000)), -5);
        assert_eq!(a.press(1, t + ms(1100)), 5, "a direction change restarts");
    }

    #[test]
    fn quick_presses_grow_up_to_twice_the_step() {
        let t = Instant::now();
        let mut a = Acceleration::new(t);
        let steps: Vec<i32> = (0..7).map(|i| a.press(1, t + ms(200 * i))).collect();
        assert_eq!(steps[0], 5);
        assert!(steps.windows(2).all(|w| w[1] >= w[0]), "{steps:?}");
        assert_eq!(*steps.last().unwrap(), 10);
        // A pause ends the streak.
        assert_eq!(a.press(1, t + ms(200 * 6 + 600)), 5);
    }

    #[test]
    fn holding_starts_fine_and_speeds_up() {
        let t = Instant::now();
        let mut a = Acceleration::new(t);
        a.press(1, t);
        // Auto-repeat after the usual 500 ms delay, then about 30 per second.
        let mut now = t + ms(500);
        a.press(1, now);
        let mut early = 0;
        for _ in 0..15 {
            now += ms(33);
            early += a.press(1, now);
        }
        // Keep holding for another 1.5 seconds.
        for _ in 0..45 {
            now += ms(33);
            a.press(1, now);
        }
        let mut late = 0;
        for _ in 0..15 {
            now += ms(33);
            late += a.press(1, now);
        }
        assert!((10..=16).contains(&early), "early half second moved {early}%");
        assert!(late >= 45, "a long hold moved only {late}% in half a second");
    }
}
