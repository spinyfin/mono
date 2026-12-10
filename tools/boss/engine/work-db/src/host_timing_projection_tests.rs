use super::*;

const BASE: i64 = 1_800_000_000_000;

fn sample(at: i64, awake: u64) -> HostClockSample {
    HostClockSample::builder()
        .identity(HostIdentity::new("local", "boot"))
        .clock_pair(ClockPairKind::Synthetic)
        .units(ClockUnits::Nanoseconds)
        .wall_unix_ms(BASE + at)
        .continuous_ns(at as u64 * 1_000_000)
        .awake_ns(awake * 1_000_000)
        .read_uncertainty_ns(0)
        .build()
}

fn open(db: &WorkDb, sample: HostClockSample) -> BeginEngineHostSessionOutcome {
    db.begin_engine_host_session(OpenEngineHostSession::builder().sample(sample).build())
        .unwrap()
}

fn persist(db: &WorkDb, session: &str, id: &str, prev: &HostClockSample, next: &HostClockSample) -> String {
    db.persist_host_timing_step(
        PersistHostTimingStep::builder()
            .session_id(session)
            .sample(next.clone())
            .trigger(HostClockSampleTrigger::Periodic)
            .start_sample_id(id)
            .outcome(evaluate_bracket(prev, next, &BracketConfig::default()))
            .build(),
    )
    .unwrap()
    .sample_id
}

fn read(db: &WorkDb, host: &str, start: i64, end: i64, since: Option<i64>) -> ExecutionDurationTiming {
    project_execution_timing(&db.connect().unwrap(), host, BASE + start, BASE + end, since).unwrap()
}

fn ledger() -> WorkDb {
    let db = WorkDb::open_in_memory().unwrap();
    let first = sample(0, 0);
    let session = open(&db, first.clone());
    persist(
        &db,
        &session.session.id,
        &session.startup_sample_id,
        &first,
        &sample(100_000, 40_000),
    );
    db
}

#[test]
fn persisted_whole_bracket_and_partial_brackets_keep_quantity_bounds() {
    let db = ledger();
    let full = read(&db, "local", 0, 100_000, Some(BASE / 1000));
    assert_eq!(full.wall_excl_sleep.point_ms, Some(40_000));
    assert_eq!(full.covered_ms, 100_000);
    assert_eq!(full.uncovered_ms, 0);
    let partial = read(&db, "local", 20_000, 80_000, Some(BASE / 1000));
    assert_eq!(partial.wall_excl_sleep.quality, TimingQuality::Partial);
    assert_eq!(partial.wall_excl_sleep.point_ms, None);
    assert_eq!(partial.wall_excl_sleep.lower_bound_ms, Some(0));
    assert_eq!(partial.wall_excl_sleep.upper_bound_ms, Some(40_000));
}

#[test]
fn absent_host_historical_and_uncovered_evidence_never_claim_zero_sleep() {
    let db = ledger();
    let remote = read(&db, "remote", 0, 100_000, Some(BASE / 1000));
    assert_eq!(remote.wall_excl_sleep.quality, TimingQuality::Missing);
    assert_eq!(remote.wall_excl_sleep.point_ms, None);
    assert_eq!(remote.wall_excl_sleep.lower_bound_ms, Some(0));
    assert_eq!(remote.wall_excl_sleep.upper_bound_ms, Some(100_000));
    for since in [None, Some(BASE / 1000 + 1)] {
        let historical = read(&db, "local", 0, 100_000, since);
        assert_eq!(historical.wall_excl_sleep.quality, TimingQuality::BeforeCoverage);
        assert_eq!(historical.wall_excl_sleep.point_ms, None);
        assert_eq!(historical.coverage_start_epoch_s, since);
    }
    let gap = read(&db, "local", 0, 120_000, Some(BASE / 1000));
    assert_eq!(gap.wall_excl_sleep.quality, TimingQuality::Partial);
    assert_eq!(gap.uncovered_ms, 20_000);
    assert_eq!(gap.wall_excl_sleep.lower_bound_ms, Some(40_000));
    assert_eq!(gap.wall_excl_sleep.upper_bound_ms, Some(60_000));
}

fn restarted(orderly: bool) -> WorkDb {
    let db = WorkDb::open_in_memory().unwrap();
    let first = sample(0, 0);
    let session = open(&db, first.clone());
    let shutdown = sample(20_000, 20_000);
    if orderly {
        db.record_orderly_engine_shutdown(
            RecordOrderlyEngineShutdown::builder()
                .session_id(&session.session.id)
                .sample(shutdown.clone())
                .start_sample_id(&session.startup_sample_id)
                .outcome(evaluate_bracket(&first, &shutdown, &BracketConfig::default()))
                .build(),
        )
        .unwrap();
    } else {
        persist(&db, &session.session.id, &session.startup_sample_id, &first, &shutdown);
    }
    let restart = sample(80_000, 40_000);
    let next = open(&db, restart.clone());
    persist(
        &db,
        &next.session.id,
        &next.startup_sample_id,
        &restart,
        &sample(100_000, 60_000),
    );
    db
}

