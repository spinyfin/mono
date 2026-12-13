//! Continue the same approved head through the existing merge poller.

use super::{
    DirectMergeExecutor, MergeFailure, MergeabilityUnsettled, WaitingForChecks, classify_direct_merge_error,
    is_merge_conflict,
};
use crate::merge_conflict_handoff::{ConflictReport, ConflictSource, report_conflict};
use crate::work::{GithubMergeIntentInsertInput, MergeIntentEnd, PendingMergeCheck, WorkDb};
use anyhow::Result;
use boss_engine_storage_values::merge_ledger::MergeLedgerEvent;
use boss_execution_contracts::ExecutionPublisher;
use boss_observation_contracts::{
    OpenPrCiStatus, OpenPrMergeability, PrLifecycleProbe, PrLifecycleState, PrReviewState,
};
use boss_protocol::{
    MERGE_INTENT_DETAIL_WAITING_CI_BUDGET_EXHAUSTED, MERGE_INTENT_INVALIDATED, MERGE_INTENT_NEEDS_REVIEW,
    MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION, MERGE_INTENT_REASON_CHANGES_REQUESTED,
    MERGE_INTENT_REASON_CI_FAILURE_EXHAUSTED, MERGE_INTENT_REASON_CI_FIX_DECLINED,
    MERGE_INTENT_REASON_GITHUB_RETRY_EXHAUSTED, MERGE_INTENT_REASON_REMERGE_REFUSED,
};
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

/// Pause after this many consecutive temporary or unclassified refusals on a waiting intent.
const UNCLASSIFIED_REFUSAL_LIMIT: u32 = 3;
/// Sweeps to wait for GitHub's merge state to settle after checks pass before
/// asking GitHub directly, so its typed refusal can pause the request.
const UNSETTLED_SWEEP_LIMIT: u32 = 3;

#[derive(Default)]
struct Streaks {
    unsettled: u32,
    refusals: u32,
}

/// Consecutive-sweep counters per intent. In memory on purpose: a restart
/// only restarts the bounded settling window, and no stored field is reused.
static STREAKS: LazyLock<Mutex<HashMap<String, Streaks>>> = LazyLock::new(Default::default);

fn with_streaks<T>(intent_id: &str, f: impl FnOnce(&mut Streaks) -> T) -> T {
    let mut map = STREAKS.lock().unwrap_or_else(|e| e.into_inner());
    f(map.entry(intent_id.to_owned()).or_default())
}

fn forget_streaks(intent_id: &str) {
    STREAKS.lock().unwrap_or_else(|e| e.into_inner()).remove(intent_id);
}

fn github_merge_state_ready(status: &str) -> bool {
    matches!(status.to_ascii_uppercase().as_str(), "CLEAN" | "UNSTABLE" | "HAS_HOOKS")
}

