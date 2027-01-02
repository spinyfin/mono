use super::helpers::*;

use std::sync::Mutex;

use anyhow::Result;
use async_trait::async_trait;

const FLAG: &str = crate::MERGE_QUEUE_REQUEUE_AFTER_FAILURE.name;

#[derive(Clone, Default)]
struct FakeRequeuer {
    calls: std::sync::Arc<Mutex<Vec<String>>>,
    fail: bool,
    not_submitted: bool,
    inflight: Option<(std::sync::Arc<tokio::sync::Notify>, std::sync::Arc<tokio::sync::Notify>)>,
}

#[async_trait]
impl crate::queue_ci_contract::QueueRequeuer for FakeRequeuer {
    async fn requeue_same_head(
        &self,
        _work_db: &WorkDb,
        _candidate: &PendingMergeCheck,
        pr_head_sha: &str,
    ) -> Result<crate::queue_ci_contract::QueueRequeueSubmission> {
        self.calls.lock().unwrap().push(pr_head_sha.to_owned());
        if let Some((entered, release)) = &self.inflight {
            entered.notify_one();
            release.notified().await;
        }
        if self.fail {
            anyhow::bail!("github is unavailable");
        }
        Ok(if self.not_submitted {
            crate::queue_ci_contract::QueueRequeueSubmission::NoActiveRequest
        } else {
            crate::queue_ci_contract::QueueRequeueSubmission::Submitted
        })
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
    let observed = clean_probe(&candidate.pr_url, failure.head);
    detect_with_probe(db, publisher, requeuer, candidate, failure, failures, &observed).await
}

async fn detect_with_probe(
    db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    requeuer: &FakeRequeuer,
    candidate: &PendingMergeCheck,
    failure: QueueFailure<'_>,
    failures: &[RequiredCheckFailure],
    observed: &PrLifecycleProbe,
) -> bool {
    let QueueFailure {
        head,
        queue_sha,
        event_at,
    } = failure;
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
                current_probe: Some(observed),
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
async fn repair_deferred_after_a_failed_requeue_is_created_on_replay() {
    let (_dir, db) = open_db();
    let pr = "https://github.com/foo/bar/pull/6020";
    let (product, chore) = make_in_review(&db, "queue requeue deferred repair", pr);
    let candidate = candidate(&product, &chore, pr);
    request_merge(&db, &chore, pr, "head");
    // The connection guard must drop before the next WorkDb call.
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "CREATE TABLE IF NOT EXISTS rebase_attempts (
             id TEXT PRIMARY KEY,
             dependent_pr_url TEXT NOT NULL,
             status TEXT NOT NULL
         )",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO rebase_attempts (id, dependent_pr_url, status) VALUES ('rebase-1', ?1, 'running')",
            [pr],
        )
        .unwrap();
    }
    let publisher = RecordingPublisher::with_enabled_flag(FLAG);
    let requeuer = FakeRequeuer {
        fail: true,
        ..FakeRequeuer::default()
    };
    let failure = QueueFailure {
        head: "head",
        queue_sha: "queue-1",
        event_at: "2027-01-01T00:00:01Z",
    };

    assert!(!detect(&db, &publisher, &requeuer, &candidate, failure, &one_failure()).await);
    assert!(
        db.list_ci_remediations(None, &[], Some(&chore), None)
            .unwrap()
            .is_empty()
    );

    db.connect()
        .unwrap()
        .execute("UPDATE rebase_attempts SET status = 'succeeded'", [])
        .unwrap();
    assert!(detect(&db, &publisher, &requeuer, &candidate, failure, &one_failure()).await);
    assert!(!detect(&db, &publisher, &requeuer, &candidate, failure, &one_failure()).await);

    assert_eq!(requeuer.calls.lock().unwrap().len(), 1, "no second requeue");
    let repair = only_repair(&db, &chore);
    assert_eq!(repair.attempt_kind, "fix");
    assert_eq!(db.get_ci_attempts_used(&chore).unwrap(), 1);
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

