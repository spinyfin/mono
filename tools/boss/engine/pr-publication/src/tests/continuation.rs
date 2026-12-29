use boss_engine_storage_values::attention_kinds::PR_CI_CONTINUATION_STALLED;
use boss_protocol::TaskStatus;
use boss_work_db::{CiAcceptance, CiContinuationState, WorkItem, WorkerPrCompletionExtras, WorkerPrCompletionTarget};

use super::*;

impl Fixture {
    /// A card whose running worker delivered head "a" before its CI finished.
    pub(super) fn delivered_ahead_of_ci(target: WorkerPrCompletionTarget) -> Self {
        let f = bound_task();
        f.set_status("active", "engine");
        let execution = f.execution(ExecutionKind::ChoreImplementation, ExecutionStatus::Running);
        let review_pending = matches!(target, WorkerPrCompletionTarget::PendingReview);
        f.db.record_worker_pr_completion_with_extras(
            &execution,
            URL,
            target,
            WorkerPrCompletionExtras::builder()
                .pr_head_after("a")
                .ci_acceptance(CiAcceptance {
                    head: "a",
                    review_pending,
                })
                .build(),
        )
        .unwrap()
        .unwrap();
        f
    }

    fn set_status(&self, status: &str, actor: &str) {
        self.db
            .connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = ?2, last_status_actor = ?3 WHERE id = ?1",
                [self.task_id.as_str(), status, actor],
            )
            .unwrap();
    }

    fn status(&self) -> TaskStatus {
        match self.db.get_work_item(&self.task_id).unwrap() {
            WorkItem::Chore(task) | WorkItem::Task(task) => task.status,
            other => panic!("unexpected item: {other:?}"),
        }
    }

    pub(super) fn hold(&self) -> Option<CiContinuationState> {
        self.db.ci_continuation(URL).unwrap().map(|row| row.state)
    }

    pub(super) async fn observe(&self, probe: Option<PrLifecycleProbe>, now: i64) -> ContinuationReport {
        if let Some(head) = probe.as_ref().and_then(|probe| probe.head_ref_oid.clone()) {
            *self.github.head.lock().unwrap() = head;
        }
        let probes = probe.into_iter().map(|probe| (URL.to_owned(), Ok(probe))).collect();
        self.publisher().reconcile_ci_continuations(&probes, now).await
    }

    fn stall(&self) -> bool {
        self.db
            .list_attention_items_for_work_item(&self.task_id)
            .unwrap()
            .iter()
            .any(|item| item.kind == PR_CI_CONTINUATION_STALLED && item.status == "open")
    }

    fn require_nothing(&self) {
        *self.github.base.responses.lock().unwrap() = (protected(&[]), json!([]));
    }
}

fn no_checks(head: &str) -> PrLifecycleProbe {
    probe_with(head, checks(CiCompleteness::Complete, Vec::new()))
}

pub(super) fn now_epoch_secs() -> i64 {
    std::time::UNIX_EPOCH.elapsed().unwrap().as_secs() as i64
}

fn after_the_stall_limit() -> i64 {
    now_epoch_secs() + CI_STALL_SECS + 60
}

#[tokio::test]
async fn the_card_advances_only_once_the_delivered_head_passes() {
    let f = Fixture::delivered_ahead_of_ci(WorkerPrCompletionTarget::InReview);
    assert_eq!(f.status(), TaskStatus::Active);

    let report = f
        .observe(Some(probe("a", LeafVerdict::InFlight)), now_epoch_secs())
        .await;
    assert_eq!(report, ContinuationReport::default());
    assert_eq!(
        (f.status(), f.hold()),
        (TaskStatus::Active, Some(CiContinuationState::Waiting))
    );

    let report = f.observe(Some(green("a")), now_epoch_secs()).await;
    assert_eq!(report.changed_items.len(), 1);
    assert!(report.review_due.is_empty());
    assert_eq!(
        (f.status(), f.hold()),
        (TaskStatus::InReview, Some(CiContinuationState::Released))
    );
}

