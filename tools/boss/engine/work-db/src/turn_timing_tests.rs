use boss_host_suspension::{BracketConfig, ClockPairKind, ClockUnits, HostClockSample, HostIdentity, evaluate_bracket};
use boss_protocol::{ActiveSleepOverlap, ActiveTimingUnknownReason};

use super::*;
use crate::{
    HostClockSampleTrigger, OpenEngineHostSession, PersistHostTimingStep,
    test_support::{create_ready_chore_execution, create_test_chore_manual, create_test_product, open_db},
};

const BASE_MS: i64 = 1_800_000_000_000;

fn sample(host: &str, boot: &str, offset_ms: i64, awake_ms: u64, read_uncertainty_ns: u64) -> HostClockSample {
    HostClockSample::builder()
        .identity(HostIdentity::new(host, boot))
        .clock_pair(ClockPairKind::Synthetic)
        .units(ClockUnits::Nanoseconds)
        .wall_unix_ms(BASE_MS + offset_ms)
        .continuous_ns(offset_ms as u64 * 1_000_000)
        .awake_ns(awake_ms * 1_000_000)
        .read_uncertainty_ns(read_uncertainty_ns)
        .build()
}

fn setup_execution_and_run(db: &WorkDb, active_ms: Option<i64>) -> (String, String) {
    let product = create_test_product(db);
    let task = create_test_chore_manual(db, product.id, "turn timing test");
    let exec = create_ready_chore_execution(db, &task.id);
    let (_exec, run) = db
        .start_execution_run(&exec.id, "worker", "repo-1", "lease-1", "ws-1", "/tmp/ws-1")
        .unwrap();
    if let Some(ms) = active_ms {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_runs SET agent_active_ms = ?2 WHERE id = ?1",
            params![run.id, ms],
        )
        .unwrap();
    }
    (exec.id, run.id)
}

fn persist_bracket(
    db: &WorkDb,
    host: &str,
    boot: &str,
    wall_offsets_ms: (i64, i64),
    awake_offsets_ms: (u64, u64),
    read_uncertainty_ns: u64,
) {
    let first = sample(host, boot, wall_offsets_ms.0, awake_offsets_ms.0, read_uncertainty_ns);
    let second = sample(host, boot, wall_offsets_ms.1, awake_offsets_ms.1, read_uncertainty_ns);
    let open = db
        .begin_engine_host_session(OpenEngineHostSession::builder().sample(first.clone()).build())
        .unwrap();
    db.persist_host_timing_step(
        PersistHostTimingStep::builder()
            .session_id(&open.session.id)
            .sample(second.clone())
            .trigger(HostClockSampleTrigger::Periodic)
            .start_sample_id(&open.startup_sample_id)
            .outcome(evaluate_bracket(&first, &second, &BracketConfig::default()))
            .build(),
    )
    .unwrap();
}

#[test]
fn sync_upserts_without_duplicating_turn_identities_and_full_replacement_clears_stale_rows() {
    let (_dir, db) = open_db();
    let (exec_id, run_id) = setup_execution_and_run(&db, Some(2_000));

    let open_turn = RunTurnTimingRecord::builder()
        .turn_id("claude:u1")
        .provider(TurnTimingProvider::Claude)
        .status(TurnTimingStatus::Open)
        .duration_source(TurnDurationSource::None)
        .start_wall_unix_ms(BASE_MS + 1_000)
        .build();
    assert!(db.sync_run_turn_timings(&exec_id, &[open_turn], false, false).unwrap());
    let rows = db.run_turn_timings(&run_id).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, TurnTimingStatus::Open);

    // Same turn identity closes with native duration and genuine bounds: replaces in place.
    let closed_turn = RunTurnTimingRecord::builder()
        .turn_id("claude:u1")
        .provider(TurnTimingProvider::Claude)
        .status(TurnTimingStatus::ClosedMeasured)
        .duration_ms(2_000)
        .duration_source(TurnDurationSource::Native)
        .start_wall_unix_ms(BASE_MS + 1_000)
        .end_wall_unix_ms(BASE_MS + 3_000)
        .build();
    for _ in 0..2 {
        assert!(
            db.sync_run_turn_timings(&exec_id, std::slice::from_ref(&closed_turn), false, false)
                .unwrap()
        );
    }
    let rows = db.run_turn_timings(&run_id).unwrap();
    assert_eq!(rows.len(), 1, "replays must not duplicate turn identity");
    assert_eq!(rows[0].status, TurnTimingStatus::ClosedMeasured);
    assert_eq!(rows[0].duration_ms, Some(2_000));
    assert_eq!(rows[0].start_wall_unix_ms, Some(BASE_MS + 1_000));
    assert_eq!(rows[0].end_wall_unix_ms, Some(BASE_MS + 3_000));

    // Subagent turn with same local turn_id in a different transcript_scope stays distinct.
    let subagent_turn = RunTurnTimingRecord::builder()
        .transcript_scope("subagent:agent-1.jsonl")
        .turn_id("claude:u1")
        .provider(TurnTimingProvider::Claude)
        .is_nested(true)
        .status(TurnTimingStatus::ClosedMeasured)
        .duration_ms(500)
        .duration_source(TurnDurationSource::Native)
        .start_wall_unix_ms(BASE_MS + 1_500)
        .end_wall_unix_ms(BASE_MS + 2_000)
        .build();
    db.sync_run_turn_timings(&exec_id, &[closed_turn.clone(), subagent_turn], false, false)
        .unwrap();
    assert_eq!(db.run_turn_timings(&run_id).unwrap().len(), 2);

    // Full replacement removes obsolete turns after transcript truncation/reset.
    db.sync_run_turn_timings(&exec_id, &[closed_turn], false, true).unwrap();
    let rows = db.run_turn_timings(&run_id).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].transcript_scope, "");
}

