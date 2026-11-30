//! Child-only environment overrides. Never modify wiri's process environment:
//! that would race other threads and would change config/include resolution.
//!
//! All launchers take one snapshot per launch, including executable/shell lookup.
//! Windows variable names are case-insensitive; inherited UTF-16 (including lone
//! surrogates and drive-current-directory entries) is preserved without a UTF-8
//! round trip. Configured entries are authoritative over per-call additions.

use anyhow::{bail, Result};
use parking_lot::RwLock;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::OsStrExt;

/// `None` removes an inherited variable; `Some("")` sets an empty value.
pub type Environment = BTreeMap<String, Option<String>>;

static CHILD_ENV: RwLock<Environment> = RwLock::new(BTreeMap::new());

// Use Windows' ordinal, locale-independent comparison, not Unicode lowercasing
// (which can expand a character and does not match Windows variable lookup).
#[link(name = "kernel32")]
extern "system" {
    fn CompareStringOrdinal(
        left: *const u16,
        left_len: i32,
        right: *const u16,
        right_len: i32,
        ignore_case: i32,
    ) -> i32;
}

fn compare_names(left: &OsStr, right: &OsStr) -> Ordering {
    let left: Vec<_> = left.encode_wide().collect();
    let right: Vec<_> = right.encode_wide().collect();
    compare_wide(&left, &right)
}

/// [`compare_names`] on names that are already UTF-16, so a snapshot can encode each name
/// once instead of twice per comparison.
fn compare_wide(left: &[u16], right: &[u16]) -> Ordering {
    // Environment names cannot approach i32::MAX UTF-16 code units.
    let result = unsafe {
        CompareStringOrdinal(
            left.as_ptr(),
            left.len() as i32,
            right.as_ptr(),
            right.len() as i32,
            1,
        )
    };
    debug_assert!((1..=3).contains(&result));
    result.cmp(&2)
}

/// Use the same Windows identity for config merging and executable lookup.
pub fn names_equal(left: &str, right: &str) -> bool {
    compare_names(OsStr::new(left), OsStr::new(right)) == Ordering::Equal
}

pub fn validate_entry(name: &str, value: Option<&str>) -> Result<()> {
    if name.is_empty() || name.contains(['=', '\0']) {
        bail!("environment variable name must be nonempty and contain neither '=' nor NUL");
    }
    if value.is_some_and(|value| value.contains('\0')) {
        bail!("environment variable {name:?} contains NUL");
    }
    Ok(())
}

pub fn validate(environment: &Environment) -> Result<()> {
    let mut names: Vec<&str> = Vec::new();
    for (name, value) in environment {
        validate_entry(name, value.as_deref())?;
        if names
            .iter()
            .any(|other| compare_names(OsStr::new(other), OsStr::new(name)) == Ordering::Equal)
        {
            bail!("duplicate Windows environment variable {name:?} (names are case-insensitive)");
        }
        names.push(name);
    }
    Ok(())
}

/// Publish only after a successful config load, before startup commands and on
/// successful reloads. Validation failure leaves the previous map untouched.
pub fn configure(environment: &Environment) -> Result<()> {
    validate(environment)?;
    *CHILD_ENV.write() = environment.clone();
    Ok(())
}

/// ShellExecute's UAC broker cannot accept a custom environment. Its launcher
/// must refuse configured overrides rather than silently bypass this contract.
pub(super) fn has_overrides() -> bool {
    !CHILD_ENV.read().is_empty()
}

/// One variable of a [`ChildEnvironment`], its name kept as UTF-16 too: every comparison
/// and the environment block use that form, and encoding it once per snapshot (instead
/// of twice per comparison) is what keeps a launch from stalling the hotkey thread.
#[derive(Debug, Clone)]
struct Entry {
    wide: Vec<u16>,
    value: OsString,
}

#[derive(Debug, Clone)]
pub(super) struct ChildEnvironment {
    /// Sorted with [`compare_wide`], one entry per (case-insensitive) name.
    entries: Vec<Entry>,
}

impl ChildEnvironment {
    pub(super) fn capture() -> Self {
        Self::capture_with(&[]).expect("an empty per-launch environment is valid")
    }

    pub(super) fn capture_with(extra: &[(String, String)]) -> Result<Self> {
        for (name, value) in extra {
            validate_entry(name, Some(value))?;
        }
        // Read the configured map in place: a reload replaces it whole, so a launch sees
        // either the old or the new map, as it did with a clone.
        let configured = CHILD_ENV.read();
        Ok(Self::from_entries(std::env::vars_os(), extra, &configured))
    }

