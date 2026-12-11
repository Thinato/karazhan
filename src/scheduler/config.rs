//! `[[automations]]` entries in the global config, and their validation.

use std::collections::HashSet;
use std::time::Duration;

use chrono::{NaiveTime, TimeDelta, Weekday};
use serde::{Deserialize, Serialize};

use crate::project_config::AgentSettings;

pub const DEFAULT_WHEN_TIMEOUT_SECS: u64 = 10;
pub const DEFAULT_CATCH_UP_MINUTES: u64 = 120;
pub const DEFAULT_KEEP_DAYS: u64 = 3;
pub const DEFAULT_KEY_HOURS: u64 = 4;
pub const DEFAULT_WAIT_HOURS: u64 = 24;

const ALL_DAYS: [Weekday; 7] = [
    Weekday::Mon,
    Weekday::Tue,
    Weekday::Wed,
    Weekday::Thu,
    Weekday::Fri,
    Weekday::Sat,
    Weekday::Sun,
];

/// One `[[automations]]` entry exactly as written in config TOML.
///
/// Days and times stay strings so a typo costs only that one entry (warn +
/// skip in [`compile`]) instead of failing the whole config file.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AutomationRule {
    pub name: String,
    pub project: String,
    pub prompt: String,
    pub days: Vec<String>,
    pub at: Vec<String>,
    pub when: Option<String>,
    pub when_timeout_seconds: Option<u64>,
    pub catch_up_minutes: Option<u64>,
    pub keep_days: Option<u64>,
    pub key_hours: Option<u64>,
    pub enabled: Option<bool>,
    pub agent_args: Option<Vec<String>>,
    pub agent_continue_args: Option<Vec<String>>,
    pub karazhan_mcp: Option<bool>,
    pub setup: Option<bool>,
    pub max_running: Option<u64>,
    pub wait_for_when: Option<bool>,
    pub wait_hours: Option<u64>,
}

/// An automation that passed validation.
#[derive(Debug, Clone, PartialEq)]
pub struct Automation {
    pub name: String,
    pub enabled: bool,
    pub project: String,
    pub prompt: String,
    pub days: Vec<Weekday>,
    pub at: Vec<NaiveTime>,
    pub when: Option<String>,
    pub when_timeout: Duration,
    pub catch_up: TimeDelta,
    /// How long a finished worktree it started is kept (`keep_days`).
    pub keep_for: TimeDelta,
    pub key_for: TimeDelta,
    pub agent: Option<AgentSettings>,
    pub setup: bool,
    pub max_running: Option<usize>,
    pub wait_for_when: bool,
    pub wait_for: TimeDelta,
}

impl Automation {
    pub fn on_trigger(&self) -> bool {
        self.at.is_empty()
    }
}

/// Validate raw `[[automations]]` entries, dropping invalid ones with a
/// warning.  The first entry with a given name wins.
pub fn compile(rules: &[AutomationRule]) -> Vec<Automation> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (i, rule) in rules.iter().enumerate() {
        let name = rule.name.trim();
        let label = label(i, rule);
        match validate(rule) {
            Err(why) => tracing::warn!("automations: `{label}` {why} — skipped"),
            Ok(_) if !seen.insert(name.to_string()) => {
                tracing::warn!("automations: duplicate name `{label}` — skipped")
            }
            Ok(a) => out.push(a),
        }
    }
    out
}

fn label(i: usize, rule: &AutomationRule) -> String {
    match rule.name.trim() {
        "" => format!("automations[{i}]"),
        name => name.to_string(),
    }
}

pub fn compile_strict(rules: &[AutomationRule]) -> Result<Vec<Automation>, String> {
    let mut seen = HashSet::new();
    rules
        .iter()
        .enumerate()
        .map(|(i, rule)| {
            let label = label(i, rule);
            let a = validate(rule).map_err(|why| format!("automation `{label}` {why}"))?;
            if !seen.insert(a.name.clone()) {
                return Err(format!("duplicate automation name `{label}`"));
            }
            Ok(a)
        })
        .collect()
}

/// DISCLAIMER: a parse error keeps only its message, never the offending line,
/// which may hold a `when` command.
pub fn parse_strict(text: &str) -> Result<Vec<Automation>, String> {
    let cfg: crate::config::Config =
        toml::from_str(text).map_err(|e| format!("the config does not parse: {}", e.message()))?;
    compile_strict(&cfg.automations)
}