#[test]
fn projection_handles_awake_jitter_confirmed_sleep_partial_brackets_absent_bounds_and_discontinuities() {
    let (_dir, db) = open_db();
    // Awake bracket [0, 20_000] with realistic macOS 2.5us read jitter -> still proven clean.
    // Sleep bracket [20_000, 120_000] with 60_000ms suspended, 40_000ms awake.
    let s0 = sample("local", "boot-1", 0, 0, 2_500);
    let s1 = sample("local", "boot-1", 20_000, 20_000, 2_500);
    let s2 = sample("local", "boot-1", 120_000, 60_000, 2_500);
    let open = db
        .begin_engine_host_session(OpenEngineHostSession::builder().sample(s0.clone()).build())
        .unwrap();
    let id1 = db
        .persist_host_timing_step(
            PersistHostTimingStep::builder()
                .session_id(&open.session.id)
                .sample(s1.clone())
                .trigger(HostClockSampleTrigger::Periodic)
                .start_sample_id(&open.startup_sample_id)
                .outcome(evaluate_bracket(&s0, &s1, &BracketConfig::default()))
                .build(),
        )
        .unwrap()
        .sample_id;
    let id2 = db
        .persist_host_timing_step(
            PersistHostTimingStep::builder()
                .session_id(&open.session.id)
                .sample(s2.clone())
                .trigger(HostClockSampleTrigger::Periodic)
                .start_sample_id(&id1)
                .outcome(evaluate_bracket(&s1, &s2, &BracketConfig::default()))
                .build(),
        )
        .unwrap()
        .sample_id;
    // Reboot discontinuity [120_000, 140_000].
    let s3 = sample("local", "boot-2", 140_000, 10_000, 0);
    db.persist_host_timing_step(
        PersistHostTimingStep::builder()
            .session_id(&open.session.id)
            .sample(s3.clone())
            .trigger(HostClockSampleTrigger::Periodic)
            .start_sample_id(&id2)
            .outcome(evaluate_bracket(&s2, &s3, &BracketConfig::default()))
            .build(),
    )
    .unwrap();

    let (e_clean, r_clean) = setup_execution_and_run(&db, Some(5_000));
    db.sync_run_turn_timings(
        &e_clean,
        &[RunTurnTimingRecord::builder()
            .turn_id("claude:clean")
            .provider(TurnTimingProvider::Claude)
            .status(TurnTimingStatus::ClosedMeasured)
            .duration_ms(5_000)
            .duration_source(TurnDurationSource::Native)
            .start_wall_unix_ms(BASE_MS + 2_000)
            .end_wall_unix_ms(BASE_MS + 7_000)
            .build()],
        false,
        true,
    )
    .unwrap();

    // Confirmed overlap: [20_000, 110_000] has L_out = 10_000 < S_min = 60_000 => min overlap = 50_000 > 0.
    let (e_confirmed, r_confirmed) = setup_execution_and_run(&db, Some(90_000));
    db.sync_run_turn_timings(
        &e_confirmed,
        &[RunTurnTimingRecord::builder()
            .turn_id("codex:confirmed")
            .provider(TurnTimingProvider::Codex)
            .status(TurnTimingStatus::ClosedMeasured)
            .duration_ms(90_000)
            .duration_source(TurnDurationSource::Native)
            .start_wall_unix_ms(BASE_MS + 20_000)
            .end_wall_unix_ms(BASE_MS + 110_000)
            .build()],
        false,
        true,
    )
    .unwrap();

    // Partial sleep bracket ambiguity: [20_000, 50_000] inside [20_000, 120_000] (L_out = 70_000 >= S_min = 60_000).
    let (e_partial, r_partial) = setup_execution_and_run(&db, Some(30_000));
    db.sync_run_turn_timings(
        &e_partial,
        &[RunTurnTimingRecord::builder()
            .turn_id("codex:partial")
            .provider(TurnTimingProvider::Codex)
            .status(TurnTimingStatus::ClosedMeasured)
            .duration_ms(30_000)
            .duration_source(TurnDurationSource::Native)
            .start_wall_unix_ms(BASE_MS + 20_000)
            .end_wall_unix_ms(BASE_MS + 50_000)
            .build()],
        false,
        true,
    )
    .unwrap();

    // Absent start bound: end timestamp + duration only, never invented.
    let (e_absent, r_absent) = setup_execution_and_run(&db, Some(4_000));
    db.sync_run_turn_timings(
        &e_absent,
        &[RunTurnTimingRecord::builder()
            .turn_id("claude:absent")
            .provider(TurnTimingProvider::Claude)
            .status(TurnTimingStatus::ClosedMeasured)
            .duration_ms(4_000)
            .duration_source(TurnDurationSource::Native)
            .end_wall_unix_ms(BASE_MS + 10_000)
            .build()],
        false,
        true,
    )
    .unwrap();

    // Discontinuity: overlaps reboot bracket [120_000, 140_000].
    let (e_disc, r_disc) = setup_execution_and_run(&db, Some(10_000));
    db.sync_run_turn_timings(
        &e_disc,
        &[RunTurnTimingRecord::builder()
            .turn_id("claude:disc")
            .provider(TurnTimingProvider::Claude)
            .status(TurnTimingStatus::ClosedMeasured)
            .duration_ms(10_000)
            .duration_source(TurnDurationSource::Native)
            .start_wall_unix_ms(BASE_MS + 125_000)
            .end_wall_unix_ms(BASE_MS + 135_000)
            .build()],
        false,
        true,
    )
    .unwrap();

    // Remote host does not inherit local sleep or local awake brackets.
    let (e_remote, r_remote) = setup_execution_and_run(&db, Some(5_000));
    db.sync_run_turn_timings(
        &e_remote,
        &[RunTurnTimingRecord::builder()
            .turn_id("claude:remote")
            .provider(TurnTimingProvider::Claude)
            .status(TurnTimingStatus::ClosedMeasured)
            .duration_ms(5_000)
            .duration_source(TurnDurationSource::Native)
            .start_wall_unix_ms(BASE_MS + 2_000)
            .end_wall_unix_ms(BASE_MS + 7_000)
            .build()],
        false,
        true,
    )
    .unwrap();

    let conn = db.connect().unwrap();
    let since = Some(BASE_MS / 1000);
    let projected = project_run_active_timings(
        &conn,
        &[
            RunActiveTimingTarget {
                run_id: &r_clean,
                host_id: "local",
                recorded_agent_active_ms: Some(5_000),
            },
            RunActiveTimingTarget {
                run_id: &r_confirmed,
                host_id: "local",
                recorded_agent_active_ms: Some(90_000),
            },
            RunActiveTimingTarget {
                run_id: &r_partial,
                host_id: "local",
                recorded_agent_active_ms: Some(30_000),
            },
            RunActiveTimingTarget {
                run_id: &r_absent,
                host_id: "local",
                recorded_agent_active_ms: Some(4_000),
            },
            RunActiveTimingTarget {
                run_id: &r_disc,
                host_id: "local",
                recorded_agent_active_ms: Some(10_000),
            },
            RunActiveTimingTarget {
                run_id: &r_remote,
                host_id: "remote-host",
                recorded_agent_active_ms: Some(5_000),
            },
        ],
        since,
    )
    .unwrap();

    let clean = &projected[&r_clean];
    assert!(clean.complete);
    assert_eq!(clean.sleep_overlap, ActiveSleepOverlap::Clean);
    assert_eq!(clean.turns_sleep_clean, 1);
    assert!(clean.unknown_reasons.is_empty());

    let confirmed = &projected[&r_confirmed];
    assert!(confirmed.complete);
    assert_eq!(confirmed.sleep_overlap, ActiveSleepOverlap::Confirmed);
    assert_eq!(confirmed.turns_sleep_overlap_confirmed, 1);
    assert!(confirmed.turn_suspended_min_ms.unwrap() >= 49_999);

    let partial = &projected[&r_partial];
    assert!(partial.complete);
    assert_eq!(partial.sleep_overlap, ActiveSleepOverlap::Unknown);
    assert_eq!(partial.turns_partial_sleep_bracket, 1);
    assert_eq!(
        partial.unknown_reasons,
        vec![ActiveTimingUnknownReason::PartialSleepBracket]
    );

    let absent = &projected[&r_absent];
    assert!(absent.complete);
    assert_eq!(absent.sleep_overlap, ActiveSleepOverlap::Unknown);
    assert_eq!(absent.turns_absent_bounds, 1);
    assert_eq!(absent.unknown_reasons, vec![ActiveTimingUnknownReason::AbsentBounds]);
    assert!(absent.turn_suspended_min_ms.is_none());

    let disc = &projected[&r_disc];
    assert!(disc.complete);
    assert_eq!(disc.sleep_overlap, ActiveSleepOverlap::Unknown);
    assert_eq!(disc.unknown_reasons, vec![ActiveTimingUnknownReason::Discontinuity]);

    let remote = &projected[&r_remote];
    assert!(remote.complete);
    assert_eq!(remote.sleep_overlap, ActiveSleepOverlap::Unknown);
    assert_eq!(remote.unknown_reasons, vec![ActiveTimingUnknownReason::Uncovered]);
}