    /// Inherited variables, then `extra`, then `configured`: a later assignment to a name
    /// (compared the Windows way, ignoring case) replaces every earlier one, takes its
    /// spelling, and `None` removes it.
    pub(super) fn from_entries(
        inherited: impl IntoIterator<Item = (OsString, OsString)>,
        extra: &[(String, String)],
        configured: &Environment,
    ) -> Self {
        let mut assignments: Vec<(Vec<u16>, Option<OsString>)> = inherited
            .into_iter()
            .map(|(name, value)| (name, Some(value)))
            .chain(
                extra
                    .iter()
                    .map(|(name, value)| (name.into(), Some(value.into()))),
            )
            .chain(
                configured
                    .iter()
                    .map(|(name, value)| (name.into(), value.as_ref().map(OsString::from))),
            )
            .map(|(name, value): (OsString, Option<OsString>)| {
                (name.encode_wide().collect(), value)
            })
            .collect();
        // A stable sort keeps the assignments to one name in the order they were made, and
        // names that compare equal end up next to each other: the last of each run wins.
        // This is the result the old remove-then-append over every earlier entry gave, in
        // O(n log n) comparisons instead of O(n²).
        assignments.sort_by(|(a, ..), (b, ..)| compare_wide(a, b));
        let mut entries = Vec::with_capacity(assignments.len());
        let mut assignments = assignments.into_iter().peekable();
        while let Some(mut last) = assignments.next() {
            while let Some(next) =
                assignments.next_if(|next| compare_wide(&last.0, &next.0).is_eq())
            {
                last = next;
            }
            let (wide, value) = last;
            if let Some(value) = value {
                entries.push(Entry { wide, value });
            }
        }
        Self { entries }
    }

    pub(super) fn get(&self, name: &str) -> Option<&OsStr> {
        let wide: Vec<u16> = OsStr::new(name).encode_wide().collect();
        self.entries
            .binary_search_by(|entry| compare_wide(&entry.wide, &wide))
            .ok()
            .map(|index| self.entries[index].value.as_os_str())
    }