/// Once the scheduled retry time has passed, a card still waiting for CI or
/// mergeability must not keep showing a time in the past.
fn resume_after_stale_retry(db: &WorkDb, intent_id: &str) -> Result<ResumeOutcome> {
    Ok(
        if super::merge_transient_retry_enabled()
            && db.clear_due_merge_retry_detail(intent_id, boss_engine_utils::epoch_time::now_epoch_secs())?
        {
            ResumeOutcome::Progressed
        } else {
            ResumeOutcome::Unchanged
        },
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResumeOutcome {
    Unchanged,
    Progressed,
    ConflictHandedOff,
}

/// Every poll includes active merge requests, including after an engine restart.
/// No timer, cached-readiness decision, or independent retry loop is needed.
/// Returns `true` when this call newly handed a conflict off to conflict
/// resolution (so the sweep must not immediately resume the merge using the
/// same pass's stale clean probe).
pub async fn resume_waiting_merge(
    db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    candidate: &PendingMergeCheck,
    probe: &PrLifecycleProbe,
    executor: &dyn DirectMergeExecutor,
) -> bool {
    match resume_for_signoff(
        db,
        candidate,
        probe,
        executor,
        publisher.feature_flag_enabled("background_coordinator"),
    )
    .await
    {
        Ok(ResumeOutcome::Progressed) => {
            publisher
                .publish_work_item_changed(&candidate.product_id, &candidate.work_item_id, "waiting_merge_progress")
                .await;
            false
        }
        Ok(ResumeOutcome::ConflictHandedOff) => {
            publisher
                .publish_work_item_changed(&candidate.product_id, &candidate.work_item_id, "waiting_merge_progress")
                .await;
            true
        }
        Ok(ResumeOutcome::Unchanged) => false,
        Err(err) => {
            tracing::warn!(?err, work_item_id = %candidate.work_item_id, "could not reconcile waiting merge");
            false
        }
    }
}

#[cfg(test)]
async fn resume(
    db: &WorkDb,
    candidate: &PendingMergeCheck,
    probe: &PrLifecycleProbe,
    executor: &dyn DirectMergeExecutor,
) -> Result<ResumeOutcome> {
    resume_for_signoff(db, candidate, probe, executor, false).await
}

async fn resume_for_signoff(
    db: &WorkDb,
    candidate: &PendingMergeCheck,
    probe: &PrLifecycleProbe,
    executor: &dyn DirectMergeExecutor,
    background_coordinator_enabled: bool,
) -> Result<ResumeOutcome> {
    let Some(intent) = db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)? else {
        return Ok(ResumeOutcome::Unchanged);
    };
    if intent.reason.as_deref() != Some("waiting_for_checks") {
        return Ok(ResumeOutcome::Unchanged);
    }
    if db.is_parked_or_assume_not(&candidate.work_item_id, "continue waiting merge") {
        return Ok(ResumeOutcome::Unchanged);
    }
    if boss_github::is_github_traffic_paused() {
        return Ok(ResumeOutcome::Unchanged);
    }
    let PrLifecycleState::Open(open) = &probe.state else {
        return Ok(ResumeOutcome::Unchanged);
    };
    let pause = |reason: &'static str, detail: String| -> Result<ResumeOutcome> {
        forget_streaks(&intent.id);
        let status = if reason == MERGE_INTENT_REASON_CHANGES_REQUESTED {
            MERGE_INTENT_INVALIDATED
        } else {
            MERGE_INTENT_NEEDS_REVIEW
        };
        let changed = db.end_merge_intent(
            &intent.id,
            &MergeIntentEnd {
                status,
                reason,
                detail: Some(detail),
                decided_head_sha: probe.head_ref_oid.clone(),
            },
        )?;
        Ok(if changed {
            ResumeOutcome::Progressed
        } else {
            ResumeOutcome::Unchanged
        })
    };
    if matches!(probe.review, PrReviewState::ChangesRequested { .. }) {
        return pause(
            MERGE_INTENT_REASON_CHANGES_REQUESTED,
            "Merge paused: address the requested review changes, then merge again.".into(),
        );
    }
    if open.mergeability == OpenPrMergeability::Conflict || matches!(open.ci, OpenPrCiStatus::Failing { .. }) {
        if let Some((reason, detail)) =
            repair_unavailable(db, candidate, probe, matches!(open.ci, OpenPrCiStatus::Failing { .. }))?
        {
            return pause(reason, detail);
        }
        forget_streaks(&intent.id);
        let held = db.hold_merge_intent_for_repair(&intent.id)?;
        if open.mergeability == OpenPrMergeability::Conflict {
            return match hand_conflict_to_resolution(
                db,
                candidate,
                probe.base_ref_name.as_deref(),
                probe.head_ref_oid.as_deref(),
            )? {
                ResumeOutcome::Unchanged if held => Ok(ResumeOutcome::Progressed),
                outcome => Ok(outcome),
            };
        }
        return Ok(if held {
            ResumeOutcome::Progressed
        } else {
            ResumeOutcome::Unchanged
        });
    }
    // Once a resolution owns the request its own continuation merges the PR
    // after the fix; the head will have moved, which is not a reason to pause.
    if db.merge_conflict_resolution_requested(&candidate.work_item_id, &candidate.pr_url)? {
        return Ok(ResumeOutcome::Unchanged);
    }
    // Once accepted by GitHub, its submission record owns subsequent probes
    // (including when a conflict resolution armed a new head).
    if db
        .get_active_github_merge_intent(&candidate.work_item_id, &candidate.pr_url)?
        .is_some()
    {
        return Ok(ResumeOutcome::Unchanged);
    }
    let Some(head) = probe.head_ref_oid.as_deref().filter(|head| !head.is_empty()) else {
        return Ok(ResumeOutcome::Unchanged);
    };
    // The engine has yet to publish this draft. Neither the draft state nor a
    // head its author is still moving is a reason to pause before then.
    if probe.is_draft != Some(false)
        && db.draft_publication_holds_merge(&candidate.pr_url, boss_engine_utils::epoch_time::now_epoch_secs())?
    {
        return resume_after_stale_retry(db, &intent.id);
    }
    if !db.design_plan_merge_signoff_allows_continuation(
        &candidate.work_item_id,
        &candidate.pr_url,
        Some(head),
        background_coordinator_enabled,
    )? {
        db.clear_design_plan_merge_approval_logged(&candidate.work_item_id, "waiting merge continuation refused");
        return pause(
            MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION,
            "Merge paused: this design plan requires explicit Merge approval in Review for the current commit.".into(),
        );
    }
    if intent.approved_head_sha.as_deref() != Some(head) {
        if db.merge_intent_repaired_head(&intent, head)? || db.merge_intent_repair_pending(&intent)? {
            // A quick automatic repair can finish between two observations,
            // before this local wait ever sees the original CI/conflict failure.
            // Its publication receipt and PR diff belong to the repair gate.
            forget_streaks(&intent.id);
            return Ok(if db.hold_merge_intent_for_repair(&intent.id)? {
                ResumeOutcome::Progressed
            } else {
                ResumeOutcome::Unchanged
            });
        }
        return pause(
            MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION,
            "Merge paused: the PR changed. Review the new commits, then merge again.".into(),
        );
    }
    if open.mergeability != OpenPrMergeability::Clean || open.ci != OpenPrCiStatus::Clean {
        return resume_after_stale_retry(db, &intent.id);
    }
    // Definite refusals pause now with a plain-language reason.
    let state = probe.raw_merge_state_status.to_ascii_uppercase();
    if state == "BEHIND" {
        return pause(
            MERGE_INTENT_REASON_REMERGE_REFUSED,
            format!("Merge paused: {}", MergeFailure::BehindBase),
        );
    }
    if state == "DRAFT" {
        return pause(
            MERGE_INTENT_REASON_REMERGE_REFUSED,
            format!("Merge paused: {}", MergeFailure::Draft),
        );
    }
    if probe.review == PrReviewState::Required {
        return pause(
            MERGE_INTENT_REASON_REMERGE_REFUSED,
            format!("Merge paused: {}", MergeFailure::ReviewRequired),
        );
    }
    // mergeStateStatus can stay BLOCKED/UNKNOWN briefly after required checks
    // turn green. Wait a bounded number of sweeps, then ask GitHub anyway so
    // its typed refusal (or the merge itself) settles the request.
    if !github_merge_state_ready(&state) {
        let unsettled = with_streaks(&intent.id, |s| {
            s.unsettled += 1;
            s.unsettled
        });
        if unsettled <= UNSETTLED_SWEEP_LIMIT {
            return resume_after_stale_retry(db, &intent.id);
        }
    }
    // Recheck the durable approval immediately before the external side effect.
    if db
        .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)?
        .as_ref()
        .map(|i| &i.id)
        != Some(&intent.id)
    {
        return Ok(ResumeOutcome::Unchanged);
    }
    if super::merge_transient_retry_enabled()
        && !db.merge_retry_due(&intent.id, boss_engine_utils::epoch_time::now_epoch_secs())?
    {
        return Ok(ResumeOutcome::Unchanged);
    }
    // An old base is brought up to date first; the request keeps waiting.
    if executor.hold_before_submit(candidate, head).await {
        return Ok(ResumeOutcome::Unchanged);
    }
    db.observe_merge_lifecycle(
        &candidate.work_item_id,
        MergeLedgerEvent::MergeAttempted,
        "waiting_checks_passed",
    );
    let result = executor.execute_matching_head(&candidate.pr_url, Some(head)).await;
    let failure_observation = result
        .as_ref()
        .err()
        .filter(|err| !super::is_paused_merge_error(err))
        .map(|err| (classify_direct_merge_error(err), format!("{err:#}")));
    let outcome = async { match result {
        Ok(success) => {
            forget_streaks(&intent.id);
            if db
                .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)?
                .as_ref()
                .map(|i| &i.id)
                != Some(&intent.id)
            {
                db.record_unrecorded_merge_disarm(&candidate.work_item_id, &candidate.pr_url, &success.head_sha, None)?;
                Ok(ResumeOutcome::Progressed)
            } else {
                let queue_url = boss_engine_merge_poller::verified_github_merge_queue_url(probe);
                let detail = boss_engine_storage_values::merge_queue_section::queued_no_position_detail_with_url(
                    queue_url.as_deref(),
                );
                db.record_github_merge_intent(
                    GithubMergeIntentInsertInput::builder()
                        .work_item_id(&candidate.work_item_id)
                        .pr_url(&candidate.pr_url)
                        .head_sha(success.head_sha)
                        .build(),
                    &detail,
                )?;
                Ok(ResumeOutcome::Progressed)
            }
        }
        Err(err) if err.is::<super::MergeNotAnswered>() && super::merge_transient_retry_enabled() => {
            let error = err.downcast_ref::<super::MergeNotAnswered>().expect("typed temporary error");
            if super::schedule_merge_retry(db, &intent.id, error, boss_engine_utils::epoch_time::now_epoch_secs())? {
                Ok(ResumeOutcome::Progressed)
            } else {
                pause(
                    MERGE_INTENT_REASON_GITHUB_RETRY_EXHAUSTED,
                    format!(
                        "Merge paused: {} after six attempts. Merge again to retry.",
                        error.retry_reason()
                    ),
                )
            }
        }
        // A draft the engine has just published can still read as a draft to
        // the merge, which reports it this way: the request keeps waiting.
        Err(err)
            if err.is::<WaitingForChecks>()
                && db.draft_publication_holds_merge(&candidate.pr_url, boss_engine_utils::epoch_time::now_epoch_secs())? =>
        {
            resume_after_stale_retry(db, &intent.id)
        }
        // The poller saw checks pass and a ready merge state, but GitHub's
        // merge command still reported pending required checks.
        Err(err) if err.is::<WaitingForChecks>() => pause(
            MERGE_INTENT_REASON_REMERGE_REFUSED,
            "Merge paused: GitHub still reports pending checks after they passed. Check the PR on GitHub, then merge again.".into(),
        ),
        // GitHub refused with an unclassified error and a fresh probe still
        // read `mergeable == UNKNOWN`: keep the request standing across a
        // bounded number of unsettled sweeps so a subsequent `CONFLICTING`
        // probe can hand off to conflict resolution without losing the
        // request. The refusal budget still accumulates, so a mix of
        // unclassified refusals and UNKNOWN re-probes still pauses.
        Err(err) if err.is::<MergeabilityUnsettled>() => {
            let unsettled = with_streaks(&intent.id, |s| {
                s.unsettled += 1;
                s.unsettled
            });
            if unsettled > UNSETTLED_SWEEP_LIMIT {
                pause(
                    MERGE_INTENT_REASON_REMERGE_REFUSED,
                    "Merge paused: GitHub has not finished checking mergeability.".into(),
                )
            } else {
                tracing::info!(
                    work_item_id = %candidate.work_item_id,
                    pr_url = %candidate.pr_url,
                    unsettled,
                    "mergeability still UNKNOWN after refusal; keeping waiting request active",
                );
                resume_after_stale_retry(db, &intent.id)
            }
        }
        // GitHub refused for a conflict the probe had not yet shown, or for failed checks.
        Err(err)
            if is_merge_conflict(&err)
                || matches!(err.downcast_ref::<MergeFailure>(), Some(MergeFailure::FailedChecks)) =>
        {
            let is_ci_failure = !is_merge_conflict(&err);
            if let Some((reason, detail)) = repair_unavailable(db, candidate, probe, is_ci_failure)? {
                pause(reason, detail)
            } else {
                forget_streaks(&intent.id);
                let held = db.hold_merge_intent_for_repair(&intent.id)?;
                if !is_ci_failure {
                    let handed_off = hand_conflict_to_resolution(
                        db,
                        candidate,
                        probe.base_ref_name.as_deref(),
                        probe.head_ref_oid.as_deref(),
                    )?;
                    // The probe did not show this conflict, so nothing else would
                    // start the fix if GitHub keeps calling the PR mergeable.
                    report_conflict(
                        db,
                        &ConflictReport {
                            source: ConflictSource::WaitingMerge,
                            work_item_id: &candidate.work_item_id,
                            pr_url: &candidate.pr_url,
                            base_branch: probe.base_ref_name.as_deref(),
                            head_sha: probe.head_ref_oid.as_deref(),
                        },
                    )?;
                    match handed_off {
                        ResumeOutcome::Unchanged if held => Ok(ResumeOutcome::Progressed),
                        outcome => Ok(outcome),
                    }
                } else {
                    Ok(if held {
                        ResumeOutcome::Progressed
                    } else {
                        ResumeOutcome::Unchanged
                    })
                }
            }
        }
        Err(err)
            if matches!(
                err.downcast_ref::<MergeFailure>(),
                Some(
                    MergeFailure::Closed
                        | MergeFailure::Permission
                        | MergeFailure::HeadChanged
                        | MergeFailure::BranchRules
                        | MergeFailure::PushRestriction { .. }
                        | MergeFailure::BehindBase
                        | MergeFailure::MergeMethodNotAllowed
                        | MergeFailure::Draft
                        | MergeFailure::ReviewRequired
                        | MergeFailure::ChangesRequested
                )
            ) =>
        {
            let reason = match err.downcast_ref::<MergeFailure>() {
                Some(MergeFailure::ChangesRequested) => MERGE_INTENT_REASON_CHANGES_REQUESTED,
                Some(MergeFailure::HeadChanged) => MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION,
                _ => MERGE_INTENT_REASON_REMERGE_REFUSED,
            };
            pause(reason, format!("Merge paused: {err}"))
        }
        // Probe and required-check failures can be transient, so preserve approval
        // through the same bounded retry window as merge-command transport errors.
        Err(err) if super::is_paused_merge_error(&err) => {
            tracing::debug!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                "waiting merge deferred while GitHub traffic is paused",
            );
            Ok(ResumeOutcome::Unchanged)
        }
        Err(err) => {
            let refusals = with_streaks(&intent.id, |s| {
                s.refusals += 1;
                s.refusals
            });
            if refusals >= UNCLASSIFIED_REFUSAL_LIMIT {
                pause(
                    MERGE_INTENT_REASON_REMERGE_REFUSED,
                    "Merge paused: GitHub kept refusing this merge. Check the PR on GitHub, then merge again.".into(),
                )
            } else {
                tracing::warn!(?err, "temporary merge failure; keeping approved request active");
                Ok(ResumeOutcome::Unchanged)
            }
        }
    } }.await;
    if let Some((classification, detail)) = failure_observation {
        db.observe_direct_merge_attempt_failed(
            &candidate.work_item_id,
            &candidate.pr_url,
            "direct_merge_error",
            classification,
            Some(&detail),
            Some(head),
        );
    }
    outcome
}

