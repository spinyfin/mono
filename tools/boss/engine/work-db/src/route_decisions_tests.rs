use super::*;

fn seed_execution(db: &WorkDb, suffix: &str) -> String {
    let product = crate::test_support::create_test_product_named(db, &format!("prod-{suffix}"));
    let task = crate::test_support::create_test_chore_manual(db, product.id, format!("chore-{suffix}"));
    let exec = crate::test_support::create_ready_chore_execution(db, &task.id);
    exec.id
}

fn sample_routed_input(execution_id: &str, decided_at: i64) -> RecordRouteDecisionInput {
    RecordRouteDecisionInput::builder()
        .execution_id(execution_id)
        .decided_at(decided_at)
        .mode(ROUTE_MODE_SHADOW)
        .policy_digest("v1:3f9c2a71")
        .work_class("revision_ci")
        .band("finish")
        .tier("standard")
        .chosen_driver("codex")
        .chosen_model("gpt-6.1-sol")
        .chosen_effort("medium")
        .basis("weighted")
        .legacy_driver("codex")
        .snapshot_json(r#"{"signals":{"effort_level":"small"},"candidates":[{"driver":"codex","verdict":"chosen"}]}"#)
        .build()
}

fn sample_wait_input(execution_id: &str, decided_at: i64, next_eligible_at: i64) -> RecordRouteDecisionInput {
    RecordRouteDecisionInput::builder()
        .execution_id(execution_id)
        .decided_at(decided_at)
        .mode(ROUTE_MODE_ENFORCE)
        .policy_digest("v1:3f9c2a71")
        .work_class("implementation")
        .band("start")
        .tier("standard")
        .basis("wait")
        .legacy_driver("claude")
        .wait_reason("route_wait")
        .next_eligible_at(next_eligible_at)
        .snapshot_json(
            r#"{"signals":{"effort_level":"medium"},"candidates":[{"driver":"claude","verdict":"rejected"}]}"#,
        )
        .build()
}

#[test]
fn migrate_is_idempotent_and_preserves_existing_rows() {
    let db = WorkDb::open_in_memory().unwrap();
    let exec_id = seed_execution(&db, "idempotent");
    let inserted = db
        .record_route_decision(&sample_routed_input(&exec_id, 1_700_000_000))
        .unwrap();
    assert!(inserted.was_inserted());

    let conn = db.connect().unwrap();
    migrate(&conn).unwrap();
    drop(conn);

    let rows = db.list_route_decisions_for_execution(&exec_id).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0], *inserted.decision());
}

