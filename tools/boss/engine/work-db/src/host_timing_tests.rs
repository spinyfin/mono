use boss_host_suspension::{
    BracketConfig, BracketDiscontinuity, BracketOutcome, ClockPairKind, ClockUnits, HostClockSample, HostIdentity,
    LOCAL_HOST_ID, evaluate_bracket,
};

use super::*;

const BASE_WALL_MS: i64 = 1_796_400_000_000;

fn sample(boot_id: &str, wall_unix_ms: i64, continuous_ns: u64, awake_ns: u64) -> HostClockSample {
    HostClockSample::builder()
        .identity(HostIdentity::new(LOCAL_HOST_ID, boot_id))
        .clock_pair(ClockPairKind::Synthetic)
        .units(ClockUnits::Nanoseconds)
        .wall_unix_ms(wall_unix_ms)
        .continuous_ns(continuous_ns)
        .awake_ns(awake_ns)
        .read_uncertainty_ns(1_000)
        .build()
}

fn window(start: i64, end: i64) -> HostTimingWindowQuery {
    HostTimingWindowQuery::builder()
        .host_id(LOCAL_HOST_ID)
        .start_wall_unix_ms(start)
        .end_wall_unix_ms(end)
        .build()
}

fn open_session(db: &WorkDb, sample: HostClockSample) -> BeginEngineHostSessionOutcome {
    db.begin_engine_host_session(OpenEngineHostSession::builder().sample(sample).build())
        .unwrap()
}

#[test]
fn migrate_is_idempotent() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE metadata (key TEXT PRIMARY KEY, value TEXT NOT NULL)")
        .unwrap();
    migrate(&conn).unwrap();
    conn.execute(
        "INSERT INTO engine_host_sessions (
             id, host_id, boot_id, clock_pair, started_at_wall_unix_ms,
             last_observed_wall_unix_ms, last_observed_continuous_ns,
             last_observed_awake_ns, last_observed_read_uncertainty_ns, exit_kind
         ) VALUES ('s1', 'local', 'boot', 'synthetic', 1, 1, 0, 0, 0, 'live')",
        [],
    )
    .unwrap();
    migrate(&conn).unwrap();
    let rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM engine_host_sessions", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 1);
}