fn claim_row(
    db: &WorkDb,
    candidate: &PendingMergeCheck,
    head: &str,
    queue_sha: &str,
    event_key: &str,
) -> crate::work::MergeQueueRequeue {
    match db
        .claim_merge_queue_requeue(
            crate::work::MergeQueueRequeueInsertInput::builder()
                .work_item_id(&candidate.work_item_id)
                .pr_url(&candidate.pr_url)
                .pr_head_sha(head)
                .maybe_queue_commit_sha(Some(queue_sha.to_owned()))
                .maybe_queue_base_sha(Some("queue-base".to_owned()))
                .failed_checks(r#"[{"name":"ci/test","conclusion":"FAILURE"}]"#)
                .event_key(event_key)
                .build(),
        )
        .unwrap()
    {
        crate::work::MergeQueueRequeueClaim::Claimed(row) => row,
        crate::work::MergeQueueRequeueClaim::Existing(_) => panic!("expected a fresh claim"),
    }
}

#[tokio::test]
async fn replayed_requeue_with_unknown_mergeability_does_not_repair() {
    let (_dir, db) = open_db();
    let pr = "https://github.com/foo/bar/pull/6010";
    let (product, chore) = make_in_review(&db, "queue requeue unknown replay", pr);
    let candidate = candidate(&product, &chore, pr);
    request_merge(&db, &chore, pr, "head");
    let publisher = RecordingPublisher::with_enabled_flag(FLAG);
    let requeuer = FakeRequeuer::default();
    let failure = QueueFailure {
        head: "head",
        queue_sha: "queue-1",
        event_at: "2027-01-01T00:00:01Z",
    };
    assert!(detect(&db, &publisher, &requeuer, &candidate, failure, &one_failure()).await);

    let unknown = probe_unknown_mergeability(pr, "head");
    assert!(
        !detect_with_probe(
            &db,
            &publisher,
            &requeuer,
            &candidate,
            failure,
            &one_failure(),
            &unknown,
        )
        .await,
        "a replayed event must not become a repair when mergeability is unknown"
    );
    assert_eq!(requeuer.calls.lock().unwrap().len(), 1);
    assert!(
        db.list_ci_remediations(None, &[], Some(&chore), None)
            .unwrap()
            .is_empty()
    );
    assert_eq!(db.get_ci_attempts_used(&chore).unwrap(), 0);
    assert_eq!(
        db.merge_queue_requeue_for_head(&chore, "head").unwrap().unwrap().status,
        "requeued"
    );
}

#[tokio::test]
async fn replayed_requeue_with_the_switch_off_or_request_ended_does_not_repair() {
    for case in ["flag_off", "request_ended"] {
        let (_dir, db) = open_db();
        let pr = "https://github.com/foo/bar/pull/6011";
        let (product, chore) = make_in_review(&db, case, pr);
        let candidate = candidate(&product, &chore, pr);
        request_merge(&db, &chore, pr, "head");
        let publisher = RecordingPublisher::with_enabled_flag(FLAG);
        let requeuer = FakeRequeuer::default();
        let failure = QueueFailure {
            head: "head",
            queue_sha: "queue-1",
            event_at: "2027-01-01T00:00:01Z",
        };
        assert!(detect(&db, &publisher, &requeuer, &candidate, failure, &one_failure()).await);

        if case == "request_ended" {
            db.park_work_item_as_actor(&chore, true, Some("later"), "human")
                .unwrap();
        }
        let flag_off = RecordingPublisher::default();
        let flag_on = RecordingPublisher::with_enabled_flag(FLAG);
        let replay_publisher: &dyn ExecutionPublisher = if case == "flag_off" { &flag_off } else { &flag_on };
        assert!(
            !detect(&db, replay_publisher, &requeuer, &candidate, failure, &one_failure()).await,
            "{case}"
        );
        assert_eq!(requeuer.calls.lock().unwrap().len(), 1, "{case}");
        assert!(
            db.list_ci_remediations(None, &[], Some(&chore), None)
                .unwrap()
                .is_empty(),
            "{case}"
        );
        assert_eq!(db.get_ci_attempts_used(&chore).unwrap(), 0, "{case}");
        assert_eq!(
            db.merge_queue_requeue_for_head(&chore, "head").unwrap().unwrap().status,
            "requeued",
            "{case}"
        );
    }
}

#[tokio::test]
async fn first_failure_with_unknown_mergeability_defers_without_claiming() {
    let (_dir, db) = open_db();
    let pr = "https://github.com/foo/bar/pull/6012";
    let (product, chore) = make_in_review(&db, "queue requeue unknown first", pr);
    let candidate = candidate(&product, &chore, pr);
    request_merge(&db, &chore, pr, "head");
    let publisher = RecordingPublisher::with_enabled_flag(FLAG);
    let requeuer = FakeRequeuer::default();
    let failure = QueueFailure {
        head: "head",
        queue_sha: "queue-1",
        event_at: "2027-01-01T00:00:01Z",
    };
    let unknown = probe_unknown_mergeability(pr, "head");
    assert!(
        !detect_with_probe(
            &db,
            &publisher,
            &requeuer,
            &candidate,
            failure,
            &one_failure(),
            &unknown,
        )
        .await
    );
    assert!(requeuer.calls.lock().unwrap().is_empty());
    assert!(db.merge_queue_requeue_for_head(&chore, "head").unwrap().is_none());
    assert!(
        db.list_ci_remediations(None, &[], Some(&chore), None)
            .unwrap()
            .is_empty()
    );
    assert_eq!(db.get_ci_attempts_used(&chore).unwrap(), 0);

    assert!(detect(&db, &publisher, &requeuer, &candidate, failure, &one_failure()).await);
    assert_eq!(requeuer.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn older_unhandled_failure_does_not_count_as_the_second_failure() {
    let (_dir, db) = open_db();
    let pr = "https://github.com/foo/bar/pull/6013";
    let (product, chore) = make_in_review(&db, "queue requeue older event", pr);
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
                queue_sha: "queue-2",
                event_at: "2027-01-01T00:00:02Z",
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
        .await
    );

    assert_eq!(requeuer.calls.lock().unwrap().len(), 1);
    assert!(
        db.list_ci_remediations(None, &[], Some(&chore), None)
            .unwrap()
            .is_empty()
    );
    let row = db.merge_queue_requeue_for_head(&chore, "head").unwrap().unwrap();
    assert_eq!(row.status, "requeued");
    assert_eq!(row.event_key, "2027-01-01T00:00:02Z");
}

#[tokio::test]
async fn later_failure_with_a_conflicting_probe_repairs_with_both_failures() {
    let (_dir, db) = open_db();
    let pr = "https://github.com/foo/bar/pull/6014";
    let (product, chore) = make_in_review(&db, "queue requeue conflict second", pr);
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
            &[failure("ci/first", "FAILURE")],
        )
        .await
    );
    let conflicting = conflicting_probe(pr, "head");
    assert!(
        detect_with_probe(
            &db,
            &publisher,
            &requeuer,
            &candidate,
            QueueFailure {
                head: "head",
                queue_sha: "queue-2",
                event_at: "2027-01-01T00:00:02Z",
            },
            &[failure("ci/second", "FAILURE")],
            &conflicting,
        )
        .await
    );

    assert_eq!(requeuer.calls.lock().unwrap().len(), 1);
    let repair = only_repair(&db, &chore);
    let checks: Vec<serde_json::Value> = serde_json::from_str(&repair.failed_checks).unwrap();
    let names: std::collections::HashSet<_> = checks.iter().filter_map(|check| check["name"].as_str()).collect();
    assert!(names.contains("ci/first"), "{checks:?}");
    assert!(names.contains("ci/second"), "{checks:?}");
    let observed: std::collections::HashSet<_> = checks
        .iter()
        .filter_map(|check| check["queue_observed_at"].as_str())
        .collect();
    assert!(observed.contains("2027-01-01T00:00:01Z"));
    assert!(observed.contains("2027-01-01T00:00:02Z"));
}

