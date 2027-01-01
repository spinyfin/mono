use super::super::DirectMergeSuccess;
use super::*;
use crate::work::WorkItemPatch;
use boss_engine_storage_values::merge_ledger::MergeLedgerEvent;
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
                "rate_limit" => super::super::MergeNotAnswered::new("API rate limit already exceeded").into(),
                "permission" => super::super::MergeFailure::Permission.into(),
                "conflict" => super::super::MergeFailure::Conflict.into(),
                "policy" => super::super::MergeFailure::BranchRules.into(),
                "failed" => MergeFailure::FailedChecks.into(),
                "other" => super::super::MergeFailure::Other.into(),
                "ProbeUnavailable" => MergeFailure::ProbeUnavailable.into(),
                "ProbeAccessDenied" => MergeFailure::ProbeAccessDenied.into(),
                "IncompletePr" => MergeFailure::IncompletePr.into(),
                "MissingHead" => MergeFailure::MissingHead.into(),
                "RequiredChecksUnreadable" => MergeFailure::RequiredChecksUnreadable.into(),
                "RequiredChecksUnconfirmed" => MergeFailure::RequiredChecksUnconfirmed.into(),
                "waiting" => WaitingForChecks { head_sha: head.into() }.into(),
                "unsettled" => MergeabilityUnsettled { head_sha: head.into() }.into(),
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
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("state.db")).unwrap();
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
        MergeLedgerEvent::Requested,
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
        MergeLedgerEvent::Requested,
        "merge_when_ready",
        ("human", "cli_or_socket", "handle_merge_when_ready request=retry"),
    )
    .unwrap();
    db.record_waiting_merge_intent(&candidate.work_item_id, &candidate.pr_url, "new-head")
        .unwrap();
    drop(db);
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("state.db")).unwrap();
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
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("state.db")).unwrap();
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

/// When a waiting request hands off a conflict to resolution, its waiting
/// marker is converted to an ordinary standing request so that once resolution
/// finishes on a new head, the next sweep's `resume_waiting_merge` does not
/// pause it with "the PR changed".
#[tokio::test]
async fn conflict_handoff_from_waiting_request_survives_resolution_on_new_head() {
    let (_dir, db, candidate, executor) = fixture();
    let conflicting = probe(&candidate, OpenPrStatus::conflict_only());
    assert!(
        resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &conflicting, &executor).await,
        "first conflict probe hands off to resolution"
    );
    let intent = db
        .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
        .unwrap()
        .expect("standing request stays active");
    assert_eq!(
        intent.reason, None,
        "waiting_for_checks marker must be cleared on handoff"
    );

    // Resolution finishes on a new head and arms GitHub auto-merge.
    assert!(
        db.finish_merge_conflict_resolution(&candidate.work_item_id, &candidate.pr_url, "resolved-head")
            .unwrap()
    );

    // Next sweep arrives with a clean probe on the new head.
    let mut clean_after_fix = probe(&candidate, OpenPrStatus::clean());
    clean_after_fix.head_ref_oid = Some("resolved-head".into());
    assert!(!resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &clean_after_fix, &executor).await);
    let standing = db
        .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
        .unwrap()
        .expect("request must remain active after resolution lands on a new head");
    assert!(
        !standing.detail.as_deref().unwrap_or_default().contains("Merge paused"),
        "no pause banner should be written, got {:?}",
        standing.detail
    );
    assert!(executor.heads.lock().unwrap().is_empty());
}