#[test]
fn round_trip_preserves_all_summary_columns_and_snapshot_json() {
    let db = WorkDb::open_in_memory().unwrap();
    let exec_routed = seed_execution(&db, "routed");
    let exec_wait = seed_execution(&db, "wait");

    let routed_input = RecordRouteDecisionInput::builder()
        .execution_id(&exec_routed)
        .decided_at(1_700_000_100)
        .mode(ROUTE_MODE_ENFORCE)
        .policy_digest("v1:abcd1234")
        .work_class("implementation")
        .band("start")
        .tier("standard")
        .chosen_driver("agy-3p")
        .chosen_model("sonnet")
        .chosen_effort("low")
        .basis("trial")
        .legacy_driver("claude")
        .trial_key("route_trial_agy_3p_v1")
        .trial_arm("treatment")
        .snapshot_json(r#"{"signals":{"product":"boss"},"candidates":[{"driver":"agy-3p","verdict":"chosen"}]}"#)
        .build();
    let routed = db.record_route_decision(&routed_input).unwrap();
    assert!(routed.was_inserted());

    let fetched_routed = db
        .latest_route_decision_for_execution(&exec_routed)
        .unwrap()
        .expect("routed decision must be stored");
    assert_eq!(fetched_routed, *routed.decision());
    assert_eq!(fetched_routed.execution_id, exec_routed);
    assert_eq!(fetched_routed.decided_at, 1_700_000_100);
    assert_eq!(fetched_routed.mode, ROUTE_MODE_ENFORCE);
    assert_eq!(fetched_routed.policy_digest, "v1:abcd1234");
    assert_eq!(fetched_routed.work_class, "implementation");
    assert_eq!(fetched_routed.band, "start");
    assert_eq!(fetched_routed.tier, "standard");
    assert_eq!(fetched_routed.chosen_driver.as_deref(), Some("agy-3p"));
    assert_eq!(fetched_routed.chosen_model.as_deref(), Some("sonnet"));
    assert_eq!(fetched_routed.chosen_effort.as_deref(), Some("low"));
    assert_eq!(fetched_routed.basis, "trial");
    assert_eq!(fetched_routed.legacy_driver.as_deref(), Some("claude"));
    assert_eq!(fetched_routed.wait_reason, None);
    assert_eq!(fetched_routed.next_eligible_at, None);
    assert_eq!(fetched_routed.launch_outcome, None);
    assert_eq!(fetched_routed.trial_key.as_deref(), Some("route_trial_agy_3p_v1"));
    assert_eq!(fetched_routed.trial_arm.as_deref(), Some("treatment"));
    assert_eq!(
        fetched_routed.snapshot_json.as_deref(),
        Some(r#"{"signals":{"product":"boss"},"candidates":[{"driver":"agy-3p","verdict":"chosen"}]}"#)
    );

    let wait_input = sample_wait_input(&exec_wait, 1_700_000_200, 1_700_001_800);
    let waited = db.record_route_decision(&wait_input).unwrap();
    assert!(waited.was_inserted());
    let fetched_wait = db
        .latest_route_decision_for_execution(&exec_wait)
        .unwrap()
        .expect("wait decision must be stored");
    assert_eq!(fetched_wait, *waited.decision());
    assert_eq!(fetched_wait.chosen_driver, None);
    assert_eq!(fetched_wait.chosen_model, None);
    assert_eq!(fetched_wait.chosen_effort, None);
    assert_eq!(fetched_wait.basis, "wait");
    assert_eq!(fetched_wait.wait_reason.as_deref(), Some("route_wait"));
    assert_eq!(fetched_wait.next_eligible_at, Some(1_700_001_800));
}

#[test]
fn change_only_skips_insert_when_only_time_and_snapshot_change() {
    let db = WorkDb::open_in_memory().unwrap();
    let exec_id = seed_execution(&db, "dedup");

    let first_input = sample_routed_input(&exec_id, 1_700_000_000);
    let first = db.record_route_decision(&first_input).unwrap();
    assert!(first.was_inserted());

    // Different timestamp and different live snapshot JSON, identical routing outcome.
    let mut second_input = sample_routed_input(&exec_id, 1_700_000_060);
    second_input.snapshot_json =
        r#"{"signals":{"effort_level":"small"},"candidates":[{"driver":"codex","running":6,"verdict":"chosen"}]}"#
            .to_owned();
    let second = db.record_route_decision(&second_input).unwrap();
    assert!(!second.was_inserted());
    assert_eq!(second, RecordRouteDecisionOutcome::Unchanged(first.decision().clone()));

    let history = db.list_route_decisions_for_execution(&exec_id).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].decided_at, 1_700_000_000);
    assert_eq!(
        history[0].snapshot_json.as_deref(),
        Some(first_input.snapshot_json.as_str())
    );
}

