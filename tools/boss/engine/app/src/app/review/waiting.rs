//! Acknowledge a merge only after its local continuation is durable.
use super::*;

pub(super) async fn accept(
    work_db: &WorkDb,
    publisher: &dyn boss_execution_contracts::ExecutionPublisher,
    event_bus: &EventBus,
    identity: (&str, &str, &str),
    reply: (&Arc<SessionSink>, &str),
    (head_sha, confirmation): (&str, &str),
    reply_already_sent: bool,
) {
    let (product_id, work_item_id, pr_url) = identity;
    let (sink, request_id) = reply;
    match work_db.record_confirmed_waiting_merge_intent(work_item_id, pr_url, head_sha, confirmation) {
        Ok(_) => {
            // The fresh reconciliation supplies a queue URL only after verifying
            // that this PR's repository and base branch have a GitHub queue.
            if !reply_already_sent {
                send_response(
                    sink,
                    request_id,
                    FrontendEvent::MergeWhenReadyAccepted {
                        work_item_id: work_item_id.to_owned(),
                        pr_url: pr_url.to_owned(),
                        action: merge_when_ready::MergeAction::Requested.as_str().to_owned(),
                    },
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
                refuse_merge_when_ready(sink, request_id, work_item_id, message);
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
    reply: (&Arc<SessionSink>, &str),
    (error, confirmation): (&merge_when_ready::MergeNotAnswered, &str),
    reply_already_sent: bool,
) {
    let (product_id, work_item_id, pr_url) = identity;
    let (sink, request_id) = reply;
    // The DB falls back to its observed PR head when the initial probe could
    // not run. A later different head still pauses for renewed approval.
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let saved = merge_when_ready::merge_retry_not_before(work_db, error, now).and_then(|not_before| {
        work_db.record_confirmed_waiting_merge_retry(
            work_item_id,
            pr_url,
            error.head_sha.as_deref().unwrap_or(""),
            confirmation,
            now,
            not_before,
            error.retry_reason(),
        )
    });
    match saved {
        Ok(true) => {
            if !reply_already_sent {
                send_response(
                    sink,
                    request_id,
                    FrontendEvent::MergeWhenReadyAccepted {
                        work_item_id: work_item_id.into(),
                        pr_url: pr_url.into(),
                        action: merge_when_ready::MergeAction::Requested.as_str().into(),
                    },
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
                refuse_merge_when_ready(sink, request_id, work_item_id, message);
            }
        }
    }
}