/// An orchestration vague refusal followed by an UNKNOWN refresh yields
/// `MergeabilityUnsettled`, which keeps the waiting request standing (never
/// pausing with a misleading pending-checks banner) so a later CONFLICTING
/// probe hands off to resolution with no second press.
#[tokio::test]
async fn unsettled_unknown_refusal_keeps_waiting_request_until_conflict_probe_hands_off() {
    use std::collections::VecDeque;

    struct ScriptedUnsettledExecutor {
        steps: Mutex<VecDeque<Result<DirectMergeSuccess>>>,
    }

    #[async_trait::async_trait]
    impl DirectMergeExecutor for ScriptedUnsettledExecutor {
        async fn execute(&self, _: &str) -> Result<DirectMergeSuccess> {
            self.steps.lock().unwrap().pop_front().expect("step")
        }
        async fn execute_matching_head(&self, _: &str, _: Option<&str>) -> Result<DirectMergeSuccess> {
            self.steps.lock().unwrap().pop_front().expect("step")
        }
        async fn disarm(&self, _: &str) -> Result<()> {
            Ok(())
        }
    }

    // Drive `orchestrate` through: stale MERGEABLE probe -> vague Other refusal -> UNKNOWN refresh.
    struct StaleThenUnknownClient {
        probes: Mutex<VecDeque<super::super::MergeProbe>>,
    }

    #[async_trait::async_trait]
    impl super::super::orchestration::MergeClient for StaleThenUnknownClient {
        async fn probe(&self, _: &str) -> Result<super::super::MergeProbe> {
            Ok(self.probes.lock().unwrap().pop_front().expect("probe"))
        }
        async fn checks(&self, _: &str) -> Result<Vec<serde_json::Value>> {
            Ok(vec![serde_json::json!({ "bucket": "pass" })])
        }
        async fn merge(&self, _: &str, _: &str, _: super::super::command_error::MergeMode) -> Result<(), MergeFailure> {
            Err(MergeFailure::Other)
        }
    }

    let client = StaleThenUnknownClient {
        probes: Mutex::new(VecDeque::from([
            super::super::MergeProbe::builder()
                .head_ref_oid("approved-head")
                .merge_state_status("CLEAN")
                .mergeable("MERGEABLE")
                .state("OPEN")
                .is_draft(false)
                .build(),
            super::super::MergeProbe::builder()
                .head_ref_oid("approved-head")
                .merge_state_status("BLOCKED")
                .mergeable("UNKNOWN")
                .state("OPEN")
                .is_draft(false)
                .build(),
        ])),
    };
    let orchestration_err = super::super::orchestration::orchestrate(
        &client,
        "https://github.com/example/repo/pull/42",
        Some("approved-head"),
    )
    .await
    .unwrap_err();
    assert!(
        orchestration_err.is::<MergeabilityUnsettled>(),
        "expected MergeabilityUnsettled, got {orchestration_err:?}"
    );

    let (_dir, db, candidate, _) = fixture();
    let executor = ScriptedUnsettledExecutor {
        steps: Mutex::new(VecDeque::from([
            Err(orchestration_err),
            Err(MergeabilityUnsettled {
                head_sha: "approved-head".into(),
            }
            .into()),
            Err(MergeabilityUnsettled {
                head_sha: "approved-head".into(),
            }
            .into()),
            Err(MergeabilityUnsettled {
                head_sha: "approved-head".into(),
            }
            .into()),
        ])),
    };

    // Stale clean probe triggers executor -> MergeabilityUnsettled -> request
    // stays standing within the unsettled bound so a later CONFLICTING probe
    // can hand off without a second press.
    let stale_clean = probe(&candidate, OpenPrStatus::clean());
    for _ in 0..UNSETTLED_SWEEP_LIMIT {
        assert!(!resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &stale_clean, &executor).await);
        assert!(request_stands(&db, &candidate));
    }
    let intent = db
        .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
        .unwrap()
        .expect("waiting request must stay active after UNKNOWN refresh");
    assert_eq!(intent.reason.as_deref(), Some("waiting_for_checks"));
    assert_eq!(intent.detail.as_deref(), Some("Will merge when checks pass"));

    // Sweep 2: GitHub settles to CONFLICTING -> hands off to conflict resolution with no second press.
    let conflicting = probe(&candidate, OpenPrStatus::conflict_only());
    assert!(resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &conflicting, &executor).await);
    assert!(resolving(&db, &candidate));
    assert!(request_stands(&db, &candidate));
}

/// GitHub can sit at `mergeable == UNKNOWN` for a long time after a refusal.
/// Each sweep that still sees UNKNOWN must not re-issue `gh pr merge`
/// forever: once the unsettled streak exceeds the same bound used for the
/// pre-attempt wait, the request pauses with a plain-language reason.
#[tokio::test]
async fn persistent_unknown_after_refusal_pauses_once_unsettled_limit_is_exceeded() {
    let (_dir, db, candidate, mut executor) = fixture();
    executor.failure = Some("unsettled");
    let observed = probe(&candidate, OpenPrStatus::clean());
    for sweep in 1..=UNSETTLED_SWEEP_LIMIT {
        resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &observed, &executor).await;
        assert!(
            request_stands(&db, &candidate),
            "sweep {sweep} must keep the request standing"
        );
    }
    resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &observed, &executor).await;
    assert!(
        !request_stands(&db, &candidate),
        "the request must pause after the unsettled bound"
    );
    assert_eq!(
        executor.heads.lock().unwrap().len(),
        (UNSETTLED_SWEEP_LIMIT + 1) as usize
    );
    let boss_protocol::WorkItem::Chore(task) = db.get_work_item(&candidate.work_item_id).unwrap() else {
        panic!("chore");
    };
    let intent = task.merge_intent.unwrap();
    assert_eq!(intent.status, MERGE_INTENT_NEEDS_REVIEW);
    let detail = intent.detail.expect("paused request has a reason");
    assert!(
        detail.starts_with("Merge paused:") && detail.contains("has not finished checking mergeability"),
        "{detail}"
    );
}