#[test]
fn change_only_inserts_when_any_outcome_column_changes_and_tracks_reversals() {
    let db = WorkDb::open_in_memory().unwrap();
    let exec_id = seed_execution(&db, "changes");

    let mut current = sample_routed_input(&exec_id, 1_700_000_000);
    let first = db.record_route_decision(&current).unwrap();
    assert!(first.was_inserted());

    type InputMutation = (&'static str, fn(&mut RecordRouteDecisionInput));
    let mutations: [InputMutation; 14] = [
        ("mode", |d| d.mode = ROUTE_MODE_ENFORCE.to_owned()),
        ("policy_digest", |d| d.policy_digest = "v2:99999999".to_owned()),
        ("work_class", |d| d.work_class = "revision_conflict".to_owned()),
        ("band", |d| d.band = "start".to_owned()),
        ("tier", |d| d.tier = "investigation".to_owned()),
        ("chosen_driver", |d| d.chosen_driver = Some("claude".to_owned())),
        ("chosen_model", |d| d.chosen_model = Some("opus".to_owned())),
        ("chosen_effort", |d| d.chosen_effort = None),
        ("basis", |d| d.basis = "next_group".to_owned()),
        ("legacy_driver", |d| d.legacy_driver = Some("agy".to_owned())),
        ("wait_reason", |d| d.wait_reason = Some("route_wait".to_owned())),
        ("next_eligible_at", |d| d.next_eligible_at = Some(1_700_005_000)),
        ("trial_key", |d| d.trial_key = Some("route_trial_agy_3p_v1".to_owned())),
        ("trial_arm", |d| d.trial_arm = Some("treatment".to_owned())),
    ];

    let mut expected_count = 1usize;
    for (label, mutate) in mutations {
        current.decided_at += 10;
        mutate(&mut current);
        let outcome = db.record_route_decision(&current).unwrap();
        assert!(outcome.was_inserted(), "changing {label} must insert a new row");
        expected_count += 1;
        // Re-submitting the same state immediately must dedup.
        current.decided_at += 1;
        let repeat = db.record_route_decision(&current).unwrap();
        assert!(
            !repeat.was_inserted(),
            "repeating unchanged state after {label} must dedup"
        );
    }

    // Returning to the original outcome (A -> ... -> A) must record a new row.
    let back_to_first = sample_routed_input(&exec_id, current.decided_at + 10);
    let reverted = db.record_route_decision(&back_to_first).unwrap();
    assert!(reverted.was_inserted(), "returning to an earlier outcome must insert");
    expected_count += 1;

    let history = db.list_route_decisions_for_execution(&exec_id).unwrap();
    assert_eq!(history.len(), expected_count);
}

#[test]
fn change_only_is_scoped_per_execution() {
    let db = WorkDb::open_in_memory().unwrap();
    let exec_a = seed_execution(&db, "exec-a");
    let exec_b = seed_execution(&db, "exec-b");

    let a = db
        .record_route_decision(&sample_routed_input(&exec_a, 1_700_000_000))
        .unwrap();
    let b = db
        .record_route_decision(&sample_routed_input(&exec_b, 1_700_000_000))
        .unwrap();
    assert!(a.was_inserted());
    assert!(b.was_inserted());
    assert_ne!(a.id(), b.id());
}

#[test]
fn change_only_inserts_new_row_after_launch_outcome_is_recorded() {
    let db = WorkDb::open_in_memory().unwrap();
    let exec_id = seed_execution(&db, "retry-after-fail");

    let first = db
        .record_route_decision(&sample_routed_input(&exec_id, 1_700_000_000))
        .unwrap();
    assert!(first.was_inserted());

    // First launch fails before brief.
    let updated_id = db
        .update_latest_route_decision_launch_outcome(&exec_id, ROUTE_LAUNCH_OUTCOME_FAILED_BEFORE_BRIEF)
        .unwrap();
    assert_eq!(updated_id, Some(first.id()));

    // Retry produces the exact same routing outcome; it must insert a new row so
    // the failed attempt's launch outcome stays intact for health calibration.
    let retry = db
        .record_route_decision(&sample_routed_input(&exec_id, 1_700_000_030))
        .unwrap();
    assert!(retry.was_inserted());
    assert_ne!(retry.id(), first.id());
    assert_eq!(retry.decision().launch_outcome, None);

    let updated_retry_id = db
        .update_latest_route_decision_launch_outcome(&exec_id, ROUTE_LAUNCH_OUTCOME_STARTED)
        .unwrap();
    assert_eq!(updated_retry_id, Some(retry.id()));

    let history = db.list_route_decisions_for_execution(&exec_id).unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(
        history[0].launch_outcome.as_deref(),
        Some(ROUTE_LAUNCH_OUTCOME_FAILED_BEFORE_BRIEF)
    );
    assert_eq!(history[1].launch_outcome.as_deref(), Some(ROUTE_LAUNCH_OUTCOME_STARTED));
}

#[test]
fn update_launch_outcome_by_id_and_by_latest_execution() {
    let db = WorkDb::open_in_memory().unwrap();
    let exec_id = seed_execution(&db, "launch-outcome");

    // No decisions yet -> both update forms report missing cleanly.
    assert!(
        !db.update_route_decision_launch_outcome(999_999, ROUTE_LAUNCH_OUTCOME_STARTED)
            .unwrap()
    );
    assert_eq!(
        db.update_latest_route_decision_launch_outcome(&exec_id, ROUTE_LAUNCH_OUTCOME_STARTED)
            .unwrap(),
        None
    );

    // Record wait then route; updating latest must touch only the routed row.
    let wait = db
        .record_route_decision(&sample_wait_input(&exec_id, 1_700_000_000, 1_700_000_300))
        .unwrap();
    let routed = db
        .record_route_decision(&sample_routed_input(&exec_id, 1_700_000_300))
        .unwrap();
    assert_eq!(
        db.update_latest_route_decision_launch_outcome(&exec_id, ROUTE_LAUNCH_OUTCOME_STARTED)
            .unwrap(),
        Some(routed.id())
    );

    let history = db.list_route_decisions_for_execution(&exec_id).unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].id, wait.id());
    assert_eq!(history[0].launch_outcome, None);
    assert_eq!(history[1].id, routed.id());
    assert_eq!(history[1].launch_outcome.as_deref(), Some(ROUTE_LAUNCH_OUTCOME_STARTED));

    // Direct update by id updates the addressed row.
    assert!(
        db.update_route_decision_launch_outcome(routed.id(), ROUTE_LAUNCH_OUTCOME_FAILED_BEFORE_BRIEF)
            .unwrap()
    );
    assert_eq!(
        db.latest_route_decision_for_execution(&exec_id)
            .unwrap()
            .unwrap()
            .launch_outcome
            .as_deref(),
        Some(ROUTE_LAUNCH_OUTCOME_FAILED_BEFORE_BRIEF)
    );

    // Empty launch outcome is rejected.
    assert!(db.update_route_decision_launch_outcome(routed.id(), "   ").is_err());
    assert!(db.update_latest_route_decision_launch_outcome(&exec_id, "").is_err());
}

