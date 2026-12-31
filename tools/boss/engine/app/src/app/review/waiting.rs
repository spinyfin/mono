//! Acknowledge a merge only after its local continuation is durable.
use super::*;

pub(super) async fn accept(
    work_db: &WorkDb,
    publisher: &dyn boss_execution_contracts::ExecutionPublisher,
    event_bus: &EventBus,
    identity: (&str, &str, &str),
    reply: (&dyn MergeReplySink, &str),
    (head_sha, confirmation): (&str, &str),
    reply_already_sent: bool,
) {
    let (product_id, work_item_id, pr_url) = identity;
    let (sink, request_id) = reply;
    match work_db.record_confirmed_waiting_merge_intent(work_item_id, pr_url, head_sha, confirmation) {
        Ok(_) => {
            finish_preparation(work_db, work_item_id, pr_url);
            // The fresh reconciliation supplies a queue URL only after verifying
            // that this PR's repository and base branch have a GitHub queue.
            if !reply_already_sent {
                super::merge_accepted(
                    sink,
                    request_id,
                    work_item_id.to_owned(),
                    pr_url.to_owned(),
                    merge_when_ready::MergeAction::Requested,
                );
            }
            event_bus.publish(Event::PrReconcileRequested {
                pr_url: pr_url.to_owned(),
            });
            publisher
                .publish_work_item_changed(product_id, work_item_id, "merge_waiting_for_checks")
                .await;
        }
        Err(err) => {
            let _ = work_db.forget_confirmed_merge_revisions(confirmation);
            tracing::error!(?err, work_item_id, "could not save waiting merge request");
            let message = super::MERGE_REQUEST_SAVE_FAILED.to_owned();
            if reply_already_sent {
                surface_ci_rebase_card_detail(
                    work_db,
                    publisher,
                    product_id,
                    work_item_id,
                    pr_url,
                    &message,
                    "merge_wait_save_failed",
                )
                .await;
            } else {
                super::merge_storage_error(sink, request_id, work_item_id, message);
            }
        }
    }
}

/// Keep the exact head and confirmation that encountered a temporary refusal.
pub(super) async fn accept_retry(
    work_db: &WorkDb,
    publisher: &dyn boss_execution_contracts::ExecutionPublisher,
    event_bus: &EventBus,
    identity: (&str, &str, &str),
    reply: (&dyn MergeReplySink, &str),
    (error, confirmation): (&merge_when_ready::MergeNotAnswered, &str),
    reply_already_sent: bool,
) {
    let (product_id, work_item_id, pr_url) = identity;
    let (sink, request_id) = reply;
    // The DB falls back to its observed PR head when the initial probe could
    // not run. A later different head still pauses for renewed approval.
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let not_before = merge_when_ready::merge_retry_not_before(error, now);
    let saved = work_db.record_confirmed_waiting_merge_retry(
        work_item_id,
        pr_url,
        error.head_sha.as_deref().unwrap_or(""),
        confirmation,
        (now, not_before, error.retry_reason()),
    );
    match saved {
        Ok(true) => {
            finish_preparation(work_db, work_item_id, pr_url);
            if !reply_already_sent {
                super::merge_accepted(
                    sink,
                    request_id,
                    work_item_id.into(),
                    pr_url.into(),
                    merge_when_ready::MergeAction::Requested,
                );
            }
            publisher
                .publish_work_item_changed(product_id, work_item_id, "merge_retry_scheduled")
                .await;
            event_bus.publish(Event::PrReconcileRequested { pr_url: pr_url.into() });
        }
        result => {
            let _ = work_db.forget_confirmed_merge_revisions(confirmation);
            tracing::error!(?result, work_item_id, "could not schedule GitHub merge retry");
            let message = super::MERGE_REQUEST_SAVE_FAILED.to_owned();
            if reply_already_sent {
                surface_ci_rebase_card_detail(
                    work_db,
                    publisher,
                    product_id,
                    work_item_id,
                    pr_url,
                    &message,
                    "merge_retry_save_failed",
                )
                .await;
            } else {
                super::merge_storage_error(sink, request_id, work_item_id, message);
            }
        }
    }
}

fn finish_preparation(db: &WorkDb, item: &str, pr: &str) {
    if let Err(err) = db.finish_merge_preparation(item, pr) {
        tracing::warn!(work_item_id = item, %err, "could not finish merge preparation");
    }
}