#[tokio::test]
async fn an_owed_review_is_handed_back_until_it_is_admitted() {
    let f = Fixture::delivered_ahead_of_ci(WorkerPrCompletionTarget::PendingReview);
    assert!(f.db.ci_continuation_blocks_review(&f.task_id).unwrap());

    for _ in 0..2 {
        let report = f.observe(Some(green("a")), now_epoch_secs()).await;
        assert_eq!(report.review_due.len(), 1);
        assert_eq!(f.status(), TaskStatus::Active);
        assert!(!f.db.ci_continuation_blocks_review(&f.task_id).unwrap());
    }

    f.db.finish_ci_continuation(URL).unwrap();
    let report = f.observe(Some(green("a")), now_epoch_secs()).await;
    assert!(report.review_due.is_empty());
}

#[tokio::test]
async fn a_parked_card_is_left_alone_until_it_is_unparked() {
    let f = Fixture::delivered_ahead_of_ci(WorkerPrCompletionTarget::InReview);
    f.db.park_work_item_as_actor(&f.task_id, true, None, "human").unwrap();

    let report = f.observe(Some(green("a")), after_the_stall_limit()).await;
    assert_eq!(report, ContinuationReport::default());
    assert!(!f.stall());
    assert_eq!(f.hold(), Some(CiContinuationState::Waiting));

    f.db.park_work_item_as_actor(&f.task_id, false, None, "human").unwrap();
    f.observe(Some(green("a")), now_epoch_secs()).await;
    assert_eq!(
        (f.status(), f.hold()),
        (TaskStatus::InReview, Some(CiContinuationState::Released))
    );
}

#[tokio::test]
async fn a_new_head_does_not_inherit_the_old_heads_result() {
    let f = Fixture::delivered_ahead_of_ci(WorkerPrCompletionTarget::InReview);
    f.observe(Some(probe("a", failed_check())), now_epoch_secs()).await;
    assert_eq!(f.hold(), Some(CiContinuationState::Failed));

    f.observe(Some(probe("b", LeafVerdict::InFlight)), now_epoch_secs())
        .await;
    let row = f.db.ci_continuation(URL).unwrap().unwrap();
    assert_eq!(
        (row.accepted_head.as_str(), row.head.as_str(), row.state),
        ("a", "b", CiContinuationState::Waiting)
    );
    assert_eq!(f.status(), TaskStatus::Active);
}

#[tokio::test]
async fn a_head_pushed_by_an_undelivered_run_is_not_released() {
    let f = Fixture::delivered_ahead_of_ci(WorkerPrCompletionTarget::InReview);
    let later = f.execution(ExecutionKind::CiRemediation, ExecutionStatus::Failed);
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions
                SET created_at = CAST(created_at AS INTEGER) + 100,
                    pr_head_after = 'b'
              WHERE id = ?1",
            [&later],
        )
        .unwrap();

    f.observe(Some(green("b")), now_epoch_secs()).await;
    assert_eq!(
        (f.status(), f.hold()),
        (TaskStatus::Active, Some(CiContinuationState::Waiting))
    );
}

#[tokio::test]
async fn a_conflicted_head_is_not_released() {
    let f = Fixture::delivered_ahead_of_ci(WorkerPrCompletionTarget::InReview);
    let mut conflicted = green("a");
    conflicted.state = PrLifecycleState::Open(OpenPrStatus {
        mergeability: OpenPrMergeability::Conflict,
        ci: OpenPrCiStatus::Clean,
    });

    f.observe(Some(conflicted), now_epoch_secs()).await;
    assert_eq!(
        (f.status(), f.hold()),
        (TaskStatus::Active, Some(CiContinuationState::Waiting))
    );
}

