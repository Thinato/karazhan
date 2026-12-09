//! Scheduled automations: the daemon starts a worktree from a library prompt
//! at set local times (`[[automations]]` in the global config).

pub mod config;
mod slot;
pub mod state;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, FixedOffset, Local};

use crate::daemon::{self, Shared};
use crate::prompts::store::PromptStore;
use config::Automation;

const TICK: Duration = Duration::from_secs(30);

/// Start the scheduler loop for the global `[[automations]]`, if any are
/// valid.  It exits once `shutdown_rx` turns true.
pub fn spawn(shared: Arc<Shared>, mut shutdown_rx: tokio::sync::watch::Receiver<bool>) {
    let automations = config::compile(&shared.config.automations);
    if automations.is_empty() {
        return;
    }
    let Some(state_path) = state::default_path() else {
        tracing::warn!("automations: cannot resolve a state dir (HOME unset), scheduler off");
        return;
    };
    tracing::info!(
        count = automations.len(),
        state = %state_path.display(),
        "automations: scheduler on"
    );
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(TICK);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    tick(&shared, &automations, &state_path, Local::now()).await;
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

/// Fire every automation that is due at `now`.
pub async fn tick(
    shared: &Arc<Shared>,
    automations: &[Automation],
    state_path: &Path,
    now: DateTime<Local>,
) {
    let state = state::load(state_path);
    for a in automations {
        let last_fired = state.get(&a.name).map(|e| e.last_fired);
        if let Some(slot) = slot::due(a, &now, last_fired) {
            fire(
                shared,
                a,
                slot.fixed_offset(),
                state_path,
                now.fixed_offset(),
            )
            .await;
        }
    }
}

async fn fire(
    shared: &Arc<Shared>,
    a: &Automation,
    slot: DateTime<FixedOffset>,
    state_path: &Path,
    now: DateTime<FixedOffset>,
) {
    let root = {
        let projects = shared.projects.lock().await;
        projects
            .iter()
            .find(|p| p.name == a.project)
            .map(|p| p.root.clone())
    };
    let Some(root) = root else {
        let why = format!("unknown project `{}`", a.project);
        return fail(shared, a, slot, state_path, now, why);
    };

    let store = PromptStore::new(root.join(".karazhan").join("prompts"));
    let path = store.path_for(&a.prompt);
    let prompt = std::fs::read_to_string(&path)
        .map_err(anyhow::Error::from)
        .and_then(|text| PromptStore::parse(&text));
    let body = match prompt {
        Ok(p) => p.body,
        Err(e) => {
            let why = format!("cannot load prompt {}: {e}", path.display());
            return fail(shared, a, slot, state_path, now, why);
        }
    };

    if let Some(command) = &a.when {
        if let Err(e) = daemon::run_shell(command, &root, a.when_timeout, &[]).await {
            tracing::info!(automation = %a.name, "automations: condition not met ({e})");
            return;
        }
    }

    // Recorded before the worktree starts: a crash mid-start must not re-fire the slot.
    if let Err(e) = state::record(state_path, &a.name, slot, "started", now) {
        shared.error(
            None,
            format!(
                "automation `{}`: not started, cannot save state: {e:#}",
                a.name
            ),
        );
        return;
    }
    tracing::info!(automation = %a.name, %slot, "automations: starting worktree");
    daemon::new_worktree(
        shared,
        a.project.clone(),
        Some(a.prompt.clone()),
        Some(body),
    )
    .await;
}

fn fail(
    shared: &Shared,
    a: &Automation,
    slot: DateTime<FixedOffset>,
    state_path: &Path,
    now: DateTime<FixedOffset>,
    why: String,
) {
    shared.error(None, format!("automation `{}`: {why}", a.name));
    if let Err(e) = state::record(state_path, &a.name, slot, &format!("error: {why}"), now) {
        tracing::warn!("automations: cannot save state for `{}`: {e:#}", a.name);
    }
}