fn validate(rule: &AutomationRule) -> Result<Automation, String> {
    for (field, value) in [
        ("name", &rule.name),
        ("project", &rule.project),
        ("prompt", &rule.prompt),
    ] {
        if value.trim().is_empty() {
            return Err(format!("has no `{field}`"));
        }
    }
    let on_trigger = rule.days.is_empty() && rule.at.is_empty();
    let days = if on_trigger {
        Vec::new()
    } else if rule.days.is_empty() {
        ALL_DAYS.to_vec()
    } else {
        rule.days
            .iter()
            .map(|d| {
                d.parse::<Weekday>()
                    .map_err(|_| format!("has unknown day `{d}`"))
            })
            .collect::<Result<_, _>>()?
    };
    if rule.at.is_empty() && !on_trigger {
        return Err("has `days` but no `at` time".to_string());
    }
    let at = rule
        .at
        .iter()
        .map(|t| {
            NaiveTime::parse_from_str(t, "%H:%M")
                .map_err(|_| format!("has invalid time `{t}` (want HH:MM)"))
        })
        .collect::<Result<_, _>>()?;
    let catch_up_minutes = rule.catch_up_minutes.unwrap_or(DEFAULT_CATCH_UP_MINUTES);
    let catch_up = i64::try_from(catch_up_minutes)
        .ok()
        .and_then(TimeDelta::try_minutes)
        .unwrap_or(TimeDelta::MAX);
    let keep_for = i64::try_from(rule.keep_days.unwrap_or(DEFAULT_KEEP_DAYS))
        .ok()
        .and_then(TimeDelta::try_days)
        .unwrap_or(TimeDelta::MAX);
    let key_for = hours(rule.key_hours.unwrap_or(DEFAULT_KEY_HOURS));
    let max_running = match rule.max_running {
        Some(0) => return Err("has `max_running = 0` (want at least 1)".to_string()),
        n => n.map(|n| usize::try_from(n).unwrap_or(usize::MAX)),
    };
    let karazhan_mcp = rule.karazhan_mcp.unwrap_or(true);
    let agent = (rule.agent_args.is_some() || rule.agent_continue_args.is_some() || !karazhan_mcp)
        .then(|| AgentSettings {
            args: rule.agent_args.clone(),
            continue_args: rule.agent_continue_args.clone(),
            karazhan_mcp,
        });
    Ok(Automation {
        name: rule.name.trim().to_string(),
        enabled: rule.enabled.unwrap_or(true),
        project: rule.project.clone(),
        prompt: rule.prompt.clone(),
        days,
        at,
        when: rule.when.clone().filter(|w| !w.trim().is_empty()),
        when_timeout: Duration::from_secs(
            rule.when_timeout_seconds
                .unwrap_or(DEFAULT_WHEN_TIMEOUT_SECS),
        ),
        catch_up,
        keep_for,
        key_for,
        agent,
        setup: rule.setup.unwrap_or(true),
        max_running,
        wait_for_when: rule.wait_for_when.unwrap_or(false),
        wait_for: hours(rule.wait_hours.unwrap_or(DEFAULT_WAIT_HOURS)),
    })
}

