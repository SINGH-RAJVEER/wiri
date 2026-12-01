//! The Win32-free half of taskbar hiding: what was recorded, how it is persisted,
//! what to restore, and how often re-hiding is allowed.  Everything here is
//! plain data and unit-tested; `win32.rs` feeds it real window handles.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{bail, Context as _};
use serde::{Deserialize, Serialize};

/// Window class of the primary taskbar.
pub const PRIMARY_CLASS: &str = "Shell_TrayWnd";
/// Window class of the taskbar on every other monitor.
pub const SECONDARY_CLASS: &str = "Shell_SecondaryTrayWnd";

/// `ABS_AUTOHIDE` from shellapi.h.
pub const ABS_AUTOHIDE: u32 = 1;
/// `ABS_ALWAYSONTOP` from shellapi.h (ignored by Windows 7 and later, kept as read).
pub const ABS_ALWAYSONTOP: u32 = 2;

/// Version of the state file layout.
pub const STATE_VERSION: u32 = 1;

/// File name of the state file under `%LOCALAPPDATA%\wiri`.
pub const STATE_FILE_NAME: &str = "shell-taskbar-state.json";

pub fn is_taskbar_class(class: &str) -> bool {
    class == PRIMARY_CLASS || class == SECONDARY_CLASS
}

/// One taskbar window as seen at some moment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskbarWindow {
    /// The `HWND` value.  Only meaningful while the Explorer that made it lives.
    pub hwnd: u64,
    pub class: String,
    pub visible: bool,
}

/// What the taskbar looked like before wiri-shell touched it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedState {
    pub version: u32,
    /// `SHAppBarMessage(ABM_GETSTATE)`, or `None` if it is unknown (a state file
    /// that could not be read), in which case the setting is left alone.
    pub appbar_state: Option<u32>,
    pub windows: Vec<TaskbarWindow>,
    /// Process that wrote the file, for diagnostics.
    #[serde(default)]
    pub pid: u32,
}

impl SavedState {
    pub fn new(appbar_state: u32, windows: Vec<TaskbarWindow>) -> Self {
        Self {
            version: STATE_VERSION,
            appbar_state: Some(appbar_state),
            windows,
            pid: std::process::id(),
        }
    }

    /// A state that knows nothing: restoring it shows every taskbar window and
    /// leaves the auto-hide setting as it is.
    pub fn unknown() -> Self {
        Self {
            version: STATE_VERSION,
            appbar_state: None,
            windows: Vec::new(),
            pid: std::process::id(),
        }
    }

    pub fn to_json(&self) -> anyhow::Result<String> {
        Ok(serde_json::to_string_pretty(self)?)
    }

    pub fn from_json(text: &str) -> anyhow::Result<Self> {
        let state: Self = serde_json::from_str(text).context("parsing the taskbar state file")?;
        if state.version != STATE_VERSION {
            bail!(
                "taskbar state file has version {}, expected {STATE_VERSION}",
                state.version
            );
        }
        Ok(state)
    }
}

/// `%LOCALAPPDATA%\wiri\shell-taskbar-state.json`.
pub fn state_file_path() -> anyhow::Result<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is not set")?;
    Ok(state_file_in(Path::new(&base)))
}

pub fn state_file_in(local_app_data: &Path) -> PathBuf {
    local_app_data.join("wiri").join(STATE_FILE_NAME)
}

/// Write the state file, creating its directory.  Written to a temporary file
/// and renamed over, so a crash mid-write never leaves a torn file.
pub fn write_state(path: &Path, state: &SavedState) -> anyhow::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, state.to_json()?).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("renaming to {}", path.display()))?;
    Ok(())
}

/// Read the state file; `Ok(None)` when it does not exist.
pub fn read_state(path: &Path) -> anyhow::Result<Option<SavedState>> {
    match std::fs::read_to_string(path) {
        Ok(text) => SavedState::from_json(&text)
            .with_context(|| format!("reading {}", path.display()))
            .map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Delete the state file; a missing file is fine.
pub fn remove_state(path: &Path) -> anyhow::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("deleting {}", path.display())),
    }
}