/// When a clean cached probe triggers a typed Conflict refusal during
/// `resume_waiting_merge`, the same sweep pass must not immediately invoke
/// `resume_merge_after_conflict` using that older clean probe and overwrite
/// the resolving state with a terminal "Merge paused" failure.
#[tokio::test]
async fn full_sweep_preserves_resolving_state_after_waiting_typed_conflict_refusal() {
    use boss_engine_merge_poller::MergeProbe;
    use std::sync::Arc;

    struct StaticCleanProbe(PrLifecycleProbe);

    #[async_trait::async_trait]
    impl MergeProbe for StaticCleanProbe {
        async fn probe(&self, _pr_url: &str) -> Result<PrLifecycleProbe> {
            Ok(self.0.clone())
        }
    }

    struct ConflictExecutor {
        calls: Mutex<usize>,
    }

    #[async_trait::async_trait]
    impl DirectMergeExecutor for ConflictExecutor {
        async fn execute(&self, _: &str) -> Result<DirectMergeSuccess> {
            *self.calls.lock().unwrap() += 1;
            Err(MergeFailure::Conflict.into())
        }
        async fn execute_matching_head(&self, _: &str, _: Option<&str>) -> Result<DirectMergeSuccess> {
            *self.calls.lock().unwrap() += 1;
            Err(MergeFailure::Conflict.into())
        }
        async fn disarm(&self, _: &str) -> Result<()> {
            Ok(())
        }
    }

    let (_dir, db, candidate, _) = fixture();
    let executor = Arc::new(ConflictExecutor { calls: Mutex::new(0) });
    let host =
        crate::merge_poller_adapters::CoreSweepHost::with_remediation(None).with_merge_executor(executor.clone());
    let clean_probe = StaticCleanProbe(probe(&candidate, OpenPrStatus::clean()));

    // Run a full sweep pass with the clean cached probe and a Conflict-returning executor.
    let _ = boss_engine_merge_poller::run_one_pass(&db, &clean_probe, &NoopExecutionPublisher, None, None, Some(&host))
        .await;

    assert_eq!(
        *executor.calls.lock().unwrap(),
        1,
        "resume_merge_after_conflict must not run in the same sweep after a fresh conflict handoff"
    );
    assert!(resolving(&db, &candidate), "card must remain in resolving_conflicts");
    assert!(
        request_stands(&db, &candidate),
        "standing merge request must remain active"
    );
    let boss_protocol::WorkItem::Chore(task) = db.get_work_item(&candidate.work_item_id).unwrap() else {
        panic!("chore");
    };
    let detail = task.merge_queue_detail.unwrap_or_default();
    assert!(
        detail.contains("Resolving conflicts with"),
        "expected neutral resolving detail, got {detail}"
    );
    assert!(
        !detail.contains("Merge paused"),
        "must not write a terminal Merge paused banner, got {detail}"
    );

    // Even if a later clean sweep invokes `resume_after_conflict`, standing
    // requests hand off to `settle_after_clean_probe` and keep the request
    // standing without writing a terminal failure.
    super::super::resume_after_conflict(&db, &NoopExecutionPublisher, &candidate, executor.as_ref()).await;
    assert!(request_stands(&db, &candidate));
    struct EquivalentReview;

    #[async_trait::async_trait]
    impl boss_engine_merge_intent_review::RepairReview for EquivalentReview {
        async fn assess_for_ready(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &boss_engine_merge_intent_review::RepairReviewContext,
        ) -> Result<boss_engine_merge_intent_review::Decision, boss_engine_merge_intent_review::TransientFailure>
        {
            Ok(boss_engine_merge_intent_review::Decision::Equivalent(
                "Same behavior".into(),
            ))
        }
    }

    let calls = *executor.calls.lock().unwrap();
    for _ in 0..4 {
        super::super::resume_after_conflict(&db, &NoopExecutionPublisher, &candidate, executor.as_ref()).await;
        crate::merge_intent::settle_after_clean_probe(
            &db,
            &NoopExecutionPublisher,
            &candidate,
            executor.as_ref(),
            &EquivalentReview,
        )
        .await;
    }
    assert_eq!(
        *executor.calls.lock().unwrap(),
        calls,
        "stale clean sweeps must not retry the same conflict generation"
    );
    let boss_protocol::WorkItem::Chore(task) = db.get_work_item(&candidate.work_item_id).unwrap() else {
        panic!("chore");
    };
    let detail = task.merge_queue_detail.unwrap_or_default();
    assert!(
        !detail.contains("Merge paused"),
        "typed Conflict in resume_after_conflict must not write a terminal failure, got {detail}"
    );
}

