//! The Win32-free half of banner suppression: what was recorded, how it is
//! persisted, which apps are left alone and what restoring does. Plain data,
//! unit-tested; `registry.rs` reads and writes the real values.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context as _};
use serde::{Deserialize, Serialize};

/// Version of the state file layout.
pub const STATE_VERSION: u32 = 1;

/// File name of the state file under `%LOCALAPPDATA%\wiri`.
pub const STATE_FILE_NAME: &str = "shell-banners-state.json";

/// The longest AppUserModelID Windows accepts.
const MAX_AUMID_LEN: usize = 128;

/// One app whose banner setting was turned off.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// The app's AppUserModelID: the name of its key under `Settings`.
    pub app_id: String,
    /// `ShowBanner` before it was set to 0; `None` when it was absent (on).
    pub previous: Option<u32>,
}

/// Every app whose banner was turned off, with its previous value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedState {
    pub version: u32,
    pub apps: Vec<Record>,
    /// Process that wrote the file, for diagnostics.
    #[serde(default)]
    pub pid: u32,
}

impl Default for SavedState {
    fn default() -> Self {
        Self {
            version: STATE_VERSION,
            apps: Vec::new(),
            pid: std::process::id(),
        }
    }
}

impl SavedState {
    pub fn contains(&self, app_id: &str) -> bool {
        self.apps
            .iter()
            .any(|r| r.app_id.eq_ignore_ascii_case(app_id))
    }

    pub fn to_json(&self) -> anyhow::Result<String> {
        Ok(serde_json::to_string_pretty(self)?)
    }

    pub fn from_json(text: &str) -> anyhow::Result<Self> {
        let state: Self = serde_json::from_str(text).context("parsing the banner state file")?;
        if state.version != STATE_VERSION {
            bail!(
                "banner state file has version {}, expected {STATE_VERSION}",
                state.version
            );
        }
        Ok(state)
    }
}

/// `%LOCALAPPDATA%\wiri\shell-banners-state.json`.
pub fn state_file_path() -> anyhow::Result<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is not set")?;
    Ok(state_file_in(Path::new(&base)))
}

pub fn state_file_in(local_app_data: &Path) -> PathBuf {
    local_app_data.join("wiri").join(STATE_FILE_NAME)
}

/// Write the state file, creating its directory. Written to a temporary file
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

/// Why an app's banner is left alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skip {
    /// The key name is not an AppUserModelID (empty, too long, spaces or a
    /// path separator), so it is not an app, and a `\` would address
    /// another key.
    NotAnAumid,
    /// wiri's own: the shell does not hide what it raises itself.
    Own,
    /// The user keeps this app out of the notification centre
    /// (`ShowInActionCenter` = 0): its toasts never reach the listener, so the
    /// banner is the only place they appear.
    NotInCentre,
}

/// Whether to leave `app_id`'s banner alone. `show_in_action_center` is that
/// app's `ShowInActionCenter` value.
pub fn skip_reason(app_id: &str, show_in_action_center: Option<u32>) -> Option<Skip> {
    if !is_aumid_shaped(app_id) {
        return Some(Skip::NotAnAumid);
    }
    if is_own(app_id) {
        return Some(Skip::Own);
    }
    if show_in_action_center == Some(0) {
        return Some(Skip::NotInCentre);
    }
    None
}

/// An AppUserModelID: 1..=128 characters, no whitespace, no control
/// characters, no `\` or `/` (a key name with `\` would be a nested key).
pub fn is_aumid_shaped(app_id: &str) -> bool {
    !app_id.is_empty()
        && app_id.chars().count() <= MAX_AUMID_LEN
        && !app_id
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '\\' || c == '/')
}

/// `wiri`, `wiri.*`, `wiri-*`, `wiri_*` (any case): the names wiri would give
/// itself.
fn is_own(app_id: &str) -> bool {
    let lower = app_id.to_ascii_lowercase();
    match lower.strip_prefix("wiri") {
        Some(rest) => rest.is_empty() || rest.starts_with(['.', '-', '_']),
        None => false,
    }
}

