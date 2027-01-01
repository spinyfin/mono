use super::*;
use crate::test_support::{create_test_chore_manual, create_test_product};
use boss_engine_driver::{ProviderLimitKind, ProviderLimitSignal};
use boss_protocol::*;

fn database() -> WorkDb {
    let db = WorkDb::open_in_memory().unwrap().with_review_pool_size(8);
    db.set_driver_traffic_split(DriverTrafficSplit::new(0, 34, 33, 33))
        .unwrap();
    db.set_review_drivers(ReviewDrivers {
        drivers: ["agy".into(), "codex".into()],
    })
    .unwrap();
    db
}

fn hold(db: &WorkDb, driver: &str, seconds: Option<i64>) {
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    crate::driver_exhaustion::record_exhaustion(
        &db.connect().unwrap(),
        driver,
        "provider-observation",
        &ProviderLimitSignal {
            kind: ProviderLimitKind::QuotaExhausted,
            provider_message: "E1215 errorreport.go:287 transport error HTTP 429 Individual quota reached".into(),
            reset_epoch_s: seconds.map(|seconds| now + seconds),
            retry_after_secs: None,
        },
        now,
    )
    .unwrap();
}

fn batch(db: &WorkDb) -> ReviewBatch {
    batch_with_single(db, false)
}

fn batch_with_single(db: &WorkDb, single: bool) -> ReviewBatch {
    let product = create_test_product(db);
    let root = create_test_chore_manual(db, &product.id, "review routing");
    db.connect().unwrap().execute("UPDATE tasks SET status='in_review',pr_url='https://github.com/spinyfin/mono/pull/5019',pr_head_sha='head' WHERE id=?1", [&root.id]).unwrap();
    let input = crate::ReviewBatchCreateInput::builder()
        .single_reviewer_light(single)
        .cycle_root_id(root.id)
        .base_sha("base")
        .target_sha("head")
        .pr_url("https://github.com/spinyfin/mono/pull/5019")
        .pr_number(5019)
        .phase(ReviewBatchPhase::PreMerge)
        .classification(
            ReviewClassification::builder()
                .changed_files(vec!["src/lib.rs".into()])
                .complexity_flags(vec![])
                .has_production_code(true)
                .metadata_missing(vec![])
                .production_languages(vec![ReviewLanguageBucket::Rust])
                .profile(ReviewProfile::Standard)
                .subsystem_buckets(vec!["engine".into()])
                .additions(10)
                .deletions(1)
                .build(),
        )
        .build();
    let crate::ReviewBatchDispatch::Created { batch, .. } = db
        .create_pre_merge_review_batch(input, "https://github.com/spinyfin/mono")
        .unwrap()
    else {
        panic!("batch not admitted")
    };
    batch
}

fn post_merge_batch(db: &WorkDb) -> ReviewBatch {
    let product = create_test_product(db);
    let root = create_test_chore_manual(db, &product.id, "post merge review routing");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status='done',pr_url='https://github.com/spinyfin/mono/pull/5020',pr_head_sha='head' WHERE id=?1",
            [&root.id],
        )
        .unwrap();
    let input = crate::ReviewBatchCreateInput::builder()
        .cycle_root_id(root.id)
        .base_sha("base")
        .target_sha("head")
        .merge_sha("head")
        .pr_url("https://github.com/spinyfin/mono/pull/5020")
        .pr_number(5020)
        .phase(ReviewBatchPhase::PostMerge)
        .classification(
            ReviewClassification::builder()
                .changed_files(vec!["src/lib.rs".into()])
                .complexity_flags(vec![])
                .has_production_code(true)
                .metadata_missing(vec![])
                .production_languages(vec![ReviewLanguageBucket::Rust])
                .profile(ReviewProfile::Standard)
                .subsystem_buckets(vec!["engine".into()])
                .additions(10)
                .deletions(1)
                .build(),
        )
        .build();
    let crate::ReviewBatchDispatch::Created { batch, .. } = db
        .create_post_merge_review_batch(input, "https://github.com/spinyfin/mono")
        .unwrap()
    else {
        panic!("post-merge batch not admitted")
    };
    batch
}