#[tokio::test]
async fn a_repository_requiring_nothing_advances() {
    let f = Fixture::delivered_ahead_of_ci(WorkerPrCompletionTarget::InReview);
    f.require_nothing();

    f.observe(Some(no_checks("a")), now_epoch_secs()).await;
    assert_eq!(f.status(), TaskStatus::InReview);
}

#[tokio::test]
async fn checks_that_never_start_raise_attention_and_still_recover() {
    let f = Fixture::delivered_ahead_of_ci(WorkerPrCompletionTarget::InReview);
    f.observe(Some(no_checks("a")), now_epoch_secs()).await;
    assert!(!f.stall());

    f.observe(Some(no_checks("a")), after_the_stall_limit()).await;
    assert!(f.stall());
    assert_eq!(f.status(), TaskStatus::Active);

    f.observe(Some(green("a")), now_epoch_secs()).await;
    assert!(!f.stall());
    assert_eq!(f.status(), TaskStatus::InReview);
}

#[tokio::test]
async fn failing_probes_raise_attention() {
    let f = Fixture::delivered_ahead_of_ci(WorkerPrCompletionTarget::InReview);

    f.observe(None, after_the_stall_limit()).await;
    assert!(f.stall());
    assert_eq!(f.status(), TaskStatus::Active);
}

#[tokio::test]
async fn the_engine_cannot_move_a_held_card_to_review_but_a_person_can() {
    let f = Fixture::delivered_ahead_of_ci(WorkerPrCompletionTarget::InReview);
    f.set_status("in_review", "engine");
    assert_eq!(f.status(), TaskStatus::Active);

    f.set_status("in_review", "human");
    f.observe(None, now_epoch_secs()).await;
    assert_eq!((f.status(), f.hold()), (TaskStatus::InReview, None));
}

#[tokio::test]
async fn the_hold_survives_a_restart() {
    let f = Fixture::delivered_ahead_of_ci(WorkerPrCompletionTarget::InReview);
    let path = f.db.connect().unwrap().path().unwrap().to_owned();
    let reopened = WorkDb::open_existing(path.into()).unwrap();

    assert!(reopened.ci_continuation_holds_pr(URL).unwrap());
    let probes = HashMap::from([(URL.to_owned(), Ok(green("a")))]);
    DraftPrPublisher::new(&reopened, f.github.as_ref())
        .reconcile_ci_continuations(&probes, now_epoch_secs())
        .await;
    assert_eq!(f.status(), TaskStatus::InReview);
}

#[tokio::test]
async fn a_cancelled_required_check_never_advances_and_is_reported_if_nothing_fixes_it() {
    let f = Fixture::delivered_ahead_of_ci(WorkerPrCompletionTarget::InReview);
    let cancelled = probe(
        "a",
        LeafVerdict::Fail {
            conclusion: "CANCELLED".to_owned(),
        },
    );

    f.observe(Some(cancelled.clone()), now_epoch_secs()).await;
    assert_eq!(f.hold(), Some(CiContinuationState::Failed));
    assert_eq!(f.status(), TaskStatus::Active);

    f.observe(Some(cancelled), after_the_stall_limit()).await;
    assert!(f.stall());
}