#[tokio::test]
async fn waiting_ci_budget_exhausted_pause_stays_on_failing_later_head_and_clears_when_green() {
    let (_dir, db, candidate, executor) = fixture();
    for _ in 0..3 {
        db.increment_ci_attempts_used(&candidate.work_item_id).unwrap();
    }
    let failed = probe(&candidate, OpenPrStatus::ci_failing(vec![]));
    resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &failed, &executor).await;
    db.update_task_pr_poll_state(
        &candidate.work_item_id,
        crate::work::PrPollStateInput {
            caller: "test",
            ci_required_state: "fail",
            review_required_state: "approved",
            pr_mergeable_state: "mergeable",
            pr_head_sha: Some("approved-head"),
            ..Default::default()
        },
    )
    .unwrap();

    let boss_protocol::WorkItem::Chore(on_head1) = db.get_work_item(&candidate.work_item_id).unwrap() else {
        panic!("chore");
    };
    assert_eq!(
        on_head1.merge_blocking_state.as_ref().map(|s| s.kind.as_str()),
        Some(boss_protocol::MERGE_BLOCKING_KIND_MERGE_BLOCKED)
    );
    assert_eq!(
        on_head1.merge_blocking_state.as_ref().map(|s| s.status_line.as_str()),
        Some(MERGE_INTENT_DETAIL_WAITING_CI_BUDGET_EXHAUSTED)
    );

    // Later head fails required checks -> block stays on the new head.
    db.update_task_pr_poll_state(
        &candidate.work_item_id,
        crate::work::PrPollStateInput {
            caller: "test",
            ci_required_state: "fail",
            review_required_state: "approved",
            pr_mergeable_state: "mergeable",
            pr_head_sha: Some("head-2"),
            ..Default::default()
        },
    )
    .unwrap();
    let boss_protocol::WorkItem::Chore(on_head2_fail) = db.get_work_item(&candidate.work_item_id).unwrap() else {
        panic!("chore");
    };
    assert_eq!(
        on_head2_fail.merge_blocking_state.as_ref().map(|s| s.kind.as_str()),
        Some(boss_protocol::MERGE_BLOCKING_KIND_MERGE_BLOCKED)
    );

    // Later head passes required checks -> block clears without reviving auto-merge.
    db.update_task_pr_poll_state(
        &candidate.work_item_id,
        crate::work::PrPollStateInput {
            caller: "test",
            ci_required_state: "success",
            review_required_state: "approved",
            pr_mergeable_state: "mergeable",
            pr_head_sha: Some("head-3"),
            ..Default::default()
        },
    )
    .unwrap();
    let boss_protocol::WorkItem::Chore(on_head3_green) = db.get_work_item(&candidate.work_item_id).unwrap() else {
        panic!("chore");
    };
    assert_eq!(on_head3_green.merge_blocking_state, None);
    assert_eq!(on_head3_green.merge_intent, None);
    assert!(
        db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn rate_limit_retains_intent_waits_for_deadline_and_merges_on_retry() {
    let (dir, db, candidate, mut executor) = fixture();
    executor.failure = Some("rate_limit");
    let probe = probe(&candidate, OpenPrStatus::clean());
    resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &probe, &executor).await;
    let intent = db
        .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
        .unwrap()
        .unwrap();
    assert!(
        intent
            .detail
            .as_deref()
            .unwrap()
            .starts_with("GitHub rate limit; Boss will retry automatically")
    );
    drop(db);
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("state.db")).unwrap();
    executor.failure = None;
    resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &probe, &executor).await;
    assert_eq!(executor.heads.lock().unwrap().len(), 1, "no attempt before deadline");
    // Move the persisted deadline into the past without bypassing the poller.
    db.schedule_github_merge_retry(&intent.id, 0, 0, "GitHub rate limit")
        .unwrap();
    resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &probe, &executor).await;
    assert_eq!(
        executor.heads.lock().unwrap().as_slice(),
        ["approved-head", "approved-head"]
    );
    assert!(
        db.get_active_github_merge_intent(&candidate.work_item_id, &candidate.pr_url)
            .unwrap()
            .is_some()
    );
}