fn badge(db: &WorkDb, batch: &ReviewBatch, state: &str) -> AiReviewBadge {
    let conn = db.connect().unwrap();
    let histories = super::super::review_badge::fetch_badge_histories(
        &conn,
        std::slice::from_ref(&batch.cycle_root_id),
        super::super::review_badge::ReviewKey::Owner,
    )
    .unwrap();
    let mut row = crate::query_task(&conn, &batch.cycle_root_id).unwrap().unwrap();
    row.ai_review_state = Some(state.into());
    let mut rows = vec![row];
    super::super::review_badge::apply_review_badges(&mut rows, &mut [], |row| histories.get(&row.id)).unwrap();
    *rows.remove(0).ai_review_badge.unwrap()
}

fn agy_slot(db: &WorkDb, batch: &ReviewBatch) -> ReviewBatchMember {
    db.review_batch_members(&batch.id)
        .unwrap()
        .into_iter()
        .find(|m| m.role == ReviewBatchMemberRole::AgyReviewer)
        .unwrap()
}

fn report(db: &WorkDb, batch: &ReviewBatch, findings: serde_json::Value) {
    let member = db
        .review_batch_members(&batch.id)
        .unwrap()
        .into_iter()
        .find(|m| m.role == ReviewBatchMemberRole::CodexReviewer)
        .unwrap();
    let id = member.execution_id.unwrap();
    let payload = serde_json::json!({"batch_id":batch.id,"target_sha":batch.target_sha,"report":{
        "batch_id":batch.id,"target_sha":batch.target_sha,"pr_url":batch.pr_url,"phase":"pre_merge","summary":"Inspected current head",
        "coverage":{"files_inspected":["src/lib.rs"],"files_omitted":[],"limitations":[]},"findings":findings}}).to_string();
    let result = db
        .submit_worker_proposal(crate::SubmitWorkerProposalInput {
            execution_id: &id,
            work_item_id: &batch.cycle_root_id,
            kind: ProposalKind::ReviewReport,
            payload_json: &payload,
            idempotency_key: "report",
        })
        .unwrap()
        .unwrap();
    assert_eq!(result.proposal.state, ProposalState::Applied);
    db.connect()
        .unwrap()
        .execute("UPDATE work_executions SET status='completed' WHERE id=?1", [id])
        .unwrap();
}