#[tokio::test]
async fn an_owned_draft_delivered_ahead_of_ci_is_published_only_once_its_head_passes() {
    let f = Fixture::delivered_ahead_of_ci(WorkerPrCompletionTarget::PendingReview);
    f.db.record_draft_pr_created(URL, &f.task_id, false).unwrap();
    let execution = f.db.draft_pr_producers(URL, &f.task_id, true).unwrap().delivered_by;
    assert!(f.db.accept_draft_pr_delivery(URL, "a", execution.as_deref()).unwrap());

    // Pending head: draft is not published, hold stays waiting.
    let pending = probe("a", LeafVerdict::InFlight);
    let draft_report = f.pass(&pending).await;
    assert_eq!(f.github.calls(), 0);
    assert!(draft_report.published.is_empty());
    f.observe(Some(pending), now_epoch_secs()).await;
    assert_eq!(
        (f.status(), f.hold()),
        (TaskStatus::Active, Some(CiContinuationState::Waiting))
    );

    // Failing head: draft is not published, hold becomes failed.
    let failing = probe("a", failed_check());
    let draft_report = f.pass(&failing).await;
    assert_eq!(f.github.calls(), 0);
    assert!(draft_report.published.is_empty());
    f.observe(Some(failing), now_epoch_secs()).await;
    assert_eq!(
        (f.status(), f.hold()),
        (TaskStatus::Active, Some(CiContinuationState::Failed))
    );

    // Stale (newer undelivered head that passed): draft is not published, hold stays waiting.
    let later = f.execution(ExecutionKind::CiRemediation, ExecutionStatus::Failed);
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions
                SET created_at = CAST(created_at AS INTEGER) + 100,
                    pr_head_after = 'b'
              WHERE id = ?1",
            [&later],
        )
        .unwrap();
    let stale_green = green("b");
    let draft_report = f.pass(&stale_green).await;
    assert_eq!(f.github.calls(), 0);
    assert!(draft_report.published.is_empty());
    f.observe(Some(stale_green), now_epoch_secs()).await;
    assert_eq!(
        (f.status(), f.hold()),
        (TaskStatus::Active, Some(CiContinuationState::Waiting))
    );

    // Delivered head passes (and no later writer blocks it): draft is published and hold advances to satisfied.
    f.db.connect()
        .unwrap()
        .execute("DELETE FROM work_executions WHERE id = ?1", [&later])
        .unwrap();
    let passing = green("a");
    let draft_report = f.pass(&passing).await;
    assert_eq!(f.github.calls(), 1);
    assert_eq!(draft_report.published.len(), 1);
    let cont_report = f.observe(Some(passing), now_epoch_secs()).await;
    assert_eq!(cont_report.review_due.len(), 1);
    assert_eq!(f.hold(), Some(CiContinuationState::Satisfied));
}

#[tokio::test]
async fn an_interrupted_release_stays_releasable_and_does_not_downgrade_satisfied() {
    let f = Fixture::delivered_ahead_of_ci(WorkerPrCompletionTarget::PendingReview);
    let row = f.db.satisfy_ci_continuation(URL, "a").unwrap().unwrap();
    assert_eq!(row.state, CiContinuationState::Satisfied);

    // Same-head Waiting observation must not downgrade `satisfied`.
    assert!(
        !f.db
            .observe_ci_continuation(URL, "a", CiContinuationState::Waiting)
            .unwrap()
    );
    assert_eq!(f.hold(), Some(CiContinuationState::Satisfied));

    // Simulate a restart after the card reached `in_review` but before `finish_ci_continuation`.
    f.set_status("in_review", "engine");
    let report = f.observe(Some(green("a")), now_epoch_secs()).await;
    assert_eq!(report.review_due.len(), 1);
    assert_eq!(f.hold(), Some(CiContinuationState::Satisfied));
}

#[tokio::test]
async fn a_passing_undelivered_head_reports_the_undelivered_reason_on_stall() {
    let f = Fixture::delivered_ahead_of_ci(WorkerPrCompletionTarget::InReview);
    let later = f.execution(ExecutionKind::CiRemediation, ExecutionStatus::Failed);
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions
                SET created_at = CAST(created_at AS INTEGER) + 100,
                    pr_head_after = 'b'
              WHERE id = ?1",
            [&later],
        )
        .unwrap();

    f.observe(Some(green("b")), now_epoch_secs()).await;
    f.observe(Some(green("b")), after_the_stall_limit()).await;

    let stall =
        f.db.list_attention_items_for_work_item(&f.task_id)
            .unwrap()
            .into_iter()
            .find(|item| item.kind == PR_CI_CONTINUATION_STALLED && item.status == "open")
            .expect("stall attention should be open");
    assert!(
        stall.body_markdown.contains("never delivered by a run"),
        "unexpected stall body: {}",
        stall.body_markdown
    );
}

