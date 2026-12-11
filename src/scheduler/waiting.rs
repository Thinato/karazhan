use std::path::{Path, PathBuf};

use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};

use super::trigger::Trigger;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Waiting {
    pub automation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    pub since: DateTime<FixedOffset>,
}

impl Waiting {
    pub fn trigger(&self) -> Trigger {
        Trigger {
            input: self.input.clone(),
            key: self.key.clone(),
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct File {
    #[serde(default)]
    waiting: Vec<Waiting>,
}

pub fn path(state_path: &Path) -> PathBuf {
    state_path.with_file_name("automation-waiting.toml")
}

/// DISCLAIMER: a file that does not parse is reported without its text, which
/// holds trigger inputs, and reads as empty.
pub fn load(path: &Path) -> Vec<Waiting> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    match toml::from_str::<File>(&text) {
        Ok(f) => f.waiting,
        Err(_) => {
            tracing::warn!(
                "automations: the wait list {} does not parse",
                path.display()
            );
            Vec::new()
        }
    }
}

pub fn save(path: &Path, waiting: &[Waiting]) -> Result<(), String> {
    let text = toml::to_string(&File {
        waiting: waiting.to_vec(),
    })
    .map_err(|e| e.to_string())?;
    crate::mcp::write_atomic(path, &text)
}

pub fn count(waiting: &[Waiting], automation: &str) -> u32 {
    let n = waiting
        .iter()
        .filter(|w| w.automation == automation)
        .count();
    u32::try_from(n).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn round_trip_keeps_order_and_stays_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = path(&dir.path().join("automations.toml"));
        assert_eq!(load(&path), Vec::new());
        let since = DateTime::parse_from_rfc3339("2026-06-15T09:00:00-03:00").unwrap();
        let list = vec![
            Waiting {
                automation: "reply".into(),
                key: Some("t.1".into()),
                input: Some("line one\n\"quoted\" ''' and more".into()),
                since,
            },
            Waiting {
                automation: "digest".into(),
                key: None,
                input: None,
                since,
            },
        ];
        save(&path, &list).unwrap();
        assert_eq!(load(&path), list);
        assert_eq!(count(&list, "reply"), 1);
        assert_eq!(count(&list, "other"), 0);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        std::fs::write(&path, "not [toml").unwrap();
        assert_eq!(load(&path), Vec::new());
    }
}