#[test]
fn long_hold_uses_an_unused_driver_at_creation_and_does_not_return_on_recovery() {
    let db = database();
    hold(&db, "agy", Some(4 * 86400));
    let batch = batch(&db);
    let member = agy_slot(&db, &batch);
    assert_eq!(member.requested_driver, "claude");
    assert_eq!(member.role, ReviewBatchMemberRole::AgyReviewer);
    assert!(has_event(&db.connect().unwrap(), &member, "reassigned").unwrap());
    db.clear_driver_refusal("agy").unwrap();
    db.reconcile_review_batches_for_quota().unwrap();
    assert_eq!(agy_slot(&db, &batch).requested_driver, "claude");
    let count: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT count(*) FROM review_driver_events WHERE kind='reassigned'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn waiting_member_can_share_a_driver_and_manual_restart_applies_the_rule() {
    let db = database();
    db.set_review_driver_recovery(false).unwrap();
    hold(&db, "agy", Some(4 * 86400));
    hold(&db, "claude", Some(4 * 86400));
    let batch = batch(&db);
    report(&db, &batch, serde_json::json!([]));
    let moved = agy_slot(&db, &batch);
    // Pre-merge resolution moves the member onto codex even with the
    // long-hold recovery switch off.
    assert_eq!(moved.requested_driver, "codex");
    assert_ne!(moved.resolved_model, "test-model");
    assert!(
        badge(&db, &batch, "review_queued")
            .tooltip
            .contains("Reviewer moved from agy to codex")
    );
    assert!(
        db.review_batch(&batch.id)
            .unwrap()
            .unwrap()
            .quota_parked_reason
            .is_none()
    );
}

#[test]
fn short_throttle_and_exact_threshold_keep_assigned_driver() {
    for seconds in [8, 2 * 3600 + 48 * 60 + 22, HOLD_THRESHOLD_SECS] {
        let db = database();
        let batch = post_merge_batch(&db);
        let member = db.review_batch_members(&batch.id).unwrap().remove(0);
        let initial_driver = member.requested_driver.clone();
        hold(&db, &initial_driver, Some(seconds));
        let error = resolve(&db.connect().unwrap(), &member, member.execution_id.as_deref().unwrap()).unwrap_err();
        let wait = error.downcast_ref::<crate::DriverAllocationWait>().unwrap();
        assert!(wait.drivers.iter().any(|driver| driver == &initial_driver), "{wait:?}");
        db.reconcile_review_batches_for_quota().unwrap();
        let after = db.review_batch_members(&batch.id).unwrap().remove(0);
        assert_eq!(after.requested_driver, initial_driver);
    }
}

#[test]
fn long_hold_moves_post_merge_member_to_another_driver() {
    let db = database();
    db.set_review_driver_recovery(true).unwrap();
    let batch = post_merge_batch(&db);
    let member = db.review_batch_members(&batch.id).unwrap().remove(0);
    let initial_driver = member.requested_driver.clone();
    hold(&db, &initial_driver, Some(HOLD_THRESHOLD_SECS + 60));
    db.reconcile_review_batches_for_quota().unwrap();
    let after = db.review_batch_members(&batch.id).unwrap().remove(0);
    assert_ne!(after.requested_driver, initial_driver);
    assert!(has_event(&db.connect().unwrap(), &after, "reassigned").unwrap());
}

#[test]
fn unknown_reset_moves_without_waiting_for_the_fallback_reprobe() {
    let db = database();
    hold(&db, "agy", None);
    let batch = batch(&db);
    assert_eq!(agy_slot(&db, &batch).requested_driver, "claude");
}

#[test]
fn credit_covered_plan_does_not_vouch_for_an_unknown_refusal_reset() {
    let db = database();
    db.set_review_drivers(ReviewDrivers {
        drivers: ["claude".into(), "codex".into()],
    })
    .unwrap();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let mut reading = DriverQuotaReading::from_windows(
        vec![
            DriverQuotaLimit::builder()
                .id("Current week")
                .label("Current week")
                .applies_to_dispatch(true)
                .used_percent(100.0)
                .window(DriverQuotaWindow::from_minutes(10_080))
                .resets_at_epoch_s(now + 4 * 86400)
                .source("claude -p /usage")
                .build(),
        ],
        0,
    );
    reading.credits = Some(DriverCreditState {
        codex: None,
        enabled: Some(true),
        remaining_credits: None,
        claude: Some(ClaudeUsageCredits {
            remaining_usd_cents: Some(221005),
            payable: Some(true),
        }),
    });
    let snapshot = DriverQuotaSnapshot {
        entries: vec![DriverQuotaEntry {
            driver: "claude".into(),
            observed_at_epoch_s: now,
            outcome: DriverQuotaOutcome::Reading(reading),
        }],
        ..Default::default()
    };
    db.record_quota_snapshot(&snapshot, now).unwrap();
    hold(&db, "claude", None);
    let batch = batch(&db);
    let members = db.review_batch_members(&batch.id).unwrap();
    let conn = db.connect().unwrap();
    assert!(members.iter().all(|m| m.requested_driver != "claude"), "{members:?}");
    assert!(members.iter().any(|m| has_event(&conn, m, "reassigned").unwrap()));
}

#[test]
fn all_held_without_a_report_waits_and_hides_raw_stderr() {
    let db = database();
    for driver in ["agy", "codex", "claude"] {
        hold(&db, driver, Some(4 * 86400));
    }
    let batch = batch(&db);
    db.reconcile_review_batches_for_quota().unwrap();
    let current = db.review_batch(&batch.id).unwrap().unwrap();
    assert_eq!(current.status, ReviewBatchStatus::Collecting);
    let reason = current.quota_parked_reason.unwrap();
    assert!(reason.contains("agy: quota exhausted"), "{reason}");
    assert!(!reason.contains("errorreport.go"));
    let histories = super::super::review_badge::fetch_badge_histories(
        &db.connect().unwrap(),
        std::slice::from_ref(&batch.cycle_root_id),
        super::super::review_badge::ReviewKey::Owner,
    )
    .unwrap();
    assert!(!histories.is_empty());
    let visible = badge(&db, &batch, "review_queued");
    assert!(visible.tooltip.contains("agy: quota exhausted"));
    assert!(!visible.tooltip.contains("review-pool slot"));
    assert!(!visible.tooltip.contains("errorreport.go"));
    assert!(
        db.list_driver_exhaustion().unwrap()["agy"]
            .effective_refusal_message()
            .contains("errorreport.go")
    );
}

#[test]
fn completed_report_finishes_all_held_batch_and_retains_findings() {
    for findings in [
        serde_json::json!([]),
        serde_json::json!([{"severity":"high","category":"correctness","confidence":"high",
        "file":"src/lib.rs","title":"Missing bound","problem":"An index is unchecked","impact":"panic","suggested_fix":"Check the index",
        "static_evidence":"The index comes from input","needs_runtime_verification":false}]),
    ] {
        let db = database();
        db.set_review_driver_recovery(false).unwrap();
        let batch = batch(&db);
        report(&db, &batch, findings.clone());
        for driver in ["agy", "codex", "claude"] {
            hold(&db, driver, Some(4 * 86400));
        }
        let held_execution = agy_slot(&db, &batch).execution_id.unwrap();
        // A previous attempt can leave an active run behind while the execution
        // is ready again. Cancelling the held reviewer must settle that history.
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO work_runs(id, execution_id, agent_id, status, created_at, started_at)
             VALUES ('held-run', ?1, 'worker', 'active', '100', '100')",
                [&held_execution],
            )
            .unwrap();
        db.set_review_driver_recovery(true).unwrap();
        db.reevaluate_review_batch_for_pool(&batch.id, 8).unwrap();
        let run = db.list_runs(&held_execution).unwrap().remove(0);
        let execution = db.get_execution(&held_execution).unwrap();
        assert_eq!(execution.status, ExecutionStatus::Cancelled);
        assert_eq!(run.status, "cancelled");
        assert!(run.finished_at.is_some());
        assert_eq!(run.finished_at, execution.finished_at);
        let finished = db.review_batch(&batch.id).unwrap().unwrap();
        assert_eq!(finished.status, ReviewBatchStatus::Applying);
        assert!(finished.quota_parked_reason.is_none());
        let dropped = agy_slot(&db, &batch);
        assert_eq!(dropped.status, ReviewBatchMemberStatus::Failed);
        assert!(has_event(&db.connect().unwrap(), &dropped, "dropped").unwrap());
        let proposal = db
            .get_worker_proposal(finished.final_verdict_proposal_id.as_ref().unwrap())
            .unwrap();
        let payload: ReviewVerdictProposalPayload = serde_json::from_str(&proposal.payload_json).unwrap();
        let verdict: boss_pr_review::SupervisorVerdict = serde_json::from_value(payload.verdict).unwrap();
        assert_eq!(verdict.findings.len(), findings.as_array().unwrap().len());
        assert_eq!(verdict.revision_warranted, !findings.as_array().unwrap().is_empty());
        assert!(verdict.summary.contains("1 completed reviewer"));
        db.reconcile_review_batches_for_quota().unwrap();
        assert_eq!(
            db.review_batch(&batch.id).unwrap().unwrap().final_verdict_proposal_id,
            finished.final_verdict_proposal_id
        );
        let applied = db
            .apply_observed_review_verdict_proposal(
                &proposal.id,
                &crate::FakePrStateChecker::always(crate::PrOpenState::Open),
                crate::ReviewVerdictObservation {
                    inputs: db.review_verdict_comparison(&proposal.id).unwrap(),
                    head_observation_generation: db.pr_head_observation_generation(&batch.cycle_root_id).unwrap(),
                    freshness: Some(crate::PreMergeTargetFreshness::Current),
                    deletions: Some(vec![]),
                    severity_gate_bar: Default::default(),
                    post_merge_pr_metadata_followup_completion: true,
                },
            )
            .unwrap();
        assert_eq!(applied.is_some(), !findings.as_array().unwrap().is_empty());
        assert_eq!(
            db.review_batch(&batch.id).unwrap().unwrap().status,
            ReviewBatchStatus::Completed
        );
        assert!(
            badge(&db, &batch, "reviewed_all_clear")
                .tooltip
                .contains("Reviewer dropped (agy)")
        );
    }
}

