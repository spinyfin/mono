//! Engine-owned resolution of a PR family's first published head's first CI.
//!
//! The experiment ledger scores the first terminal required-CI result on the
//! first head a family publishes. The merge poller resolves it for a family
//! with no live worker, but while a worker is live the poller skips the item,
//! so the control arm would otherwise record it only when the worker happens to
//! ask `boss pr checks` at the right moment. This module resolves it the same
//! way for every arm: publication pins the head, then a bounded watcher holds a
//! shared CI interest on the PR until that head's result is terminal.

use std::time::Duration;

use super::*;
use boss_github::LeafVerdict;
use boss_observation_contracts::OpenPrCiStatus;
use boss_observation_contracts::ci_observations::{CheckRole, CiChecks, CiObservations, CiReading};

/// How long the watcher keeps its interest in a head whose CI never settles.
const WATCH_DEADLINE: Duration = Duration::from_secs(4 * 60 * 60);

/// The ledger state for one observation: `fail` as soon as any required CI
/// check has failed, `success` once every check has settled clean, and `None`
/// while the result is not terminal. The single definition both the worker's
/// `boss pr checks` and the engine watcher record with.
pub(super) fn first_ci_state(checks: &CiChecks) -> Option<&'static str> {
    let failed = checks
        .checks
        .iter()
        .any(|c| c.required && c.role == CheckRole::Ci && matches!(c.verdict, LeafVerdict::Fail { .. }));
    if failed {
        return Some("fail");
    }
    (checks.settled() && matches!(checks.required_status, OpenPrCiStatus::Clean)).then_some("success")
}

/// Handle a verified publication that pushed something: pin the family's first
/// head (always, independent of the history display flag), date the head for
/// history when that flag is on, and start the first-CI watcher.
pub(super) fn record_publication(server_state: &Arc<ServerState>, execution_id: &str, sha: &str, pr_url: Option<&str>) {
    let work_item_id = match server_state.work_db.get_execution(execution_id) {
        Ok(execution) => execution.work_item_id,
        Err(err) => {
            tracing::warn!(
                execution_id,
                ?err,
                "could not read execution to record PR head publication"
            );
            return;
        }
    };
    if let Err(err) = server_state.work_db.pin_family_first_head(&work_item_id, sha) {
        tracing::warn!(execution_id, ?err, "could not pin the family's first published head");
    }
    if server_state
        .feature_flags
        .is_enabled(boss_feature_flags::WORK_ITEM_HISTORY_PLAIN_TIMELINE_FLAG)
        && let Err(err) = server_state.work_db.record_pr_head_published(&work_item_id, sha)
    {
        tracing::warn!(execution_id, ?err, "could not record PR head publication time");
    }
    if let Some(pr_url) = pr_url {
        spawn(server_state, work_item_id, pr_url.to_owned(), sha.to_owned());
    }
}

fn spawn(server_state: &Arc<ServerState>, work_item_id: String, pr_url: String, head: String) {
    if !server_state
        .feature_flags
        .is_enabled(boss_feature_flags::FAMILY_FIRST_CI_WATCH_FLAG)
    {
        return;
    }
    match server_state.work_db.family_first_ci_pending(&work_item_id, &head) {
        Ok(true) => {}
        Ok(false) => return,
        Err(err) => {
            tracing::warn!(work_item_id, ?err, "first-CI watch: could not read the family ledger");
            return;
        }
    }
    let work_db = server_state.work_db.clone();
    let observations = server_state.ci_observations.clone();
    tokio::spawn(async move {
        watch(&work_db, &observations, &work_item_id, &pr_url, &head, WATCH_DEADLINE).await;
    });
}

/// Hold a CI interest on `pr_url` until `head`'s first terminal result is
/// recorded, the ledger no longer wants it, the PR moves past `head` before a
/// terminal result was seen (genuinely unavailable), or `deadline` passes.
async fn watch(
    work_db: &WorkDb,
    observations: &CiObservations,
    work_item_id: &str,
    pr_url: &str,
    head: &str,
    deadline: Duration,
) {
    let mut interest = observations.subscribe(pr_url);
    let deadline = tokio::time::Instant::now() + deadline;
    loop {
        if let CiReading::Observed(observation) = interest.current(head)
            && let Ok(checks) = &observation.result
            && let Some(state) = first_ci_state(checks)
        {
            if let Err(err) = work_db.record_family_ci_observation(work_item_id, head, state) {
                tracing::warn!(work_item_id, ?err, "first-CI watch: could not record the result");
            }
            return;
        }
        if observations
            .announced_head(pr_url)
            .is_some_and(|announced| announced != head)
        {
            return;
        }
        match work_db.family_first_ci_pending(work_item_id, head) {
            Ok(true) => {}
            _ => return,
        }
        match tokio::time::timeout_at(deadline, interest.changed()).await {
            Ok(Ok(())) => {}
            _ => return,
        }
    }
}