#[test]
fn fresh_db_stamps_coverage_start_and_has_empty_ledger() {
    let db = WorkDb::open_in_memory().unwrap();
    let since = db
        .host_timing_since()
        .unwrap()
        .expect("fresh DB must stamp host_timing_since");
    assert!(since > 0);
    assert!(db.latest_engine_host_session(LOCAL_HOST_ID).unwrap().is_none());
    assert!(db.list_host_clock_samples(window(0, i64::MAX)).unwrap().is_empty());
    assert!(
        db.list_host_suspension_brackets(window(0, i64::MAX))
            .unwrap()
            .is_empty()
    );
    assert!(
        db.list_engine_availability_intervals(window(0, i64::MAX))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn first_session_persists_startup_sample_without_availability_gap() {
    let db = WorkDb::open_in_memory().unwrap();
    let started = open_session(&db, sample("boot-1", BASE_WALL_MS, 10_000, 8_000));
    assert!(started.recovered.is_none());
    assert_eq!(started.session.exit_kind, EngineHostSessionExitKind::Live);
    assert_eq!(started.session.boot_id, "boot-1");
    let samples = db.list_host_clock_samples(window(BASE_WALL_MS, BASE_WALL_MS)).unwrap();
    assert_eq!(samples.len(), 1);
    assert_eq!(samples[0].trigger, HostClockSampleTrigger::Startup);
    assert_eq!(samples[0].sample.continuous_ns, 10_000);
    assert!(
        db.list_engine_availability_intervals(window(0, i64::MAX))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn orderly_shutdown_then_restart_records_confirmed_unavailability() {
    let db = WorkDb::open_in_memory().unwrap();
    let first_sample = sample("boot-1", BASE_WALL_MS, 1_000, 1_000);
    let first = open_session(&db, first_sample.clone());
    let shutdown_sample = sample("boot-1", BASE_WALL_MS + 15_000, 16_000_000_000, 16_000_000_000);
    let shutdown_outcome = evaluate_bracket(&first_sample, &shutdown_sample, &BracketConfig::default());
    let shutdown = db
        .record_orderly_engine_shutdown(
            RecordOrderlyEngineShutdown::builder()
                .session_id(first.session.id.clone())
                .sample(shutdown_sample.clone())
                .start_sample_id(first.startup_sample_id.clone())
                .outcome(shutdown_outcome)
                .build(),
        )
        .unwrap();
    assert_eq!(shutdown.exit_kind, EngineHostSessionExitKind::OrderlyShutdown);
    assert_eq!(shutdown.shutdown_wall_unix_ms, Some(BASE_WALL_MS + 15_000));
    assert_eq!(
        db.record_orderly_engine_shutdown(
            RecordOrderlyEngineShutdown::builder()
                .session_id(first.session.id.clone())
                .sample(shutdown_sample)
                .build(),
        )
        .unwrap()
        .id,
        shutdown.id,
        "orderly shutdown is idempotent"
    );

    let restart_wall = BASE_WALL_MS + 45_000;
    let second = open_session(&db, sample("boot-1", restart_wall, 46_000_000_000, 31_000_000_000));
    let recovered = second.recovered.expect("orderly restart must recover a gap");
    assert_eq!(recovered.previous_exit_kind, EngineHostSessionExitKind::OrderlyShutdown);
    assert_eq!(recovered.availability.kind, EngineAvailabilityKind::OrderlyUnavailable);
    assert!(recovered.availability.confirmed);
    assert_eq!(recovered.availability.lower_bound_wall_unix_ms, BASE_WALL_MS + 15_000);
    assert_eq!(recovered.availability.upper_bound_wall_unix_ms, restart_wall);
    let bracket = recovered.recovery_bracket.expect("same-boot recovery bracket");
    assert_eq!(bracket.outcome, StoredHostTimingBracketOutcome::Measured);
    let measured = bracket.measured.expect("measured recovery");
    assert_eq!(measured.suspended_ms(), 15_000);
}

#[test]
fn crash_restart_uses_last_observed_bounds_and_does_not_claim_the_wall_gap() {
    let db = WorkDb::open_in_memory().unwrap();
    let first = open_session(&db, sample("boot-1", BASE_WALL_MS, 1_000, 1_000));
    db.persist_host_timing_step(
        PersistHostTimingStep::builder()
            .session_id(first.session.id.clone())
            .sample(sample("boot-1", BASE_WALL_MS + 5_000, 6_000_000_000, 6_000_000_000))
            .trigger(HostClockSampleTrigger::Periodic)
            .start_sample_id(first.startup_sample_id.clone())
            .build(),
    )
    .unwrap();

    let restart_wall = BASE_WALL_MS + 3_600_000;
    let second = open_session(&db, sample("boot-1", restart_wall, 1_806_000_000_000, 6_000_000_000));
    let recovered = second.recovered.expect("crash restart must recover a gap");
    assert_eq!(recovered.previous_exit_kind, EngineHostSessionExitKind::UncertainExit);
    assert_eq!(recovered.availability.kind, EngineAvailabilityKind::UncertainExit);
    assert!(!recovered.availability.confirmed);
    assert_eq!(recovered.availability.lower_bound_wall_unix_ms, BASE_WALL_MS + 5_000);
    assert_eq!(recovered.availability.upper_bound_wall_unix_ms, restart_wall);
    let wall_gap_ms = restart_wall - (BASE_WALL_MS + 5_000);
    assert_eq!(wall_gap_ms, 3_595_000);
    let bracket = recovered.recovery_bracket.expect("same-boot recovery bracket");
    let measured = bracket.measured.expect("measured recovery");
    assert_eq!(
        measured.suspended_ms(),
        1_800_000,
        "crash recovery stores observed sleep, not the wall gap as engine downtime"
    );
    assert_ne!(measured.suspended_ms(), wall_gap_ms as u64);
}

#[test]
fn reboot_recovery_stores_discontinuity_without_fabricating_sleep() {
    let db = WorkDb::open_in_memory().unwrap();
    let _first = open_session(&db, sample("boot-1", BASE_WALL_MS, 9_000, 8_000));
    let second = open_session(&db, sample("boot-2", BASE_WALL_MS + 30_000, 100, 100));
    let recovered = second.recovered.expect("reboot must recover a gap");
    assert_eq!(recovered.previous_exit_kind, EngineHostSessionExitKind::UncertainExit);
    let bracket = recovered.recovery_bracket.expect("discontinuity row");
    assert_eq!(bracket.outcome, StoredHostTimingBracketOutcome::Discontinuity);
    assert!(bracket.measured.is_none());
    assert!(
        matches!(bracket.discontinuity, Some(BracketDiscontinuity::BootChanged { .. })),
        "reboot must not be stored as a sleep quantity"
    );
}

#[test]
fn persist_step_stores_measured_bracket_and_epoch_discontinuity() {
    let db = WorkDb::open_in_memory().unwrap();
    let first = open_session(&db, sample("boot-1", BASE_WALL_MS, 0, 0));
    let prev = sample("boot-1", BASE_WALL_MS, 0, 0);
    let mut curr = sample("boot-1", BASE_WALL_MS + 5_000, 5_000_000_000, 5_000_000_000);
    curr.wall_unix_ms = BASE_WALL_MS - 120_000;
    let outcome = evaluate_bracket(&prev, &curr, &BracketConfig::default());
    assert!(matches!(outcome, BracketOutcome::Measured(_)));
    db.persist_host_timing_step(
        PersistHostTimingStep::builder()
            .session_id(first.session.id.clone())
            .sample(curr)
            .trigger(HostClockSampleTrigger::Periodic)
            .start_sample_id(first.startup_sample_id.clone())
            .outcome(outcome)
            .build(),
    )
    .unwrap();
    let brackets = db
        .list_host_suspension_brackets(window(BASE_WALL_MS - 120_000, BASE_WALL_MS))
        .unwrap();
    assert_eq!(brackets.len(), 1);
    let measured = brackets[0].measured.as_ref().unwrap();
    assert!(measured.has_epoch_discontinuity());
    assert_eq!(measured.suspended_ms(), 0);
}

#[test]
fn window_query_is_bounded_and_ordered() {
    let db = WorkDb::open_in_memory().unwrap();
    let first = open_session(&db, sample("boot-1", BASE_WALL_MS, 0, 0));
    for i in 1..=5 {
        db.persist_host_timing_step(
            PersistHostTimingStep::builder()
                .session_id(first.session.id.clone())
                .sample(sample(
                    "boot-1",
                    BASE_WALL_MS + i * 1_000,
                    i as u64 * 1_000_000_000,
                    i as u64 * 1_000_000_000,
                ))
                .trigger(HostClockSampleTrigger::Periodic)
                .build(),
        )
        .unwrap();
    }
    let limited = db
        .list_host_clock_samples(
            HostTimingWindowQuery::builder()
                .host_id(LOCAL_HOST_ID)
                .start_wall_unix_ms(BASE_WALL_MS)
                .end_wall_unix_ms(BASE_WALL_MS + 10_000)
                .limit(3)
                .build(),
        )
        .unwrap();
    assert_eq!(limited.len(), 3);
    let walls: Vec<i64> = limited.iter().map(|s| s.sample.wall_unix_ms).collect();
    assert_eq!(walls, vec![BASE_WALL_MS, BASE_WALL_MS + 1_000, BASE_WALL_MS + 2_000]);

    let over_cap = db
        .list_host_clock_samples(
            HostTimingWindowQuery::builder()
                .host_id(LOCAL_HOST_ID)
                .start_wall_unix_ms(0)
                .end_wall_unix_ms(i64::MAX)
                .limit(HOST_TIMING_WINDOW_QUERY_MAX + 50)
                .build(),
        )
        .unwrap();
    assert_eq!(over_cap.len(), 6);
}

#[test]
fn live_execution_ids_for_host_skips_terminal_rows() {
    let db = WorkDb::open_in_memory().unwrap();
    let product = crate::test_support::create_test_product(&db);
    let task = crate::test_support::create_test_chore_manual(&db, product.id, "timing");
    let live = crate::test_support::create_ready_chore_execution(&db, &task.id);
    db.start_execution_run(&live.id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
        .unwrap();
    let queued = crate::test_support::create_ready_chore_execution(&db, &task.id);
    db.mark_execution_orphaned(&queued.id, "historical").unwrap();
    let ids = db.live_execution_ids_for_host(LOCAL_HOST_ID).unwrap();
    assert_eq!(ids, vec![live.id.clone()]);
    let session = open_session(&db, sample("boot-1", BASE_WALL_MS, 1_000, 1_000));
    let missing = db
        .live_execution_ids_missing_start_samples(LOCAL_HOST_ID, &session.session.id)
        .unwrap();
    assert_eq!(missing, vec![live.id.clone()]);

    db.persist_host_timing_step(
        PersistHostTimingStep::builder()
            .session_id(session.session.id.clone())
            .sample(sample("boot-1", BASE_WALL_MS, 1_000, 1_000))
            .trigger(HostClockSampleTrigger::ExecutionStart)
            .execution_id(live.id.clone())
            .build(),
    )
    .unwrap();
    assert!(
        db.live_execution_ids_missing_start_samples(LOCAL_HOST_ID, &session.session.id)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn crash_then_later_crash_keeps_one_interval_per_previous_session() {
    let db = WorkDb::open_in_memory().unwrap();
    let first = open_session(&db, sample("boot-1", BASE_WALL_MS, 1_000, 1_000));
    let second = open_session(
        &db,
        sample("boot-1", BASE_WALL_MS + 10_000, 11_000_000_000, 11_000_000_000),
    );
    assert_eq!(second.recovered.as_ref().unwrap().previous_session_id, first.session.id);
    let third = open_session(
        &db,
        sample("boot-1", BASE_WALL_MS + 20_000, 21_000_000_000, 21_000_000_000),
    );
    assert_eq!(third.recovered.as_ref().unwrap().previous_session_id, second.session.id);
    let intervals = db.list_engine_availability_intervals(window(0, i64::MAX)).unwrap();
    assert_eq!(intervals.len(), 2);
    assert_eq!(
        intervals
            .iter()
            .filter(|interval| interval.previous_session_id.as_deref() == Some(&first.session.id))
            .count(),
        1,
        "a later crash recovery must not duplicate the first session's availability interval"
    );
}

#[test]
fn unique_live_session_is_enforced_per_host() {
    let db = WorkDb::open_in_memory().unwrap();
    open_session(&db, sample("boot-1", BASE_WALL_MS, 0, 0));
    let conn = db.connect().unwrap();
    let err = conn
        .execute(
            "INSERT INTO engine_host_sessions (
                 id, host_id, boot_id, clock_pair, started_at_wall_unix_ms,
                 last_observed_wall_unix_ms, last_observed_continuous_ns,
                 last_observed_awake_ns, last_observed_read_uncertainty_ns, exit_kind
             ) VALUES ('dup', 'local', 'boot-1', 'synthetic', 2, 2, 0, 0, 0, 'live')",
            [],
        )
        .unwrap_err();
    assert!(err.to_string().contains("UNIQUE") || err.to_string().contains("unique"));
}

#[test]
fn measured_bracket_never_stores_sleep_edges() {
    let db = WorkDb::open_in_memory().unwrap();
    let start = sample("boot-1", BASE_WALL_MS, 10_000_000_000, 10_000_000_000);
    let end = sample("boot-1", BASE_WALL_MS + 60_000, 70_000_000_000, 20_000_000_000);
    let session = open_session(&db, start.clone());
    let outcome = evaluate_bracket(&start, &end, &BracketConfig::default());
    assert!(matches!(outcome, BracketOutcome::Measured(_)));
    db.persist_host_timing_step(
        PersistHostTimingStep::builder()
            .session_id(session.session.id.clone())
            .sample(end)
            .trigger(HostClockSampleTrigger::Periodic)
            .start_sample_id(session.startup_sample_id)
            .outcome(outcome)
            .build(),
    )
    .unwrap();

    let brackets = db
        .list_host_suspension_brackets(window(BASE_WALL_MS, BASE_WALL_MS + 60_000))
        .unwrap();
    assert_eq!(brackets.len(), 1);
    assert_eq!(brackets[0].measured.as_ref().unwrap().suspended_ms(), 50_000);

    let conn = db.connect().unwrap();
    let mut stmt = conn.prepare("PRAGMA table_info(host_suspension_brackets)").unwrap();
    let columns: Vec<String> = stmt
        .query_map([], |row| row.get(1))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert!(
        !columns.iter().any(|col| col.contains("sleep")),
        "host_suspension_brackets must never store sleep_start/sleep_end columns; got {columns:?}"
    );
}

#[test]
fn three_session_crash_with_backward_wall_step_recovers_latest_by_sequence() {
    let db = WorkDb::open_in_memory().unwrap();
    let first = open_session(&db, sample("boot-1", BASE_WALL_MS, 10_000_000_000, 10_000_000_000));
    assert_eq!(first.session.session_seq, 1);

    // Wall clock steps backwards by 2 minutes; second session starts and then crashes while live.
    let second = open_session(
        &db,
        sample("boot-1", BASE_WALL_MS - 120_000, 20_000_000_000, 20_000_000_000),
    );
    assert_eq!(second.session.session_seq, 2);
    assert_eq!(second.recovered.as_ref().unwrap().previous_session_id, first.session.id);

    // Third session starts with wall clock still earlier than session 1.
    let third = open_session(
        &db,
        sample("boot-1", BASE_WALL_MS - 60_000, 30_000_000_000, 30_000_000_000),
    );
    assert_eq!(third.session.session_seq, 3);
    let recovered = third
        .recovered
        .expect("third session must recover crashed second session");
    assert_eq!(recovered.previous_session_id, second.session.id);
    assert_eq!(recovered.previous_exit_kind, EngineHostSessionExitKind::UncertainExit);
    assert_eq!(recovered.availability.lower_bound_wall_unix_ms, BASE_WALL_MS - 120_000);
    assert_eq!(recovered.availability.upper_bound_wall_unix_ms, BASE_WALL_MS - 60_000);
    assert_eq!(
        db.latest_engine_host_session(LOCAL_HOST_ID).unwrap().unwrap().id,
        third.session.id
    );
}

#[test]
fn three_session_orderly_restart_with_backward_wall_step_recovers_each_gap() {
    let db = WorkDb::open_in_memory().unwrap();
    let s1_start = sample("boot-1", BASE_WALL_MS, 10_000_000_000, 10_000_000_000);
    let first = open_session(&db, s1_start);
    db.record_orderly_engine_shutdown(
        RecordOrderlyEngineShutdown::builder()
            .session_id(first.session.id.clone())
            .sample(sample("boot-1", BASE_WALL_MS + 10_000, 20_000_000_000, 20_000_000_000))
            .build(),
    )
    .unwrap();

    // Wall clock steps backwards; session 2 starts and shuts down orderly.
    let second = open_session(
        &db,
        sample("boot-1", BASE_WALL_MS - 120_000, 30_000_000_000, 30_000_000_000),
    );
    assert_eq!(second.recovered.as_ref().unwrap().previous_session_id, first.session.id);
    db.record_orderly_engine_shutdown(
        RecordOrderlyEngineShutdown::builder()
            .session_id(second.session.id.clone())
            .sample(sample("boot-1", BASE_WALL_MS - 110_000, 40_000_000_000, 40_000_000_000))
            .build(),
    )
    .unwrap();

    // Session 3 starts with wall clock still earlier than session 1; must recover
    // session 2's gap rather than colliding with session 1's availability row.
    let third = open_session(
        &db,
        sample("boot-1", BASE_WALL_MS - 100_000, 50_000_000_000, 50_000_000_000),
    );
    let recovered = third.recovered.expect("third session must recover session 2 gap");
    assert_eq!(recovered.previous_session_id, second.session.id);
    assert_eq!(recovered.availability.kind, EngineAvailabilityKind::OrderlyUnavailable);
    assert!(recovered.availability.confirmed);
    assert_eq!(recovered.availability.lower_bound_wall_unix_ms, BASE_WALL_MS - 110_000);
    assert_eq!(recovered.availability.upper_bound_wall_unix_ms, BASE_WALL_MS - 100_000);

    let intervals = db.list_engine_availability_intervals(window(0, i64::MAX)).unwrap();
    assert_eq!(intervals.len(), 2);
}

#[test]
fn window_queries_return_reversed_brackets_and_availability_intervals() {
    let db = WorkDb::open_in_memory().unwrap();
    let s1_sample = sample("boot-1", 1_000, 10_000_000_000, 10_000_000_000);
    let first = open_session(&db, s1_sample.clone());

    // Backward wall step: bracket raw bounds are [1000, 880].
    let stepped = sample("boot-1", 880, 15_000_000_000, 15_000_000_000);
    let outcome = evaluate_bracket(&s1_sample, &stepped, &BracketConfig::default());
    db.persist_host_timing_step(
        PersistHostTimingStep::builder()
            .session_id(first.session.id.clone())
            .sample(stepped)
            .trigger(HostClockSampleTrigger::Periodic)
            .start_sample_id(first.startup_sample_id)
            .outcome(outcome)
            .build(),
    )
    .unwrap();

    // Query strictly inside the reversed bracket [1000, 880] -> [900, 950].
    let brackets = db.list_host_suspension_brackets(window(900, 950)).unwrap();
    assert_eq!(brackets.len(), 1);
    assert_eq!(brackets[0].start_wall_unix_ms, 1_000);
    assert_eq!(brackets[0].end_wall_unix_ms, 880);

    // Crash and restart with another backward wall step: availability bounds [880, 700].
    let _second = open_session(&db, sample("boot-1", 700, 20_000_000_000, 20_000_000_000));
    let intervals = db.list_engine_availability_intervals(window(750, 800)).unwrap();
    assert_eq!(intervals.len(), 1);
    assert_eq!(intervals[0].lower_bound_wall_unix_ms, 880);
    assert_eq!(intervals[0].upper_bound_wall_unix_ms, 700);
}

#[test]
fn persist_step_rejects_closed_sessions_and_keeps_last_observed_monotonic() {
    let db = WorkDb::open_in_memory().unwrap();
    let first = open_session(&db, sample("boot-1", BASE_WALL_MS, 10_000_000_000, 10_000_000_000));

    // Advance last_observed to continuous_ns = 20s.
    db.persist_host_timing_step(
        PersistHostTimingStep::builder()
            .session_id(first.session.id.clone())
            .sample(sample("boot-1", BASE_WALL_MS + 10_000, 20_000_000_000, 20_000_000_000))
            .trigger(HostClockSampleTrigger::Periodic)
            .build(),
    )
    .unwrap();

    // Out-of-order older continuous_ns on the same boot must not regress last_observed.
    db.persist_host_timing_step(
        PersistHostTimingStep::builder()
            .session_id(first.session.id.clone())
            .sample(sample("boot-1", BASE_WALL_MS + 5_000, 15_000_000_000, 15_000_000_000))
            .trigger(HostClockSampleTrigger::Periodic)
            .build(),
    )
    .unwrap();
    let live = db.latest_engine_host_session(LOCAL_HOST_ID).unwrap().unwrap();
    assert_eq!(live.last_observed_continuous_ns, 20_000_000_000);

    // Close as orderly_shutdown; further writes to the session must be rejected.
    db.record_orderly_engine_shutdown(
        RecordOrderlyEngineShutdown::builder()
            .session_id(first.session.id.clone())
            .sample(sample("boot-1", BASE_WALL_MS + 15_000, 25_000_000_000, 25_000_000_000))
            .build(),
    )
    .unwrap();
    let before_count = db.list_host_clock_samples(window(0, i64::MAX)).unwrap().len();
    let err = db
        .persist_host_timing_step(
            PersistHostTimingStep::builder()
                .session_id(first.session.id.clone())
                .sample(sample("boot-1", BASE_WALL_MS + 20_000, 30_000_000_000, 30_000_000_000))
                .trigger(HostClockSampleTrigger::Periodic)
                .build(),
        )
        .unwrap_err();
    assert!(err.to_string().contains("not live"));
    assert_eq!(
        db.list_host_clock_samples(window(0, i64::MAX)).unwrap().len(),
        before_count,
        "rejected write must not leave a sample row in a closed session"
    );

    // Also verify uncertain_exit rejects writes.
    let second = open_session(
        &db,
        sample("boot-1", BASE_WALL_MS + 30_000, 40_000_000_000, 40_000_000_000),
    );
    db.record_uncertain_engine_shutdown(&second.session.id).unwrap();
    let err = db
        .persist_host_timing_step(
            PersistHostTimingStep::builder()
                .session_id(second.session.id.clone())
                .sample(sample("boot-1", BASE_WALL_MS + 35_000, 45_000_000_000, 45_000_000_000))
                .trigger(HostClockSampleTrigger::Periodic)
                .build(),
        )
        .unwrap_err();
    assert!(err.to_string().contains("not live"));
}

#[test]
fn clock_pair_and_units_round_trip_via_from_str() {
    for pair in [
        ClockPairKind::MacosRawPair,
        ClockPairKind::LinuxBoottimePair,
        ClockPairKind::Synthetic,
    ] {
        assert_eq!(pair.as_str().parse::<ClockPairKind>().unwrap(), pair);
        assert_eq!(ClockPairKind::from_str_opt(pair.as_str()), Some(pair));
    }
    assert!("bogus".parse::<ClockPairKind>().is_err());
    assert_eq!(
        ClockUnits::Nanoseconds.as_str().parse::<ClockUnits>().unwrap(),
        ClockUnits::Nanoseconds
    );
    assert!("ms".parse::<ClockUnits>().is_err());
}