#[tokio::test]
async fn a_writer_created_in_the_same_second_blocks_releasing_a_newer_head() {
    let f = Fixture::delivered_ahead_of_ci(WorkerPrCompletionTarget::InReview);
    let accepted_id = f.db.ci_continuation(URL).unwrap().unwrap().execution_id;
    let later = f.execution(ExecutionKind::CiRemediation, ExecutionStatus::Failed);
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions
                SET created_at = (SELECT created_at FROM work_executions WHERE id = ?2),
                    pr_head_after = 'b'
              WHERE id = ?1",
            rusqlite::params![&later, &accepted_id],
        )
        .unwrap();

    f.observe(Some(green("b")), now_epoch_secs()).await;
    assert_eq!(
        (f.status(), f.hold()),
        (TaskStatus::Active, Some(CiContinuationState::Waiting))
    );
}

#[tokio::test]
async fn a_later_failed_run_that_never_pushed_does_not_block_releasing_a_newer_head() {
    let f = Fixture::delivered_ahead_of_ci(WorkerPrCompletionTarget::InReview);
    for status in [
        ExecutionStatus::Failed,
        ExecutionStatus::Cancelled,
        ExecutionStatus::Abandoned,
    ] {
        let later = f.execution(ExecutionKind::CiRemediation, status);
        f.db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET created_at = CAST(created_at AS INTEGER) + 100 WHERE id = ?1",
                [&later],
            )
            .unwrap();
    }

    f.observe(Some(green("b")), now_epoch_secs()).await;
    assert_eq!(
        (f.status(), f.hold()),
        (TaskStatus::InReview, Some(CiContinuationState::Released))
    );
}

