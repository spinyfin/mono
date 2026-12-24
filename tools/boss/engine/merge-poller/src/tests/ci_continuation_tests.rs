//! A PR delivered ahead of its CI is polled like one in review, and a failure
//! goes through the usual CI watch without releasing the hold.

use boss_protocol::TaskStatus;
use boss_work_db::CiContinuationState;

use super::*;

const PR: &str = "https://github.com/foo/bar/pull/900";

#[tokio::test]
async fn a_held_card_gets_one_ci_fix_and_stays_held() {
    let (_dir, db) = open_db();
    let (_, chore) = make_chore_in_review(&db, "held", PR);
    hold_for_ci(&db, &chore, PR, "head-1");
    let probe = StubProbe::new();
    probe.set_probe(PR, probe_ci_failing(PR, "head-1"));
    let publisher = RecordingPublisher::default();

    for _ in 0..2 {
        run_one_pass(&db, probe.as_ref(), &publisher, None, None, None).await;
    }

    assert!(probe.call_count(PR) > 0);
    assert_eq!(db.get_ci_attempts_used(&chore).unwrap(), 1);
    assert_eq!(db.list_ci_remediations(None, &[], Some(&chore), None).unwrap().len(), 1);
    let (WorkItem::Task(task) | WorkItem::Chore(task)) = db.get_work_item(&chore).unwrap() else {
        panic!("expected a task");
    };
    assert_eq!(task.status, TaskStatus::Active);
    assert_eq!(db.ci_continuation(PR).unwrap().unwrap().accepted_head, "head-1");
    assert_ne!(
        db.ci_continuation(PR).unwrap().unwrap().state,
        CiContinuationState::Satisfied
    );
}
