//! Which apps the launcher started, and when: the frecency that breaks ties
//! between equally good matches and fills the list for an empty query.
//!
//! Kept in `%LOCALAPPDATA%\wiri\launcher-history.json` (written to a
//! temporary file and renamed over), keyed by the app's parsing name. Read
//! when the launcher opens, written after a launch; never otherwise.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use serde::{Deserialize, Serialize};

/// Version of the file layout.
pub const VERSION: u32 = 1;
/// File name under `%LOCALAPPDATA%\wiri`.
pub const FILE_NAME: &str = "launcher-history.json";
/// At most this many apps are kept (the least frecent go first).
pub const MAX_APPS: usize = 300;

const DAY: u64 = 24 * 60 * 60;

/// One app's launches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Uses {
    pub count: u32,
    /// The last launch, Unix seconds.
    pub last: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct History {
    pub version: u32,
    pub apps: BTreeMap<String, Uses>,
}

impl Default for History {
    fn default() -> Self {
        History {
            version: VERSION,
            apps: BTreeMap::new(),
        }
    }
}

/// How much a launch counts by its age: recent use weighs more, as in
/// Firefox's frecency buckets.
fn recency_weight(age_secs: u64) -> u32 {
    match age_secs / DAY {
        0..4 => 100,
        4..14 => 70,
        14..31 => 50,
        31..90 => 30,
        _ => 10,
    }
}

impl History {
    /// Record a launch of `id` at `now` (Unix seconds).
    pub fn record(&mut self, id: &str, now: u64) {
        let uses = self.apps.entry(id.to_string()).or_insert(Uses {
            count: 0,
            last: now,
        });
        uses.count = uses.count.saturating_add(1).min(10_000);
        uses.last = uses.last.max(now);
        if self.apps.len() > MAX_APPS {
            self.prune(now);
        }
    }

    /// 0 for an app never launched; otherwise launches times a weight for
    /// how recent the last one was.
    pub fn frecency(&self, id: &str, now: u64) -> u32 {
        self.apps.get(id).map_or(0, |u| {
            u.count
                .saturating_mul(recency_weight(now.saturating_sub(u.last)))
        })
    }

    /// Keep the [`MAX_APPS`] most frecent.
    fn prune(&mut self, now: u64) {
        let mut ranked: Vec<(String, u32)> = self
            .apps
            .keys()
            .map(|id| (id.clone(), self.frecency(id, now)))
            .collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        for (id, _) in ranked.into_iter().skip(MAX_APPS) {
            self.apps.remove(&id);
        }
    }

    pub fn to_json(&self) -> anyhow::Result<String> {
        Ok(serde_json::to_string_pretty(self)?)
    }

    pub fn from_json(text: &str) -> anyhow::Result<Self> {
        let history: History =
            serde_json::from_str(text).context("parsing the launcher history")?;
        anyhow::ensure!(
            history.version == VERSION,
            "launcher history has version {}, expected {VERSION}",
            history.version
        );
        Ok(history)
    }

    /// The history in `path`; empty when the file is missing or unreadable
    /// (logged: losing the ordering is better than refusing to open).
    pub fn load(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => History::from_json(&text).unwrap_or_else(|e| {
                tracing::warn!("ignoring {}: {e:#}", path.display());
                History::default()
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => History::default(),
            Err(e) => {
                tracing::warn!("reading {}: {e}", path.display());
                History::default()
            }
        }
    }

    /// Write to `path` (temporary file, then renamed over).
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, self.to_json()?)
            .with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::rename(&tmp, path).with_context(|| format!("renaming to {}", path.display()))
    }
}

/// `%LOCALAPPDATA%\wiri\launcher-history.json`.
pub fn path() -> anyhow::Result<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is not set")?;
    Ok(Path::new(&base).join("wiri").join(FILE_NAME))
}

/// Now, as Unix seconds.
pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;

    #[test]
    fn frecency_counts_and_ages() {
        let mut h = History::default();
        assert_eq!(h.frecency("a", NOW), 0);
        h.record("a", NOW);
        h.record("a", NOW);
        assert_eq!(h.frecency("a", NOW), 200);
        assert_eq!(h.frecency("a", NOW + 5 * DAY), 140);
        assert_eq!(h.frecency("a", NOW + 20 * DAY), 100);
        assert_eq!(h.frecency("a", NOW + 60 * DAY), 60);
        assert_eq!(h.frecency("a", NOW + 400 * DAY), 20);
        // A clock that went backwards counts as "just now".
        assert_eq!(h.frecency("a", NOW - DAY), 200);
        // Ten launches a year ago weigh as much as one today.
        h.record("b", NOW + 400 * DAY);
        for _ in 0..8 {
            h.record("a", NOW);
        }
        assert_eq!(h.frecency("a", NOW + 400 * DAY), 100);
        assert_eq!(h.frecency("b", NOW + 400 * DAY), 100);
    }

    #[test]
    fn the_last_launch_only_moves_forward() {
        let mut h = History::default();
        h.record("a", NOW);
        h.record("a", NOW - 100);
        assert_eq!(
            h.apps["a"],
            Uses {
                count: 2,
                last: NOW
            }
        );
    }

    #[test]
    fn pruned_to_the_most_frecent() {
        let mut h = History::default();
        for i in 0..MAX_APPS {
            h.record(&format!("app{i:03}"), NOW - 200 * DAY);
        }
        h.record("fresh", NOW);
        assert_eq!(h.apps.len(), MAX_APPS);
        assert!(h.apps.contains_key("fresh"));
    }

    #[test]
    fn file_round_trip_and_bad_files() {
        let dir =
            std::env::temp_dir().join(format!("wiri-launcher-history-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("wiri").join(FILE_NAME);
        assert_eq!(History::load(&path), History::default(), "missing: empty");

        let mut h = History::default();
        h.record("Microsoft.WindowsCalculator_8wekyb3d8bbwe!App", NOW);
        h.save(&path).unwrap();
        assert_eq!(History::load(&path), h);
        assert!(!path.with_extension("json.tmp").exists());

        std::fs::write(&path, "{nope").unwrap();
        assert_eq!(History::load(&path), History::default());
        std::fs::write(&path, r#"{"version":9,"apps":{}}"#).unwrap();
        assert_eq!(History::load(&path), History::default());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
