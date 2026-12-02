use super::super::DirectMergeSuccess;
use super::*;
use crate::work::WorkItemPatch;
use boss_execution_contracts::NoopExecutionPublisher;
use boss_observation_contracts::OpenPrStatus;
use std::sync::Mutex;

struct Executor {
    heads: Mutex<Vec<String>>,
    failure: Option<&'static str>,
}

#[async_trait::async_trait]
impl DirectMergeExecutor for Executor {
    async fn execute(&self, _: &str) -> Result<DirectMergeSuccess> {
        panic!("continuations must pin the approved head")
    }
    async fn execute_matching_head(&self, _: &str, head: Option<&str>) -> Result<DirectMergeSuccess> {
        let head = head.expect("approved head");
        self.heads.lock().unwrap().push(head.into());
        if let Some(failure) = self.failure {
            return Err(match failure {
                "permission" => super::super::MergeFailure::Permission.into(),
                "conflict" => super::super::MergeFailure::Conflict.into(),
                "policy" => super::super::MergeFailure::BranchRules.into(),
                "conflict" => MergeFailure::Conflict.into(),
                "failed" => MergeFailure::FailedChecks.into(),
                "other" => super::super::MergeFailure::Other.into(),
                "ProbeUnavailable" => MergeFailure::ProbeUnavailable.into(),
                "ProbeAccessDenied" => MergeFailure::ProbeAccessDenied.into(),
                "IncompletePr" => MergeFailure::IncompletePr.into(),
                "MissingHead" => MergeFailure::MissingHead.into(),
                "RequiredChecksUnreadable" => MergeFailure::RequiredChecksUnreadable.into(),
                "RequiredChecksUnconfirmed" => MergeFailure::RequiredChecksUnconfirmed.into(),
                "waiting" => WaitingForChecks { head_sha: head.into() }.into(),
                _ => anyhow::anyhow!(failure),
            });
        }
        Ok(DirectMergeSuccess { head_sha: head.into() })
    }
    async fn disarm(&self, _: &str) -> Result<()> {
        panic!("local waits never arm auto-merge")
    }
}

fn fixture() -> (tempfile::TempDir, WorkDb, PendingMergeCheck, Executor) {
    let dir = tempfile::tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("state.db")).unwrap();
    let product = boss_work_db::test_support::create_test_product_named(&db, "Waiting merge");
    let task = boss_work_db::test_support::create_test_chore_manual(&db, product.id.clone(), "Merge");
    let candidate = PendingMergeCheck {
        work_item_id: task.id.clone(),
        product_id: product.id,
        pr_url: "https://github.com/example/repo/pull/42".into(),
    };
    db.update_work_item(
        &task.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(candidate.pr_url.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    db.record_merge_observation(
        &task.id,
        "requested",
        "merge_when_ready",
        ("human", "app_button", "handle_merge_when_ready"),
    )
    .unwrap();
    db.record_waiting_merge_intent(&task.id, &candidate.pr_url, "approved-head")
        .unwrap();
    (
        dir,
        db,
        candidate,
        Executor {
            heads: Mutex::new(vec![]),
            failure: None,
        },
    )
}

#[tokio::test]
async fn merge_lifecycle_records_head_change_retry_enqueue_and_merge_across_restart() {
    let (dir, db, candidate, executor) = fixture();
    let pending = probe(
        &candidate,
        OpenPrStatus {
            mergeability: OpenPrMergeability::Clean,
            ci: OpenPrCiStatus::InFlight,
        },
    );
    resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &pending, &executor).await;
    let mut changed = probe(&candidate, OpenPrStatus::clean());
    changed.head_ref_oid = Some("new-head".into());
    resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &changed, &executor).await;
    assert!(
        db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
            .unwrap()
            .is_none()
    );
    db.record_merge_observation(
        &candidate.work_item_id,
        "requested",
        "merge_when_ready",
        ("human", "cli_or_socket", "handle_merge_when_ready request=retry"),
    )
    .unwrap();
    db.record_waiting_merge_intent(&candidate.work_item_id, &candidate.pr_url, "new-head")
        .unwrap();
    drop(db);
    let db = WorkDb::open(dir.path().join("state.db")).unwrap();
    resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &changed, &executor).await;
    assert_eq!(*executor.heads.lock().unwrap(), ["new-head"]);
    db.retire_github_merge_intent(&candidate.work_item_id, &candidate.pr_url, "merged")
        .unwrap();
    let mut events = vec![];
    db.emit_merge_intent_audit(|event| {
        events.push(event.clone());
        Ok(())
    })
    .unwrap();
    let kinds: Vec<_> = events.iter().map(|event| event["event"].as_str().unwrap()).collect();
    assert_eq!(
        kinds,
        [
            "requested",
            "accepted",
            "deferred",
            "cleared",
            "requested",
            "accepted",
            "deferred",
            "merge_attempted",
            "enqueued",
            "merged",
            "merged"
        ]
    );
    assert_eq!(events[0]["surface"], "app_button");
    assert_eq!(events[2]["reason"], "waiting_for_checks");
    assert_eq!(events[3]["head_sha"], "new-head");
    assert!(events[3]["detail"].as_str().unwrap().contains("the PR changed"));
    assert!(
        events[3]["code_path"]
            .as_str()
            .unwrap()
            .contains("merge_intent::end_by_id caller=")
    );
    assert!(events[3]["code_path"].as_str().unwrap().contains("merge_waiting.rs"));
    assert_eq!(events[4]["surface"], "cli_or_socket");
    assert_eq!(events[8]["head_sha"], "new-head");
    assert!(
        events
            .iter()
            .all(|event| event["timestamp"].as_str().unwrap().ends_with('Z'))
    );
}

