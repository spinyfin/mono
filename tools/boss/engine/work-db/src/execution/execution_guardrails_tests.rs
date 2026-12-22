use crate::*;

fn seed_running_execution(db: &WorkDb, name: &str) -> String {
    let product = crate::test_support::create_test_product(db);
    let task = crate::test_support::create_test_chore_manual(db, product.id, name);
    let exec = crate::test_support::request_manual_execution(db, &task.id);
    db.start_execution_run(&exec.id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
        .unwrap();
    exec.id
}

fn declare_wait(
    db: &WorkDb,
    execution_id: &str,
    declared_at: i64,
    duration_secs: u64,
    reason: &str,
    proposal_id: Option<&str>,
) -> RecordedDurableWait {
    db.record_declared_wait(
        DeclareDurableWaitInput::builder()
            .execution_id(execution_id)
            .maybe_proposal_id(proposal_id)
            .reason(reason)
            .declared_at_epoch(declared_at)
            .expires_at_epoch(declared_at + duration_secs as i64)
            .granted_secs(duration_secs)
            .build(),
    )
    .unwrap()
}

#[test]
fn fresh_db_records_coverage_start_and_has_no_events() {
    let (_dir, db) = crate::test_support::open_db();
    let since = db
        .execution_guardrails_since()
        .unwrap()
        .expect("fresh DB must stamp execution_guardrails_since");
    assert!(since > 0);
    let exec_id = seed_running_execution(&db, "fresh");
    assert!(db.list_durable_waits_for_execution(&exec_id).unwrap().is_empty());
    assert!(db.list_execution_guardrail_events(&exec_id).unwrap().is_empty());
}

#[test]
fn bulk_counts_keep_wait_events_distinct_from_affected_executions_and_bound_observation() {
    let (_dir, db) = crate::test_support::open_db();
    let first = seed_running_execution(&db, "multiple expiries");
    let other = seed_running_execution(&db, "outside cohort");
    let wait = declare_wait(&db, &first, 100, 10, "first wait", None);
    db.record_wait_expired_by_id(&wait.wait_id, 115).unwrap();
    db.record_wait_expired_by_id(&wait.wait_id, 116).unwrap();
    let wait = declare_wait(&db, &first, 120, 10, "second wait", None);
    db.record_wait_expired_by_id(&wait.wait_id, 140).unwrap();
    declare_wait(&db, &first, 150, 100, "ongoing wait", None);
    let other_wait = declare_wait(&db, &other, 100, 10, "other wait", None);
    db.record_wait_expired_by_id(&other_wait.wait_id, 115).unwrap();
    let cohort = vec![first.clone()];
    let earlier = db.execution_guardrail_counts(&cohort, 135).unwrap();
    assert_eq!(earlier[&first].waits_declared, 2);
    assert_eq!(earlier[&first].waits_expired, 1, "second expiry was not yet observed");
    let counts = db.execution_guardrail_counts(&cohort, 200).unwrap();
    assert!(!counts.contains_key(&other));
    assert_eq!(counts[&first].waits_declared, 3);
    assert_eq!(counts[&first].waits_expired, 2);
    assert_eq!(counts[&first].executions_wait_expired, 1);
    assert_eq!(counts[&first].stale_reaps, 0);
    assert!(db.execution_guardrail_counts(&[], 200).unwrap().is_empty());
}

#[test]
fn wait_expiry_records_deadline_and_observation_time_once_across_repeated_polls() {
    let (_dir, db) = crate::test_support::open_db();
    let exec_id = seed_running_execution(&db, "expiry");
    let wait = declare_wait(&db, &exec_id, 1_000, 60, "bazel test", Some("prop_1"));
    assert_eq!(wait.generation, 1);
    assert!(wait.superseded_expired_wait_id.is_none());

    // Before deadline: NotYetDue, zero events.
    assert_eq!(
        db.record_wait_expired_by_id(&wait.wait_id, 1_059).unwrap(),
        WaitExpiryTransition::NotYetDue
    );
    assert!(db.list_execution_guardrail_events(&exec_id).unwrap().is_empty());

    // First observation past deadline: atomically transitions and writes one event.
    let observed = 1_095;
    let first = db.record_wait_expired_by_id(&wait.wait_id, observed).unwrap();
    let event_id = match first {
        WaitExpiryTransition::Expired { event_id } => event_id,
        other => panic!("expected Expired, got {other:?}"),
    };

    // Repeated polls and reconciliation passes are no-ops.
    assert_eq!(
        db.record_wait_expired_by_id(&wait.wait_id, 1_100).unwrap(),
        WaitExpiryTransition::AlreadySettled
    );
    assert_eq!(
        db.reconcile_durable_waits(1_200).unwrap(),
        GuardrailWaitReconcileOutcome::default()
    );

    let waits = db.list_durable_waits_for_execution(&exec_id).unwrap();
    assert_eq!(waits.len(), 1);
    assert_eq!(waits[0].id, wait.wait_id);
    assert_eq!(waits[0].generation, 1);
    assert_eq!(waits[0].proposal_id.as_deref(), Some("prop_1"));
    assert_eq!(waits[0].state, DurableWaitState::Expired);
    assert_eq!(waits[0].expires_at, 1_060);
    assert_eq!(waits[0].observed_expired_at, Some(observed));
    assert_eq!(waits[0].ended_at, Some(observed));

    let events = db.list_execution_guardrail_events(&exec_id).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].id, event_id);
    assert_eq!(events[0].event_key, wait_expired_event_key(&exec_id, 1));
    assert_eq!(events[0].event_kind, ExecutionGuardrailEventKind::WaitExpired);
    assert_eq!(events[0].occurred_at, 1_060, "occurred_at must preserve deadline");
    assert_eq!(
        events[0].observed_at, observed,
        "observed_at must preserve observation time separately"
    );
    assert_eq!(events[0].wait_id.as_deref(), Some(wait.wait_id.as_str()));
    assert_eq!(events[0].wait_generation, Some(1));
}