#[test]
fn orderly_restart_subtracts_sleep_downtime_union_once() {
    let db = restarted(true);
    let result = read(&db, "local", 0, 100_000, Some(BASE / 1000));
    assert_eq!(result.wall_excl_sleep.point_ms, Some(60_000));
    assert_eq!(result.engine_unavailable_min_ms, Some(60_000));
    assert_eq!(result.engine_unavailable_max_ms, Some(60_000));
    assert_eq!(result.wall_excl_sleep_and_engine_down.point_ms, Some(40_000));
    // The query is entirely inside known downtime, even though the sleep
    // placement within the recovery bracket is ambiguous.
    let inside = read(&db, "local", 30_000, 70_000, Some(BASE / 1000));
    assert_eq!(inside.wall_excl_sleep.point_ms, None);
    assert_eq!(inside.wall_excl_sleep_and_engine_down.lower_bound_ms, Some(0));
    assert_eq!(inside.wall_excl_sleep_and_engine_down.upper_bound_ms, Some(0));
    assert_eq!(inside.wall_excl_sleep_and_engine_down.point_ms, Some(0));
}

#[test]
fn crash_has_sleep_correction_but_only_engine_down_bounds() {
    let db = restarted(false);
    let result = read(&db, "local", 0, 100_000, Some(BASE / 1000));
    assert_eq!(result.wall_excl_sleep.point_ms, Some(60_000));
    assert_eq!(result.engine_unavailable_min_ms, Some(0));
    assert_eq!(result.engine_unavailable_max_ms, Some(60_000));
    assert_eq!(
        result.wall_excl_sleep_and_engine_down.quality,
        TimingQuality::UncertainExit
    );
    assert_eq!(result.wall_excl_sleep_and_engine_down.point_ms, None);
    assert_eq!(result.wall_excl_sleep_and_engine_down.lower_bound_ms, Some(40_000));
    assert_eq!(result.wall_excl_sleep_and_engine_down.upper_bound_ms, Some(60_000));
}

#[test]
fn persisted_reboot_and_wall_jumps_withhold_epoch_corrections() {
    for change in ["reboot", "forward", "backward", "reset"] {
        let db = WorkDb::open_in_memory().unwrap();
        let first = sample(50_000, 50_000);
        let session = open(&db, first.clone());
        let mut next = sample(100_000, 80_000);
        match change {
            "reboot" => next.identity.boot_id = "next-boot".into(),
            "forward" => next.wall_unix_ms += 10_000,
            "backward" => next.wall_unix_ms = BASE + 10_000,
            "reset" => next.continuous_ns = 1,
            _ => unreachable!(),
        }
        persist(&db, &session.session.id, &session.startup_sample_id, &first, &next);
        let result = read(&db, "local", 0, 120_000, Some(BASE / 1000));
        for correction in [&result.wall_excl_sleep, &result.wall_excl_sleep_and_engine_down] {
            assert_eq!(correction.quality, TimingQuality::Discontinuity, "{change}");
            assert_eq!(correction.point_ms, None);
            assert_eq!(correction.lower_bound_ms, None);
            assert_eq!(correction.upper_bound_ms, None);
        }
    }
}

#[test]
fn measured_zero_and_subresolution_bounds_remain_measured() {
    let db = WorkDb::open_in_memory().unwrap();
    let first = sample(0, 0);
    let session = open(&db, first.clone());
    persist(
        &db,
        &session.session.id,
        &session.startup_sample_id,
        &first,
        &sample(100_000, 0),
    );
    let full = read(&db, "local", 0, 100_000, Some(BASE / 1000));
    assert_eq!(full.wall_excl_sleep.point_ms, Some(0));
    let short = read(&db, "local", 500, 100_000, Some(BASE / 1000));
    assert_eq!(short.wall_excl_sleep.point_ms, Some(0));
}

