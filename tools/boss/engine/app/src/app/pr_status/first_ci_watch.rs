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

use crate::app::*;
use boss_feature_flags::FeatureFlagsStore;
use boss_github::LeafVerdict;
use boss_observation_contracts::ci_observations::{CheckRole, CiChecks, CiObservations, CiReading};
use boss_observation_contracts::{MergeProbe, OpenPrCiStatus};

/// How long the watcher keeps its interest in a head whose CI never settles.
const WATCH_DEADLINE: Duration = Duration::from_secs(4 * 60 * 60);

/// Timing of one watcher.
#[derive(Clone, Copy)]
pub(in crate::app) struct Bounds {
    /// How long the watcher may run.
    pub(in crate::app) deadline: Duration,
    /// Longest it sleeps before re-reading the kill switch and the ledger,
    /// however quiet its interest is.
    pub(in crate::app) recheck: Duration,
    /// Pause between commit-addressed lookups of a head the PR has moved past.
    pub(in crate::app) retry: Duration,
}

const DEFAULT_BOUNDS: Bounds = Bounds {
    deadline: WATCH_DEADLINE,
    recheck: Duration::from_secs(60),
    retry: Duration::from_secs(60),
};

/// Bound on one commit-addressed lookup.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(60);

/// The ledger state for one observation: `fail` as soon as any required CI
/// check has failed, `success` once every check has settled clean, and `None`
/// while the result is not terminal. The single definition both the worker's
/// `boss pr checks` and the engine watcher record with.
pub(in crate::app) fn first_ci_state(checks: &CiChecks) -> Option<&'static str> {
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
pub(in crate::app) fn record_publication(
    server_state: &Arc<ServerState>,
    execution_id: &str,
    sha: &str,
    pr_url: Option<&str>,
) {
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
    let probe = server_state.merge_probe.clone();
    let flags = server_state.feature_flags.clone();
    tokio::spawn(async move {
        let target = Target {
            work_item_id: &work_item_id,
            pr_url: &pr_url,
            head: &head,
        };
        watch(&work_db, &observations, probe.as_ref(), &flags, target, DEFAULT_BOUNDS).await;
    });
}

/// Start a watcher for every open family whose first head is pinned but whose
/// first CI result was never recorded, such as one a restart interrupted.
/// Each gets a fresh bounded deadline.
pub(in crate::app) fn rearm(server_state: &Arc<ServerState>) {
    if !server_state
        .feature_flags
        .is_enabled(boss_feature_flags::FAMILY_FIRST_CI_WATCH_FLAG)
    {
        return;
    }
    match server_state.work_db.family_first_ci_unresolved() {
        Ok(rows) => {
            for (work_item_id, pr_url, head) in rows {
                spawn(server_state, work_item_id, pr_url, head);
            }
        }
        Err(err) => tracing::warn!(?err, "first-CI watch: could not list unresolved families"),
    }
}

/// The ledger row and PR head one watcher resolves.
#[derive(Clone, Copy)]
pub(in crate::app) struct Target<'a> {
    pub(in crate::app) work_item_id: &'a str,
    pub(in crate::app) pr_url: &'a str,
    pub(in crate::app) head: &'a str,
}

/// Resolve `target.head`'s first terminal required-CI result into the ledger:
/// from the shared PR observation while the PR is still on that head, and by
/// commit id once the PR has moved past it, since GitHub keeps each commit's
/// results. Gives up when the ledger no longer wants the result, the
/// `family_first_ci_watch` switch is turned off, GitHub has no result for the
/// commit, or the deadline in `bounds` passes. The shared interest is held only while the PR
/// is on `head`.
pub(in crate::app) async fn watch(
    work_db: &WorkDb,
    observations: &CiObservations,
    probe: &dyn MergeProbe,
    flags: &FeatureFlagsStore,
    target: Target<'_>,
    bounds: Bounds,
) {
    let Target {
        work_item_id,
        pr_url,
        head,
    } = target;
    let record = |state: &str| {
        if let Err(err) = work_db.record_family_ci_observation(work_item_id, head, state) {
            tracing::warn!(work_item_id, ?err, "first-CI watch: could not record the result");
        }
    };
    let mut interest = Some(observations.subscribe(pr_url));
    let deadline = tokio::time::Instant::now() + bounds.deadline;
    loop {
        if !flags.is_enabled(boss_feature_flags::FAMILY_FIRST_CI_WATCH_FLAG) {
            return;
        }
        if !matches!(work_db.family_first_ci_pending(work_item_id, head), Ok(true)) {
            return;
        }
        if let Some(current) = &interest {
            if let CiReading::Observed(observation) = current.current(head)
                && let Ok(checks) = &observation.result
                && let Some(state) = first_ci_state(checks)
            {
                record(state);
                return;
            }
            let moved_on = observations
                .announced_head(pr_url)
                .or_else(|| current.observed_head().map(|(observed, _)| observed))
                .is_some_and(|latest| latest != head);
            if moved_on {
                interest = None;
            }
        }
        let wake = (tokio::time::Instant::now() + bounds.recheck).min(deadline);
        if interest.is_none() {
            match tokio::time::timeout(LOOKUP_TIMEOUT, probe.probe_commit_ci(pr_url, head)).await {
                Ok(Ok(Some(checks))) => {
                    if let Some(state) = first_ci_state(&checks) {
                        record(state);
                        return;
                    }
                }
                Ok(Ok(None)) => return,
                Ok(Err(err)) => {
                    tracing::debug!(work_item_id, %err, "first-CI watch: commit CI lookup failed; will retry")
                }
                Err(_) => tracing::debug!(work_item_id, "first-CI watch: commit CI lookup timed out; will retry"),
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return;
        }
        match &mut interest {
            Some(current) => {
                if let Ok(Err(_)) = tokio::time::timeout_at(wake, current.changed()).await {
                    return;
                }
            }
            None => tokio::time::sleep_until((tokio::time::Instant::now() + bounds.retry).min(deadline)).await,
        }
    }
}