#[test]
fn retry_backoff_honors_server_deadline_and_caps_attempts_across_reopen() {
    let (dir, db, candidate, _) = fixture();
    let intent = db
        .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
        .unwrap()
        .unwrap();
    assert!(
        db.schedule_github_merge_retry(&intent.id, 100, 2000, "GitHub rate limit")
            .unwrap()
    );
    assert!(!db.merge_retry_due(&intent.id, 1999).unwrap());
    assert!(db.merge_retry_due(&intent.id, 2000).unwrap());
    drop(db);
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("state.db")).unwrap();
    for delay in [120, 240, 480, 900] {
        assert!(
            db.schedule_github_merge_retry(&intent.id, 2000, 0, "GitHub rate limit")
                .unwrap()
        );
        assert!(!db.merge_retry_due(&intent.id, 2000 + delay - 1).unwrap());
        assert!(db.merge_retry_due(&intent.id, 2000 + delay).unwrap());
    }
    assert!(
        !db.schedule_github_merge_retry(&intent.id, 3000, 0, "GitHub rate limit")
            .unwrap()
    );
}

#[test]
fn secondary_rate_limit_retries_after_sixty_seconds() {
    let (_dir, db, candidate, _) = fixture();
    let intent = db
        .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
        .unwrap()
        .unwrap();
    let error =
        super::super::MergeNotAnswered::new("You have exceeded a secondary rate limit\nx-ratelimit-reset: 5000");
    assert!(super::super::schedule_merge_retry(&db, &intent.id, &error, 100).unwrap());
    assert!(!db.merge_retry_due(&intent.id, 159).unwrap());
    assert!(db.merge_retry_due(&intent.id, 160).unwrap());
}

#[test]
fn retry_ignores_unrelated_recorded_rate_limit_reset() {
    let (_dir, db, candidate, _) = fixture();
    let intent = db
        .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
        .unwrap()
        .unwrap();
    db.insert_github_api_calls(&[crate::work::GithubApiCallRow::builder()
        .started_at_ms(1_000)
        .caller("merge_poller.sweep")
        .api("graphql")
        .verb("POST")
        .endpoint("graphql")
        .outcome("ok")
        .duration_ms(10)
        .points_remaining(4999)
        .reset_at_ms(5_000_000)
        .build()])
        .unwrap();
    let error = super::super::MergeNotAnswered::new("GraphQL: API rate limit already exceeded");
    assert!(super::super::schedule_merge_retry(&db, &intent.id, &error, 100).unwrap());
    assert!(!db.merge_retry_due(&intent.id, 159).unwrap());
    assert!(db.merge_retry_due(&intent.id, 160).unwrap());
}

#[tokio::test]
async fn exhausted_github_retries_pause_with_the_rate_limit_reason() {
    let (_dir, db, candidate, mut executor) = fixture();
    let intent = db
        .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
        .unwrap()
        .unwrap();
    for _ in 0..5 {
        assert!(
            db.schedule_github_merge_retry(&intent.id, 0, 0, "GitHub rate limit")
                .unwrap()
        );
    }
    executor.failure = Some("rate_limit");
    let observed = probe(&candidate, OpenPrStatus::clean());
    resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &observed, &executor).await;
    assert!(
        db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
            .unwrap()
            .is_none()
    );
    let boss_protocol::WorkItem::Chore(task) = db.get_work_item(&candidate.work_item_id).unwrap() else {
        panic!("chore")
    };
    assert_eq!(
        task.merge_intent.as_ref().unwrap().reason.as_deref(),
        Some(MERGE_INTENT_REASON_GITHUB_RETRY_EXHAUSTED)
    );
    let status = task.merge_popover_status.unwrap();
    assert!(status.detail.contains("GitHub rate limit after six attempts"));
    assert!(!status.detail.contains("check why"));
    assert_eq!(
        status.action.as_deref(),
        Some(boss_protocol::MERGE_POPOVER_ACTION_REQUEST_MERGE)
    );
}

