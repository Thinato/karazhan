use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

const MAX_TITLE: usize = 200;
const MAX_DETAILS: usize = 4000;
pub const KEPT_LOCAL: &str = "kept-local";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Bug,
    Feature,
    Friction,
    Unexpected,
}

impl Kind {
    pub fn parse(s: &str) -> Option<Self> {
        serde_json::from_value(serde_json::Value::String(s.to_string())).ok()
    }

    fn as_str(self) -> &'static str {
        match self {
            Kind::Bug => "bug",
            Kind::Feature => "feature",
            Kind::Friction => "friction",
            Kind::Unexpected => "unexpected",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Agent,
    Auto,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub ts: DateTime<Utc>,
    pub kind: Kind,
    pub title: String,
    pub details: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    pub source: Source,
    pub karazhan_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
}

impl Entry {
    pub fn new(kind: Kind, source: Source, title: &str, details: &str) -> Self {
        Entry {
            ts: Utc::now(),
            kind,
            title: truncate(title.trim(), MAX_TITLE),
            details: truncate(details.trim(), MAX_DETAILS),
            tool: None,
            source,
            karazhan_version: env!("CARGO_PKG_VERSION").to_string(),
            project: None,
            worktree: None,
        }
    }

    /// DISCLAIMER: the title is the normalized first line, so the same failure
    /// from another worktree or with another id shares the key.
    pub fn auto(tool: &str, error: &str) -> Self {
        let first = error.lines().next().unwrap_or_default();
        let mut e = Entry::new(Kind::Unexpected, Source::Auto, &normalize(first), error);
        e.tool = Some(tool.to_string());
        e
    }