#[test]
fn projection_rejects_before_coverage_subagents_incomplete_and_sum_mismatch_as_not_clean() {
    let (_dir, db) = open_db();
    persist_bracket(&db, "local", "boot-1", (0, 20_000), (0, 20_000), 0);

    let (e_old, r_old) = setup_execution_and_run(&db, Some(5_000));
    db.sync_run_turn_timings(
        &e_old,
        &[RunTurnTimingRecord::builder()
            .turn_id("claude:old")
            .provider(TurnTimingProvider::Claude)
            .status(TurnTimingStatus::ClosedMeasured)
            .duration_ms(5_000)
            .duration_source(TurnDurationSource::Native)
            .start_wall_unix_ms(BASE_MS + 2_000)
            .end_wall_unix_ms(BASE_MS + 7_000)
            .build()],
        false,
        true,
    )
    .unwrap();

    let (e_sub, r_sub) = setup_execution_and_run(&db, Some(5_000));
    db.sync_run_turn_timings(
        &e_sub,
        &[RunTurnTimingRecord::builder()
            .turn_id("claude:parent")
            .provider(TurnTimingProvider::Claude)
            .status(TurnTimingStatus::ClosedMeasured)
            .duration_ms(5_000)
            .duration_source(TurnDurationSource::Native)
            .start_wall_unix_ms(BASE_MS + 2_000)
            .end_wall_unix_ms(BASE_MS + 7_000)
            .build()],
        true,
        true,
    )
    .unwrap();

    let (e_mismatch, r_mismatch) = setup_execution_and_run(&db, Some(9_999));
    db.sync_run_turn_timings(
        &e_mismatch,
        &[RunTurnTimingRecord::builder()
            .turn_id("claude:mismatch")
            .provider(TurnTimingProvider::Claude)
            .status(TurnTimingStatus::ClosedMeasured)
            .duration_ms(5_000)
            .duration_source(TurnDurationSource::Native)
            .start_wall_unix_ms(BASE_MS + 2_000)
            .end_wall_unix_ms(BASE_MS + 7_000)
            .build()],
        false,
        true,
    )
    .unwrap();

    let conn = db.connect().unwrap();
    // Coverage starts AFTER the turn started -> BeforeCoverage.
    let projected_old = project_run_active_timings(
        &conn,
        &[RunActiveTimingTarget {
            run_id: &r_old,
            host_id: "local",
            recorded_agent_active_ms: Some(5_000),
        }],
        Some(BASE_MS / 1000 + 10),
    )
    .unwrap();
    assert_eq!(projected_old[&r_old].sleep_overlap, ActiveSleepOverlap::Unknown);
    assert_eq!(
        projected_old[&r_old].unknown_reasons,
        vec![ActiveTimingUnknownReason::BeforeCoverage]
    );

    let projected = project_run_active_timings(
        &conn,
        &[
            RunActiveTimingTarget {
                run_id: &r_sub,
                host_id: "local",
                recorded_agent_active_ms: Some(5_000),
            },
            RunActiveTimingTarget {
                run_id: &r_mismatch,
                host_id: "local",
                recorded_agent_active_ms: Some(9_999),
            },
        ],
        Some(BASE_MS / 1000),
    )
    .unwrap();

    let sub = &projected[&r_sub];
    assert!(!sub.complete, "unreadable subagents make active time incomplete");
    assert!(sub.subagents_incomplete);
    assert_eq!(sub.sleep_overlap, ActiveSleepOverlap::Unknown);

    let mismatch = &projected[&r_mismatch];
    assert!(!mismatch.complete);
    assert_eq!(mismatch.sleep_overlap, ActiveSleepOverlap::Unknown);
    assert_eq!(mismatch.unknown_reasons, vec![ActiveTimingUnknownReason::SumMismatch]);
}