#[test]
fn read_uncertainty_controls_admission_and_awake_partial_brackets_are_exact() {
    for (uncertainty_ns, expected) in [(0, Some(40_000)), (500_000_000, Some(40_000)), (4_000_000_000, None)] {
        let db = WorkDb::open_in_memory().unwrap();
        let first = sample(0, 0);
        let session = open(&db, first.clone());
        let mut last = sample(100_000, 40_000);
        last.read_uncertainty_ns = uncertainty_ns;
        persist(&db, &session.session.id, &session.startup_sample_id, &first, &last);
        let result = read(&db, "local", 0, 100_000, Some(BASE / 1000));
        assert_eq!(result.wall_excl_sleep.point_ms, expected);
    }
    let db = WorkDb::open_in_memory().unwrap();
    let first = sample(0, 0);
    let session = open(&db, first.clone());
    persist(
        &db,
        &session.session.id,
        &session.startup_sample_id,
        &first,
        &sample(100_000, 100_000),
    );
    let awake = read(&db, "local", 25_000, 75_000, Some(BASE / 1000));
    assert_eq!(awake.wall_excl_sleep.point_ms, Some(50_000));
}

#[test]
fn missing_persisted_bracket_leaves_a_gap_even_with_samples_on_both_sides() {
    let db = WorkDb::open_in_memory().unwrap();
    let first = sample(0, 0);
    let session = open(&db, first.clone());
    let later = sample(50_000, 50_000);
    let id = db
        .persist_host_timing_step(
            PersistHostTimingStep::builder()
                .session_id(&session.session.id)
                .sample(later.clone())
                .trigger(HostClockSampleTrigger::Periodic)
                .build(),
        )
        .unwrap()
        .sample_id;
    persist(&db, &session.session.id, &id, &later, &sample(100_000, 100_000));
    let result = read(&db, "local", 0, 100_000, Some(BASE / 1000));
    assert_eq!(result.wall_excl_sleep.quality, TimingQuality::Partial);
    assert_eq!(result.covered_ms, 50_000);
    assert_eq!(result.uncovered_ms, 50_000);
    assert_eq!(result.wall_excl_sleep.lower_bound_ms, Some(50_000));
    assert_eq!(result.wall_excl_sleep.upper_bound_ms, Some(100_000));
    assert_eq!(result.wall_excl_sleep.point_ms, None);
}

#[test]
fn overlapping_availability_intervals_are_unioned_and_capped_reads_are_explicit() {
    let db = restarted(true);
    let conn = db.connect().unwrap();
    conn.execute(
        "INSERT INTO engine_availability_intervals
        (id,host_id,kind,lower_bound_wall_unix_ms,upper_bound_wall_unix_ms,confirmed)
        VALUES ('additional','local','orderly_unavailable',?1,?2,1)",
        params![BASE + 10_000, BASE + 40_000],
    )
    .unwrap();
    drop(conn);
    let result = read(&db, "local", 0, 100_000, Some(BASE / 1000));
    assert_eq!(result.engine_unavailable_min_ms, Some(70_000));
    assert_eq!(result.engine_unavailable_max_ms, Some(70_000));
    assert_eq!(result.wall_excl_sleep_and_engine_down.point_ms, Some(30_000));
    db.connect()
        .unwrap()
        .execute(
            "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM n WHERE x < ?1)
        INSERT INTO engine_availability_intervals
        (id,host_id,kind,lower_bound_wall_unix_ms,upper_bound_wall_unix_ms,confirmed)
        SELECT 'extra-' || x,'local','orderly_unavailable',?2,?3,1 FROM n",
            params![HOST_TIMING_WINDOW_QUERY_MAX, BASE + 20_000, BASE + 80_000],
        )
        .unwrap();
    let capped = read(&db, "local", 0, 100_000, Some(BASE / 1000));
    assert_eq!(capped.wall_excl_sleep.point_ms, Some(60_000));
    assert_eq!(
        capped.wall_excl_sleep_and_engine_down.quality,
        TimingQuality::QueryLimit
    );
    assert_eq!(capped.wall_excl_sleep_and_engine_down.point_ms, None);
    assert_eq!(capped.wall_excl_sleep_and_engine_down.lower_bound_ms, None);
    assert_eq!(capped.wall_excl_sleep_and_engine_down.upper_bound_ms, None);
}

#[test]
fn equal_wall_samples_do_not_make_adjacent_brackets_overlap() {
    let db = WorkDb::open_in_memory().unwrap();
    let first = sample(0, 0);
    let session = open(&db, first.clone());
    let middle = sample(50_000, 50_000);
    let id = persist(&db, &session.session.id, &session.startup_sample_id, &first, &middle);
    let id = persist(&db, &session.session.id, &id, &middle, &middle);
    persist(&db, &session.session.id, &id, &middle, &sample(100_000, 100_000));
    let result = read(&db, "local", 0, 100_000, Some(BASE / 1000));
    assert_eq!(result.wall_excl_sleep.point_ms, Some(100_000));
}