#[tokio::test]
async fn restart_after_claim_before_submission_repairs_without_requeueing() {
    let (_dir, db) = open_db();
    let pr = "https://github.com/foo/bar/pull/6015";
    let (product, chore) = make_in_review(&db, "queue requeue abandoned claim", pr);
    let candidate = candidate(&product, &chore, pr);
    request_merge(&db, &chore, pr, "head");
    claim_row(&db, &candidate, "head", "queue-1", "2027-01-01T00:00:01Z");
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

    assert!(requeuer.calls.lock().unwrap().is_empty(), "must not enqueue again");
    let row = db.merge_queue_requeue_for_head(&chore, "head").unwrap().unwrap();
    assert_eq!(row.status, "requeue_failed");
    let repair = only_repair(&db, &chore);
    assert_eq!(repair.attempt_kind, "fix");
    let checks: Vec<serde_json::Value> = serde_json::from_str(&repair.failed_checks).unwrap();
    assert_eq!(checks.len(), 1, "one dequeue lists its check once: {checks:?}");
    assert!(db.list_attention_items_for_work_item(&chore).unwrap().iter().any(
        |item| item.kind == boss_engine_storage_values::attention_kinds::MERGE_QUEUE_REQUEUE_FAILED_ATTENTION_KIND
    ));
}