fn probe(candidate: &PendingMergeCheck, open: OpenPrStatus) -> PrLifecycleProbe {
    PrLifecycleProbe::builder()
        .url(&candidate.pr_url)
        .state(PrLifecycleState::Open(open))
        .head_ref_oid("approved-head")
        .labels(vec![])
        .review(PrReviewState::Unknown)
        .raw_merge_state_status("CLEAN")
        .build()
}

#[tokio::test]
async fn pending_request_survives_reopen_and_submits_once_when_green() {
    let (dir, db, candidate, executor) = fixture();
    drop(db);
    let db = WorkDb::open(dir.path().join("state.db")).unwrap();
    assert!(
        db.list_work_item_ids_with_pending_merge()
            .unwrap()
            .contains(&candidate.work_item_id)
    );
    let pending = probe(
        &candidate,
        OpenPrStatus {
            mergeability: OpenPrMergeability::Clean,
            ci: OpenPrCiStatus::InFlight,
        },
    );
    resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &pending, &executor).await;
    assert!(executor.heads.lock().unwrap().is_empty());
    let clean = probe(&candidate, OpenPrStatus::clean());
    for _ in 0..2 {
        resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &clean, &executor).await;
    }
    assert_eq!(*executor.heads.lock().unwrap(), ["approved-head"]);
    assert!(
        db.get_active_github_merge_intent(&candidate.work_item_id, &candidate.pr_url)
            .unwrap()
            .is_some()
    );
    assert_eq!(
        db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
            .unwrap()
            .unwrap()
            .reason,
        None
    );
}

#[tokio::test]
async fn changed_or_refused_pr_pauses_visibly() {
    for case in ["head", "permission"] {
        let (_dir, db, candidate, mut executor) = fixture();
        let mut observed = probe(&candidate, OpenPrStatus::clean());
        match case {
            "head" => observed.head_ref_oid = Some("new-head".into()),
            _ => executor.failure = Some("permission"),
        }
        for _ in 0..2 {
            resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &observed, &executor).await;
        }
        assert!(
            db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
                .unwrap()
                .is_none()
        );
        let item = db.get_work_item(&candidate.work_item_id).unwrap();
        let boss_protocol::WorkItem::Chore(task) = item else {
            panic!("chore");
        };
        let intent = task.merge_intent.unwrap();
        assert_eq!(intent.status, MERGE_INTENT_NEEDS_REVIEW);
        assert!(intent.detail.unwrap().starts_with("Merge paused:"));
        assert_eq!(executor.heads.lock().unwrap().len(), usize::from(case == "permission"));
    }
}

fn resolving(db: &WorkDb, candidate: &PendingMergeCheck) -> bool {
    db.merge_conflict_resolution_requested(&candidate.work_item_id, &candidate.pr_url)
        .unwrap()
}

fn request_stands(db: &WorkDb, candidate: &PendingMergeCheck) -> bool {
    db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
        .unwrap()
        .is_some()
}