/// What restoring one app does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreAction {
    /// Write nothing: the value is no longer the 0 we wrote (the user turned
    /// the banner back on, or the app's key went away), or 0 was the user's
    /// own value.
    Leave,
    /// The value was absent: delete it.
    Delete,
    /// Put back this value.
    Set(u32),
}

/// `previous` is what was recorded, `current` what the value is now.
pub fn restore_action(previous: Option<u32>, current: Option<u32>) -> RestoreAction {
    if current != Some(0) {
        return RestoreAction::Leave;
    }
    match previous {
        Some(0) => RestoreAction::Leave,
        Some(v) => RestoreAction::Set(v),
        None => RestoreAction::Delete,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_round_trip_and_checks() {
        let s = SavedState {
            apps: vec![
                Record {
                    app_id: "Contoso.App".into(),
                    previous: None,
                },
                Record {
                    app_id: "Helium".into(),
                    previous: Some(1),
                },
            ],
            ..Default::default()
        };
        assert_eq!(SavedState::from_json(&s.to_json().unwrap()).unwrap(), s);

        let mut other = s.clone();
        other.version = 9;
        assert!(SavedState::from_json(&other.to_json().unwrap()).is_err());
        assert!(SavedState::from_json("{nope").is_err());
        let no_pid = SavedState::from_json(r#"{"version":1,"apps":[]}"#).unwrap();
        assert_eq!(no_pid.pid, 0);
    }

    #[test]
    fn contains_ignores_case() {
        let s = SavedState {
            apps: vec![Record {
                app_id: "Contoso.App".into(),
                previous: None,
            }],
            ..Default::default()
        };
        assert!(s.contains("contoso.app"));
        assert!(!s.contains("Contoso"));
    }

    #[test]
    fn skips() {
        assert_eq!(skip_reason("com.squirrel.Discord.Discord", None), None);
        assert_eq!(skip_reason("Helium", Some(1)), None);
        assert_eq!(
            skip_reason("Windows.SystemToast.AutoPlay", None),
            None,
            "system toasts are real toasts the shell shows"
        );
        assert_eq!(skip_reason("", None), Some(Skip::NotAnAumid));
        assert_eq!(skip_reason("has space", None), Some(Skip::NotAnAumid));
        assert_eq!(
            skip_reason(
                r"{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe",
                None
            ),
            Some(Skip::NotAnAumid)
        );
        assert_eq!(skip_reason(&"x".repeat(129), None), Some(Skip::NotAnAumid));
        assert_eq!(skip_reason(&"x".repeat(128), None), None);
        assert_eq!(skip_reason("wiri", None), Some(Skip::Own));
        assert_eq!(skip_reason("Wiri.Shell", None), Some(Skip::Own));
        assert_eq!(skip_reason("wiri-shell", None), Some(Skip::Own));
        assert_eq!(skip_reason("WiriShellProbe.Test", None), None);
        assert_eq!(skip_reason("Contoso.App", Some(0)), Some(Skip::NotInCentre));
    }

    #[test]
    fn restore_only_undoes_our_zero() {
        use RestoreAction::*;
        assert_eq!(restore_action(None, Some(0)), Delete);
        assert_eq!(restore_action(Some(1), Some(0)), Set(1));
        assert_eq!(restore_action(Some(0), Some(0)), Leave);
        // The user turned it back on (Settings writes 1 or deletes the value).
        assert_eq!(restore_action(None, Some(1)), Leave);
        assert_eq!(restore_action(Some(1), None), Leave);
        assert_eq!(restore_action(None, None), Leave);
    }

    #[test]
    fn state_file_write_read_remove() {
        let dir = std::env::temp_dir().join(format!(
            "wiri-shell-banners-state-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let path = state_file_in(&dir);
        assert_eq!(path, dir.join("wiri").join(STATE_FILE_NAME));
        assert_eq!(read_state(&path).unwrap(), None);
        remove_state(&path).unwrap();

        let s = SavedState::default();
        write_state(&path, &s).unwrap();
        assert_eq!(read_state(&path).unwrap(), Some(s));
        assert!(!path.with_extension("json.tmp").exists());
        remove_state(&path).unwrap();
        assert_eq!(read_state(&path).unwrap(), None);

        std::fs::write(&path, "garbage").unwrap();
        assert!(read_state(&path).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
