//! Last-fired state per automation, persisted under the XDG state dir.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};

/// What happened the last time an automation's slot was taken.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub last_fired: DateTime<FixedOffset>,
    pub last_outcome: String,
    pub last_outcome_at: DateTime<FixedOffset>,
}

/// Automation name → its last-fired entry.
pub type State = BTreeMap<String, Entry>;

/// `$XDG_STATE_HOME/karazhan/automations.toml`, falling back to
/// `~/.local/state/karazhan/automations.toml`.
pub fn default_path() -> Option<PathBuf> {
    path_from(std::env::var_os("XDG_STATE_HOME"), std::env::var_os("HOME"))
}

fn path_from(xdg_state_home: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    let base = match xdg_state_home.filter(|x| !x.is_empty()) {
        Some(xdg) => PathBuf::from(xdg),
        None => PathBuf::from(home?).join(".local").join("state"),
    };
    Some(base.join("karazhan").join("automations.toml"))
}

/// Read the state file.  Missing → empty; malformed → warning + empty.
pub fn load(path: &Path) -> State {
    let Ok(text) = std::fs::read_to_string(path) else {
        return State::new();
    };
    toml::from_str(&text).unwrap_or_else(|e| {
        tracing::warn!("automations: malformed state {} ({e})", path.display());
        State::new()
    })
}

/// Record that `name` took `slot`, with `outcome`, at `at`.  Written to a
/// temp file and renamed so a crash never leaves a half-written state.
pub fn record(
    path: &Path,
    name: &str,
    slot: DateTime<FixedOffset>,
    outcome: &str,
    at: DateTime<FixedOffset>,
) -> Result<()> {
    let mut state = load(path);
    state.insert(
        name.to_string(),
        Entry {
            last_fired: slot,
            last_outcome: outcome.to_string(),
            last_outcome_at: at,
        },
    );
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, toml::to_string(&state)?)
        .with_context(|| format!("cannot write {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("cannot replace {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(h: u32) -> DateTime<FixedOffset> {
        FixedOffset::east_opt(-3 * 3600)
            .unwrap()
            .with_ymd_and_hms(2026, 6, 15, h, 0, 0)
            .unwrap()
    }

    #[test]
    fn round_trip_in_tempdir() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("automations.toml");
        assert!(load(&path).is_empty());

        record(&path, "scout", at(9), "started", at(10)).unwrap();
        record(&path, "my.job", at(13), "error: unknown project", at(13)).unwrap();
        record(&path, "scout", at(11), "started", at(11)).unwrap();

        let state = load(&path);
        assert_eq!(state.len(), 2);
        assert_eq!(
            state["scout"],
            Entry {
                last_fired: at(11),
                last_outcome: "started".to_string(),
                last_outcome_at: at(11),
            }
        );
        assert_eq!(state["my.job"].last_outcome, "error: unknown project");
    }

    #[test]
    fn malformed_state_reads_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("automations.toml");
        std::fs::write(&path, "not { toml").unwrap();
        assert!(load(&path).is_empty());
    }

    #[test]
    fn path_prefers_xdg_state_home() {
        assert_eq!(
            path_from(Some("/x".into()), Some("/h".into())),
            Some(PathBuf::from("/x/karazhan/automations.toml"))
        );
        assert_eq!(
            path_from(Some("".into()), Some("/h".into())),
            Some(PathBuf::from("/h/.local/state/karazhan/automations.toml"))
        );
        assert_eq!(path_from(None, None), None);
    }
}