#[tokio::test]
async fn a_conflict_seen_while_waiting_starts_resolution_and_keeps_the_request() {
    let (_dir, db, candidate, executor) = fixture();
    let mut observed = probe(&candidate, OpenPrStatus::conflict_only());
    observed.base_ref_name = Some("release".into());
    for _ in 0..3 {
        resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &observed, &executor).await;
    }
    assert!(resolving(&db, &candidate), "the card enters the resolving state");
    assert!(request_stands(&db, &candidate), "the request is kept");
    assert!(executor.heads.lock().unwrap().is_empty());
    let boss_protocol::WorkItem::Chore(task) = db.get_work_item(&candidate.work_item_id).unwrap() else {
        panic!("chore");
    };
    let detail = task.merge_queue_detail.unwrap();
    assert!(detail.contains("Resolving conflicts with release"), "{detail}");
    assert!(!detail.contains("resolve the PR conflicts"), "{detail}");
}

#[tokio::test]
async fn a_typed_conflict_refusal_from_the_continuation_starts_resolution_and_keeps_the_request() {
    // GitHub reads the PR as clean and ready, then refuses the merge for a conflict.
    let (_dir, db, candidate, mut executor) = fixture();
    executor.failure = Some("conflict");
    let observed = probe(&candidate, OpenPrStatus::clean());
    resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &observed, &executor).await;
    assert_eq!(executor.heads.lock().unwrap().len(), 1);
    assert!(resolving(&db, &candidate));
    assert!(request_stands(&db, &candidate));
    // The resolution owns the request now: a changed head is not a pause.
    let mut moved = observed.clone();
    moved.head_ref_oid = Some("resolved-head".into());
    resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &moved, &executor).await;
    assert!(request_stands(&db, &candidate));
    assert_eq!(executor.heads.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn readiness_without_a_live_request_never_merges() {
    let (_dir, db, candidate, executor) = fixture();
    db.park_work_item_as_actor(&candidate.work_item_id, true, None, "human")
        .unwrap();
    resume_waiting_merge(
        &db,
        &NoopExecutionPublisher,
        &candidate,
        &probe(&candidate, OpenPrStatus::clean()),
        &executor,
    )
    .await;
    assert!(executor.heads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn temporary_network_failure_preserves_approval_for_next_sweep() {
    for failure in [
        "ProbeUnavailable",
        "ProbeAccessDenied",
        "IncompletePr",
        "MissingHead",
        "RequiredChecksUnreadable",
        "RequiredChecksUnconfirmed",
        "temporary GitHub connection failure",
        "other",
    ] {
        let (_dir, db, candidate, mut executor) = fixture();
        executor.failure = Some(failure);
        let observed = probe(&candidate, OpenPrStatus::clean());
        resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &observed, &executor).await;
        assert!(
            db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
                .unwrap()
                .is_some()
        );
        assert!(
            db.get_active_github_merge_intent(&candidate.work_item_id, &candidate.pr_url)
                .unwrap()
                .is_none()
        );
        executor.failure = None;
        resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &observed, &executor).await;
        assert!(
            db.get_active_github_merge_intent(&candidate.work_item_id, &candidate.pr_url)
                .unwrap()
                .is_some()
        );
        assert_eq!(*executor.heads.lock().unwrap(), ["approved-head", "approved-head"]);
    }
}

#[tokio::test]
async fn blocked_merge_state_waits_until_github_reports_ready() {
    let (_dir, db, candidate, executor) = fixture();
    let mut blocked = probe(&candidate, OpenPrStatus::clean());
    blocked.raw_merge_state_status = "BLOCKED".into();
    resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &blocked, &executor).await;
    assert!(executor.heads.lock().unwrap().is_empty());
    assert!(
        db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
            .unwrap()
            .is_some()
    );
    resume_waiting_merge(
        &db,
        &NoopExecutionPublisher,
        &candidate,
        &probe(&candidate, OpenPrStatus::clean()),
        &executor,
    )
    .await;
    assert_eq!(*executor.heads.lock().unwrap(), ["approved-head"]);
    assert!(
        db.get_active_github_merge_intent(&candidate.work_item_id, &candidate.pr_url)
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn repeated_unclassified_refusals_pause_the_request() {
    let (_dir, db, candidate, mut executor) = fixture();
    executor.failure = Some("other");
    let observed = probe(&candidate, OpenPrStatus::clean());
    for _ in 0..5 {
        resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &observed, &executor).await;
    }
    assert_eq!(executor.heads.lock().unwrap().len(), 3);
    assert!(
        db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn one_unclassified_refusal_keeps_the_request_active() {
    let (_dir, db, candidate, mut executor) = fixture();
    executor.failure = Some("other");
    let observed = probe(&candidate, OpenPrStatus::clean());
    resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &observed, &executor).await;
    assert!(
        db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
            .unwrap()
            .is_some()
    );
    executor.failure = None;
    resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &observed, &executor).await;
    assert!(
        db.get_active_github_merge_intent(&candidate.work_item_id, &candidate.pr_url)
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn repeated_policy_or_contradictory_wait_refusals_pause_once() {
    for failure in ["policy", "waiting"] {
        let (_dir, db, candidate, mut executor) = fixture();
        executor.failure = Some(failure);
        let observed = probe(&candidate, OpenPrStatus::clean());
        for _ in 0..4 {
            resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &observed, &executor).await;
        }
        assert_eq!(executor.heads.lock().unwrap().len(), 1);
        assert!(
            db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
                .unwrap()
                .is_none()
        );
    }
}

async fn detail_after_sweeps(candidate_state: &str, review: PrReviewState, sweeps: usize) -> (usize, Option<String>) {
    let (_dir, db, candidate, executor) = fixture();
    let mut observed = probe(&candidate, OpenPrStatus::clean());
    observed.raw_merge_state_status = candidate_state.into();
    observed.review = review;
    for _ in 0..sweeps {
        resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &observed, &executor).await;
    }
    let boss_protocol::WorkItem::Chore(task) = db.get_work_item(&candidate.work_item_id).unwrap() else {
        panic!("chore");
    };
    let detail = task.merge_intent.and_then(|i| i.detail);
    (executor.heads.lock().unwrap().len(), detail)
}

#[tokio::test]
async fn definite_refusal_states_pause_immediately_with_a_reason() {
    for (state, review, expected) in [
        ("BEHIND", PrReviewState::Unknown, "needs an update from its base branch"),
        ("DRAFT", PrReviewState::Unknown, "ready for review"),
        ("BLOCKED", PrReviewState::Required, "approving review"),
    ] {
        let (calls, detail) = detail_after_sweeps(state, review, 1).await;
        assert_eq!(calls, 0, "{state}");
        let detail = detail.unwrap();
        assert!(
            detail.starts_with("Merge paused:") && detail.contains(expected),
            "{detail}"
        );
    }
}

#[tokio::test]
async fn persistently_blocked_state_is_eventually_put_to_github_and_pauses() {
    let (_dir, db, candidate, mut executor) = fixture();
    executor.failure = Some("policy");
    let mut observed = probe(&candidate, OpenPrStatus::clean());
    observed.raw_merge_state_status = "BLOCKED".into();
    for _ in 0..UNSETTLED_SWEEP_LIMIT {
        resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &observed, &executor).await;
    }
    assert!(executor.heads.lock().unwrap().is_empty());
    resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &observed, &executor).await;
    assert_eq!(executor.heads.lock().unwrap().len(), 1);
    assert!(
        db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn unclassified_refusals_do_not_touch_automatic_merges() {
    let (_dir, db, candidate, mut executor) = fixture();
    executor.failure = Some("other");
    let observed = probe(&candidate, OpenPrStatus::clean());
    for _ in 0..2 {
        resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &observed, &executor).await;
    }
    let intent = db
        .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
        .unwrap()
        .unwrap();
    assert_eq!(intent.automatic_merges, 0);
}