/// The state to restore to when hiding.  A state file left by a run that died
/// describes the taskbar before *that* run hid it, while what we observe now is
/// that run's doing, so the file wins.
pub fn choose_original(existing: Option<SavedState>, observed: SavedState) -> SavedState {
    existing.unwrap_or(observed)
}

/// The `ABM_SETSTATE` value that makes the taskbar give up its work area.
pub fn hidden_appbar_state(original: Option<u32>) -> u32 {
    (original.unwrap_or(0) & ABS_ALWAYSONTOP) | ABS_AUTOHIDE
}

/// Whether `ABM_SETSTATE(target)` would change anything.  Only auto-hide is
/// compared: Windows 7+ ignores always-on-top and may report it either way.
pub fn appbar_needs_set(current: u32, target: u32) -> bool {
    (current ^ target) & ABS_AUTOHIDE != 0
}

/// What restoring has to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestorePlan {
    /// Windows to show (currently hidden, were visible).
    pub show: Vec<u64>,
    /// `ABM_SETSTATE` value to put back, if known.
    pub appbar_state: Option<u32>,
}

/// Decide what to show, given the recorded state and the taskbar windows that
/// exist now.  Windows are matched by handle *and* class (a handle may be
/// reused after an Explorer restart).  A window that was not recorded (Explorer
/// restarted, or a monitor was added) takes the recorded visibility of its
/// class, else of the primary taskbar, else is shown.  Nothing is ever hidden.
pub fn plan_restore(saved: &SavedState, current: &[TaskbarWindow]) -> RestorePlan {
    let class_default = |class: &str| -> Option<bool> {
        let mut seen = saved.windows.iter().filter(|w| w.class == class).peekable();
        seen.peek()?;
        Some(seen.any(|w| w.visible))
    };
    let fallback = class_default(PRIMARY_CLASS).unwrap_or(true);

    let show = current
        .iter()
        .filter(|w| !w.visible)
        .filter(|w| {
            let recorded = saved
                .windows
                .iter()
                .find(|s| s.hwnd == w.hwnd && s.class == w.class);
            match recorded {
                Some(s) => s.visible,
                None => class_default(&w.class).unwrap_or(fallback),
            }
        })
        .map(|w| w.hwnd)
        .collect();

    RestorePlan {
        show,
        appbar_state: saved.appbar_state,
    }
}

/// Result of asking the [`RateLimiter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admit {
    Now,
    /// Over budget: try again after this long.
    RetryIn(Duration),
}

/// At most `max` re-hides per sliding `window`, so wiri-shell and Explorer
/// can't fight in a tight show/hide loop.
#[derive(Debug)]
pub struct RateLimiter {
    window: Duration,
    max: usize,
    recent: VecDeque<Instant>,
}

impl RateLimiter {
    pub fn new(max: usize, window: Duration) -> Self {
        Self {
            window,
            max: max.max(1),
            recent: VecDeque::new(),
        }
    }