#[tokio::test]
async fn due_retry_clears_stale_retry_detail_while_ci_is_pending() {
    let (_dir, db, candidate, executor) = fixture();
    let intent = db
        .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
        .unwrap()
        .unwrap();
    assert!(
        db.schedule_github_merge_retry(&intent.id, 0, 0, "GitHub rate limit")
            .unwrap()
    );
    assert!(
        db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
            .unwrap()
            .unwrap()
            .detail
            .as_deref()
            .unwrap()
            .contains("Boss will retry automatically")
    );
    let pending = probe(
        &candidate,
        OpenPrStatus {
            mergeability: OpenPrMergeability::Clean,
            ci: OpenPrCiStatus::InFlight,
        },
    );
    let publisher = boss_execution_contracts::test_doubles::RecordingPublisher::default();
    resume_waiting_merge(&db, &publisher, &candidate, &pending, &executor).await;
    assert!(
        executor.heads.lock().unwrap().is_empty(),
        "pending CI must not attempt GitHub while the retry is already due"
    );
    let standing = db
        .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
        .unwrap()
        .unwrap();
    assert_eq!(standing.id, intent.id);
    assert!(
        !standing
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains("Boss will retry automatically"),
        "due retry waiting on CI must drop the past retry time: {:?}",
        standing.detail
    );
    assert!(
        db.merge_retry_due(&intent.id, boss_engine_utils::epoch_time::now_epoch_secs())
            .unwrap(),
        "failure count must remain so a later GitHub attempt continues the bound"
    );
    let events = publisher.events.lock().await.clone();
    assert!(
        events.iter().any(|(_, _, reason)| reason == "waiting_merge_progress"),
        "clearing the stale retry sentence must refresh the card: {events:?}"
    );
}

#[tokio::test]
async fn waiting_resume_does_not_schedule_retry_when_kill_switch_is_off() {
    let (_dir, db, candidate, mut executor) = fixture();
    let intent = db
        .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
        .unwrap()
        .unwrap();
    executor.failure = Some("rate_limit");
    let observed = probe(&candidate, OpenPrStatus::clean());
    super::super::with_merge_transient_retry_enabled(
        false,
        resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &observed, &executor),
    )
    .await;
    assert!(
        db.merge_retry_due(&intent.id, boss_engine_utils::epoch_time::now_epoch_secs())
            .unwrap(),
        "no retry row should be scheduled when kill switch is off"
    );
    let current = db
        .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
        .unwrap()
        .unwrap();
    assert!(
        !current
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains("Boss will retry automatically"),
        "detail should not be rewritten with a retry schedule when kill switch is off: {:?}",
        current.detail
    );
}

#[tokio::test]
async fn failed_attempt_is_observed_even_when_failure_handling_cannot_commit() {
    let (_dir, db, candidate, mut executor) = fixture();
    let bus = std::sync::Arc::new(boss_event_bus::EventBus::new());
    let db = db.with_event_bus(bus.clone());
    let mut events = bus.subscribe(boss_event_bus::TopicFilter::kinds([
        boss_event_bus::EventKind::DirectMergeAttemptFailed,
    ]));
    executor.failure = Some("permission");
    db.connect()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER reject_merge_failure_handling BEFORE UPDATE OF status ON merge_intents
         BEGIN SELECT RAISE(ABORT, 'injected failure handling error'); END;",
        )
        .unwrap();
    let clean = probe(&candidate, OpenPrStatus::clean());
    let err = resume(&db, &candidate, &clean, &executor).await.unwrap_err();
    assert!(format!("{err:#}").contains("injected failure handling error"));
    assert_eq!(executor.heads.lock().unwrap().as_slice(), ["approved-head"]);
    let detail: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT detail FROM task_status_audit WHERE work_item_id = ?1
         AND property = 'merge_intent' AND json_extract(new_value, '$.event') = 'attempt_failed'",
            [&candidate.work_item_id],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!detail.is_empty());
    let event = tokio::time::timeout(std::time::Duration::from_secs(1), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(event, boss_event_bus::Event::DirectMergeAttemptFailed { classification, .. } if classification == "permission")
    );
}