fn repair_unavailable(
    db: &WorkDb,
    candidate: &PendingMergeCheck,
    probe: &PrLifecycleProbe,
    ci_failure: bool,
) -> Result<Option<(&'static str, String)>> {
    if crate::ci_watch::auto_pr_maintenance_disabled(db, candidate, &probe.labels) {
        return Ok(Some((
            MERGE_INTENT_REASON_CI_FIX_DECLINED,
            "Merge paused: automatic PR repairs are disabled. Fix the PR, then merge again.".into(),
        )));
    }
    if ci_failure
        && db.is_ci_failure_suppressed(
            &candidate.work_item_id,
            probe.head_ref_oid.as_deref().unwrap_or_default(),
        )?
    {
        return Ok(Some((
            MERGE_INTENT_REASON_CI_FIX_DECLINED,
            "Merge paused: automatic CI repairs were stopped for this commit. Fix the PR, then merge again.".into(),
        )));
    }
    if ci_failure
        && db.get_ci_attempts_used(&candidate.work_item_id)? >= db.effective_ci_budget(&candidate.work_item_id)?
    {
        return Ok(Some((
            MERGE_INTENT_REASON_CI_FAILURE_EXHAUSTED,
            MERGE_INTENT_DETAIL_WAITING_CI_BUDGET_EXHAUSTED.into(),
        )));
    }
    Ok(None)
}