    pub fn admit(&mut self, now: Instant) -> Admit {
        while let Some(&t) = self.recent.front() {
            if now.saturating_duration_since(t) >= self.window {
                self.recent.pop_front();
            } else {
                break;
            }
        }
        if self.recent.len() < self.max {
            self.recent.push_back(now);
            Admit::Now
        } else {
            let oldest = self.recent.front().copied().unwrap_or(now);
            let wait = (oldest + self.window).saturating_duration_since(now);
            Admit::RetryIn(wait.max(Duration::from_millis(1)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(hwnd: u64, class: &str, visible: bool) -> TaskbarWindow {
        TaskbarWindow {
            hwnd,
            class: class.into(),
            visible,
        }
    }

    fn saved(appbar: u32, windows: Vec<TaskbarWindow>) -> SavedState {
        SavedState::new(appbar, windows)
    }

    #[test]
    fn json_round_trip() {
        let s = saved(
            2,
            vec![
                win(10, PRIMARY_CLASS, true),
                win(20, SECONDARY_CLASS, false),
            ],
        );
        let back = SavedState::from_json(&s.to_json().unwrap()).unwrap();
        assert_eq!(s, back);
    }

    #[test]
    fn json_rejects_other_versions_and_garbage() {
        let mut s = saved(0, vec![]);
        s.version = 99;
        assert!(SavedState::from_json(&s.to_json().unwrap()).is_err());
        assert!(SavedState::from_json("{not json").is_err());
    }

    #[test]
    fn json_pid_is_optional() {
        let s = SavedState::from_json(r#"{"version":1,"appbar_state":3,"windows":[]}"#).unwrap();
        assert_eq!(s.pid, 0);
        assert_eq!(s.appbar_state, Some(3));
    }

    #[test]
    fn existing_state_file_wins() {
        let leftover = saved(2, vec![win(1, PRIMARY_CLASS, true)]);
        let observed = saved(3, vec![win(1, PRIMARY_CLASS, false)]);
        assert_eq!(
            choose_original(Some(leftover.clone()), observed.clone()),
            leftover
        );
        assert_eq!(choose_original(None, observed.clone()), observed);
    }

    #[test]
    fn hidden_state_sets_autohide_and_keeps_always_on_top() {
        assert_eq!(hidden_appbar_state(Some(0)), ABS_AUTOHIDE);
        assert_eq!(
            hidden_appbar_state(Some(ABS_ALWAYSONTOP)),
            ABS_AUTOHIDE | ABS_ALWAYSONTOP
        );
        assert_eq!(hidden_appbar_state(Some(ABS_AUTOHIDE)), ABS_AUTOHIDE);
        assert_eq!(hidden_appbar_state(None), ABS_AUTOHIDE);
    }

    #[test]
    fn appbar_compare_ignores_always_on_top() {
        assert!(!appbar_needs_set(ABS_AUTOHIDE, ABS_AUTOHIDE));
        assert!(!appbar_needs_set(
            ABS_AUTOHIDE | ABS_ALWAYSONTOP,
            ABS_AUTOHIDE
        ));
        assert!(!appbar_needs_set(ABS_ALWAYSONTOP, 0));
        assert!(appbar_needs_set(ABS_AUTOHIDE, 0));
        assert!(appbar_needs_set(0, ABS_AUTOHIDE));
    }

    #[test]
    fn restore_shows_only_what_was_visible() {
        let s = saved(
            0,
            vec![win(1, PRIMARY_CLASS, true), win(2, SECONDARY_CLASS, false)],
        );
        let now = [win(1, PRIMARY_CLASS, false), win(2, SECONDARY_CLASS, false)];
        let plan = plan_restore(&s, &now);
        assert_eq!(plan.show, vec![1]);
        assert_eq!(plan.appbar_state, Some(0));
    }

    #[test]
    fn restore_skips_windows_already_visible_and_never_hides() {
        let s = saved(
            0,
            vec![win(1, PRIMARY_CLASS, true), win(2, SECONDARY_CLASS, false)],
        );
        let now = [win(1, PRIMARY_CLASS, true), win(2, SECONDARY_CLASS, true)];
        assert!(plan_restore(&s, &now).show.is_empty());
    }

    #[test]
    fn new_windows_follow_their_class_then_the_primary() {
        // Explorer restarted: every handle is new.
        let s = saved(
            0,
            vec![win(1, PRIMARY_CLASS, true), win(2, SECONDARY_CLASS, false)],
        );
        let now = [
            win(11, PRIMARY_CLASS, false),
            win(12, SECONDARY_CLASS, false),
        ];
        assert_eq!(plan_restore(&s, &now).show, vec![11]);

        // A monitor was added; no secondary was recorded, so it follows the primary.
        let s = saved(0, vec![win(1, PRIMARY_CLASS, true)]);
        let now = [win(1, PRIMARY_CLASS, false), win(5, SECONDARY_CLASS, false)];
        assert_eq!(plan_restore(&s, &now).show, vec![1, 5]);

        // The primary was hidden by someone else: keep new windows hidden too.
        let s = saved(0, vec![win(1, PRIMARY_CLASS, false)]);
        let now = [win(1, PRIMARY_CLASS, false), win(5, SECONDARY_CLASS, false)];
        assert!(plan_restore(&s, &now).show.is_empty());
    }

    #[test]
    fn reused_handle_with_other_class_is_treated_as_new() {
        let s = saved(
            0,
            vec![win(1, SECONDARY_CLASS, false), win(2, PRIMARY_CLASS, true)],
        );
        // Handle 1 now belongs to a primary taskbar: it follows the primary's class.
        let now = [win(1, PRIMARY_CLASS, false)];
        assert_eq!(plan_restore(&s, &now).show, vec![1]);
    }

    #[test]
    fn unknown_state_shows_everything_and_leaves_autohide() {
        let now = [win(1, PRIMARY_CLASS, false), win(2, SECONDARY_CLASS, false)];
        let plan = plan_restore(&SavedState::unknown(), &now);
        assert_eq!(plan.show, vec![1, 2]);
        assert_eq!(plan.appbar_state, None);
    }

    #[test]
    fn rate_limiter_allows_a_burst_then_defers() {
        let t0 = Instant::now();
        let mut rl = RateLimiter::new(3, Duration::from_secs(2));
        assert_eq!(rl.admit(t0), Admit::Now);
        assert_eq!(rl.admit(t0 + Duration::from_millis(100)), Admit::Now);
        assert_eq!(rl.admit(t0 + Duration::from_millis(200)), Admit::Now);
        assert_eq!(
            rl.admit(t0 + Duration::from_millis(500)),
            Admit::RetryIn(Duration::from_millis(1500))
        );
        // The oldest slot frees up after the window.
        assert_eq!(rl.admit(t0 + Duration::from_secs(2)), Admit::Now);
        assert!(matches!(
            rl.admit(t0 + Duration::from_millis(2050)),
            Admit::RetryIn(_)
        ));
        // Long quiet period: the whole budget is back.
        let later = t0 + Duration::from_secs(10);
        for _ in 0..3 {
            assert_eq!(rl.admit(later), Admit::Now);
        }
    }

    #[test]
    fn rate_limiter_never_says_retry_in_zero() {
        let t0 = Instant::now();
        let mut rl = RateLimiter::new(1, Duration::from_millis(10));
        assert_eq!(rl.admit(t0), Admit::Now);
        match rl.admit(t0 + Duration::from_millis(9)) {
            Admit::RetryIn(d) => assert!(d >= Duration::from_millis(1)),
            Admit::Now => panic!("should be over budget"),
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "wiri-shell-taskbar-test-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn state_file_write_read_remove() {
        let dir = temp_dir("io");
        let path = state_file_in(&dir);
        assert_eq!(path, dir.join("wiri").join(STATE_FILE_NAME));

        assert_eq!(read_state(&path).unwrap(), None);
        remove_state(&path).unwrap(); // absent is fine

        let s = saved(2, vec![win(7, PRIMARY_CLASS, true)]);
        write_state(&path, &s).unwrap(); // creates the directory
        assert_eq!(read_state(&path).unwrap(), Some(s.clone()));
        assert!(!path.with_extension("json.tmp").exists());

        let s2 = saved(3, vec![]);
        write_state(&path, &s2).unwrap(); // overwrites
        assert_eq!(read_state(&path).unwrap(), Some(s2));

        remove_state(&path).unwrap();
        assert_eq!(read_state(&path).unwrap(), None);

        std::fs::write(&path, "garbage").unwrap();
        assert!(read_state(&path).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