fn hours(n: u64) -> TimeDelta {
    i64::try_from(n)
        .ok()
        .and_then(TimeDelta::try_hours)
        .unwrap_or(TimeDelta::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(name: &str) -> AutomationRule {
        AutomationRule {
            name: name.to_string(),
            project: "core".to_string(),
            prompt: "scout".to_string(),
            at: vec!["09:00".to_string()],
            ..AutomationRule::default()
        }
    }

    #[test]
    fn defaults_fill_in() {
        let a = &compile(&[rule("scout")])[0];
        assert_eq!(a.days, ALL_DAYS.to_vec());
        assert_eq!(a.at, vec![NaiveTime::from_hms_opt(9, 0, 0).unwrap()]);
        assert_eq!(a.when_timeout, Duration::from_secs(10));
        assert_eq!(a.catch_up, TimeDelta::minutes(120));
        assert_eq!(a.keep_for, TimeDelta::days(3));
        assert_eq!(a.key_for, TimeDelta::hours(4));
        assert!(a.when.is_none());
        assert!(!a.on_trigger());
        assert_eq!(a.agent, None);
        assert!(a.setup);
        assert_eq!(a.max_running, None);
        assert!(!a.wait_for_when);
        assert_eq!(a.wait_for, TimeDelta::hours(24));
    }

    #[test]
    fn agent_settings_caps_and_wait_are_parsed() {
        let mut r = rule("reply");
        r.agent_continue_args = Some(vec!["-c".to_string()]);
        r.karazhan_mcp = Some(false);
        r.setup = Some(false);
        r.max_running = Some(2);
        r.wait_for_when = Some(true);
        r.wait_hours = Some(6);
        let a = &compile(&[r])[0];
        assert_eq!(
            a.agent,
            Some(AgentSettings {
                args: None,
                continue_args: Some(vec!["-c".to_string()]),
                karazhan_mcp: false,
            })
        );
        assert!(!a.setup);
        assert_eq!(a.max_running, Some(2));
        assert!(a.wait_for_when);
        assert_eq!(a.wait_for, TimeDelta::hours(6));
    }

    #[test]
    fn max_running_zero_is_an_error() {
        let mut r = rule("capped");
        r.max_running = Some(0);
        assert_eq!(
            compile_strict(&[r]).unwrap_err(),
            "automation `capped` has `max_running = 0` (want at least 1)"
        );
    }

    #[test]
    fn no_days_and_no_at_is_trigger_only() {
        let mut r = rule("listener");
        r.at.clear();
        r.key_hours = Some(1);
        let a = &compile(&[r])[0];
        assert!(a.on_trigger());
        assert!(a.days.is_empty());
        assert_eq!(a.key_for, TimeDelta::hours(1));
    }

    #[test]
    fn days_without_at_is_an_error() {
        let mut r = rule("half");
        r.at.clear();
        r.days = vec!["mon".to_string()];
        assert_eq!(
            compile_strict(&[r]).unwrap_err(),
            "automation `half` has `days` but no `at` time"
        );
    }

    #[test]
    fn explicit_fields_are_parsed() {
        let mut r = rule("scout");
        r.days = vec!["mon".to_string(), "fri".to_string()];
        r.at = vec!["09:00".to_string(), "13:30".to_string()];
        r.when = Some("true".to_string());
        r.when_timeout_seconds = Some(3);
        r.catch_up_minutes = Some(5);
        r.keep_days = Some(0);
        let a = &compile(&[r])[0];
        assert_eq!(a.days, vec![Weekday::Mon, Weekday::Fri]);
        assert_eq!(a.at[1], NaiveTime::from_hms_opt(13, 30, 0).unwrap());
        assert_eq!(a.when.as_deref(), Some("true"));
        assert_eq!(a.when_timeout, Duration::from_secs(3));
        assert_eq!(a.catch_up, TimeDelta::minutes(5));
        assert_eq!(a.keep_for, TimeDelta::zero());
    }

    #[test]
    fn invalid_entries_are_skipped() {
        let mut bad_day = rule("a");
        bad_day.days = vec!["funday".to_string()];
        let mut bad_time = rule("b");
        bad_time.at = vec!["25:00".to_string()];
        let mut no_at = rule("c");
        no_at.at.clear();
        no_at.days = vec!["mon".to_string()];
        let mut no_project = rule("d");
        no_project.project.clear();
        let mut no_prompt = rule("e");
        no_prompt.prompt = " ".to_string();
        let no_name = rule("");
        let rules = [
            bad_day,
            bad_time,
            no_at,
            no_project,
            no_prompt,
            no_name,
            rule("ok"),
        ];
        let compiled = compile(&rules);
        assert_eq!(compiled.len(), 1);
        assert_eq!(compiled[0].name, "ok");
    }

    #[test]
    fn duplicate_name_keeps_first() {
        let mut second = rule("scout");
        second.prompt = "other".to_string();
        let compiled = compile(&[rule("scout"), second]);
        assert_eq!(compiled.len(), 1);
        assert_eq!(compiled[0].prompt, "scout");
    }

    #[test]
    fn disabled_entry_is_kept_as_disabled() {
        let mut r = rule("scout");
        r.enabled = Some(false);
        assert!(!compile(&[r])[0].enabled);
        assert!(compile(&[rule("scout")])[0].enabled);
    }
}
