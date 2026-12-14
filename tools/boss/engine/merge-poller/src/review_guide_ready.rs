//! Ready-triggered review-guide notification for an open PR probe.
//!
//! Runs *after* `sweep_one` has processed the probe's conflict and CI axes so
//! conflict deferral, opt-out, or stopped conflict remediation has already
//! settled in `WorkDb` before deciding whether the PR is waiting on a person.

use super::*;

pub(super) fn maybe_report_ready(
    work_db: &WorkDb,
    completion_handler: Option<&dyn CompletionRequests>,
    candidate: &PendingMergeCheck,
    probe_result: &PrLifecycleProbe,
    open: &OpenPrStatus,
) {
    let (Some(handler), Some(head_sha)) = (completion_handler, probe_result.head_ref_oid.as_deref()) else {
        return;
    };
    if open.ci != OpenPrCiStatus::Clean {
        return;
    }
    let ready_for_human = match open.mergeability {
        OpenPrMergeability::Clean => true,
        OpenPrMergeability::Conflict => {
            handler.review_guide_conflicting_ready_enabled()
                && conflict_resolution_waits_on_human(work_db, candidate, &probe_result.labels)
        }
        OpenPrMergeability::Unknown => false,
    };
    if ready_for_human {
        handler.review_guide_ready_from_probe(&candidate.work_item_id, &candidate.pr_url, head_sha);
    }
}

/// True when a conflicting PR is waiting on a person rather than an automated
/// conflict resolver: no rebase attempt, `pending`/`running` conflict
/// resolution, or live conflict revision is in flight, and conflict handling
/// has settled into a human-owned state (deferred under
/// `conflict_resolution_deferral`, opted out of automatic PR maintenance, or
/// stopped after a `failed`/`abandoned` attempt).
fn conflict_resolution_waits_on_human(work_db: &WorkDb, candidate: &PendingMergeCheck, labels: &[String]) -> bool {
    if work_db
        .has_active_rebase_attempt_for_pr(&candidate.pr_url)
        .unwrap_or(true)
    {
        return false;
    }
    if work_db
        .active_conflict_resolution_for_work_item(&candidate.work_item_id)
        .map_or(true, |active| active.is_some())
    {
        return false;
    }
    if work_db
        .has_live_conflict_revision_for_pr(&candidate.pr_url)
        .unwrap_or(true)
    {
        return false;
    }
    if work_db
        .open_conflict_deferral(&candidate.work_item_id)
        .ok()
        .flatten()
        .is_some()
    {
        return true;
    }
    if crate::ci_watch::auto_pr_maintenance_disabled(work_db, candidate, labels) {
        return true;
    }
    work_db
        .latest_actionable_conflict_resolution(&candidate.work_item_id)
        .ok()
        .flatten()
        .is_some_and(|latest| {
            latest.pr_url == candidate.pr_url && matches!(latest.status.as_str(), "failed" | "abandoned")
        })
}
