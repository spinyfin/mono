use crate::ci_watch::*;
use crate::test_support::{RecordingPublisher, create_test_chore_manual, create_test_product};
use crate::tests::RecordingCubeClient;
use crate::work::{
    CiRemediationInsertInput, ConflictResolutionInsertInput, FakePrStateChecker, PrOpenState, SubmitWorkerProposalInput,
};
use boss_protocol::{CreateExecutionInput, ExecutionKind, ExecutionStatus, ProposalKind};

fn open_db() -> WorkDb {
    WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap()
}

fn bind_pr(db: &WorkDb, item: &str, pr: &str) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = ?2, status = 'in_review' WHERE id = ?1",
            rusqlite::params![item, pr],
        )
        .unwrap();
}

fn progression_run(db: &WorkDb, item: &str, stuck: &str) -> String {
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(item)
                .kind(ExecutionKind::Progression)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    db.capture_progression_neighbourhood(&execution.id).unwrap();
    db.record_progression_episode(&execution.id, "fp-retire", stuck)
        .unwrap();
    execution.id
}

fn submit_clear(db: &WorkDb, run: &str, item: &str, reason: &str) -> crate::work::SubmitWorkerProposalOutcome {
    db.submit_progression_verb(
        SubmitWorkerProposalInput {
            execution_id: run,
            work_item_id: item,
            kind: ProposalKind::ClearSignal,
            payload_json: &format!(r#"{{"reason":"{reason}"}}"#),
            idempotency_key: "clear-1",
        },
        &FakePrStateChecker::always(PrOpenState::Open),
    )
    .unwrap()
    .unwrap_or_else(|error| panic!("clear-signal refused: {error}"))
}

#[tokio::test]
async fn progression_clear_signal_releases_conflict_lease_and_publishes_once() {
    let db = open_db();
    let product = create_test_product(&db).id;
    let item = create_test_chore_manual(&db, product.clone(), "Conflicted").id;
    let pr = "https://github.com/spinyfin/mono/pull/3522";
    bind_pr(&db, &item, pr);
    assert!(db.mark_chore_blocked_merge_conflict(&item, pr).unwrap().is_some());
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_mergeable_state = 'MERGEABLE' WHERE id = ?1",
            [&item],
        )
        .unwrap();
    let attempt = db
        .insert_conflict_resolution(ConflictResolutionInsertInput {
            product_id: product.clone(),
            work_item_id: item.clone(),
            pr_url: pr.into(),
            pr_number: 3522,
            head_branch: "feature".into(),
            base_branch: "main".into(),
            base_sha_at_trigger: Some("base-1".into()),
            head_sha_before: Some("head-1".into()),
        })
        .unwrap()
        .expect("conflict attempt");
    db.mark_conflict_resolution_running(&attempt.id, "lease-conflict-1", "ws-1", "worker-1")
        .unwrap();

    let run = progression_run(&db, &item, "S5_merge_conflict");
    let outcome = submit_clear(&db, &run, &item, "merge_conflict");
    let retirement = outcome.signal_retirement.expect("fresh clear-signal retires");
    let replay = submit_clear(&db, &run, &item, "merge_conflict");
    assert!(replay.already_submitted);
    assert!(
        replay.signal_retirement.is_none(),
        "replay must not re-run post-commit lease release or events"
    );
    let cube = RecordingCubeClient::default();
    let publisher = RecordingPublisher::default();
    let candidate = PendingMergeCheck {
        work_item_id: item.clone(),
        product_id: product.clone(),
        pr_url: pr.into(),
    };
    apply_retired_signal(&db, &publisher, Some(&cube), &candidate, retirement).await;

    let releases = cube.releases.lock().await.clone();
    assert_eq!(releases, vec!["lease-conflict-1".to_owned()]);
    let succeeded = publisher
        .typed_events
        .lock()
        .await
        .iter()
        .filter(|(_, event)| matches!(event, FrontendEvent::ConflictResolutionSucceeded { .. }))
        .count();
    assert_eq!(succeeded, 1);
}

#[tokio::test]
async fn progression_clear_signal_publishes_ci_success_once() {
    let db = open_db();
    let product = create_test_product(&db).id;
    let item = create_test_chore_manual(&db, product.clone(), "CI red").id;
    let pr = "https://github.com/spinyfin/mono/pull/3523";
    bind_pr(&db, &item, pr);
    let attempt = db
        .insert_ci_remediation(CiRemediationInsertInput {
            product_id: product.clone(),
            work_item_id: item.clone(),
            pr_url: pr.into(),
            pr_number: 3523,
            head_branch: "feature".into(),
            head_sha_at_trigger: "head-1".into(),
            attempt_kind: "fix".into(),
            consumes_budget: 1,
            failed_checks: "[]".into(),
            failure_kind: "pr_branch_ci".into(),
            before_commit_sha: None,
        })
        .unwrap()
        .expect("ci attempt");
    assert!(
        db.mark_chore_blocked_ci_failure(&item, pr, Some(&attempt.id))
            .unwrap()
            .is_some()
    );
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET ci_required_state = 'success' WHERE id = ?1", [&item])
        .unwrap();

    let run = progression_run(&db, &item, "S6_ci_failure");
    let outcome = submit_clear(&db, &run, &item, "ci_failure");
    let retirement = outcome.signal_retirement.expect("fresh clear-signal retires");
    let replay = submit_clear(&db, &run, &item, "ci_failure");
    assert!(replay.already_submitted);
    assert!(replay.signal_retirement.is_none());
    let cube = RecordingCubeClient::default();
    let publisher = RecordingPublisher::default();
    let candidate = PendingMergeCheck {
        work_item_id: item.clone(),
        product_id: product.clone(),
        pr_url: pr.into(),
    };
    apply_retired_signal(&db, &publisher, Some(&cube), &candidate, retirement).await;

    assert!(cube.releases.lock().await.is_empty());
    let succeeded = publisher
        .typed_events
        .lock()
        .await
        .iter()
        .filter(|(_, event)| matches!(event, FrontendEvent::CiRemediationSucceeded { .. }))
        .count();
    assert_eq!(succeeded, 1);
}
