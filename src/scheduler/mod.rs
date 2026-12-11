//! Scheduled automations: the daemon starts a worktree from a library prompt
//! at set local times (`[[automations]]` in the global config).

pub mod cleanup;
pub mod config;
mod slot;
pub mod state;
pub mod trigger;

use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, FixedOffset, Local};

use crate::daemon::{self, Shared};
use crate::ipc::{AutomationOutcome, AutomationView};
use crate::prompts::store::PromptStore;
use config::Automation;
use trigger::{Route, Trigger};

const TICK: Duration = Duration::from_secs(30);
const SWEEP_EVERY: Duration = Duration::from_secs(60 * 60);

pub(crate) fn rules(shared: &Shared) -> Vec<Automation> {
    shared
        .automations
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// DISCLAIMER: the length is part of the stamp because an mtime can repeat
/// within its resolution on some filesystems.
pub(crate) type Stamp = (SystemTime, u64);

pub(crate) fn stamp(path: &Path) -> Option<Stamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// DISCLAIMER: a missing file keeps the current rules, because editors that
/// save by renaming leave a moment with no file; deleting the config only takes
/// effect at the next daemon start.
pub(crate) fn reload(shared: &Shared, path: &Path, seen: &mut Option<Stamp>) {
    let Some(now) = stamp(path) else {
        return;
    };
    if *seen == Some(now) {
        return;
    }
    *seen = Some(now);
    let parsed = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read the config: {e}"))
        .and_then(|text| config::parse_strict(&text));
    match parsed {
        Ok(new) => {
            tracing::info!(count = new.len(), "automations: config reloaded");
            *shared
                .automations
                .write()
                .unwrap_or_else(PoisonError::into_inner) = new;
        }
        Err(why) => shared.error(
            None,
            format!("automations: {why}; keeping the previous automations"),
        ),
    }
}

/// Start the scheduler loop: reload the config and fire due automations
/// every 30 s, clean up finished automation worktrees hourly.  It exits once
/// `shutdown_rx` turns true.
pub fn spawn(shared: Arc<Shared>, mut shutdown_rx: tokio::sync::watch::Receiver<bool>) {
    let enabled = rules(&shared).iter().filter(|a| a.enabled).count();
    let config_path = crate::config::Config::config_path();
    let mut seen = config_path.as_deref().and_then(stamp);
    let Some(state_path) = shared.automations_state.as_deref() else {
        tracing::warn!("automations: cannot resolve a state dir (HOME unset), scheduler off");
        return;
    };
    tracing::info!(
        count = enabled,
        state = %state_path.display(),
        "automations: scheduler on"
    );
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(TICK);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut sweeper = tokio::time::interval(SWEEP_EVERY);
        sweeper.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    if let Some(path) = &config_path {
                        reload(&shared, path, &mut seen);
                    }
                    tick(&shared, Local::now()).await;
                }
                _ = sweeper.tick(), if !rules(&shared).is_empty() => {
                    daemon::ensure_github_watcher();
                    cleanup::sweep(&shared, chrono::Utc::now()).await;
                }
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        tracing::info!("automations: shutdown signal received, exiting");
                        break;
                    }
                }
            }
        }
    });
}

/// Fire every enabled automation that is due at `now`.
pub async fn tick(shared: &Arc<Shared>, now: DateTime<Local>) {
    let Some(state_path) = shared.automations_state.as_deref() else {
        return;
    };
    let rules = rules(shared);
    if rules.is_empty() {
        return;
    }
    let state = state::load(state_path);
    for a in rules.iter().filter(|a| a.enabled) {
        let last_fired = state.get(&a.name).and_then(|e| e.last_fired);
        if let Some(slot) = slot::due(a, &now, last_fired) {
            let slot = Some(slot.fixed_offset());
            fire(
                shared,
                a,
                state_path,
                slot,
                now.fixed_offset(),
                &Trigger::default(),
            )
            .await;
        }
    }
}

/// Every automation with its next run and last recorded outcome.
pub fn list(shared: &Shared, now: DateTime<Local>) -> Vec<AutomationView> {
    let state = shared
        .automations_state
        .as_deref()
        .map(state::load)
        .unwrap_or_default();
    rules(shared)
        .iter()
        .map(|a| {
            let entry = state.get(&a.name);
            let last_fired = entry.and_then(|e| e.last_fired);
            let next_run = a
                .enabled
                .then(|| slot::due(a, &now, last_fired).or_else(|| slot::next_slot(a, &now)))
                .flatten();
            AutomationView {
                name: a.name.clone(),
                project: a.project.clone(),
                enabled: a.enabled,
                on_trigger: a.on_trigger(),
                next_run: next_run.map(|t| t.fixed_offset()),
                last_fired,
                last_outcome: entry.map(|e| e.last_outcome.clone()),
                last_outcome_at: entry.map(|e| e.last_outcome_at),
            }
        })
        .collect()
}

/// Fire the automation `name` now, ignoring its schedule (and `enabled`) but
/// still running its `when`.
pub async fn run_now(
    shared: &Arc<Shared>,
    name: &str,
    trigger: &Trigger,
    now: DateTime<Local>,
) -> AutomationOutcome {
    if let Err(why) = trigger.check() {
        return AutomationOutcome::Error(why);
    }
    let rules = rules(shared);
    let Some(a) = rules.iter().find(|a| a.name == name) else {
        return AutomationOutcome::Error("unknown automation".to_string());
    };
    let Some(state_path) = shared.automations_state.as_deref() else {
        return AutomationOutcome::Error("cannot resolve a state dir (HOME unset)".to_string());
    };
    fire(shared, a, state_path, None, now.fixed_offset(), trigger).await
}