#[test]
fn per_execution_query_returns_chronological_history_and_works_read_only() {
    let (dir, db) = crate::test_support::open_db();
    let path = db.path().to_path_buf();
    let exec_1 = seed_execution(&db, "hist-1");
    let exec_2 = seed_execution(&db, "hist-2");

    let d1 = db
        .record_route_decision(&sample_wait_input(&exec_1, 1_700_000_010, 1_700_000_100))
        .unwrap();
    let _other = db
        .record_route_decision(&sample_routed_input(&exec_2, 1_700_000_020))
        .unwrap();
    let d2 = db
        .record_route_decision(&sample_routed_input(&exec_1, 1_700_000_100))
        .unwrap();

    let reader = WorkDb::open_read_only(path).unwrap();
    let history = reader.list_route_decisions_for_execution(&exec_1).unwrap();
    assert_eq!(history.iter().map(|d| d.id).collect::<Vec<_>>(), vec![d1.id(), d2.id()]);
    assert_eq!(
        reader.latest_route_decision_for_execution(&exec_1).unwrap(),
        Some(d2.decision().clone())
    );
    assert!(
        reader
            .list_route_decisions_for_execution("nonexistent")
            .unwrap()
            .is_empty()
    );
    assert_eq!(reader.latest_route_decision_for_execution("nonexistent").unwrap(), None);
    drop(reader);
    drop(db);
    drop(dir);
}