#[test]
fn cancelled_pending_member_is_recreated_and_reassigned() {
    let db = database();
    db.set_review_driver_recovery(false).unwrap();
    hold(&db, "agy", Some(4 * 86400));
    let batch = batch(&db);
    report(&db, &batch, serde_json::json!([]));
    let before = agy_slot(&db, &batch);
    db.set_review_driver_recovery(true).unwrap();
    let cancelled = db.cancel_execution(before.execution_id.as_ref().unwrap()).unwrap();
    assert_eq!(cancelled.status, ExecutionStatus::Cancelled);
    db.reevaluate_review_batch_for_pool(&batch.id, 8).unwrap();
    let after = agy_slot(&db, &batch);
    assert_ne!(before.execution_id, after.execution_id);
    assert_eq!(after.requested_driver, "claude");
    assert_eq!(after.status, ReviewBatchMemberStatus::Pending);
    assert!(has_event(&db.connect().unwrap(), &after, "cancelled").unwrap());
}

#[test]
fn kill_switch_keeps_long_held_member_even_when_another_reported() {
    let db = database();
    db.set_review_driver_recovery(false).unwrap();
    let batch = post_merge_batch(&db);
    let initial_driver = db.review_batch_members(&batch.id).unwrap().remove(0).requested_driver;
    hold(&db, &initial_driver, Some(4 * 86400));
    db.reevaluate_review_batch_for_pool(&batch.id, 8).unwrap();
    let after = db.review_batch_members(&batch.id).unwrap().remove(0);
    assert_eq!(after.requested_driver, initial_driver);
    assert_eq!(after.status, ReviewBatchMemberStatus::Pending);
    assert_eq!(
        db.review_batch(&batch.id).unwrap().unwrap().status,
        ReviewBatchStatus::Collecting
    );
}

