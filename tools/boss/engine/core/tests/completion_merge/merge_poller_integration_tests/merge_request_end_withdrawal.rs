//! A merge request ended by a revision has its GitHub submission withdrawn by
//! the next whole poller pass.

use super::*;
use boss_engine_runtime::merge_when_ready::{DirectMergeExecutor, DirectMergeSuccess};
use boss_engine_runtime::work::{FakePrStateChecker, GithubMergeIntentInsertInput, PrOpenState};
use boss_protocol::CreateRevisionInput;
use boss_work_db::WorkDbTestCreators;
use std::sync::atomic::{AtomicUsize, Ordering};

const PR: &str = "https://github.com/foo/bar/pull/5381";

#[derive(Default)]
struct Withdrawals(AtomicUsize);

#[async_trait]
impl DirectMergeExecutor for Withdrawals {
    async fn execute(&self, _: &str) -> Result<DirectMergeSuccess> {
        panic!("an ended request is never resubmitted")
    }

    async fn disarm(&self, _: &str) -> Result<()> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// A requested merge GitHub accepted, then ended by a revision the repo owner
/// asked for.
fn ended_by_owner_revision() -> (WorkDb, String) {
    let db = boss_work_db::test_support::open_with_cached_schema(":memory:".into()).unwrap();
    let (_, id) = make_chore_in_review(&db, "Withdraw on revision", PR);
    db.record_merge_intent(&id, PR, Some("original")).unwrap();
    db.record_github_merge_intent(
        GithubMergeIntentInsertInput::builder()
            .work_item_id(&id)
            .pr_url(PR)
            .head_sha("original")
            .build(),
        "{}",
    )
    .unwrap();
    db.create_revision(
        CreateRevisionInput::builder()
            .parent_task_id(&id)
            .description("Change the approach")
            .build(),
        &FakePrStateChecker::always(PrOpenState::Open),
    )
    .unwrap();
    assert!(db.merge_disarm_pending(&id, PR).unwrap());
    (db, id)
}

async fn pass(db: &WorkDb, probe: &StubProbe, executor: Arc<Withdrawals>) {
    let host = core_host().with_merge_executor(executor);
    run_one_pass(db, probe, &RecordingPublisher::default(), None, None, Some(&host)).await;
}

#[tokio::test]
async fn a_queued_or_armed_merge_is_withdrawn_once() {
    let queued = probe_with_queue_fields(true, Some("AWAITING_CHECKS"), Some(1), None, false, None);
    let armed = probe_with_queue_fields(false, None, None, None, true, None);
    for observed in [queued, armed] {
        let (db, id) = ended_by_owner_revision();
        let probe = StubProbe::new();
        probe.set_probe(PR, observed);
        let executor = Arc::new(Withdrawals::default());
        pass(&db, probe.as_ref(), executor.clone()).await;
        pass(&db, probe.as_ref(), executor.clone()).await;
        assert_eq!(executor.0.load(Ordering::SeqCst), 1);
        assert!(!db.merge_disarm_pending(&id, PR).unwrap());
    }
}

#[tokio::test]
async fn a_merge_that_wins_the_race_is_still_recorded_as_merged() {
    let (db, id) = ended_by_owner_revision();
    let probe = StubProbe::new();
    probe.set(PR, PrLifecycleState::Merged);
    let executor = Arc::new(Withdrawals::default());
    pass(&db, probe.as_ref(), executor.clone()).await;
    assert_eq!(executor.0.load(Ordering::SeqCst), 0);
    assert!(!db.merge_disarm_pending(&id, PR).unwrap());
    let WorkItem::Chore(chore) = db.get_work_item(&id).unwrap() else {
        panic!("expected a chore");
    };
    assert_eq!(chore.status, TaskStatus::Done);
}