static KEYED: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Start `a`'s worktree.  `slot` is the scheduled slot being taken; `None`
/// is a manual run, which records its outcome but keeps `last_fired`, so it
/// never uses up the next scheduled slot.
async fn fire(
    shared: &Arc<Shared>,
    a: &Automation,
    state_path: &Path,
    slot: Option<DateTime<FixedOffset>>,
    now: DateTime<FixedOffset>,
    trigger: &Trigger,
) -> AutomationOutcome {
    let save = |outcome: &AutomationOutcome| {
        let text = match slot {
            Some(_) => outcome.to_string(),
            None => format!("manual run: {outcome}"),
        };
        state::record(state_path, &a.name, slot, &text, now)
    };

    let (root, body) = match resolve(shared, a).await {
        Ok(found) => found,
        Err(why) => {
            shared.error(None, format!("automation `{}`: {why}", a.name));
            let outcome = AutomationOutcome::Error(why);
            if let Err(e) = save(&outcome) {
                tracing::warn!("automations: cannot save state for `{}`: {e:#}", a.name);
            }
            return outcome;
        }
    };

    if let Some(command) = &a.when {
        if let Err(e) = daemon::run_shell(command, &root, a.when_timeout, &[]).await {
            let outcome = AutomationOutcome::ConditionNotMet(format!("`when` {e}"));
            tracing::info!(automation = %a.name, "automations: {outcome}");
            if slot.is_none() {
                if let Err(e) = save(&outcome) {
                    tracing::warn!("automations: cannot save state for `{}`: {e:#}", a.name);
                }
            }
            return outcome;
        }
    }

    let keyed = trigger
        .key
        .as_deref()
        .map(|key| (trigger::keys_path(state_path), key));
    let _serialised = match keyed {
        Some(_) => Some(KEYED.lock().await),
        None => None,
    };
    let mut follow_up = None;
    if let Some((path, key)) = &keyed {
        let entry = trigger::lookup(path, &a.name, key);
        let target = match &entry {
            Some(e) => daemon::follow_up_target(shared, &e.worktree).await,
            None => trigger::Target::Gone,
        };
        match trigger::route(entry, target, now, a.key_for) {
            Route::Busy => {
                let outcome = AutomationOutcome::Busy;
                if let Err(e) = save(&outcome) {
                    tracing::warn!("automations: cannot save state for `{}`: {e:#}", a.name);
                }
                return outcome;
            }
            Route::FollowUp(worktree) => follow_up = Some(worktree),
            Route::New => {}
        }
    }

    // Recorded before the worktree starts: a crash mid-start must not re-fire the slot.
    if let Err(e) = save(&AutomationOutcome::Started) {
        let why = format!("not started, cannot save state: {e:#}");
        shared.error(None, format!("automation `{}`: {why}", a.name));
        return AutomationOutcome::Error(why);
    }
    if let (Some(worktree), Some((path, key))) = (follow_up, &keyed) {
        tracing::info!(automation = %a.name, "automations: follow-up in its keyed worktree");
        remember(path, a, key, &worktree, now);
        let prompt = trigger::follow_up(&body, trigger.input.as_deref());
        daemon::send_follow_up(shared, worktree, prompt).await;
        return AutomationOutcome::Started;
    }
    let prompt = trigger::prompt(&body, trigger.input.as_deref());
    tracing::info!(automation = %a.name, ?slot, "automations: starting worktree");
    let started = daemon::new_worktree(
        shared,
        a.project.clone(),
        Some(a.prompt.clone()),
        Some(prompt),
        Some(a.name.clone()),
        Some(format!(
            "{} {}",
            slot.unwrap_or(now).format("%a %H:%M"),
            a.name
        )),
        None,
    )
    .await;
    if let (Some((path, key)), Some(worktree)) = (&keyed, started) {
        remember(path, a, key, &worktree, now);
    }
    AutomationOutcome::Started
}

fn remember(path: &Path, a: &Automation, key: &str, worktree: &Path, now: DateTime<FixedOffset>) {
    if let Err(e) = trigger::remember(path, &a.name, key, worktree, now, a.key_for) {
        tracing::warn!("automations: cannot save the key of `{}`: {e}", a.name);
    }
}

/// The project root and prompt body for `a`.
async fn resolve(shared: &Shared, a: &Automation) -> Result<(PathBuf, String), String> {
    let root = {
        let projects = shared.projects.lock().await;
        projects
            .iter()
            .find(|p| p.name == a.project)
            .map(|p| p.root.clone())
    };
    let root = root.ok_or_else(|| format!("unknown project `{}`", a.project))?;
    let path = PromptStore::new(root.join(".karazhan").join("prompts")).path_for(&a.prompt);
    let prompt = std::fs::read_to_string(&path)
        .map_err(anyhow::Error::from)
        .and_then(|text| PromptStore::parse(&text))
        .map_err(|e| format!("cannot load prompt {}: {e}", path.display()))?;
    Ok((root, prompt.body))
}
