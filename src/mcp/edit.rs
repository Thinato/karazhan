use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use serde_json::Value;
use toml_edit::{Array, ArrayOfTables, DocumentMut, Item, Table};

use super::tools::Args;
use crate::scheduler::config::{parse_strict, Automation};

#[derive(Clone, Copy)]
enum Kind {
    Str,
    StrList,
    Count,
    Bool,
}

const FIELDS: &[(&str, Kind, bool)] = &[
    ("name", Kind::Str, true),
    ("project", Kind::Str, true),
    ("prompt", Kind::Str, true),
    ("days", Kind::StrList, false),
    ("at", Kind::StrList, false),
    ("when", Kind::Str, false),
    ("when_timeout_seconds", Kind::Count, false),
    ("catch_up_minutes", Kind::Count, false),
    ("keep_days", Kind::Count, false),
    ("key_hours", Kind::Count, false),
    ("enabled", Kind::Bool, false),
    ("agent_args", Kind::StrList, false),
    ("agent_continue_args", Kind::StrList, false),
    ("karazhan_mcp", Kind::Bool, false),
    ("setup", Kind::Bool, false),
    ("max_running", Kind::Count, false),
    ("wait_for_when", Kind::Bool, false),
    ("wait_hours", Kind::Count, false),
];

pub enum Op<'a> {
    Add(&'a Args),
    Update(&'a str, &'a Args),
    Remove(&'a str),
}

fn to_toml(key: &str, kind: Kind, json: &Value) -> Result<toml_edit::Value, String> {
    let bad = |want: &str| format!("`{key}` must be {want}");
    Ok(match kind {
        Kind::Str => json.as_str().ok_or_else(|| bad("a string"))?.into(),
        Kind::Bool => json.as_bool().ok_or_else(|| bad("a boolean"))?.into(),
        Kind::Count => {
            let n = json.as_u64().ok_or_else(|| bad("a non-negative integer"))?;
            i64::try_from(n).map_err(|_| bad("smaller"))?.into()
        }
        Kind::StrList => {
            let items = json.as_array().ok_or_else(|| bad("a list of strings"))?;
            let mut array = Array::new();
            for item in items {
                array.push(item.as_str().ok_or_else(|| bad("a list of strings"))?);
            }
            array.into()
        }
    })
}

fn field(key: &str) -> Result<(Kind, bool), String> {
    FIELDS
        .iter()
        .find(|(k, ..)| *k == key)
        .map(|(_, kind, required)| (*kind, *required))
        .ok_or_else(|| format!("unknown field `{key}`"))
}

fn position(aot: &ArrayOfTables, name: &str) -> Option<usize> {
    aot.iter()
        .position(|t| t.get("name").and_then(Item::as_str).map(str::trim) == Some(name))
}

fn not_found(name: &str, aot: Option<&ArrayOfTables>) -> String {
    let names: Vec<&str> = aot
        .into_iter()
        .flat_map(ArrayOfTables::iter)
        .filter_map(|t| t.get("name").and_then(Item::as_str))
        .collect();
    match names.as_slice() {
        [] => format!("no automation named `{name}` in the config"),
        _ => format!(
            "no automation named `{name}` in the config (have: {})",
            names.join(", ")
        ),
    }
}

pub fn apply(text: &str, op: Op) -> Result<(String, Option<Automation>), String> {
    let mut doc: DocumentMut = text.parse().map_err(|_| {
        "the config is not valid TOML; fix it by hand first (`e` in the Automations tab)"
            .to_string()
    })?;
    if matches!(op, Op::Add(_)) && !doc.contains_key("automations") {
        doc.insert("automations", Item::ArrayOfTables(ArrayOfTables::new()));
    }
    let aot = match doc.get_mut("automations") {
        None => {
            return Err(match op {
                Op::Update(name, _) | Op::Remove(name) => not_found(name, None),
                Op::Add(_) => unreachable!("inserted above"),
            })
        }
        Some(item) => item
            .as_array_of_tables_mut()
            .ok_or("`automations` is not written as [[automations]] tables; edit it by hand")?,
    };
    let name = match op {
        Op::Add(args) => {
            let name = args
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
                .to_string();
            if position(aot, &name).is_some() {
                return Err(format!("an automation named `{name}` already exists"));
            }
            for key in args.keys() {
                field(key)?;
            }
            let mut table = Table::new();
            for (key, kind, required) in FIELDS {
                match args.get(*key) {
                    None | Some(Value::Null) if *required => {
                        return Err(format!("`{key}` is required"))
                    }
                    None | Some(Value::Null) => {}
                    Some(json) => {
                        table.insert(key, Item::Value(to_toml(key, *kind, json)?));
                    }
                }
            }
            aot.push(table);
            Some(name)
        }
        Op::Update(name, args) => {
            let i = position(aot, name).ok_or_else(|| not_found(name, Some(&*aot)))?;
            let table = aot.get_mut(i).expect("position is in range");
            for (key, json) in args.iter().filter(|(k, _)| *k != "name") {
                let (kind, required) = field(key)?;
                if json.is_null() {
                    if required {
                        return Err(format!("`{key}` is required and cannot be removed"));
                    }
                    table.remove(key);
                    continue;
                }
                let mut value = to_toml(key, kind, json)?;
                if let Some(old) = table.get(key).and_then(Item::as_value) {
                    *value.decor_mut() = old.decor().clone();
                }
                table.insert(key, Item::Value(value));
            }
            Some(name.to_string())
        }
        Op::Remove(name) => {
            let i = position(aot, name).ok_or_else(|| not_found(name, Some(&*aot)))?;
            aot.remove(i);
            None
        }
    };
    let text = doc.to_string();
    let rules = parse_strict(&text).map_err(|why| format!("not saved: {why}"))?;
    let edited = name.and_then(|n| rules.into_iter().find(|a| a.name == n));
    Ok((text, edited))
}

pub fn set_enabled(path: &Path, name: &str, enabled: bool) -> Result<String, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    let args = Args::from_iter([("enabled".to_string(), Value::Bool(enabled))]);
    let (text, _) = apply(&text, Op::Update(name, &args))?;
    write_atomic(path, &text)?;
    let state = if enabled { "enabled" } else { "disabled" };
    Ok(format!("{name} {state} — the daemon applies it within 30s"))
}