#[test]
fn filtered_list_query_supports_all_filters_time_range_ordering_and_limits() {
    let db = WorkDb::open_in_memory().unwrap();
    let e1 = seed_execution(&db, "f1");
    let e2 = seed_execution(&db, "f2");
    let e3 = seed_execution(&db, "f3");
    let e4 = seed_execution(&db, "f4");

    // Seed four distinct decisions across time, driver, class, band, basis, mode, trial, and launch outcome.
    let r1 = db
        .record_route_decision(
            &RecordRouteDecisionInput::builder()
                .execution_id(&e1)
                .decided_at(1_000)
                .mode(ROUTE_MODE_SHADOW)
                .policy_digest("v1:aaa")
                .work_class("implementation")
                .band("start")
                .tier("standard")
                .chosen_driver("claude")
                .chosen_model("sonnet")
                .chosen_effort("medium")
                .basis("weighted")
                .legacy_driver("codex")
                .snapshot_json(r#"{"n":1}"#)
                .build(),
        )
        .unwrap();
    let r2 = db
        .record_route_decision(
            &RecordRouteDecisionInput::builder()
                .execution_id(&e2)
                .decided_at(2_000)
                .mode(ROUTE_MODE_ENFORCE)
                .policy_digest("v1:aaa")
                .work_class("revision_ci")
                .band("finish")
                .tier("standard")
                .chosen_driver("codex")
                .chosen_model("gpt-6.1-sol")
                .chosen_effort("high")
                .basis("pin")
                .legacy_driver("codex")
                .trial_key("route_trial_agy_3p_v1")
                .trial_arm("control")
                .snapshot_json(r#"{"n":2}"#)
                .build(),
        )
        .unwrap();
    db.update_route_decision_launch_outcome(r2.id(), ROUTE_LAUNCH_OUTCOME_STARTED)
        .unwrap();

    // Same timestamp as r2 (2_000) to verify deterministic id DESC tie-breaker.
    let r3 = db
        .record_route_decision(
            &RecordRouteDecisionInput::builder()
                .execution_id(&e3)
                .decided_at(2_000)
                .mode(ROUTE_MODE_ENFORCE)
                .policy_digest("v1:aaa")
                .work_class("review_post_merge")
                .band("background")
                .tier("standard")
                .chosen_driver("agy-3p")
                .chosen_model("sonnet")
                .basis("trial")
                .trial_key("route_trial_agy_3p_v1")
                .trial_arm("treatment")
                .snapshot_json(r#"{"n":3}"#)
                .build(),
        )
        .unwrap();
    db.update_route_decision_launch_outcome(r3.id(), ROUTE_LAUNCH_OUTCOME_FAILED_BEFORE_BRIEF)
        .unwrap();

    let r4 = db.record_route_decision(&sample_wait_input(&e4, 3_000, 3_600)).unwrap();

    // Default filter returns newest-first with id DESC tie-break at decided_at = 2_000.
    let all = db.list_route_decisions(&RouteDecisionFilter::default()).unwrap();
    assert_eq!(
        all.iter().map(|d| d.id).collect::<Vec<_>>(),
        vec![r4.id(), r3.id(), r2.id(), r1.id()]
    );

    // Individual filters.
    let by_driver = db
        .list_route_decisions(&RouteDecisionFilter::builder().driver("codex").build())
        .unwrap();
    assert_eq!(by_driver.iter().map(|d| d.id).collect::<Vec<_>>(), vec![r2.id()]);

    let by_class = db
        .list_route_decisions(&RouteDecisionFilter::builder().work_class("implementation").build())
        .unwrap();
    assert_eq!(
        by_class.iter().map(|d| d.id).collect::<Vec<_>>(),
        vec![r4.id(), r1.id()]
    );

    let by_band = db
        .list_route_decisions(&RouteDecisionFilter::builder().band("background").build())
        .unwrap();
    assert_eq!(by_band.iter().map(|d| d.id).collect::<Vec<_>>(), vec![r3.id()]);

    let by_basis = db
        .list_route_decisions(&RouteDecisionFilter::builder().basis("wait").build())
        .unwrap();
    assert_eq!(by_basis.iter().map(|d| d.id).collect::<Vec<_>>(), vec![r4.id()]);

    let by_mode = db
        .list_route_decisions(&RouteDecisionFilter::builder().mode(ROUTE_MODE_SHADOW).build())
        .unwrap();
    assert_eq!(by_mode.iter().map(|d| d.id).collect::<Vec<_>>(), vec![r1.id()]);

    let by_trial = db
        .list_route_decisions(
            &RouteDecisionFilter::builder()
                .trial_key("route_trial_agy_3p_v1")
                .build(),
        )
        .unwrap();
    assert_eq!(
        by_trial.iter().map(|d| d.id).collect::<Vec<_>>(),
        vec![r3.id(), r2.id()]
    );

    let by_launch_outcome = db
        .list_route_decisions(
            &RouteDecisionFilter::builder()
                .launch_outcome(ROUTE_LAUNCH_OUTCOME_FAILED_BEFORE_BRIEF)
                .build(),
        )
        .unwrap();
    assert_eq!(
        by_launch_outcome.iter().map(|d| d.id).collect::<Vec<_>>(),
        vec![r3.id()]
    );

    // Inclusive time range.
    let in_range = db
        .list_route_decisions(
            &RouteDecisionFilter::builder()
                .since_epoch_s(1_000)
                .until_epoch_s(2_000)
                .build(),
        )
        .unwrap();
    assert_eq!(
        in_range.iter().map(|d| d.id).collect::<Vec<_>>(),
        vec![r3.id(), r2.id(), r1.id()]
    );

    // Combined filters.
    let combined = db
        .list_route_decisions(
            &RouteDecisionFilter::builder()
                .mode(ROUTE_MODE_ENFORCE)
                .trial_key("route_trial_agy_3p_v1")
                .driver("agy-3p")
                .since_epoch_s(2_000)
                .until_epoch_s(2_000)
                .build(),
        )
        .unwrap();
    assert_eq!(combined.iter().map(|d| d.id).collect::<Vec<_>>(), vec![r3.id()]);

    // Limits.
    let limited = db
        .list_route_decisions(&RouteDecisionFilter::builder().limit(2).build())
        .unwrap();
    assert_eq!(limited.iter().map(|d| d.id).collect::<Vec<_>>(), vec![r4.id(), r3.id()]);
    let zero = db
        .list_route_decisions(&RouteDecisionFilter::builder().limit(0).build())
        .unwrap();
    assert!(zero.is_empty());
    assert!(
        db.list_route_decisions(
            &RouteDecisionFilter::builder()
                .limit(MAX_ROUTE_DECISION_LIST_LIMIT + 1)
                .build()
        )
        .is_err()
    );
}

#[test]
fn clear_expired_snapshots_clears_older_than_30_days_and_keeps_summary_columns() {
    let db = WorkDb::open_in_memory().unwrap();
    let exec_old = seed_execution(&db, "old");
    let exec_boundary = seed_execution(&db, "boundary");
    let exec_recent = seed_execution(&db, "recent");

    const NOW: i64 = 1_800_000_000;
    let cutoff = NOW - ROUTE_DECISION_SNAPSHOT_RETENTION_SECS;

    let old_input = RecordRouteDecisionInput::builder()
        .execution_id(&exec_old)
        .decided_at(cutoff - 1)
        .mode(ROUTE_MODE_ENFORCE)
        .policy_digest("v1:old")
        .work_class("revision_review")
        .band("finish")
        .tier("standard")
        .chosen_driver("claude")
        .chosen_model("sonnet")
        .chosen_effort("medium")
        .basis("trial")
        .legacy_driver("codex")
        .wait_reason("none")
        .next_eligible_at(cutoff + 60)
        .trial_key("route_trial_agy_3p_v1")
        .trial_arm("control")
        .snapshot_json(r#"{"inputs":"expired"}"#)
        .build();
    let old = db.record_route_decision(&old_input).unwrap();
    db.update_route_decision_launch_outcome(old.id(), ROUTE_LAUNCH_OUTCOME_STARTED)
        .unwrap();

    let boundary = db
        .record_route_decision(&sample_routed_input(&exec_boundary, cutoff))
        .unwrap();
    let recent = db
        .record_route_decision(&sample_routed_input(&exec_recent, NOW - 86_400))
        .unwrap();

    assert_eq!(db.clear_expired_route_decision_snapshots(NOW).unwrap(), 1);
    // Second pass at the same timestamp is a no-op.
    assert_eq!(db.clear_expired_route_decision_snapshots(NOW).unwrap(), 0);

    let old_after = db
        .latest_route_decision_for_execution(&exec_old)
        .unwrap()
        .expect("old decision summary must remain");
    assert_eq!(old_after.snapshot_json, None);
    assert_eq!(old_after.id, old.id());
    assert_eq!(old_after.execution_id, exec_old);
    assert_eq!(old_after.decided_at, cutoff - 1);
    assert_eq!(old_after.mode, ROUTE_MODE_ENFORCE);
    assert_eq!(old_after.policy_digest, "v1:old");
    assert_eq!(old_after.work_class, "revision_review");
    assert_eq!(old_after.band, "finish");
    assert_eq!(old_after.tier, "standard");
    assert_eq!(old_after.chosen_driver.as_deref(), Some("claude"));
    assert_eq!(old_after.chosen_model.as_deref(), Some("sonnet"));
    assert_eq!(old_after.chosen_effort.as_deref(), Some("medium"));
    assert_eq!(old_after.basis, "trial");
    assert_eq!(old_after.legacy_driver.as_deref(), Some("codex"));
    assert_eq!(old_after.wait_reason.as_deref(), Some("none"));
    assert_eq!(old_after.next_eligible_at, Some(cutoff + 60));
    assert_eq!(old_after.launch_outcome.as_deref(), Some(ROUTE_LAUNCH_OUTCOME_STARTED));
    assert_eq!(old_after.trial_key.as_deref(), Some("route_trial_agy_3p_v1"));
    assert_eq!(old_after.trial_arm.as_deref(), Some("control"));

    let boundary_after = db.latest_route_decision_for_execution(&exec_boundary).unwrap().unwrap();
    assert_eq!(boundary_after.snapshot_json, boundary.decision().snapshot_json);

    let recent_after = db.latest_route_decision_for_execution(&exec_recent).unwrap().unwrap();
    assert_eq!(recent_after.snapshot_json, recent.decision().snapshot_json);
}

#[test]
fn validation_rejects_invalid_json_and_empty_required_fields() {
    let db = WorkDb::open_in_memory().unwrap();
    let exec_id = seed_execution(&db, "validation");

    let mut bad_json = sample_routed_input(&exec_id, 1_700_000_000);
    bad_json.snapshot_json = "{not valid json".to_owned();
    assert!(db.record_route_decision(&bad_json).is_err());

    let mut empty_mode = sample_routed_input(&exec_id, 1_700_000_000);
    empty_mode.mode = "   ".to_owned();
    assert!(db.record_route_decision(&empty_mode).is_err());

    let mut empty_basis = sample_routed_input(&exec_id, 1_700_000_000);
    empty_basis.basis = String::new();
    assert!(db.record_route_decision(&empty_basis).is_err());

    assert!(db.list_route_decisions_for_execution(&exec_id).unwrap().is_empty());
}

#[test]
fn deleting_execution_cascades_to_route_decisions() {
    let db = WorkDb::open_in_memory().unwrap();
    let exec_deleted = seed_execution(&db, "cascade-del");
    let exec_kept = seed_execution(&db, "cascade-keep");

    db.record_route_decision(&sample_routed_input(&exec_deleted, 1_700_000_000))
        .unwrap();
    db.record_route_decision(&sample_routed_input(&exec_kept, 1_700_000_000))
        .unwrap();

    db.connect()
        .unwrap()
        .execute("DELETE FROM work_executions WHERE id = ?1", [&exec_deleted])
        .unwrap();

    assert!(db.list_route_decisions_for_execution(&exec_deleted).unwrap().is_empty());
    assert_eq!(db.list_route_decisions_for_execution(&exec_kept).unwrap().len(), 1);
}
