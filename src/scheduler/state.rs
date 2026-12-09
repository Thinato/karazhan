//! Last-fired state per automation, persisted under the XDG state dir.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};
use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};

/// What happened the last time an automation's slot was taken.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// Last scheduled slot taken; manual runs leave it unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_fired: Option<DateTime<FixedOffset>>,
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

/// Serialises read-modify-write of the state file between the scheduler tick
/// and manual runs, which would otherwise drop each other's updates.
static WRITE_LOCK: Mutex<()> = Mutex::new(());

/// Record `outcome` for `name` at `at`, and `slot` as its last fired slot when
/// given (`None` keeps the previous one).  Written to a temp file and renamed
/// so a crash never leaves a half-written state.
pub fn record(
    path: &Path,
    name: &str,
    slot: Option<DateTime<FixedOffset>>,
    outcome: &str,
    at: DateTime<FixedOffset>,
) -> Result<()> {
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut state = load(path);
    let last_fired = slot.or_else(|| state.get(name).and_then(|e| e.last_fired));
    state.insert(
        name.to_string(),
        Entry {
            last_fired,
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

        record(&path, "scout", Some(at(9)), "started", at(10)).unwrap();
        record(
            &path,
            "my.job",
            Some(at(13)),
            "error: unknown project",
            at(13),
        )
        .unwrap();
        record(&path, "scout", Some(at(11)), "started", at(11)).unwrap();

        let state = load(&path);
        assert_eq!(state.len(), 2);
        assert_eq!(
            state["scout"],
            Entry {
                last_fired: Some(at(11)),
                last_outcome: "started".to_string(),
                last_outcome_at: at(11),
            }
        );
        assert_eq!(state["my.job"].last_outcome, "error: unknown project");
    }

    #[test]
    fn manual_record_keeps_last_fired() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("automations.toml");
        record(&path, "fresh", None, "manual run: started", at(8)).unwrap();
        record(&path, "scout", Some(at(9)), "started", at(9)).unwrap();
        record(&path, "scout", None, "manual run: started", at(12)).unwrap();

        let state = load(&path);
        assert_eq!(state["fresh"].last_fired, None);
        assert_eq!(state["scout"].last_fired, Some(at(9)));
        assert_eq!(state["scout"].last_outcome, "manual run: started");
        assert_eq!(state["scout"].last_outcome_at, at(12));
    }

    #[test]
    fn concurrent_manual_records_never_restore_a_stale_last_fired() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("automations.toml");
        let slot = |i: i64| at(0) + chrono::TimeDelta::minutes(i);
        std::thread::scope(|s| {
            s.spawn(|| {
                for _ in 0..500 {
                    record(&path, "scout", None, "manual run: started", at(0)).unwrap();
                    std::thread::yield_now();
                }
            });
            for i in 1..=500 {
                record(&path, "scout", Some(slot(i)), "started", at(0)).unwrap();
                assert_eq!(
                    load(&path).get("scout").and_then(|e| e.last_fired),
                    Some(slot(i)),
                    "a manual record wrote back an older last_fired"
                );
                std::thread::yield_now();
            }
        });
        assert_eq!(load(&path)["scout"].last_fired, Some(slot(500)));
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