/// Start resolving a conflict on the PR a waiting request is for, converting
/// the waiting marker into an ordinary standing request in the same write so
/// the resolution's new head does not later trip the waiting-head guard.
/// Returns `ConflictHandedOff` when this call newly entered conflict
/// resolution.
fn hand_conflict_to_resolution(
    db: &WorkDb,
    candidate: &PendingMergeCheck,
    base_branch: Option<&str>,
    head_sha: Option<&str>,
) -> Result<ResumeOutcome> {
    if db.merge_conflict_resolution_requested(&candidate.work_item_id, &candidate.pr_url)? {
        return Ok(ResumeOutcome::Unchanged);
    }
    let handoff = crate::merge_conflict_handoff::start_resolution(
        db,
        &candidate.work_item_id,
        &candidate.pr_url,
        &crate::merge_conflict_handoff::ConflictEvidence {
            confirmed: true,
            base_branch,
            head_sha,
        },
    );
    if handoff.is_none() {
        tracing::warn!(
            work_item_id = %candidate.work_item_id,
            "waiting merge: the PR conflicts but the card could not enter conflict resolution",
        );
        return Ok(ResumeOutcome::Unchanged);
    }
    Ok(ResumeOutcome::ConflictHandedOff)
}
#[cfg(test)]
#[path = "merge_waiting_tests.rs"]
mod tests;