#[test]
fn renewal_before_deadline_supersedes_without_expiry_while_renewal_after_deadline_records_expiry() {
    let (_dir, db) = crate::test_support::open_db();
    let exec_id = seed_running_execution(&db, "renewal");

    // Gen 1 declared at 1_000 (deadline 1_060).
    let g1 = declare_wait(&db, &exec_id, 1_000, 60, "phase 1", None);
    assert_eq!(g1.generation, 1);

    // Gen 2 renews BEFORE gen 1's deadline (1_030 < 1_060) -> gen 1 becomes Renewed, 0 expiry events.
    let g2 = declare_wait(&db, &exec_id, 1_030, 60, "phase 2", None);
    assert_eq!(g2.generation, 2);
    assert!(g2.superseded_expired_wait_id.is_none());
    assert!(db.list_execution_guardrail_events(&exec_id).unwrap().is_empty());

    // Even after gen 1's old deadline (1_065), gen 1 must never expire.
    assert_eq!(
        db.record_wait_expired_by_id(&g1.wait_id, 1_065).unwrap(),
        WaitExpiryTransition::AlreadySettled
    );
    assert_eq!(
        db.reconcile_durable_waits(1_065).unwrap(),
        GuardrailWaitReconcileOutcome::default()
    );
    assert!(db.list_execution_guardrail_events(&exec_id).unwrap().is_empty());

    // Gen 3 is declared AFTER gen 2's deadline (1_120 >= 1_090) -> gen 2 expires atomically at 1_090 (observed 1_120).
    let g3 = declare_wait(&db, &exec_id, 1_120, 60, "phase 3", None);
    assert_eq!(g3.generation, 3);
    assert_eq!(g3.superseded_expired_wait_id.as_deref(), Some(g2.wait_id.as_str()));

    // Gen 3 is cancelled before its deadline (1_150 < 1_180).
    let settled = db
        .settle_active_waits_for_execution(&exec_id, 1_150, "wait_forgotten")
        .unwrap();
    assert_eq!(
        settled,
        WaitSettleOutcome {
            cancelled: 1,
            expired: 0
        }
    );

    // Reconciling far past all deadlines must still leave only gen 2's single expiry event.
    assert_eq!(
        db.reconcile_durable_waits(2_000).unwrap(),
        GuardrailWaitReconcileOutcome::default()
    );

    let waits = db.list_durable_waits_for_execution(&exec_id).unwrap();
    assert_eq!(waits.len(), 3);
    assert_eq!(waits[0].state, DurableWaitState::Renewed);
    assert_eq!(waits[0].superseded_by_generation, Some(2));
    assert_eq!(waits[1].state, DurableWaitState::Expired);
    assert_eq!(waits[1].observed_expired_at, Some(1_120));
    assert_eq!(waits[2].state, DurableWaitState::Cancelled);
    assert_eq!(waits[2].end_reason.as_deref(), Some("wait_forgotten"));

    let events = db.list_execution_guardrail_events(&exec_id).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].wait_generation, Some(2));
    assert_eq!(events[0].occurred_at, 1_090);
    assert_eq!(events[0].observed_at, 1_120);
}