#[tokio::test]
async fn a_no_review_release_cascades_dependents_in_review() {
    let f = Fixture::delivered_ahead_of_ci(WorkerPrCompletionTarget::InReview);
    let product_id = match f.db.get_work_item(&f.task_id).unwrap() {
        WorkItem::Chore(t) | WorkItem::Task(t) => t.product_id,
        other => panic!("unexpected item: {other:?}"),
    };
    let rev_a = "task_rev_c8_a".to_owned();
    let rev_b = "task_rev_c8_b".to_owned();
    f.db.connect()
        .unwrap()
        .execute_batch(&format!(
            "INSERT INTO tasks (id, product_id, parent_task_id, kind, name, status, blocked_reason, priority, created_at, updated_at)
             VALUES ('{rev_a}', '{product_id}', '{}', 'revision', 'rev-a', 'active', NULL, 'medium', '1', '1'),
                    ('{rev_b}', '{product_id}', '{}', 'revision', 'rev-b', 'blocked', 'dependency', 'medium', '1', '1');",
            f.task_id, f.task_id
        ))
        .unwrap();
    let rev_a_exec =
        f.db.create_execution(
            CreateExecutionInput::builder()
                .work_item_id(rev_a.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    f.db.record_worker_pr_completion_with_extras(
        &rev_a_exec.id,
        URL,
        WorkerPrCompletionTarget::InReview,
        WorkerPrCompletionExtras::builder()
            .pr_head_after("a")
            .ci_acceptance(CiAcceptance {
                head: "a",
                review_pending: false,
            })
            .build(),
    )
    .unwrap()
    .unwrap();
    f.db.connect()
        .unwrap()
        .execute(
            "INSERT INTO work_item_dependencies (dependent_id, prerequisite_id, relation, created_at)
             VALUES (?1, ?2, 'blocks', '1')",
            rusqlite::params![rev_b, rev_a],
        )
        .unwrap();

    f.observe(Some(green("a")), now_epoch_secs()).await;

    assert_eq!(f.status(), TaskStatus::InReview);
    let WorkItem::Task(rev_b_after) = f.db.get_work_item(&rev_b).unwrap() else {
        panic!("expected revision task");
    };
    assert_eq!(rev_b_after.status, TaskStatus::Todo);
}

#[tokio::test]
async fn experiment_arms_keep_unfinished_heads_out_of_review_across_restart_and_new_push() {
    for treated in [false, true] {
        for state in ["pending", "missing", "cancelled", "failed", "no_required"] {
            let f = bound_task();
            f.set_status("active", "engine");
            let execution = f.execution(ExecutionKind::ChoreImplementation, ExecutionStatus::Running);
            let arm = if treated { "treatment" } else { "control" };
            f.db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_executions SET experiment_arms=?2 WHERE id=?1",
                    rusqlite::params![execution, format!(r#"{{"free_workers_during_ci_v1":"{arm}"}}"#)],
                )
                .unwrap();
            if treated {
                f.db.opt_in_ci_continuation(&execution).unwrap();
                f.db.record_worker_pr_completion_with_extras(
                    &execution,
                    URL,
                    WorkerPrCompletionTarget::InReview,
                    WorkerPrCompletionExtras::builder()
                        .pr_head_after("a")
                        .ci_acceptance(CiAcceptance {
                            head: "a",
                            review_pending: false,
                        })
                        .build(),
                )
                .unwrap()
                .unwrap();
                // A stopped launch cannot remove an accepted hold.
                f.db.clear_ci_continuation_opt_in(&execution).unwrap();
            }
            let observation = match state {
                "pending" => probe("a", LeafVerdict::InFlight),
                "missing" | "no_required" => no_checks("a"),
                "cancelled" => probe(
                    "a",
                    LeafVerdict::Fail {
                        conclusion: "CANCELLED".to_owned(),
                    },
                ),
                _ => probe(
                    "a",
                    LeafVerdict::Fail {
                        conclusion: "FAILURE".to_owned(),
                    },
                ),
            };
            if state == "no_required" {
                f.require_nothing();
            }
            let path = f.db.connect().unwrap().path().unwrap().to_owned();
            let reopened = WorkDb::open_existing(path.into()).unwrap();
            let observations = HashMap::from([(URL.to_owned(), Ok(observation))]);
            DraftPrPublisher::new(&reopened, f.github.as_ref())
                .reconcile_ci_continuations(&observations, now_epoch_secs())
                .await;
            if state == "no_required" && treated {
                assert_eq!(f.status(), TaskStatus::InReview);
                continue;
            }
            assert_eq!(f.status(), TaskStatus::Active, "{arm}: {state}");
            assert_eq!(f.hold().is_some(), treated);
            if treated {
                let later = f.execution(ExecutionKind::ChoreImplementation, ExecutionStatus::Running);
                f.observe(Some(green("b")), now_epoch_secs()).await;
                assert_eq!(
                    f.status(),
                    TaskStatus::Active,
                    "new undelivered head must not inherit delivery"
                );
                // Rebase/push becomes accepted only when that exact head is delivered.
                f.db.record_worker_pr_completion_with_extras(
                    &later,
                    URL,
                    WorkerPrCompletionTarget::InReview,
                    WorkerPrCompletionExtras::builder()
                        .pr_head_after("b")
                        .ci_acceptance(CiAcceptance {
                            head: "b",
                            review_pending: false,
                        })
                        .build(),
                )
                .unwrap()
                .unwrap();
                f.observe(Some(green("b")), now_epoch_secs()).await;
            } else {
                // Control completes only after its worker has seen passing CI.
                f.db.record_worker_pr_completion_with_extras(
                    &execution,
                    URL,
                    WorkerPrCompletionTarget::InReview,
                    WorkerPrCompletionExtras::builder().pr_head_after("a").build(),
                )
                .unwrap()
                .unwrap();
            }
            assert_eq!(f.status(), TaskStatus::InReview, "{arm}: {state}");
        }
    }
}
