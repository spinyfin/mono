//! Bridge from committed work-item changes on the event bus to board
//! `work_invalidated` pushes.
//!
//! Database-side writers (dependency and dispatch recovery, revision settle,
//! review-verdict application) often run with no frontend request to publish
//! on their behalf. They stage an [`boss_event_bus::Event`] in their
//! transaction instead, and this bridge turns each committed one into the
//! push that makes the app refetch.
//!
//! Activity events are recorded by database triggers as well as by writers, so
//! [`spawn_activity_invalidations`] follows the ledger itself.

use std::sync::Arc;
use std::time::Duration;

use crate::work::WorkDb;

/// How long to let a burst of commits settle before reading the ledger.
const ACTIVITY_COALESCE: Duration = Duration::from_millis(200);

/// Invalidate the product of every work item that gains an activity event.
/// Events already recorded when this is called are not replayed.
pub fn spawn_activity_invalidations(
    work_db: Arc<WorkDb>,
    publisher: Arc<dyn boss_execution_contracts::ExecutionPublisher>,
) -> anyhow::Result<tokio::task::JoinHandle<()>> {
    let committed = Arc::new(tokio::sync::Notify::new());
    let signal = committed.clone();
    // `notify_one` keeps a permit, so a commit during a read is not lost.
    work_db.set_commit_observer(move || signal.notify_one())?;
    let mut cursor = work_db.activity_cursor()?;
    Ok(boss_task_scope::spawn(async move {
        loop {
            committed.notified().await;
            tokio::time::sleep(ACTIVITY_COALESCE).await;
            match work_db.activity_targets_after(cursor) {
                Ok((next, targets)) => {
                    cursor = next;
                    for target in targets {
                        publisher
                            .publish_work_item_changed(&target.product_id, &target.work_item_id, "activity_event")
                            .await;
                    }
                }
                Err(err) => tracing::warn!(error = %err, "failed to read new activity events"),
            }
        }
    }))
}

/// Forward every committed `WorkItemChanged` and `ReviewVerdictApplied` event
/// to the board as a work-item invalidation.
pub fn spawn_notifications(
    event_bus: Arc<boss_event_bus::EventBus>,
    publisher: Arc<dyn boss_execution_contracts::ExecutionPublisher>,
) -> tokio::task::JoinHandle<()> {
    // Subscribe before returning so an immediately applied verdict is not lost.
    let subscription = event_bus.subscribe(boss_event_bus::TopicFilter::kinds([
        boss_event_bus::EventKind::ReviewVerdictApplied,
        boss_event_bus::EventKind::WorkItemChanged,
    ]));
    boss_task_scope::spawn(async move {
        forward_notifications(subscription, publisher.as_ref()).await;
    })
}

async fn forward_notifications(
    mut subscription: boss_event_bus::Subscription,
    publisher: &dyn boss_execution_contracts::ExecutionPublisher,
) {
    while let Some(event) = subscription.recv().await {
        let (product_id, task_id, reason) = match event {
            boss_event_bus::Event::ReviewVerdictApplied { product_id, task_id } => {
                (product_id, task_id, "review_verdict_applied")
            }
            boss_event_bus::Event::WorkItemChanged { product_id, task_id } => {
                (product_id, task_id, "work_item_changed")
            }
            _ => continue,
        };
        publisher.publish_work_item_changed(&product_id, &task_id, reason).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn task_changes_reach_the_board_through_the_registered_bridge() {
        let bus = Arc::new(boss_event_bus::EventBus::new());
        let publisher = Arc::new(crate::test_support::RecordingPublisher::default());
        let handle = spawn_notifications(bus.clone(), publisher.clone());
        bus.publish(boss_event_bus::Event::WorkItemChanged {
            product_id: "product".into(),
            task_id: "task".into(),
        });
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if !publisher.events.lock().await.is_empty() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            *publisher.events.lock().await,
            vec![("product".into(), "task".into(), "work_item_changed".into())]
        );
        handle.abort();
        let _ = handle.await;
    }

    #[tokio::test]
    async fn a_new_activity_event_invalidates_its_product() {
        let (_dir, db) = crate::test_support::open_db_arc();
        let product = crate::test_support::create_test_product(&db);
        let chore = crate::test_support::create_test_chore(&db, &product.id, "Watched");
        db.update_work_item(
            &chore.id,
            crate::work::WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some("https://github.com/example/repo/pull/1".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let publisher = Arc::new(crate::test_support::RecordingPublisher::default());
        let handle = spawn_activity_invalidations(db.clone(), publisher.clone()).unwrap();

        // No request handler and no event-bus event: only the ledger row.
        db.update_task_pr_poll_state(
            &chore.id,
            crate::work::PrPollStateInput::builder()
                .ci_required_state("fail")
                .review_required_state("approved")
                .pr_mergeable_state("mergeable")
                .pr_head_sha("head")
                .preserve_merge_queue_state(false)
                .build(),
        )
        .unwrap();

        tokio::time::timeout(Duration::from_secs(30), async {
            while publisher.events.lock().await.is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            *publisher.events.lock().await,
            vec![(product.id.clone(), chore.id.clone(), "activity_event".into())]
        );
        handle.abort();
        let _ = handle.await;
    }
}
