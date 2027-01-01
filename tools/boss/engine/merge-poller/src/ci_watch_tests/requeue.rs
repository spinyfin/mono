use super::helpers::*;

use std::sync::Mutex;

use anyhow::Result;
use async_trait::async_trait;

const FLAG: &str = crate::MERGE_QUEUE_REQUEUE_AFTER_FAILURE.name;

#[derive(Default)]
struct FakeRequeuer {
    calls: Mutex<Vec<String>>,
    fail: bool,
    not_submitted: bool,
}

#[async_trait]
impl crate::queue_ci_contract::QueueRequeuer for FakeRequeuer {
    async fn requeue_same_head(
        &self,
        _work_db: &WorkDb,
        _candidate: &PendingMergeCheck,
        pr_head_sha: &str,
    ) -> Result<bool> {
        self.calls.lock().unwrap().push(pr_head_sha.to_owned());
        if self.fail {
            anyhow::bail!("github is unavailable");
        }
        Ok(!self.not_submitted)
    }
}

fn request_merge(db: &WorkDb, chore: &str, pr: &str, head: &str) {
    db.record_merge_intent(chore, pr, Some(head)).unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_head_sha = ?2 WHERE id = ?1",
            rusqlite::params![chore, head],
        )
        .unwrap();
}

fn clean_probe(pr: &str, head: &str) -> PrLifecycleProbe {
    probe(pr, head)
}

fn conflicting_probe(pr: &str, head: &str) -> PrLifecycleProbe {
    PrLifecycleProbe::builder()
        .url(pr)
        .state(PrLifecycleState::Open(OpenPrStatus {
            mergeability: OpenPrMergeability::Conflict,
            ci: OpenPrCiStatus::Clean,
        }))
        .base_ref_oid("base-1")
        .head_ref_oid(head)
        .labels(Vec::new())
        .review(crate::PrReviewState::Unknown)
        .build()
}

#[derive(Clone, Copy)]
struct QueueFailure<'a> {
    head: &'a str,
    queue_sha: &'a str,
    event_at: &'a str,
}

async fn detect(
    db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    requeuer: &FakeRequeuer,
    candidate: &PendingMergeCheck,
    failure: QueueFailure<'_>,
    failures: &[RequiredCheckFailure],
) -> bool {
    let QueueFailure {
        head,
        queue_sha,
        event_at,
    } = failure;
    let observed = clean_probe(&candidate.pr_url, head);
    on_merge_queue_rebounce_detected_with_context(
        db,
        crate::queue_ci_contract::test_context(publisher),
        candidate,
        MergeQueueRebounceEvent {
            pr_head_sha: head,
            queue_commit_sha: queue_sha,
            queue_base_sha: Some("queue-base"),
            failures,
            requeue: crate::queue_ci_contract::QueueRequeueContext {
                requeuer: Some(requeuer),
                current_probe: Some(&observed),
                event_created_at: Some(event_at),
            },
        },
    )
    .await
}

fn only_repair(db: &WorkDb, chore: &str) -> crate::work::CiRemediation {
    let attempts = db.list_ci_remediations(None, &[], Some(chore), None).unwrap();
    assert_eq!(attempts.len(), 1, "expected exactly one CI repair row");
    attempts.into_iter().next().unwrap()
}

#[tokio::test]
async fn first_queue_failure_requeues_once_without_a_repair_or_budget() {
    let (_dir, db) = open_db();
    let pr = "https://github.com/foo/bar/pull/6001";
    let (product, chore) = make_in_review(&db, "queue requeue first", pr);
    let candidate = candidate(&product, &chore, pr);
    request_merge(&db, &chore, pr, "head");
    let publisher = RecordingPublisher::with_enabled_flag(FLAG);
    let requeuer = FakeRequeuer::default();

    assert!(
        detect(
            &db,
            &publisher,
            &requeuer,
            &candidate,
            QueueFailure {
                head: "head",
                queue_sha: "queue-1",
                event_at: "2027-01-01T00:00:01Z",
            },
            &one_failure(),
        )
        .await
    );

    assert_eq!(*requeuer.calls.lock().unwrap(), vec!["head".to_owned()]);
    assert!(
        db.list_ci_remediations(None, &[], Some(&chore), None)
            .unwrap()
            .is_empty(),
        "requeue must not mint a CI repair"
    );
    assert_eq!(db.get_ci_attempts_used(&chore).unwrap(), 0);
    assert!(
        db.list_executions(Some(&chore))
            .unwrap()
            .iter()
            .all(|execution| execution.kind != ExecutionKind::RevisionImplementation)
    );
    let row = db.merge_queue_requeue_for_head(&chore, "head").unwrap().unwrap();
    assert_eq!(row.status, "requeued");
    assert_eq!(row.queue_commit_sha.as_deref(), Some("queue-1"));
    assert!(row.failed_checks.contains("ci/test"));
    let detail = db.get_task_merge_queue_detail(&chore).unwrap().unwrap();
    assert!(detail.contains("Requeued after a merge queue CI failure"), "{detail}");
}

