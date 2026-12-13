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
    waiting_for_branch_update: bool,
) {
    let (product_id, work_item_id, pr_url) = identity;
    let (sink, request_id) = reply;
    let recorded = if waiting_for_branch_update {
        work_db.record_confirmed_waiting_merge_for_branch_update(work_item_id, pr_url, head_sha, confirmation)
    } else {
        work_db.record_confirmed_waiting_merge_intent(work_item_id, pr_url, head_sha, confirmation)
    };
    match recorded {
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