#[tokio::test]
async fn repeated_temporary_failures_pause_at_refusal_limit() {
    for failure in [
        "ProbeUnavailable",
        "ProbeAccessDenied",
        "IncompletePr",
        "MissingHead",
        "RequiredChecksUnreadable",
        "RequiredChecksUnconfirmed",
        "temporary GitHub connection failure",
        "other",
    ] {
        let (_dir, db, candidate, mut executor) = fixture();
        executor.failure = Some(failure);
        let observed = probe(&candidate, OpenPrStatus::clean());
        for sweep in 1..=UNCLASSIFIED_REFUSAL_LIMIT {
            resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &observed, &executor).await;
            assert_eq!(
                db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
                    .unwrap()
                    .is_some(),
                sweep < UNCLASSIFIED_REFUSAL_LIMIT,
                "{failure}: sweep {sweep}"
            );
        }
        resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &observed, &executor).await;
        assert_eq!(
            executor.heads.lock().unwrap().len(),
            UNCLASSIFIED_REFUSAL_LIMIT as usize
        );
        assert!(
            db.get_active_github_merge_intent(&candidate.work_item_id, &candidate.pr_url)
                .unwrap()
                .is_none()
        );
        let boss_protocol::WorkItem::Chore(task) = db.get_work_item(&candidate.work_item_id).unwrap() else {
            panic!("chore");
        };
        assert_eq!(task.merge_intent.unwrap().status, MERGE_INTENT_NEEDS_REVIEW);
    }
}