#[tokio::test]
async fn second_queue_failure_repairs_with_both_failures_evidence() {
    let (_dir, db) = open_db();
    let pr = "https://github.com/foo/bar/pull/6002";
    let (product, chore) = make_in_review(&db, "queue requeue second", pr);
    let candidate = candidate(&product, &chore, pr);
    request_merge(&db, &chore, pr, "head");
    let publisher = RecordingPublisher::with_enabled_flag(FLAG);
    let requeuer = FakeRequeuer::default();

    assert!(
        detect(
            &db,
            &publisher,
            &requeuer,
            &candidate,
            QueueFailure {
                head: "head",
                queue_sha: "queue-1",
                event_at: "2027-01-01T00:00:01Z",
            },
            &[failure("ci/test", "FAILURE")],
        )
        .await
    );
    assert!(
        detect(
            &db,
            &publisher,
            &requeuer,
            &candidate,
            // A retry can reproduce the same synthetic merge commit when the
            // base has not moved; the dequeue-event identity distinguishes it.
            QueueFailure {
                head: "head",
                queue_sha: "queue-1",
                event_at: "2027-01-01T00:00:02Z",
            },
            &[failure("ci/test", "FAILURE")],
        )
        .await
    );

    assert_eq!(requeuer.calls.lock().unwrap().len(), 1, "one requeue per head");
    let repair = only_repair(&db, &chore);
    assert_eq!(repair.failure_kind.as_deref(), Some("merge_queue_rebounce"));
    assert_eq!(repair.before_commit_sha.as_deref(), Some("queue-1"));
    let checks: Vec<serde_json::Value> = serde_json::from_str(&repair.failed_checks).unwrap();
    assert_eq!(checks.len(), 2);
    assert!(checks.iter().all(|check| check["queue_sha"] == "queue-1"));
    let observed: std::collections::HashSet<_> = checks
        .iter()
        .filter_map(|check| check["queue_observed_at"].as_str())
        .collect();
    assert!(observed.contains("2027-01-01T00:00:01Z"));
    assert!(observed.contains("2027-01-01T00:00:02Z"));
    assert_eq!(db.get_ci_attempts_used(&chore).unwrap(), 1);
    let row = db.merge_queue_requeue_for_head(&chore, "head").unwrap().unwrap();
    assert_eq!(row.status, "failed_again");
    assert!(row.result_detail.unwrap().contains("queue-1"));
}