    /// Sorted, case-insensitive UTF-16 `name=value\0...\0\0` block for
    /// CREATE_UNICODE_ENVIRONMENT. Even an empty block has two terminators.
    pub(super) fn to_block(&self) -> Vec<u16> {
        let mut result = Vec::new();
        for entry in &self.entries {
            result.extend_from_slice(&entry.wide);
            result.push(b'=' as u16);
            result.extend(entry.value.encode_wide());
            result.push(0);
        }
        if result.is_empty() {
            result.push(0);
        }
        result.push(0);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::ffi::OsStringExt;

    #[test]
    fn overrides_remove_and_empty_are_case_insensitive() {
        let inherited = [("Path", "old"), ("REMOVE", "old"), ("kept", "base")]
            .map(|(key, value)| (key.into(), value.into()));
        let configured = BTreeMap::from([
            ("PATH".into(), Some("new".into())),
            ("remove".into(), None),
            ("EMPTY".into(), Some(String::new())),
        ]);
        let snapshot = ChildEnvironment::from_entries(
            inherited,
            &[("path".into(), "per-call".into())],
            &configured,
        );
        assert_eq!(snapshot.get("pAtH"), Some(OsStr::new("new")));
        assert_eq!(snapshot.get("remove"), None);
        assert_eq!(snapshot.get("empty"), Some(OsStr::new("")));
        assert_eq!(snapshot.get("kept"), Some(OsStr::new("base")));
        let block = String::from_utf16(&snapshot.to_block()).unwrap();
        assert_eq!(block, "EMPTY=\0kept=base\0PATH=new\0\0");
    }

    #[test]
    fn preserves_utf16_unicode_and_drive_entries() {
        let raw = OsString::from_wide(&[0xd800]);
        let snapshot = ChildEnvironment::from_entries(
            [
                ("=C:".into(), "C:\\work".into()),
                ("raw".into(), raw.clone()),
            ],
            &[],
            &BTreeMap::from([("日本語".into(), Some("hello 🦀".into()))]),
        );
        assert_eq!(snapshot.get("raw"), Some(raw.as_os_str()));
        assert_eq!(snapshot.get("日本語"), Some(OsStr::new("hello 🦀")));
        assert!(snapshot.to_block().contains(&0xd800));
        assert!(snapshot
            .to_block()
            .starts_with(&"=C:=C:\\work\0".encode_utf16().collect::<Vec<_>>()));
    }

    #[test]
    fn empty_block_is_double_terminated() {
        let snapshot = ChildEnvironment::from_entries([], &[], &Environment::new());
        assert_eq!(snapshot.to_block(), [0, 0]);
    }

    #[test]
    fn validates_entries_and_windows_duplicates() {
        for name in ["", "A=B", "A\0B"] {
            assert!(validate_entry(name, Some("value")).is_err());
        }
        assert!(validate_entry("NAME", Some("a\0b")).is_err());
        assert!(validate_entry("NAME", None).is_ok());
        assert!(validate(&BTreeMap::from([
            ("Path".into(), None),
            ("PATH".into(), Some("new".into()))
        ]))
        .is_err());
    }

    /// The merge as it was written before snapshots kept UTF-16 names: remove every entry
    /// of the same name, append, then sort.  The sorted merge must give the same block.
    fn reference_block(
        inherited: &[(OsString, OsString)],
        extra: &[(String, String)],
        configured: &Environment,
    ) -> Vec<u16> {
        let mut entries: Vec<(OsString, OsString)> = Vec::new();
        let mut set = |name: OsString, value: Option<OsString>| {
            entries.retain(|(other, _)| compare_names(other, &name) != Ordering::Equal);
            if let Some(value) = value {
                entries.push((name, value));
            }
        };
        for (name, value) in inherited {
            set(name.clone(), Some(value.clone()));
        }
        for (name, value) in extra {
            set(name.into(), Some(value.into()));
        }
        for (name, value) in configured {
            set(name.into(), value.as_ref().map(OsString::from));
        }
        entries.sort_by(|(a, _), (b, _)| compare_names(a, b));
        let mut block = Vec::new();
        for (name, value) in &entries {
            block.extend(name.encode_wide());
            block.push(b'=' as u16);
            block.extend(value.encode_wide());
            block.push(0);
        }
        if block.is_empty() {
            block.push(0);
        }
        block.push(0);
        block
    }

    #[test]
    fn the_sorted_merge_matches_remove_then_append_for_every_case_mix() {
        let names = [
            "Path", "PATH", "path", "PathExt", "=C:", "=D:", "ä", "Ä", "z", "Z_", "a-b", "A-B",
        ];
        let os = |text: &str| OsString::from(text);
        // Duplicate inherited names (a hand-built parent block), later overrides by
        // `extra`, removals and empty values in `configured`, in several rotations so each
        // name is in turn first and last.
        for rotation in 0..names.len() {
            let rotated: Vec<&str> = names
                .iter()
                .cycle()
                .skip(rotation)
                .take(names.len())
                .copied()
                .collect();
            let inherited: Vec<(OsString, OsString)> = rotated
                .iter()
                .enumerate()
                .map(|(i, name)| (os(name), os(&format!("inherited-{i}"))))
                .collect();
            let extra: Vec<(String, String)> = rotated
                .iter()
                .step_by(3)
                .map(|name| (name.to_lowercase(), format!("extra-{name}")))
                .collect();
            let mut configured = Environment::new();
            for (i, name) in rotated.iter().enumerate().skip(1).step_by(4) {
                let value = match i % 3 {
                    0 => None,
                    1 => Some(String::new()),
                    _ => Some(format!("configured-{name}")),
                };
                configured.insert(name.to_uppercase(), value);
            }
            let snapshot = ChildEnvironment::from_entries(inherited.clone(), &extra, &configured);
            assert_eq!(
                snapshot.to_block(),
                reference_block(&inherited, &extra, &configured),
                "rotation {rotation}"
            );
            for name in names {
                let expected = reference_lookup(&inherited, &extra, &configured, name);
                assert_eq!(snapshot.get(name), expected.as_deref(), "{name}");
            }
        }
        // The live process environment merges the same way.
        let live: Vec<_> = std::env::vars_os().collect();
        let configured = Environment::from([("path".into(), Some("x".into()))]);
        assert_eq!(
            ChildEnvironment::from_entries(live.clone(), &[], &configured).to_block(),
            reference_block(&live, &[], &configured)
        );
    }

    fn reference_lookup(
        inherited: &[(OsString, OsString)],
        extra: &[(String, String)],
        configured: &Environment,
        name: &str,
    ) -> Option<OsString> {
        let mut found = None;
        let same = |other: &OsStr| names_equal(&other.to_string_lossy(), name);
        for (other, value) in inherited {
            if same(other) {
                found = Some(value.clone());
            }
        }
        for (other, value) in extra {
            if same(OsStr::new(other)) {
                found = Some(OsString::from(value));
            }
        }
        for (other, value) in configured {
            if same(OsStr::new(other)) {
                found = value.as_ref().map(OsString::from);
            }
        }
        found
    }

    #[test]
    fn snapshots_do_not_mutate_the_parent() {
        let before = std::env::var_os("PATH");
        let configured = BTreeMap::from([("PATH".into(), None)]);
        let snapshot = ChildEnvironment::from_entries(std::env::vars_os(), &[], &configured);
        assert!(snapshot.get("PATH").is_none());
        assert_eq!(std::env::var_os("PATH"), before);
    }
}