#[test]
fn credential_hold_moves_and_records_a_safe_reason() {
    let db = database();
    db.record_driver_credential_failure(&boss_engine_driver::DriverCredentialsUnavailable::new(
        "agy",
        "login expired",
    ))
    .unwrap();
    let batch = batch(&db);
    let member = agy_slot(&db, &batch);
    assert_eq!(member.requested_driver, "claude");
    let summary: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT summary FROM review_driver_events WHERE member_id=?1",
            [&member.id],
            |r| r.get(0),
        )
        .unwrap();
    assert!(summary.contains("credentials unavailable, reset unknown"));
}

#[test]
fn zero_share_drivers_are_not_used_as_replacements() {
    let db = database();
    db.set_driver_traffic_split(DriverTrafficSplit::new(0, 0, 100, 0))
        .unwrap();
    hold(&db, "agy", Some(4 * 86400));
    let batch = batch(&db);
    assert_eq!(agy_slot(&db, &batch).requested_driver, "codex");
}

#[test]
fn warm_board_refreshes_when_a_driver_waits_and_then_moves() {
    let db = database();
    let batch = batch(&db);
    let product = crate::query_task(&db.connect().unwrap(), &batch.cycle_root_id)
        .unwrap()
        .unwrap()
        .product_id;
    let caches = crate::board_caches::BoardCaches::default();
    let tooltip = || {
        let mut trace = boss_metrics::population_timing::PopulationTrace::new(
            &product,
            "review-driver-cache",
            None,
            std::time::Instant::now(),
        );
        let cached = db.get_work_tree_cached(&product, &mut trace, &caches).unwrap();
        let uncached = db.get_work_tree(&product).unwrap();
        let read = |tree: WorkTree| {
            tree.chores
                .into_iter()
                .find(|row| row.id == batch.cycle_root_id)
                .unwrap()
                .ai_review_badge
                .unwrap()
                .tooltip
        };
        let cached = read(cached);
        assert_eq!(cached, read(uncached));
        cached
    };
    tooltip();
    tooltip();
    hold(&db, "agy", Some(2 * 3600));
    db.reconcile_review_batches_for_quota().unwrap();
    assert!(tooltip().contains("quota exhausted"));
    hold(&db, "agy", Some(4 * 86400));
    db.reconcile_review_batches_for_quota().unwrap();
    let moved = tooltip();
    assert!(moved.contains("Reviewer moved from agy to claude"), "{moved}");
    assert!(!moved.contains("agy: quota exhausted"), "{moved}");
}

#[test]
fn explicit_cancel_with_a_completed_report_drops_the_member_and_finishes() {
    let db = database();
    db.set_review_driver_recovery(false).unwrap();
    hold(&db, "agy", Some(4 * 86400));
    let batch = batch(&db);
    report(&db, &batch, serde_json::json!([]));
    let before = agy_slot(&db, &batch);
    db.cancel_execution_with_provenance(
        before.execution_id.as_ref().unwrap(),
        crate::CancelExecutionOpts::builder().build(),
        CancelProvenance::new(CancelSource::Bossctl, "operator", "stop this reviewer").unwrap(),
        Default::default(),
    )
    .unwrap();
    db.set_review_driver_recovery(true).unwrap();
    let mut conn = db.connect().unwrap();
    let tx = conn.transaction().unwrap();
    let mut pending = crate::PendingEvents::new();
    assert!(super::super::review_driver_completion::finish_if_all_held(&tx, &batch, &mut pending).unwrap());
    assert!(
        !pending
            .into_events()
            .iter()
            .any(|event| matches!(event, boss_event_bus::Event::ExecutionTerminal { .. }))
    );
    tx.commit().unwrap();
    drop(conn);
    let after = agy_slot(&db, &batch);
    assert_eq!(after.status, ReviewBatchMemberStatus::Failed);
    assert!(has_event(&db.connect().unwrap(), &after, "dropped").unwrap());
    assert_ne!(
        db.review_batch(&batch.id).unwrap().unwrap().status,
        ReviewBatchStatus::Collecting
    );
}