#[tokio::test]
async fn duplicate_observation_and_restart_do_not_requeue_twice() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("boss.db");
    let db = boss_work_db::test_support::open_with_cached_schema(path.clone()).unwrap();
    let pr = "https://github.com/foo/bar/pull/6003";
    let (product, chore) = make_in_review(&db, "queue requeue duplicate", pr);
    let candidate = candidate(&product, &chore, pr);
    request_merge(&db, &chore, pr, "head");
    let publisher = RecordingPublisher::with_enabled_flag(FLAG);
    let requeuer = FakeRequeuer::default();

    assert!(
        detect(
            &db,
            &publisher,
            &requeuer,
            &candidate,
            QueueFailure {
                head: "head",
                queue_sha: "queue-1",
                event_at: "2027-01-01T00:00:01Z",
            },
            &one_failure(),
        )
        .await
    );
    assert!(
        !detect(
            &db,
            &publisher,
            &requeuer,
            &candidate,
            QueueFailure {
                head: "head",
                queue_sha: "queue-1",
                event_at: "2027-01-01T00:00:01Z",
            },
            &one_failure(),
        )
        .await,
        "a repeated observation must not requeue or repair"
    );
    assert_eq!(requeuer.calls.lock().unwrap().len(), 1);
    assert!(
        db.list_ci_remediations(None, &[], Some(&chore), None)
            .unwrap()
            .is_empty()
    );

    drop(db);
    let db = boss_work_db::test_support::open_with_cached_schema(path).unwrap();
    assert!(
        !detect(
            &db,
            &publisher,
            &requeuer,
            &candidate,
            QueueFailure {
                head: "head",
                queue_sha: "queue-1",
                event_at: "2027-01-01T00:00:01Z",
            },
            &one_failure(),
        )
        .await
    );
    assert_eq!(requeuer.calls.lock().unwrap().len(), 1);
    assert!(
        db.list_ci_remediations(None, &[], Some(&chore), None)
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn changed_head_conflict_or_cancelled_request_does_not_requeue() {
    for case in ["changed_head", "conflict", "cancelled"] {
        let (_dir, db) = open_db();
        let pr = "https://github.com/foo/bar/pull/6004";
        let (product, chore) = make_in_review(&db, case, pr);
        let candidate = candidate(&product, &chore, pr);
        if case != "cancelled" {
            request_merge(&db, &chore, pr, "head");
        }
        let publisher = RecordingPublisher::with_enabled_flag(FLAG);
        let requeuer = FakeRequeuer::default();
        let observed = if case == "conflict" {
            conflicting_probe(pr, "head")
        } else {
            clean_probe(pr, if case == "changed_head" { "new-head" } else { "head" })
        };
        assert!(
            on_merge_queue_rebounce_detected_with_context(
                &db,
                crate::queue_ci_contract::test_context(&publisher),
                &candidate,
                MergeQueueRebounceEvent {
                    pr_head_sha: "head",
                    queue_commit_sha: "queue-1",
                    queue_base_sha: None,
                    failures: &one_failure(),
                    requeue: crate::queue_ci_contract::QueueRequeueContext {
                        requeuer: Some(&requeuer),
                        current_probe: Some(&observed),
                        event_created_at: Some("2027-01-01T00:00:01Z"),
                    },
                },
            )
            .await,
            "{case}"
        );
        assert!(requeuer.calls.lock().unwrap().is_empty(), "{case}");
        assert_eq!(only_repair(&db, &chore).attempt_kind, "fix", "{case}");
    }
}

#[tokio::test]
async fn failed_requeue_call_falls_back_to_repair() {
    let (_dir, db) = open_db();
    let pr = "https://github.com/foo/bar/pull/6005";
    let (product, chore) = make_in_review(&db, "queue requeue failure", pr);
    let candidate = candidate(&product, &chore, pr);
    request_merge(&db, &chore, pr, "head");
    let publisher = RecordingPublisher::with_enabled_flag(FLAG);
    let requeuer = FakeRequeuer {
        fail: true,
        ..FakeRequeuer::default()
    };

    assert!(
        detect(
            &db,
            &publisher,
            &requeuer,
            &candidate,
            QueueFailure {
                head: "head",
                queue_sha: "queue-1",
                event_at: "2027-01-01T00:00:01Z",
            },
            &one_failure(),
        )
        .await
    );
    assert_eq!(requeuer.calls.lock().unwrap().len(), 1);
    assert_eq!(only_repair(&db, &chore).attempt_kind, "fix");
    let row = db.merge_queue_requeue_for_head(&chore, "head").unwrap().unwrap();
    assert_eq!(row.status, "requeue_failed");
    assert!(row.result_detail.unwrap().contains("github is unavailable"));
    assert!(db.list_attention_items_for_work_item(&chore).unwrap().iter().any(
        |item| item.kind == boss_engine_storage_values::attention_kinds::MERGE_QUEUE_REQUEUE_FAILED_ATTENTION_KIND
    ));
}

#[tokio::test]
async fn flag_off_restores_repair_on_first_failure() {
    let (_dir, db) = open_db();
    let pr = "https://github.com/foo/bar/pull/6006";
    let (product, chore) = make_in_review(&db, "queue requeue flag off", pr);
    let candidate = candidate(&product, &chore, pr);
    request_merge(&db, &chore, pr, "head");
    let publisher = RecordingPublisher::default();
    let requeuer = FakeRequeuer::default();

    assert!(
        detect(
            &db,
            &publisher,
            &requeuer,
            &candidate,
            QueueFailure {
                head: "head",
                queue_sha: "queue-1",
                event_at: "2027-01-01T00:00:01Z",
            },
            &one_failure(),
        )
        .await
    );
    assert!(requeuer.calls.lock().unwrap().is_empty());
    assert_eq!(only_repair(&db, &chore).attempt_kind, "fix");
    assert!(db.merge_queue_requeue_for_head(&chore, "head").unwrap().is_none());
}

#[tokio::test]
async fn a_new_head_gets_a_fresh_requeue_allowance() {
    let (_dir, db) = open_db();
    let pr = "https://github.com/foo/bar/pull/6007";
    let (product, chore) = make_in_review(&db, "queue requeue new head", pr);
    let candidate = candidate(&product, &chore, pr);
    request_merge(&db, &chore, pr, "head");
    let publisher = RecordingPublisher::with_enabled_flag(FLAG);
    let requeuer = FakeRequeuer::default();

    for (head, queue, event_at) in [
        ("head", "queue-1", "2027-01-01T00:00:01Z"),
        ("head-2", "queue-2", "2027-01-01T00:00:02Z"),
    ] {
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_head_sha = ?2 WHERE id = ?1",
                rusqlite::params![&chore, head],
            )
            .unwrap();
        assert!(
            detect(
                &db,
                &publisher,
                &requeuer,
                &candidate,
                QueueFailure {
                    head,
                    queue_sha: queue,
                    event_at,
                },
                &one_failure()
            )
            .await
        );
    }

    assert_eq!(
        *requeuer.calls.lock().unwrap(),
        vec!["head".to_owned(), "head-2".to_owned()]
    );
    assert!(
        db.list_ci_remediations(None, &[], Some(&chore), None)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        db.merge_queue_requeue_for_head(&chore, "head").unwrap().unwrap().status,
        "requeued"
    );
    assert_eq!(
        db.merge_queue_requeue_for_head(&chore, "head-2")
            .unwrap()
            .unwrap()
            .status,
        "requeued"
    );
}