    pub fn key(&self) -> String {
        key(self.kind, self.tool.as_deref(), &self.title)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Mark {
    pub to: String,
    pub at: DateTime<Utc>,
}

pub struct Store {
    inbox: PathBuf,
    triaged: PathBuf,
}

impl Store {
    pub fn default_location() -> Option<Self> {
        let state = crate::scheduler::state::default_path()?;
        Some(Self::in_dir(state.parent()?))
    }

    pub fn in_dir(dir: &Path) -> Self {
        Store {
            inbox: dir.join("feedback.jsonl"),
            triaged: dir.join("feedback-triaged.json"),
        }
    }

    /// DISCLAIMER: one `write` on an `O_APPEND` file, so lines from several
    /// MCP servers appending at once never interleave.
    pub fn append(&self, entry: &Entry) -> std::io::Result<()> {
        if let Some(dir) = self.inbox.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut line = serde_json::to_vec(entry)?;
        line.push(b'\n');
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.inbox)?
            .write_all(&line)
    }

    /// DISCLAIMER: skips unreadable lines, such as one cut short by a crash.
    pub fn entries(&self) -> std::io::Result<Vec<Entry>> {
        let text = match std::fs::read_to_string(&self.inbox) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        Ok(text
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect())
    }

    pub fn marks(&self) -> Result<BTreeMap<String, Mark>, String> {
        match std::fs::read_to_string(&self.triaged) {
            Ok(t) => serde_json::from_str(&t)
                .map_err(|e| format!("malformed {}: {e}", self.triaged.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(e) => Err(format!("cannot read {}: {e}", self.triaged.display())),
        }
    }

    /// DISCLAIMER: read-modify-write without a lock; one triage run marks at a
    /// time. Marking again moves `at`, which resets "seen again".
    pub fn mark(&self, key: &str, target: &str) -> Result<String, String> {
        let to = match target {
            "local" | KEPT_LOCAL => KEPT_LOCAL.to_string(),
            url if url.starts_with("https://") => url.to_string(),
            _ => return Err("the target must be an https:// issue url or `local`".into()),
        };
        let entries = self.entries().map_err(|e| e.to_string())?;
        if !entries.iter().any(|e| e.key() == key) {
            return Err(format!("no feedback with key `{key}`"));
        }
        let mut marks = self.marks()?;
        marks.insert(
            key.to_string(),
            Mark {
                to: to.clone(),
                at: Utc::now(),
            },
        );
        let text = serde_json::to_string_pretty(&marks).map_err(|e| e.to_string())?;
        crate::mcp::write_atomic(&self.triaged, &(text + "\n"))?;
        Ok(format!("marked {key} as {to}"))
    }

    pub fn rows(&self, all: bool) -> Result<Vec<Row>, String> {
        let entries = self.entries().map_err(|e| e.to_string())?;
        let mut rows = rows(&entries, &self.marks()?);
        if !all {
            rows.retain(|r| r.triaged.is_none() || r.seen_again > 0);
        }
        Ok(rows)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Row {
    pub key: String,
    pub kind: Kind,
    pub tool: Option<String>,
    pub title: String,
    pub sources: BTreeSet<&'static str>,
    pub count: usize,
    pub first_seen: DateTime<Utc>,
    pub last_seen: DateTime<Utc>,
    pub latest_details: String,
    pub versions: BTreeSet<String>,
    pub triaged: Option<Mark>,
    pub seen_again: usize,
}

pub fn rows(entries: &[Entry], marks: &BTreeMap<String, Mark>) -> Vec<Row> {
    let mut by_key: BTreeMap<String, Row> = BTreeMap::new();
    for e in entries {
        let key = e.key();
        let mark = marks.get(&key);
        let row = by_key.entry(key.clone()).or_insert_with(|| Row {
            key,
            kind: e.kind,
            tool: e.tool.clone(),
            title: e.title.clone(),
            sources: BTreeSet::new(),
            count: 0,
            first_seen: e.ts,
            last_seen: e.ts,
            latest_details: e.details.clone(),
            versions: BTreeSet::new(),
            triaged: mark.cloned(),
            seen_again: 0,
        });
        row.count += 1;
        row.sources.insert(match e.source {
            Source::Agent => "agent",
            Source::Auto => "auto",
        });
        row.versions.insert(e.karazhan_version.clone());
        row.first_seen = row.first_seen.min(e.ts);
        if e.ts >= row.last_seen {
            row.last_seen = e.ts;
            row.title = e.title.clone();
            row.latest_details = e.details.clone();
        }
        if mark.is_some_and(|m| e.ts > m.at) {
            row.seen_again += 1;
        }
    }
    let mut rows: Vec<Row> = by_key.into_values().collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r.last_seen));
    rows
}

pub fn cli_list(store: &Store, all: bool, json: bool) -> Result<String, String> {
    let rows = store.rows(all)?;
    if json {
        return serde_json::to_string_pretty(&rows).map_err(|e| e.to_string());
    }
    Ok(render(&rows))
}

pub fn render(rows: &[Row]) -> String {
    if rows.is_empty() {
        return "no feedback to triage".into();
    }
    rows.iter()
        .map(|r| {
            let mut s = format!(
                "{} {} {}x{} \"{}\"\n  {} .. {} from {} on v{}",
                r.key,
                r.kind.as_str(),
                r.count,
                r.tool
                    .as_deref()
                    .map(|t| format!(" [{t}]"))
                    .unwrap_or_default(),
                r.title,
                r.first_seen.format("%Y-%m-%d %H:%M"),
                r.last_seen.format("%Y-%m-%d %H:%M"),
                r.sources.iter().copied().collect::<Vec<_>>().join("+"),
                r.versions.iter().cloned().collect::<Vec<_>>().join(", v"),
            );
            if let Some(m) = &r.triaged {
                s += &format!("\n  triaged: {}", m.to);
                if r.seen_again > 0 {
                    s += &format!(", seen again {}x since triage", r.seen_again);
                }
            }
            if !r.latest_details.is_empty() {
                s += &format!("\n  latest: {}", truncate(&r.latest_details, 300));
            }
            s
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// DISCLAIMER: FNV-1a rather than `DefaultHasher`, whose output may change
/// between Rust releases; keys are persisted in the triaged file.
pub fn key(kind: Kind, tool: Option<&str>, title: &str) -> String {
    let text = format!(
        "{}\0{}\0{}",
        kind.as_str(),
        tool.unwrap_or_default(),
        normalize(title).to_lowercase()
    );
    let hash = text.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("{hash:016x}")[..12].to_string()
}

/// DISCLAIMER: a path holding a space is cut at the space; good enough for keys.
pub fn normalize(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let word_start =
            i == 0 || chars[i - 1].is_whitespace() || "\"'`([{=".contains(chars[i - 1]);
        let rest: String = chars[i..chars.len().min(i + 36)].iter().collect();
        if c.is_whitespace() {
            while i < chars.len() && chars[i].is_whitespace() {
                i += 1;
            }
            out.push(' ');
        } else if word_start && (c == '/' || rest.starts_with("~/")) {
            let end = (i..chars.len())
                .find(|&j| chars[j].is_whitespace() || "\"'`)]},;".contains(chars[j]))
                .unwrap_or(chars.len());
            let mut end_path = end;
            while end_path > i + 1 && ".:".contains(chars[end_path - 1]) {
                end_path -= 1;
            }
            out.push_str("<path>");
            i = end_path;
        } else if rest.len() == 36 && uuid::Uuid::parse_str(&rest).is_ok() {
            out.push_str("<id>");
            i += 36;
        } else if c.is_ascii_alphanumeric() {
            let end = (i..chars.len())
                .find(|&j| !chars[j].is_ascii_alphanumeric())
                .unwrap_or(chars.len());
            let run = &chars[i..end];
            if run.len() >= 7
                && run.iter().all(char::is_ascii_hexdigit)
                && run.iter().any(char::is_ascii_digit)
            {
                out.push_str("<id>");
            } else {
                let mut prev_digit = false;
                for &ch in run {
                    if ch.is_ascii_digit() {
                        if !prev_digit {
                            out.push_str("<n>");
                        }
                    } else {
                        out.push(ch);
                    }
                    prev_digit = ch.is_ascii_digit();
                }
            }
            i = end;
        } else {
            out.push(c);
            i += 1;
        }
    }
    out.trim().to_string()
}

fn truncate(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn at(e: Entry, ts: DateTime<Utc>) -> Entry {
        Entry { ts, ..e }
    }

    #[test]
    fn normalize_strips_paths_ids_and_numbers() {
        let a = "the karazhan daemon is not running (nothing listens on /Users/a/.local/state/k.sock); open karazhan to start it";
        let b = "the karazhan daemon is not running (nothing listens on /home/b/run/k.sock); open karazhan to start it";
        assert_eq!(normalize(a), normalize(b));
        assert_eq!(
            normalize(a),
            "the karazhan daemon is not running (nothing listens on <path>); open karazhan to start it"
        );
        assert_eq!(
            normalize("removal of /wt/core/kara-1a2b3c4d-0000-4000-8000-000000000000: still running after 60s"),
            "removal of <path>: still running after <n>s"
        );
        assert_eq!(
            normalize("no worktree kara-1a2b3c4d-0000-4000-8000-000000000000 or 9f8e7d6c at ~/wt/x, try again"),
            "no worktree kara-<id> or <id> at <path>, try again"
        );
        assert_eq!(
            normalize("protocol v12,  this binary  speaks v13"),
            "protocol v<n>, this binary speaks v<n>"
        );
        assert_eq!(
            normalize("deadbeef facade"),
            "deadbeef facade",
            "hex-looking words stay"
        );
        assert_eq!(
            normalize("see https://github.com/o/r/pull/7"),
            "see https://github.com/o/r/pull/<n>"
        );
    }

    #[test]
    fn keys_ignore_case_ids_and_whitespace_but_not_kind_or_tool() {
        let k = key(
            Kind::Bug,
            Some("new_worktree"),
            "Hangs on  worktree 1a2b3c4d",
        );
        assert_eq!(k.len(), 12);
        assert_eq!(
            k,
            key(
                Kind::Bug,
                Some("new_worktree"),
                "hangs on worktree 99aa88bb"
            )
        );
        assert_ne!(
            k,
            key(Kind::Friction, Some("new_worktree"), "hangs on worktree")
        );
        assert_ne!(k, key(Kind::Bug, None, "hangs on worktree 1a2b3c4d"));
        assert_eq!(
            key(Kind::Bug, None, "x"),
            "a7186cfad761",
            "stable across builds"
        );
    }

    #[test]
    fn concurrent_appends_never_interleave_and_a_cut_line_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        let threads: Vec<_> = (0..8)
            .map(|t| {
                let path = path.clone();
                std::thread::spawn(move || {
                    let store = Store::in_dir(&path);
                    for i in 0..50 {
                        let details = format!("{t}-{i} {}", "x".repeat(3000));
                        store
                            .append(&Entry::new(Kind::Bug, Source::Agent, "same", &details))
                            .unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let store = Store::in_dir(&path);
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(path.join("feedback.jsonl"))
            .unwrap();
        f.write_all(br#"{"ts":"2026-12-10T00:00:00Z","kind":"bu"#)
            .unwrap();
        let entries = store.entries().unwrap();
        assert_eq!(entries.len(), 400);
        let rows = store.rows(false).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].count, 400);
    }

    #[test]
    fn rows_dedupe_and_triaged_keys_come_back_when_seen_again() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::in_dir(dir.path());
        let t0 = Utc::now() - Duration::hours(3);
        let fail = |wt: &str| {
            Entry::auto(
                "list_worktrees",
                &format!("cannot reach the karazhan daemon at /x/{wt}/k.sock: timed out"),
            )
        };
        store.append(&at(fail("a"), t0)).unwrap();
        store
            .append(&at(fail("b"), t0 + Duration::hours(1)))
            .unwrap();
        let mut idea = Entry::new(Kind::Feature, Source::Agent, "List PR checks", "please");
        idea.tool = Some("get_worktree".into());
        store.append(&at(idea, t0)).unwrap();

        let rows = store.rows(false).unwrap();
        assert_eq!(rows.len(), 2);
        let auto = &rows[0];
        assert_eq!(auto.count, 2);
        assert_eq!(
            auto.title,
            "cannot reach the karazhan daemon at <path>: timed out"
        );
        assert!(
            auto.latest_details.contains("/x/b/"),
            "{}",
            auto.latest_details
        );
        assert_eq!(auto.first_seen, t0);
        assert_eq!(auto.sources, BTreeSet::from(["auto"]));
        let key = auto.key.clone();

        assert!(store
            .mark(&key, "ftp://x")
            .unwrap_err()
            .contains("https://"));
        assert!(store
            .mark("nope", "local")
            .unwrap_err()
            .contains("no feedback"));
        store.mark(&key, "https://github.com/o/r/issues/9").unwrap();
        let rows = store.rows(false).unwrap();
        assert_eq!(rows.len(), 1, "triaged key hidden");
        assert_eq!(store.rows(true).unwrap().len(), 2);

        store.append(&fail("c")).unwrap();
        let rows = store.rows(false).unwrap();
        let again = rows.iter().find(|r| r.key == key).unwrap();
        assert_eq!((again.count, again.seen_again), (3, 1));
        assert!(render(&rows).contains("triaged: https://github.com/o/r/issues/9, seen again 1x"));

        store.mark(&key, "local").unwrap();
        assert_eq!(store.marks().unwrap()[&key].to, KEPT_LOCAL);
        assert_eq!(
            store.rows(false).unwrap().len(),
            1,
            "re-marking resets seen again"
        );
    }
}
