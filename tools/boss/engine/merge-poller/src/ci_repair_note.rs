//! Records whether a PR held for CI has an automatic repair scheduled, so its
//! card does not promise a fix that is not being started.

use boss_work_db::{PendingMergeCheck, WorkDb};

use crate::ExecutionPublisher;

/// Why maintenance is off for a PR, given its labels.
pub(crate) fn maintenance_reason(labels: &[String]) -> &'static str {
    if crate::pr_labels_opt_out(labels) {
        "opt_out_label"
    } else {
        "maintenance_disabled"
    }
}

/// Store `no_repair` as the reason CI watch started no repair, or clear it when
/// `None`. A pending or running attempt also clears it, unless its revision has
/// already delivered and is only waiting on CI.
pub(crate) async fn record_repair(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    candidate: &PendingMergeCheck,
    no_repair: Option<&str>,
) {
    let reason = no_repair.filter(|_| !repair_in_flight(work_db, &candidate.work_item_id));
    let change = if reason.is_some() {
        "ci_continuation_no_repair"
    } else {
        "ci_continuation_repair_eligible"
    };
    let withheld = work_db.set_ci_repair_withheld_reason(&candidate.work_item_id, reason);
    let continuation = work_db.set_ci_continuation_no_repair_reason(&candidate.pr_url, reason);
    match withheld.and_then(|changed| continuation.map(|other| changed || other)) {
        Ok(true) => {
            publisher
                .publish_work_item_changed(&candidate.product_id, &candidate.work_item_id, change)
                .await;
        }
        Ok(false) => {}
        Err(err) => {
            tracing::warn!(pr_url = %candidate.pr_url, ?err, "ci_watch: failed to record repair state");
        }
    }
}

fn repair_in_flight(work_db: &WorkDb, work_item_id: &str) -> bool {
    let Ok(Some(attempt)) = work_db.active_ci_remediation_for_work_item(work_item_id) else {
        return false;
    };
    attempt.revision_task_id.is_none_or(|revision| {
        !work_db
            .is_delivered_ci_continuation_revision(&revision)
            .unwrap_or(false)
    })
}