#[test]
fn explicit_cancel_with_nothing_completed_is_recreated() {
    let db = database();
    db.set_review_driver_recovery(false).unwrap();
    hold(&db, "agy", Some(4 * 86400));
    let batch = batch(&db);
    let before = agy_slot(&db, &batch);
    db.set_review_driver_recovery(true).unwrap();
    db.cancel_execution_with_provenance(
        before.execution_id.as_ref().unwrap(),
        crate::CancelExecutionOpts::builder().build(),
        CancelProvenance::new(CancelSource::Bossctl, "operator", "stop this reviewer").unwrap(),
        Default::default(),
    )
    .unwrap();
    db.reevaluate_review_batch_for_pool(&batch.id, 8).unwrap();
    assert_ne!(agy_slot(&db, &batch).execution_id, before.execution_id);
}

#[test]
fn reparking_an_unchanged_hold_does_not_bump_the_board_epoch() {
    let db = database();
    for driver in ["agy", "codex", "claude"] {
        hold(&db, driver, Some(4 * 86400));
    }
    let batch = batch(&db);
    db.reconcile_review_batches_for_quota().unwrap();
    let epoch = |db: &WorkDb| -> i64 {
        db.connect()
            .unwrap()
            .query_row(
                "SELECT COALESCE(MAX(epoch),0) FROM board_review_epoch WHERE work_item_id=?1",
                [&batch.cycle_root_id],
                |r| r.get(0),
            )
            .unwrap()
    };
    let before = epoch(&db);
    db.reconcile_review_batches_for_quota().unwrap();
    assert_eq!(epoch(&db), before);
    let reason = db
        .review_batch(&batch.id)
        .unwrap()
        .unwrap()
        .quota_parked_reason
        .unwrap();
    assert!(!reason.contains("resets in"), "{reason}");
}

#[test]
fn tooltip_hides_parked_reason_when_recovery_is_off() {
    let db = database();
    db.set_review_driver_recovery(false).unwrap();
    for driver in ["agy", "codex", "claude"] {
        hold(&db, driver, Some(4 * 86400));
    }
    let batch = batch(&db);
    db.reconcile_review_batches_for_quota().unwrap();
    let tooltip = badge(&db, &batch, "review_queued").tooltip;
    assert!(!tooltip.contains("errorreport.go"), "{tooltip}");
}

#[path = "review_current_pair_tests.rs"]
mod current_pair_tests;

#[test]
fn terminal_run_closure_disabled_cancels_held_reviewer_without_closing_run_or_terminal_event() {
    let db = database();
    db.set_metadata(boss_feature_flags::TERMINAL_RUN_CLOSURE_FLAG, "false")
        .unwrap();
    db.set_review_driver_recovery(false).unwrap();
    let batch = batch(&db);
    report(&db, &batch, serde_json::json!([]));
    for driver in ["agy", "codex", "claude"] {
        hold(&db, driver, Some(4 * 86400));
    }
    let execution_id = agy_slot(&db, &batch).execution_id.unwrap();
    let mut conn = db.connect().unwrap();
    conn.execute(
        "INSERT INTO work_runs(id, execution_id, agent_id, status, created_at, started_at)
         VALUES ('held-run', ?1, 'worker', 'active', '100', '100')",
        [&execution_id],
    )
    .unwrap();
    let tx = conn.transaction().unwrap();
    let mut pending = crate::PendingEvents::new();
    assert!(super::super::review_driver_completion::finish_if_all_held(&tx, &batch, &mut pending).unwrap());
    assert!(
        !pending
            .into_events()
            .iter()
            .any(|event| matches!(event, boss_event_bus::Event::ExecutionTerminal { .. }))
    );
    tx.commit().unwrap();
    drop(conn);
    let execution = db.get_execution(&execution_id).unwrap();
    assert_eq!(execution.status, ExecutionStatus::Cancelled);
    assert!(execution.finished_at.is_some());
    let run = db.list_runs(&execution_id).unwrap().remove(0);
    assert_eq!(run.status, "active");
    assert!(run.finished_at.is_none());
    assert_eq!(
        db.review_batch(&batch.id).unwrap().unwrap().status,
        ReviewBatchStatus::Applying
    );
}