#[test]
fn execution_terminalization_cancels_unexpired_wait_atomically() {
    let (_dir, db) = crate::test_support::open_db();
    let exec_id = seed_running_execution(&db, "cancel-before-deadline");
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let wait = declare_wait(&db, &exec_id, now, 3_600, "long build", None);

    db.cancel_execution(&exec_id).unwrap();

    // Even far past the original deadline, no expiry event may ever be recorded.
    assert_eq!(
        db.reconcile_durable_waits(now + 10_000).unwrap(),
        GuardrailWaitReconcileOutcome::default()
    );
    assert_eq!(
        db.record_wait_expired_by_id(&wait.wait_id, now + 10_000).unwrap(),
        WaitExpiryTransition::AlreadySettled
    );

    let waits = db.list_durable_waits_for_execution(&exec_id).unwrap();
    assert_eq!(waits.len(), 1);
    assert_eq!(waits[0].state, DurableWaitState::Cancelled);
    assert_eq!(waits[0].end_reason.as_deref(), Some("execution_cancelled"));
    assert!(db.list_execution_guardrail_events(&exec_id).unwrap().is_empty());
}

#[test]
fn execution_terminalization_after_deadline_records_overdue_wait_expiry() {
    let (_dir, db) = crate::test_support::open_db();
    let exec_id = seed_running_execution(&db, "terminal-after-deadline");
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let wait = declare_wait(&db, &exec_id, now - 200, 60, "expired before finish", None);

    db.cancel_execution(&exec_id).unwrap();

    let waits = db.list_durable_waits_for_execution(&exec_id).unwrap();
    assert_eq!(waits.len(), 1);
    assert_eq!(waits[0].state, DurableWaitState::Expired);

    let events = db.list_execution_guardrail_events(&exec_id).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event_kind, ExecutionGuardrailEventKind::WaitExpired);
    assert_eq!(events[0].wait_id.as_deref(), Some(wait.wait_id.as_str()));
    assert_eq!(events[0].occurred_at, now - 140);
    assert!(events[0].observed_at >= now);
}