/// DISCLAIMER: writes through a symlink (dotfile managers link the config)
/// and keeps the file's mode (a `when` can hold private hosts or tokens).
pub fn write_atomic(path: &Path, text: &str) -> Result<(), String> {
    let target = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let dir = target.parent().ok_or("the config path has no directory")?;
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let mode = std::fs::metadata(&target).map_or(0o600, |m| m.permissions().mode() & 0o7777);
    let file_name = target.file_name().unwrap_or_default().to_string_lossy();
    let tmp = dir.join(format!(".{file_name}.karazhan-{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&tmp)
        .and_then(|mut f| {
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
            f.set_permissions(std::fs::Permissions::from_mode(mode))
        })
        .and_then(|()| std::fs::rename(&tmp, &target));
    written.map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("cannot write {}: {e}", target.display())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const CONFIG: &str = r#"# karazhan config — hand-written
poll_interval_secs = 45 # poll often

[colors]
idle = "gray"

# morning scout
[[automations]]
name = "scout"
project = "core"
prompt = "scout"
at = ["09:00"] # before standup
when = "nc -z db.internal 5432"

# weekly report
[[automations]]
name = "report"
project = "core"
prompt = "report"
days = ["fri"]
at = ["16:00"]
"#;

    fn args(v: Value) -> Args {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn add_appends_a_table_and_keeps_everything_else() {
        let a = args(json!({
            "name": "nightly", "project": "web", "prompt": "deps",
            "at": ["02:00"], "days": ["mon", "thu"], "enabled": false, "when": "test -f /tmp/go"
        }));
        let (text, edited) = apply(CONFIG, Op::Add(&a)).unwrap();
        assert!(text.starts_with(CONFIG), "{text}");
        assert!(text.ends_with(
            "[[automations]]\nname = \"nightly\"\nproject = \"web\"\nprompt = \"deps\"\ndays = [\"mon\", \"thu\"]\nat = [\"02:00\"]\nwhen = \"test -f /tmp/go\"\nenabled = false\n"
        ), "{text}");
        let edited = edited.unwrap();
        assert_eq!(edited.name, "nightly");
        assert!(!edited.enabled);
    }

    #[test]
    fn add_to_a_config_without_automations() {
        let a = args(json!({"name": "a", "project": "p", "prompt": "x", "at": ["09:00"]}));
        let (text, _) = apply("poll_interval_secs = 45\n", Op::Add(&a)).unwrap();
        assert!(text.starts_with("poll_interval_secs = 45\n"), "{text}");
        assert!(text.contains("[[automations]]\nname = \"a\""), "{text}");
        let (text, _) = apply("", Op::Add(&a)).unwrap();
        assert!(text.contains("[[automations]]"), "{text}");
    }

    #[test]
    fn update_changes_only_the_named_keys_and_keeps_inline_comments() {
        let a =
            args(json!({"name": "scout", "at": ["08:30", "13:00"], "when": null, "keep_days": 7}));
        let (text, edited) = apply(CONFIG, Op::Update("scout", &a)).unwrap();
        let expected = CONFIG.replace(
            "at = [\"09:00\"] # before standup\nwhen = \"nc -z db.internal 5432\"\n",
            "at = [\"08:30\", \"13:00\"] # before standup\nkeep_days = 7\n",
        );
        assert_eq!(text, expected);
        assert!(edited.unwrap().when.is_none());
    }

    #[test]
    fn update_sets_the_agent_settings_caps_and_wait() {
        let a = args(json!({
            "name": "scout",
            "agent_args": ["--permission-mode", "plan"],
            "agent_continue_args": ["-c"],
            "karazhan_mcp": false,
            "setup": false,
            "max_running": 2,
            "wait_for_when": true,
            "wait_hours": 6,
        }));
        let (text, edited) = apply(CONFIG, Op::Update("scout", &a)).unwrap();
        for line in [
            "agent_args = [\"--permission-mode\", \"plan\"]",
            "agent_continue_args = [\"-c\"]",
            "karazhan_mcp = false",
            "setup = false",
            "max_running = 2",
            "wait_for_when = true",
            "wait_hours = 6",
        ] {
            assert!(text.contains(&format!("{line}\n")), "{text}");
        }
        let edited = edited.unwrap();
        assert!(!edited.agent.unwrap().karazhan_mcp);
        assert!(!edited.setup);
        assert_eq!(edited.max_running, Some(2));
        assert!(edited.wait_for_when);
        assert_eq!(edited.wait_for, chrono::TimeDelta::hours(6));
    }

    #[test]
    fn remove_drops_only_that_table() {
        let (text, edited) = apply(CONFIG, Op::Remove("report")).unwrap();
        assert!(edited.is_none());
        let expected = CONFIG
            .split("\n# weekly report")
            .next()
            .unwrap()
            .to_string();
        assert_eq!(text, expected);
        assert!(text.contains("# morning scout") && text.contains("# poll often"));
    }

    #[test]
    fn invalid_edits_are_rejected() {
        let cases = [
            (
                Op::Add(&args(
                    json!({"name": "scout", "project": "p", "prompt": "x", "at": ["09:00"]}),
                )),
                "already exists",
            ),
            (
                Op::Add(&args(
                    json!({"name": "x", "project": "p", "prompt": "x", "days": ["mon"]}),
                )),
                "has `days` but no `at` time",
            ),
            (
                Op::Add(&args(
                    json!({"name": "x", "project": "p", "prompt": "x", "at": ["25:00"]}),
                )),
                "invalid time",
            ),
            (
                Op::Add(&args(
                    json!({"name": "x", "project": "p", "prompt": "x", "at": ["09:00"], "colour": 1}),
                )),
                "unknown field `colour`",
            ),
            (
                Op::Update("scout", &args(json!({"days": ["funday"]}))),
                "unknown day `funday`",
            ),
            (
                Op::Update("scout", &args(json!({"project": null}))),
                "cannot be removed",
            ),
            (
                Op::Update("scout", &args(json!({"keep_days": -1}))),
                "non-negative integer",
            ),
            (
                Op::Update("scout", &args(json!({"max_running": 0}))),
                "`max_running = 0` (want at least 1)",
            ),
            (
                Op::Update("scout", &args(json!({"agent_args": ["--x", 1]}))),
                "`agent_args` must be a list of strings",
            ),
            (
                Op::Update("scout", &args(json!({"agent_args": "--x"}))),
                "`agent_args` must be a list of strings",
            ),
            (
                Op::Update("nope", &args(json!({"enabled": false}))),
                "no automation named `nope`",
            ),
            (Op::Remove("nope"), "no automation named `nope`"),
        ];
        for (op, want) in cases {
            let err = apply(CONFIG, op).unwrap_err();
            assert!(err.contains(want), "{err} (want {want})");
            assert!(!err.contains("db.internal"), "{err}");
        }
        let (_, added) = apply(
            CONFIG,
            Op::Add(&args(json!({"name": "x", "project": "p", "prompt": "x"}))),
        )
        .unwrap();
        assert!(
            added.unwrap().on_trigger(),
            "no days and no at is trigger-only"
        );
        let err = apply("x = [\nwhen = \"nc secret.host\"", Op::Remove("a")).unwrap_err();
        assert!(!err.contains("secret.host"), "{err}");
        let inline = "automations = [{ name = \"a\" }]\n";
        assert!(apply(inline, Op::Remove("a"))
            .unwrap_err()
            .contains("edit it by hand"));
    }

    #[test]
    fn set_enabled_flips_only_that_key_and_names_the_automations_on_a_typo() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, CONFIG).unwrap();

        let msg = set_enabled(&path, "report", false).unwrap();
        assert_eq!(msg, "report disabled — the daemon applies it within 30s");
        let disabled = std::fs::read_to_string(&path).unwrap();
        assert_eq!(disabled, format!("{CONFIG}enabled = false\n"));

        set_enabled(&path, "report", true).unwrap();
        let enabled = std::fs::read_to_string(&path).unwrap();
        assert_eq!(enabled, format!("{CONFIG}enabled = true\n"));

        let err = set_enabled(&path, "nope", false).unwrap_err();
        assert_eq!(
            err,
            "no automation named `nope` in the config (have: scout, report)"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), enabled);
    }

    #[test]
    fn write_atomic_keeps_the_mode_and_follows_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("dotfiles-config.toml");
        std::fs::write(&real, "old").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.path().join("config.toml");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        write_atomic(&link, "new").unwrap();
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "new");
        assert_eq!(
            std::fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            2,
            "no temp file left"
        );

        let fresh = dir.path().join("sub").join("config.toml");
        write_atomic(&fresh, "x").unwrap();
        assert_eq!(std::fs::read_to_string(&fresh).unwrap(), "x");
    }
}
