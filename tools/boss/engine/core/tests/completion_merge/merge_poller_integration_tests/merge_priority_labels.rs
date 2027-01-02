//! Merge-priority label reconciliation runs off the poller's critical path:
//! a label API that never returns must not hold up later merge work, and its
//! timeout must release the label for retry.

use super::*;
use boss_engine_merge_priority_label::MergePriorityLabelApi;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[derive(Default)]
struct HangingLabelApi {
    add_calls: AtomicUsize,
    hang_next_add: AtomicBool,
}

#[async_trait]
impl MergePriorityLabelApi for HangingLabelApi {
    async fn add_label(&self, _pr_url: &str, _label: &str) -> Result<()> {
        self.add_calls.fetch_add(1, Ordering::SeqCst);
        if self.hang_next_add.swap(false, Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        Ok(())
    }

    async fn remove_label(&self, _pr_url: &str, _label: &str) -> Result<()> {
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn hanging_label_call_does_not_block_merge_work_and_can_be_retried() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let label_pr = "https://github.com/foo/bar/pull/7001";
    let merged_pr = "https://github.com/foo/bar/pull/7002";
    let (_, label_task) = make_chore_in_review(&db, "label-target", label_pr);
    db.begin_merge_preparation(&label_task, label_pr, "Rebasing onto main")
        .unwrap();
    let (_, merged_task) = make_chore_in_review(&db, "merged-target", merged_pr);

    let probe = StubProbe::new();
    probe.set_with_base_head(
        label_pr,
        PrLifecycleState::Open(OpenPrStatus::clean()),
        "base",
        "head-label",
    );
    probe.set(merged_pr, PrLifecycleState::Merged);

    let api = Arc::new(HangingLabelApi::default());
    api.hang_next_add.store(true, Ordering::SeqCst);
    let host = core_host();
    host.set_merge_priority_labels(api.clone());
    let publisher = RecordingPublisher::default();

    run_one_pass(&db, probe.as_ref(), &publisher, None, None, Some(&host)).await;

    // The label call is still hanging, yet the pass reached its later merge
    // work and marked the merged PR done.
    let WorkItem::Chore(merged) = db.get_work_item(&merged_task).unwrap() else {
        panic!("expected a chore");
    };
    assert_eq!(merged.status, TaskStatus::Done);
    for _ in 0..50 {
        if api.add_calls.load(Ordering::SeqCst) == 1 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        api.add_calls.load(Ordering::SeqCst),
        1,
        "background label call must start (desired={:?}, record={:?})",
        db.merge_priority_label_is_desired(label_pr),
        db.merge_priority_label_record(label_pr)
    );

    // Advance past the label call timeout so the error is recorded and the
    // per-PR lock and in-progress marker are released.
    let mut timed_out = false;
    for _ in 0..50 {
        tokio::task::yield_now().await;
        if let Some(rec) = db.merge_priority_label_record(label_pr).unwrap()
            && rec.last_error.as_deref().is_some_and(|err| err.contains("timed out"))
        {
            timed_out = true;
            break;
        }
        tokio::time::advance(Duration::from_secs(1)).await;
    }
    assert!(timed_out, "a hanging label call must time out and record its error");

    // Clear the retry backoff and reconcile again: the label can be retried.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_priority_labels SET last_attempt_at = 0 WHERE pr_url = ?1 AND label = 'merge-requested'",
            [label_pr],
        )
        .unwrap();
    reconcile_one(&db, probe.as_ref(), &publisher, None, None, Some(&host), label_pr).await;
    let mut retried = false;
    for _ in 0..50 {
        tokio::task::yield_now().await;
        if api.add_calls.load(Ordering::SeqCst) == 2
            && db
                .merge_priority_label_record(label_pr)
                .unwrap()
                .is_some_and(|rec| rec.state == boss_work_db::MERGE_PRIORITY_LABEL_PRESENT)
        {
            retried = true;
            break;
        }
        tokio::time::advance(Duration::from_millis(20)).await;
    }
    assert!(retried, "the label add must be retried after its timeout");
}