#[test]
fn stale_reap_transition_is_atomic_unique_and_separate_from_cleanup_failures() {
    let (_dir, db) = crate::test_support::open_db();
    let stale_exec = seed_running_execution(&db, "stale");
    let generic_orphan = seed_running_execution(&db, "generic-orphan");
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    // An unexpired wait on the stale execution must be cancelled, not expired.
    declare_wait(&db, &stale_exec, now, 3_600, "waiting", None);

    // Ordinary orphan transition must NOT create a stale_reap guardrail event.
    db.mark_execution_orphaned(&generic_orphan, "dead pid").unwrap();
    assert!(db.list_execution_guardrail_events(&generic_orphan).unwrap().is_empty());

    let reap_input = StaleReapGuardrailInput::builder()
        .reap_path(StaleReapPath::TmuxAutoReap)
        .occurred_at(now)
        .observed_at(now)
        .threshold_secs(7_200)
        .last_progress_at("2026-12-04T00:00:00Z")
        .session_name("boss-worker-1")
        .slot_id(1)
        .detail("auto-reap fired")
        .build();
    let orphaned = db
        .mark_execution_orphaned_with_stale_reap(&stale_exec, "stale-worker-auto-reap", reap_input.clone())
        .unwrap();
    assert_eq!(orphaned.status, ExecutionStatus::Orphaned);

    // A second stale-reap attempt on the now-terminal execution must error and write nothing.
    assert!(
        db.mark_execution_orphaned_with_stale_reap(&stale_exec, "retry", reap_input)
            .is_err()
    );

    // Physical cleanup failures are recorded separately and deduplicated per stage.
    assert!(
        db.record_stale_reap_cleanup_failure(
            StaleReapCleanupFailureInput::builder()
                .execution_id(&stale_exec)
                .reap_path(StaleReapPath::TmuxAutoReap)
                .stage(StaleReapCleanupStage::PaneTeardown)
                .observed_at(now + 1)
                .detail("pane_teardown_unconfirmed")
                .build()
        )
        .unwrap()
    );
    assert!(
        !db.record_stale_reap_cleanup_failure(
            StaleReapCleanupFailureInput::builder()
                .execution_id(&stale_exec)
                .reap_path(StaleReapPath::TmuxAutoReap)
                .stage(StaleReapCleanupStage::PaneTeardown)
                .observed_at(now + 5)
                .detail("retry still failing")
                .build()
        )
        .unwrap(),
        "repeated cleanup failure on same stage must be idempotent"
    );
    assert!(
        db.record_stale_reap_cleanup_failure(
            StaleReapCleanupFailureInput::builder()
                .execution_id(&stale_exec)
                .reap_path(StaleReapPath::TmuxAutoReap)
                .stage(StaleReapCleanupStage::LeaseRelease)
                .observed_at(now + 2)
                .detail("cube release failed")
                .build()
        )
        .unwrap()
    );

    let events = db.list_execution_guardrail_events(&stale_exec).unwrap();
    assert_eq!(events.len(), 3);
    assert_eq!(events[0].event_kind, ExecutionGuardrailEventKind::StaleReap);
    assert_eq!(events[0].event_key, stale_reap_event_key(&stale_exec));
    assert_eq!(events[0].reap_path, Some(StaleReapPath::TmuxAutoReap));
    assert_eq!(
        events[1].event_kind,
        ExecutionGuardrailEventKind::StaleReapCleanupFailed
    );
    assert_eq!(events[1].cleanup_stage, Some(StaleReapCleanupStage::PaneTeardown));
    assert_eq!(
        events[2].event_kind,
        ExecutionGuardrailEventKind::StaleReapCleanupFailed
    );
    assert_eq!(events[2].cleanup_stage, Some(StaleReapCleanupStage::LeaseRelease));

    let waits = db.list_durable_waits_for_execution(&stale_exec).unwrap();
    assert_eq!(waits[0].state, DurableWaitState::Cancelled);

    let counts = db
        .execution_guardrail_counts(&[stale_exec.clone(), generic_orphan.clone()], now + 10)
        .unwrap();
    assert_eq!(counts[&stale_exec].stale_reaps, 1);
    assert_eq!(counts[&stale_exec].cleanup_failures, 2);
    assert_eq!(counts[&stale_exec].executions_reaped, 1);
    assert!(!counts.contains_key(&generic_orphan));

    let summary = db
        .summarize_guardrail_events_for_executions(&[stale_exec, generic_orphan])
        .unwrap();
    assert_eq!(
        summary,
        ExecutionGuardrailSummary {
            stale_reap_events: 1,
            stale_reap_executions: 1,
            stale_reap_cleanup_failure_events: 2,
            wait_expired_events: 0,
            wait_expired_executions: 0,
        }
    );
}

#[test]
fn schema_enforces_unique_event_keys_wait_generations_and_single_active_wait() {
    let (_dir, db) = crate::test_support::open_db();
    let exec_id = seed_running_execution(&db, "constraints");
    let w1 = declare_wait(&db, &exec_id, 1_000, 60, "first", None);

    let conn = db.connect().unwrap();
    // Duplicate (execution_id, generation) is rejected.
    let dup_gen = conn.execute(
        "INSERT INTO execution_declared_waits (
            id, execution_id, generation, reason, declared_at, expires_at, granted_secs, state
         ) VALUES ('wait_dup_gen', ?1, 1, 'dup', 1000, 1060, 60, 'cancelled')",
        params![exec_id],
    );
    assert!(dup_gen.is_err(), "duplicate (execution_id, generation) must fail");

    // Second simultaneous active wait on the same execution is rejected.
    let second_active = conn.execute(
        "INSERT INTO execution_declared_waits (
            id, execution_id, generation, reason, declared_at, expires_at, granted_secs, state
         ) VALUES ('wait_second_active', ?1, 2, 'second', 1010, 1070, 60, 'active')",
        params![exec_id],
    );
    assert!(
        second_active.is_err(),
        "partial unique index must reject two active waits on one execution"
    );

    // Duplicate event_key is rejected.
    let key = wait_expired_event_key(&exec_id, 1);
    conn.execute(
        "INSERT INTO execution_guardrail_events (
            id, event_key, execution_id, event_kind, occurred_at, observed_at, wait_id, wait_generation
         ) VALUES ('e1', ?1, ?2, 'wait_expired', 1060, 1065, ?3, 1)",
        params![key, exec_id, w1.wait_id],
    )
    .unwrap();
    let dup_key = conn.execute(
        "INSERT INTO execution_guardrail_events (
            id, event_key, execution_id, event_kind, occurred_at, observed_at, wait_id, wait_generation
         ) VALUES ('e2', ?1, ?2, 'wait_expired', 1060, 1070, ?3, 1)",
        params![key, exec_id, w1.wait_id],
    );
    assert!(dup_key.is_err(), "duplicate event_key must fail UNIQUE constraint");
}