#[test]
fn reboot_recovery_keeps_wall_duration_but_cannot_correct_across_boots() {
    let db = WorkDb::open_in_memory().unwrap();
    open(&db, sample(0, 0));
    let mut reboot = sample(50_000, 0);
    reboot.identity.boot_id = "reboot".into();
    reboot.continuous_ns = 0;
    open(&db, reboot);
    let result = read(&db, "local", 0, 50_000, Some(BASE / 1000));
    assert_eq!(result.wall_excl_sleep.quality, TimingQuality::Discontinuity);
    assert_eq!(result.wall_excl_sleep_and_engine_down.point_ms, None);
}

#[test]
fn engine_unavailable_max_does_not_double_count_uncovered_gaps_inside_downtime() {
    let db = WorkDb::open_in_memory().unwrap();
    let s0 = sample(0, 0);
    let session = open(&db, s0.clone());
    // Cover [0, 20_000] awake, leave [20_000, 70_000] uncovered by brackets,
    // and cover [70_000, 100_000] awake.
    let s20 = sample(20_000, 20_000);
    persist(&db, &session.session.id, &session.startup_sample_id, &s0, &s20);
    let s70 = sample(70_000, 70_000);
    let id70 = db
        .persist_host_timing_step(
            PersistHostTimingStep::builder()
                .session_id(&session.session.id)
                .sample(s70.clone())
                .trigger(HostClockSampleTrigger::Periodic)
                .build(),
        )
        .unwrap()
        .sample_id;
    persist(&db, &session.session.id, &id70, &s70, &sample(100_000, 100_000));

    // Possible downtime covers [20_000, 60_000] (40_000 ms), which lies inside
    // the 50_000 ms uncovered bracket gap. Only the 10_000 ms uncovered gap
    // outside possible downtime ([60_000, 70_000]) may be added to the upper bound.
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO engine_availability_intervals
            (id,host_id,kind,lower_bound_wall_unix_ms,upper_bound_wall_unix_ms,confirmed)
            VALUES ('uncertain-gap','local','uncertain_exit',?1,?2,0)",
            params![BASE + 20_000, BASE + 60_000],
        )
        .unwrap();

    let result = read(&db, "local", 0, 100_000, Some(BASE / 1000));
    assert_eq!(result.uncovered_ms, 50_000);
    assert_eq!(result.engine_unavailable_min_ms, Some(0));
    assert_eq!(result.engine_unavailable_max_ms, Some(50_000));
}

#[test]
fn batched_projection_matches_single_projection_and_includes_wide_discontinuity_brackets() {
    let db = WorkDb::open_in_memory().unwrap();
    let s0 = sample(0, 0);
    let session = open(&db, s0.clone());
    let s50 = sample(50_000, 30_000);
    let id50 = persist(&db, &session.session.id, &session.startup_sample_id, &s0, &s50);
    let s100 = sample(100_000, 80_000);
    persist(&db, &session.session.id, &id50, &s50, &s100);

    // Insert a wide discontinuity bracket starting well before the first
    // execution [50_000, 100_000] and overlapping only into [50_000, 60_000],
    // leaving [70_000, 100_000] unaffected.
    let disc_json = serde_json::to_string(&BracketDiscontinuity::BootChanged {
        prev_boot_id: "boot-0".into(),
        curr_boot_id: "boot".into(),
    })
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO host_suspension_brackets
            (id,session_id,host_id,start_wall_unix_ms,end_wall_unix_ms,outcome,units,epoch_discontinuity,discontinuity_kind)
            VALUES ('wide-disc',?1,'local',?2,?3,'discontinuity','ns',0,?4)",
            params![session.session.id, BASE - 500_000, BASE + 60_000, disc_json],
        )
        .unwrap();

    let conn = db.connect().unwrap();
    let windows = [
        ExecutionTimingWindow {
            host_id: "local",
            start_wall_unix_ms: BASE + 50_000,
            end_wall_unix_ms: BASE + 100_000,
        },
        ExecutionTimingWindow {
            host_id: "local",
            start_wall_unix_ms: BASE + 70_000,
            end_wall_unix_ms: BASE + 100_000,
        },
        ExecutionTimingWindow {
            host_id: "remote",
            start_wall_unix_ms: BASE,
            end_wall_unix_ms: BASE + 50_000,
        },
    ];
    let batched = project_execution_timings(&conn, &windows, Some(BASE / 1000)).unwrap();
    assert_eq!(batched.len(), 3);
    for (window, got) in windows.iter().zip(&batched) {
        let single = project_execution_timing(
            &conn,
            window.host_id,
            window.start_wall_unix_ms,
            window.end_wall_unix_ms,
            Some(BASE / 1000),
        )
        .unwrap();
        assert_eq!(got, &single);
    }
    assert_eq!(batched[0].wall_excl_sleep.quality, TimingQuality::Discontinuity);
    assert_eq!(batched[1].wall_excl_sleep.quality, TimingQuality::Measured);
    assert_eq!(batched[2].wall_excl_sleep.quality, TimingQuality::Missing);
}