#[tokio::test]
async fn restart_after_acceptance_before_result_persistence_does_not_requeue_twice() {
    let (_dir, db) = open_db();
    let pr = "https://github.com/foo/bar/pull/6016";
    let (product, chore) = make_in_review(&db, "queue requeue accepted restart", pr);
    let candidate = candidate(&product, &chore, pr);
    request_merge(&db, &chore, pr, "head");
    claim_row(&db, &candidate, "head", "queue-1", "2027-01-01T00:00:01Z");
    // The rearm transaction committed before the process stopped, but the
    // requeue row was never marked.
    let intent = db.active_merge_intent(&chore, pr).unwrap().unwrap();
    db.record_merge_intent_rearm(&intent.id, "head").unwrap();
    let publisher = RecordingPublisher::with_enabled_flag(FLAG);
    let requeuer = FakeRequeuer::default();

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

    assert!(requeuer.calls.lock().unwrap().is_empty(), "must not enqueue again");
    let row = db.merge_queue_requeue_for_head(&chore, "head").unwrap().unwrap();
    assert_eq!(row.status, "requeued");
    assert!(
        db.list_ci_remediations(None, &[], Some(&chore), None)
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn a_submission_in_flight_in_this_process_is_not_treated_as_abandoned() {
    let (_dir, db) = open_db();
    let pr = "https://github.com/foo/bar/pull/6017";
    let (product, chore) = make_in_review(&db, "queue requeue in flight", pr);
    let candidate = candidate(&product, &chore, pr);
    request_merge(&db, &chore, pr, "head");
    let entered = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    let requeuer = FakeRequeuer {
        inflight: Some((entered.clone(), release.clone())),
        ..FakeRequeuer::default()
    };
    let failure = QueueFailure {
        head: "head",
        queue_sha: "queue-1",
        event_at: "2027-01-01T00:00:01Z",
    };

    let db_first = db.clone();
    let candidate_first = candidate.clone();
    let requeuer_first = requeuer.clone();
    let failures_first = one_failure();
    let first = tokio::spawn(async move {
        let publisher = RecordingPublisher::with_enabled_flag(FLAG);
        detect(
            &db_first,
            &publisher,
            &requeuer_first,
            &candidate_first,
            failure,
            &failures_first,
        )
        .await
    });
    entered.notified().await;

    let publisher = RecordingPublisher::with_enabled_flag(FLAG);
    assert!(
        !detect(&db, &publisher, &requeuer, &candidate, failure, &one_failure()).await,
        "the concurrent observation must leave the in-flight submission alone"
    );
    assert_eq!(requeuer.calls.lock().unwrap().len(), 1);

    release.notify_one();
    assert!(first.await.unwrap());
    assert_eq!(requeuer.calls.lock().unwrap().len(), 1);
    assert_eq!(
        db.merge_queue_requeue_for_head(&chore, "head").unwrap().unwrap().status,
        "requeued"
    );
    assert!(
        db.list_ci_remediations(None, &[], Some(&chore), None)
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn rebounce_pass_does_not_refetch_ci_after_a_successful_requeue() {
    let (_dir, db) = open_db();
    let pr = "https://github.com/foo/bar/pull/6020";
    let (product, chore) = make_in_review(&db, "queue requeue no refetch", pr);
    let candidate = candidate(&product, &chore, pr);
    request_merge(&db, &chore, pr, "head");
    let publisher = RecordingPublisher::with_enabled_flag(FLAG);
    let requeuer = FakeRequeuer::default();
    let observed = clean_probe(pr, "head");
    let events = std::collections::HashMap::from([(
        pr.to_owned(),
        vec![crate::MergeQueueDequeueEvent {
            reason: "failed_checks".to_owned(),
            created_at: Some("2027-01-01T00:00:01Z".to_owned()),
            pr_head_oid: Some("head".to_owned()),
            before_commit_oid: Some("queue-1".to_owned()),
            queue_base_oid: Some("queue-base".to_owned()),
        }],
    )]);
    let fetches = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    crate::merge_queue::TEST_QUEUE_FAILURE_FETCHES
        .scope(
            fetches.clone(),
            crate::merge_queue::TEST_QUEUE_FAILURES.scope(one_failure(), async {
                let mut outcome = crate::SweepOutcome::default();
                crate::merge_queue::check_merge_queue_rebounce_with_context(
                    &db,
                    crate::queue_ci_contract::test_context(&publisher),
                    &candidate,
                    &events,
                    &mut outcome,
                    crate::queue_ci_contract::QueueRequeueContext {
                        requeuer: Some(&requeuer),
                        current_probe: Some(&observed),
                        event_created_at: None,
                    },
                )
                .await;
                assert_eq!(
                    fetches.load(std::sync::atomic::Ordering::SeqCst),
                    1,
                    "the first rebounce pass fetches CI evidence"
                );
                assert_eq!(requeuer.calls.lock().unwrap().as_slice(), ["head"]);
                assert_eq!(
                    db.merge_queue_requeue_for_head(&chore, "head").unwrap().unwrap().status,
                    "requeued"
                );
                crate::merge_queue::check_merge_queue_rebounce_with_context(
                    &db,
                    crate::queue_ci_contract::test_context(&publisher),
                    &candidate,
                    &events,
                    &mut outcome,
                    crate::queue_ci_contract::QueueRequeueContext {
                        requeuer: Some(&requeuer),
                        current_probe: Some(&observed),
                        event_created_at: None,
                    },
                )
                .await;
                assert_eq!(
                    fetches.load(std::sync::atomic::Ordering::SeqCst),
                    1,
                    "a replayed dequeue after a successful requeue must not fetch CI evidence again"
                );
                assert_eq!(requeuer.calls.lock().unwrap().len(), 1);
            }),
        )
        .await;
}

#[tokio::test]
async fn merged_transition_records_fail_then_pass_on_a_requeued_head() {
    let (_dir, db) = open_db();
    let pr = "https://github.com/foo/bar/pull/6021";
    let (product, chore) = make_in_review(&db, "queue requeue merged result", pr);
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
    let before = db.merge_queue_requeue_for_head(&chore, "head").unwrap().unwrap();
    assert_eq!(before.status, "requeued");
    assert!(before.failed_checks.contains("ci/test"));

    let probe = PrLifecycleProbe::builder()
        .url(pr.to_owned())
        .state(PrLifecycleState::Merged)
        .head_ref_oid("head")
        .labels(Vec::new())
        .review(crate::PrReviewState::Unknown)
        .build();
    let mut outcome = crate::SweepOutcome::default();
    crate::sweep::complete_merged_transition(&db, &publisher, None, None, &candidate, &probe, &mut outcome).await;

    let row = db.merge_queue_requeue_for_head(&chore, "head").unwrap().unwrap();
    assert_eq!(row.status, "merged");
    assert!(row.failed_checks.contains("ci/test"));
    assert_eq!(row.queue_commit_sha.as_deref(), Some("queue-1"));
    assert_eq!(row.pr_head_sha, "head");
}

#[tokio::test]
async fn on_demand_recheck_requeues_the_first_failure_and_skips_the_replay() {
    let (_dir, db) = open_db();
    let pr = "https://github.com/foo/bar/pull/6019";
    let (product, chore) = make_in_review(&db, "queue requeue on demand", pr);
    let candidate = candidate(&product, &chore, pr);
    request_merge(&db, &chore, pr, "head");
    let publisher = RecordingPublisher::with_enabled_flag(FLAG);
    let requeuer = FakeRequeuer::default();
    let probe = crate::tests::StubProbe::new();
    probe.set_probe(pr, crate::tests::probe_ci_clean(pr, "head"));
    let events = std::collections::HashMap::from([(
        pr.to_owned(),
        vec![crate::MergeQueueDequeueEvent {
            reason: "failed_checks".to_owned(),
            created_at: Some("2027-01-01T00:00:01Z".to_owned()),
            pr_head_oid: Some("head".to_owned()),
            before_commit_oid: Some("queue-1".to_owned()),
            queue_base_oid: Some("queue-base".to_owned()),
        }],
    )]);

    for _ in 0..2 {
        crate::merge_queue::TEST_DEQUEUE_EVENTS
            .scope(
                events.clone(),
                crate::merge_queue::TEST_QUEUE_FAILURES.scope(
                    one_failure(),
                    crate::reconcile_pr_on_demand(&db, probe.as_ref(), &publisher, &candidate, Some(&requeuer)),
                ),
            )
            .await
            .unwrap();
    }

    assert_eq!(requeuer.calls.lock().unwrap().len(), 1, "one requeue per head");
    assert!(
        db.list_ci_remediations(None, &[], Some(&chore), None)
            .unwrap()
            .is_empty(),
        "the on-demand recheck must not repair a requeued failure"
    );
    assert_eq!(db.get_ci_attempts_used(&chore).unwrap(), 0);
    let row = db.merge_queue_requeue_for_head(&chore, "head").unwrap().unwrap();
    assert_eq!(row.status, "requeued");
}