#[test]
fn summary_distinguishes_event_count_from_affected_execution_count() {
    let (_dir, db) = crate::test_support::open_db();
    let exec_a = seed_running_execution(&db, "exec-a");
    let exec_b = seed_running_execution(&db, "exec-b");

    // Execution A has TWO expired wait generations.
    let a1 = declare_wait(&db, &exec_a, 1_000, 60, "wait 1", None);
    assert!(matches!(
        db.record_wait_expired_by_id(&a1.wait_id, 1_065).unwrap(),
        WaitExpiryTransition::Expired { .. }
    ));
    let a2 = declare_wait(&db, &exec_a, 1_100, 60, "wait 2", None);
    assert!(matches!(
        db.record_wait_expired_by_id(&a2.wait_id, 1_170).unwrap(),
        WaitExpiryTransition::Expired { .. }
    ));

    // Execution B has ONE expired wait generation.
    let b1 = declare_wait(&db, &exec_b, 1_000, 30, "wait b", None);
    assert!(matches!(
        db.record_wait_expired_by_id(&b1.wait_id, 1_040).unwrap(),
        WaitExpiryTransition::Expired { .. }
    ));

    let summary = db.summarize_guardrail_events_for_executions(&[exec_a, exec_b]).unwrap();
    assert_eq!(summary.wait_expired_events, 3);
    assert_eq!(summary.wait_expired_executions, 2);
}

#[test]
fn reconcile_durable_waits_across_restart_handles_overdue_and_terminal_waits_idempotently() {
    let (dir, db) = crate::test_support::open_db();
    let path = db.path().to_path_buf();
    let overdue_live = seed_running_execution(&db, "overdue-live");
    let unexpired_live = seed_running_execution(&db, "unexpired-live");

    declare_wait(&db, &overdue_live, 1_000, 60, "overdue across restart", None);
    declare_wait(&db, &unexpired_live, 1_000, 600, "still live across restart", None);
    drop(db);

    // Simulated restart at t = 1_100: overdue_live expired at 1_060; unexpired_live is still active.
    let reopened = crate::test_support::open_with_cached_schema(path).unwrap();
    let first = reopened.reconcile_durable_waits(1_100).unwrap();
    assert_eq!(
        first,
        GuardrailWaitReconcileOutcome {
            expired_waits: 1,
            cancelled_terminal_waits: 0,
        }
    );

    // Re-running reconciliation is idempotent.
    assert_eq!(
        reopened.reconcile_durable_waits(1_150).unwrap(),
        GuardrailWaitReconcileOutcome::default()
    );

    let overdue_events = reopened.list_execution_guardrail_events(&overdue_live).unwrap();
    assert_eq!(overdue_events.len(), 1);
    assert_eq!(overdue_events[0].occurred_at, 1_060);
    assert_eq!(overdue_events[0].observed_at, 1_100);

    // Unexpired wait stays active until its deadline passes or it is renewed.
    let unexpired_rows = reopened.list_durable_waits_for_execution(&unexpired_live).unwrap();
    assert_eq!(unexpired_rows.len(), 1);
    assert_eq!(unexpired_rows[0].state, DurableWaitState::Active);

    // Post-restart renewal allocates generation 2 and supersedes generation 1 cleanly.
    let g2 = declare_wait(&reopened, &unexpired_live, 1_200, 120, "renewed after restart", None);
    assert_eq!(g2.generation, 2);
    assert!(
        reopened
            .list_execution_guardrail_events(&unexpired_live)
            .unwrap()
            .is_empty()
    );

    // Later reconciliation past gen 2's deadline (1_320) expires only gen 2.
    let second = reopened.reconcile_durable_waits(1_400).unwrap();
    assert_eq!(
        second,
        GuardrailWaitReconcileOutcome {
            expired_waits: 1,
            cancelled_terminal_waits: 0,
        }
    );
    let unexpired_events = reopened.list_execution_guardrail_events(&unexpired_live).unwrap();
    assert_eq!(unexpired_events.len(), 1);
    assert_eq!(unexpired_events[0].wait_generation, Some(2));
    assert_eq!(unexpired_events[0].occurred_at, 1_320);
    assert_eq!(unexpired_events[0].observed_at, 1_400);
    drop(dir);
}