#[tokio::test]
async fn failed_or_conflicting_wait_keeps_the_original_request_for_repair() {
    for state in [OpenPrStatus::ci_failing(vec![]), OpenPrStatus::conflict_only()] {
        let (_dir, db, candidate, executor) = fixture();
        let original = db
            .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
            .unwrap()
            .unwrap();
        resume_waiting_merge(
            &db,
            &NoopExecutionPublisher,
            &candidate,
            &probe(&candidate, state),
            &executor,
        )
        .await;
        let held = db
            .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
            .unwrap()
            .unwrap();
        assert_eq!(held.id, original.id);
        assert_eq!(held.requested_at, original.requested_at);
        assert_eq!(held.approved_head_sha, original.approved_head_sha);
        assert_eq!(held.reason, None);
        assert!(executor.heads.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn repairable_refusal_racing_a_clean_probe_keeps_the_request() {
    for failure in ["conflict", "failed"] {
        let (_dir, db, candidate, mut executor) = fixture();
        executor.failure = Some(failure);
        let original = db
            .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
            .unwrap()
            .unwrap();
        resume_waiting_merge(
            &db,
            &NoopExecutionPublisher,
            &candidate,
            &probe(&candidate, OpenPrStatus::clean()),
            &executor,
        )
        .await;
        let held = db
            .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
            .unwrap()
            .unwrap();
        assert_eq!(held.id, original.id);
        assert_eq!(held.reason, None);
        assert_eq!(executor.heads.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn an_automatic_push_between_observations_hands_the_wait_to_repair_review() {
    let (_dir, db, candidate, executor) = fixture();
    let original = db
        .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
        .unwrap()
        .unwrap();
    let attempt = db
        .insert_conflict_resolution(
            crate::work::ConflictResolutionInsertInput::builder()
                .product_id(&candidate.product_id)
                .work_item_id(&candidate.work_item_id)
                .pr_url(&candidate.pr_url)
                .pr_number(42)
                .head_branch("feature")
                .base_branch("main")
                .head_sha_before("approved-head")
                .build(),
        )
        .unwrap()
        .unwrap();
    db.mark_conflict_resolution_succeeded(&attempt.id, Some("repaired-head"))
        .unwrap();
    let mut observed = probe(&candidate, OpenPrStatus::clean());
    observed.head_ref_oid = Some("repaired-head".into());
    resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &observed, &executor).await;
    let held = db
        .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
        .unwrap()
        .unwrap();
    assert_eq!(held.id, original.id);
    assert_eq!(held.approved_head_sha, original.approved_head_sha);
    assert_eq!(held.reason, None);
    assert!(
        executor.heads.lock().unwrap().is_empty(),
        "the repaired head needs the semantic gate first"
    );
}

#[tokio::test]
async fn disabled_repairs_end_a_check_wait_even_if_checks_later_turn_green() {
    for disabled in ["maintenance", "suppressed"] {
        let (_dir, db, candidate, executor) = fixture();
        if disabled == "maintenance" {
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE products SET auto_pr_maintenance_enabled = 0 WHERE id = ?1",
                    [&candidate.product_id],
                )
                .unwrap();
        } else {
            db.connect().unwrap().execute("INSERT INTO ci_failure_suppressions(work_item_id, head_sha, created_at) VALUES (?1, 'approved-head', '1')", [&candidate.work_item_id]).unwrap();
        }
        let pending = probe(
            &candidate,
            OpenPrStatus {
                mergeability: OpenPrMergeability::Clean,
                ci: OpenPrCiStatus::InFlight,
            },
        );
        resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &pending, &executor).await;
        let mut failed = probe(&candidate, OpenPrStatus::clean());
        failed.state = PrLifecycleState::Open(OpenPrStatus {
            mergeability: OpenPrMergeability::Clean,
            ci: OpenPrCiStatus::Failing { failures: vec![] },
        });
        resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &failed, &executor).await;
        let clean = probe(&candidate, OpenPrStatus::clean());
        resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &clean, &executor).await;
        assert!(
            db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
                .unwrap()
                .is_none(),
            "{disabled}"
        );
        assert!(executor.heads.lock().unwrap().is_empty());
    }
}
