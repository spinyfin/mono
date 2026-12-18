use std::path::Path;

use boss_host_suspension::{BracketConfig, ClockPairKind, HostClockSample, HostIdentity, evaluate_bracket};
use boss_protocol::{ActiveSleepOverlap, ActiveTimingUnknownReason, ExecutionStatus, LOCAL_HOST_ID};
use boss_usage_report::{UsageRowsQuery, build_usage_rows_report, duration};
use rusqlite::params;
use serde_json::json;

use boss_engine_runtime::run_cost::{RunCostCapture, SubagentSource};
use boss_run_cost_capture::active_time;
use boss_work_db::test_support::{create_product, create_ready_chore_execution, create_test_chore, open_db};
use boss_work_db::{
    FinishExecutionRunInput, HostClockSampleTrigger, OpenEngineHostSession, PersistHostTimingStep, TurnDurationSource,
    TurnTimingProvider, TurnTimingStatus, WorkDb,
};

fn parse_rfc3339_ms(raw: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(raw)
        .expect("rfc3339")
        .timestamp_millis()
}

fn setup_completed_run(db: &WorkDb, driver: &str, model: &str, started_s: i64, finished_s: i64) -> (String, String) {
    let product = create_product(db);
    let task = create_test_chore(db, &product, "turn timing fixture");
    let execution = create_ready_chore_execution(db, &task.id);
    db.record_execution_launch_config(&execution.id, driver, model, None)
        .unwrap();
    let (_exec, run) = db
        .start_execution_run(&execution.id, "worker", "repo-1", "lease-1", "ws-1", "/tmp/ws-1")
        .unwrap();
    db.finish_execution_run(
        FinishExecutionRunInput::builder()
            .execution_id(&execution.id)
            .run_id(&run.id)
            .execution_status(ExecutionStatus::Completed)
            .run_status("completed")
            .build(),
    )
    .unwrap();
    let conn = rusqlite::Connection::open(db.path()).unwrap();
    conn.execute(
        "UPDATE work_executions SET started_at = ?2, finished_at = ?3, host_id = ?4 WHERE id = ?1",
        params![
            execution.id,
            started_s.to_string(),
            finished_s.to_string(),
            LOCAL_HOST_ID
        ],
    )
    .unwrap();
    conn.execute(
        "UPDATE work_runs SET created_at = ?2 WHERE id = ?1",
        params![run.id, started_s.to_string()],
    )
    .unwrap();
    (execution.id, run.id)
}

fn set_host_timing_since(db: &WorkDb, epoch_s: i64) {
    let conn = rusqlite::Connection::open(db.path()).unwrap();
    conn.execute(
        "INSERT INTO metadata (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![boss_work_db::HOST_TIMING_SINCE_METADATA_KEY, epoch_s.to_string()],
    )
    .unwrap();
}

struct HostTimingTape<'a> {
    db: &'a WorkDb,
    session_id: String,
    prev_sample_id: String,
    prev_sample: HostClockSample,
}

impl<'a> HostTimingTape<'a> {
    fn start(db: &'a WorkDb, start_ms: i64, read_uncertainty_ns: u64) -> Self {
        let first = HostClockSample::builder()
            .identity(HostIdentity::new(LOCAL_HOST_ID, "boot-1"))
            .clock_pair(ClockPairKind::MacosRawPair)
            .wall_unix_ms(start_ms)
            .continuous_ns(10_000_000_000)
            .awake_ns(10_000_000_000)
            .read_uncertainty_ns(read_uncertainty_ns)
            .build();
        let open = db
            .begin_engine_host_session(OpenEngineHostSession::builder().sample(first.clone()).build())
            .unwrap();
        Self {
            db,
            session_id: open.session.id,
            prev_sample_id: open.startup_sample_id,
            prev_sample: first,
        }
    }

    fn advance(&mut self, end_ms: i64, suspended_ms: u64, read_uncertainty_ns: u64) {
        let delta_ms = u64::try_from(end_ms - self.prev_sample.wall_unix_ms).expect("non-negative bracket");
        let continuous_ns = self.prev_sample.continuous_ns + delta_ms * 1_000_000;
        let awake_ns = self.prev_sample.awake_ns + delta_ms.saturating_sub(suspended_ms) * 1_000_000;
        let curr = HostClockSample::builder()
            .identity(HostIdentity::new(LOCAL_HOST_ID, "boot-1"))
            .clock_pair(ClockPairKind::MacosRawPair)
            .wall_unix_ms(end_ms)
            .continuous_ns(continuous_ns)
            .awake_ns(awake_ns)
            .read_uncertainty_ns(read_uncertainty_ns)
            .build();
        let outcome = evaluate_bracket(&self.prev_sample, &curr, &BracketConfig::default());
        let step = self
            .db
            .persist_host_timing_step(
                PersistHostTimingStep::builder()
                    .session_id(&self.session_id)
                    .sample(curr.clone())
                    .trigger(HostClockSampleTrigger::Periodic)
                    .start_sample_id(&self.prev_sample_id)
                    .outcome(outcome)
                    .build(),
            )
            .unwrap();
        self.prev_sample_id = step.sample_id;
        self.prev_sample = curr;
    }
}

fn build_report(db: &WorkDb, since_s: i64, until_s: i64) -> boss_protocol::TokenUsageRowsReport {
    let records = db.usage_records_for_window(since_s, until_s).unwrap();
    let query = UsageRowsQuery::builder()
        .since_epoch_s(since_s)
        .until_epoch_s(until_s)
        .generated_at_epoch_s(until_s + 10)
        .capture_start_epoch_s(0)
        .retention_max_age_secs(14 * 86_400)
        .build();
    build_usage_rows_report(&query, &records, None)
}

#[tokio::test]
async fn real_claude_and_codex_fixtures_capture_genuine_bounds_and_replay_idempotently() {
    let (dir, db) = open_db();
    let cases = [
        (
            "claude_tui",
            "claude",
            "claude-sonnet-4-5",
            include_str!("testdata/claude_2_1_336_tui.jsonl"),
            TurnTimingProvider::Claude,
            TurnDurationSource::Native,
            77_i64,
            parse_rfc3339_ms("2026-12-04T17:33:10.713Z"),
            parse_rfc3339_ms("2026-12-04T17:33:10.780Z"),
        ),
        (
            "claude_print",
            "claude",
            "claude-sonnet-4-5",
            include_str!("testdata/claude_2_1_336_timing.jsonl"),
            TurnTimingProvider::Claude,
            TurnDurationSource::BoundaryFallback,
            33_i64,
            parse_rfc3339_ms("2026-12-04T17:23:26.630Z"),
            parse_rfc3339_ms("2026-12-04T17:23:26.663Z"),
        ),
        (
            "claude_aborted",
            "claude",
            "claude-sonnet-4-5",
            include_str!("testdata/claude_2_1_336_aborted.jsonl"),
            TurnTimingProvider::Claude,
            TurnDurationSource::BoundaryFallback,
            1757_i64,
            parse_rfc3339_ms("2026-12-04T17:36:02.393Z"),
            parse_rfc3339_ms("2026-12-04T17:36:04.150Z"),
        ),
        (
            "claude_failed",
            "claude",
            "claude-sonnet-4-5",
            include_str!("testdata/claude_synthetic_failed.jsonl"),
            TurnTimingProvider::Claude,
            TurnDurationSource::BoundaryFallback,
            4020_i64,
            parse_rfc3339_ms("2026-12-05T14:10:01.100Z"),
            parse_rfc3339_ms("2026-12-05T14:10:05.120Z"),
        ),
        (
            "codex_complete",
            "codex",
            "gpt-6.2-sol",
            include_str!("testdata/codex_0_169_complete.jsonl"),
            TurnTimingProvider::Codex,
            TurnDurationSource::Native,
            3047_i64,
            parse_rfc3339_ms("2026-12-04T17:51:53.444Z"),
            parse_rfc3339_ms("2026-12-04T17:51:56.480Z"),
        ),
        (
            "codex_aborted",
            "codex",
            "gpt-6.2-sol",
            include_str!("testdata/codex_0_169_aborted.jsonl"),
            TurnTimingProvider::Codex,
            TurnDurationSource::Native,
            3073_i64,
            parse_rfc3339_ms("2026-12-04T17:52:13.587Z"),
            parse_rfc3339_ms("2026-12-04T17:52:16.660Z"),
        ),
        (
            "codex_failed",
            "codex",
            "gpt-5.6-terra",
            include_str!("testdata/codex_synthetic_failed.jsonl"),
            TurnTimingProvider::Codex,
            TurnDurationSource::Native,
            5790_i64,
            parse_rfc3339_ms("2026-12-05T15:20:00.120Z"),
            parse_rfc3339_ms("2026-12-05T15:20:05.910Z"),
        ),
    ];

    let capture = RunCostCapture::new();
    for (name, driver, model, fixture, provider, source, expected_ms, start_ms, end_ms) in cases {
        let (exec_id, run_id) = setup_completed_run(&db, driver, model, start_ms / 1000, end_ms / 1000 + 1);
        let path = dir.path().join(format!("{name}.jsonl"));
        std::fs::write(&path, fixture).unwrap();

        capture
            .capture_and_persist(&db, &exec_id, &path, Some(dir.path()))
            .await
            .unwrap();
        // Second poll + restart replay must not duplicate turn identities.
        capture
            .capture_and_persist(&db, &exec_id, &path, Some(dir.path()))
            .await
            .unwrap();
        capture.forget(&exec_id);
        capture
            .capture_and_persist(&db, &exec_id, &path, Some(dir.path()))
            .await
            .unwrap();

        let turns = db.run_turn_timings(&run_id).unwrap();
        assert_eq!(turns.len(), 1, "{name}: must keep single turn identity on replay");
        let turn = &turns[0];
        assert_eq!(turn.provider, provider, "{name}");
        assert_eq!(turn.status, TurnTimingStatus::ClosedMeasured, "{name}");
        assert_eq!(turn.duration_ms, Some(expected_ms), "{name}");
        assert_eq!(turn.duration_source, source, "{name}");
        assert_eq!(turn.start_wall_unix_ms, Some(start_ms), "{name}");
        assert_eq!(turn.end_wall_unix_ms, Some(end_ms), "{name}");
        assert!(!turn.is_nested, "{name}");
        assert!(turn.transcript_scope.is_empty(), "{name}");
        capture.forget(&exec_id);
    }
}

#[tokio::test]
async fn absent_bounds_never_invent_start_timestamps_and_project_unknown_caveat() {
    let (dir, db) = open_db();
    let base_s = 1_796_400_000_i64;
    let base_ms = base_s * 1000;
    set_host_timing_since(&db, base_s - 60);
    let mut tape = HostTimingTape::start(&db, base_ms - 5_000, 2_000);
    tape.advance(base_ms + 30_000, 0, 2_000);

    // Claude transcript with one bounded turn (120ms), one orphan turn_duration
    // with uuid (350ms, no start), and one anonymous turn_duration (80ms, no uuid or start).
    let (claude_exec, claude_run) = setup_completed_run(&db, "claude", "claude-sonnet-4-5", base_s, base_s + 20);
    let claude_path = dir.path().join("claude-absent.jsonl");
    let claude_lines = [
        json!({
            "type": "user",
            "uuid": "u1",
            "timestamp": "2026-12-04T16:00:01.000Z",
            "message": {"role": "user", "content": "work"}
        }),
        json!({
            "type": "assistant",
            "uuid": "a1",
            "timestamp": "2026-12-04T16:00:01.100Z",
            "message": {"id": "m1", "role": "assistant", "model": "claude-sonnet-4-5", "stop_reason": "end_turn", "usage": {"input_tokens": 10, "output_tokens": 5, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0}}
        }),
        json!({
            "type": "system",
            "subtype": "turn_duration",
            "uuid": "td1",
            "durationMs": 120,
            "timestamp": "2026-12-04T16:00:01.120Z"
        }),
        json!({
            "type": "system",
            "subtype": "turn_duration",
            "uuid": "td2",
            "durationMs": 350,
            "timestamp": "2026-12-04T16:00:05.000Z"
        }),
        json!({
            "type": "system",
            "subtype": "turn_duration",
            "durationMs": 80,
            "timestamp": "2026-12-04T16:00:06.000Z"
        }),
    ];
    std::fs::write(
        &claude_path,
        claude_lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();

    // Codex duration-only task_complete (no task_started).
    let (codex_exec, codex_run) = setup_completed_run(&db, "codex", "gpt-6.2-sol", base_s, base_s + 20);
    let codex_path = dir.path().join("codex-absent.jsonl");
    let codex_line = json!({
        "timestamp": "2026-12-04T16:00:08.000Z",
        "ordinal": 1,
        "type": "event_msg",
        "payload": {
            "type": "task_complete",
            "turn_id": "t-only",
            "duration_ms": 2500
        }
    });
    std::fs::write(&codex_path, format!("{codex_line}\n")).unwrap();

    let capture = RunCostCapture::new();
    capture
        .capture_and_persist(&db, &claude_exec, &claude_path, Some(dir.path()))
        .await
        .unwrap();
    capture
        .capture_and_persist(&db, &codex_exec, &codex_path, Some(dir.path()))
        .await
        .unwrap();

    let claude_turns = db.run_turn_timings(&claude_run).unwrap();
    assert_eq!(claude_turns.len(), 3);
    let orphan = claude_turns.iter().find(|t| t.turn_id == "claude:td2").unwrap();
    assert_eq!(
        orphan.start_wall_unix_ms, None,
        "must never invent start = end - duration"
    );
    assert!(orphan.end_wall_unix_ms.is_some());
    assert_eq!(orphan.duration_ms, Some(350));
    let anon = claude_turns.iter().find(|t| t.turn_id == "claude:anon:0").unwrap();
    assert_eq!(anon.start_wall_unix_ms, None, "anonymous turn must not invent start");
    assert_eq!(anon.duration_ms, Some(80));

    let codex_turns = db.run_turn_timings(&codex_run).unwrap();
    assert_eq!(codex_turns.len(), 1);
    assert_eq!(codex_turns[0].start_wall_unix_ms, None);
    assert!(codex_turns[0].end_wall_unix_ms.is_some());
    assert_eq!(codex_turns[0].duration_ms, Some(2500));

    let report = build_report(&db, base_s - 5, base_s + 30);
    let dur = report.duration.expect("duration section");
    // Provider-reported complete active remains unchanged (550ms and 2500ms).
    assert_eq!(dur.complete_active.coverage.measured, 2);
    // Neither execution can enter sleep_clean_active because both have absent bounds.
    let sleep_clean = dur.sleep_clean_active.as_ref().expect("sleep_clean_active");
    assert_eq!(sleep_clean.coverage.measured, 0);
    assert_eq!(sleep_clean.coverage.missing, 2);
    assert_eq!(sleep_clean.coverage.excluded, 0);
    let active_summary = dur.active_timing.as_ref().expect("active_timing summary");
    assert_eq!(active_summary.executions_sleep_overlap_unknown, 2);
    assert_eq!(active_summary.turns_absent_bounds, 3);
    assert!(dur.notes.iter().any(|n| n.code == duration::note::ACTIVE_SLEEP_UNKNOWN));
    for row in &dur.timing {
        let at = row.active_timing.as_ref().expect("execution active timing");
        assert_eq!(at.sleep_overlap, ActiveSleepOverlap::Unknown);
        assert!(at.unknown_reasons.contains(&ActiveTimingUnknownReason::AbsentBounds));
    }
    capture.forget(&claude_exec);
    capture.forget(&codex_exec);
}

#[tokio::test]
async fn nested_claude_subagent_and_codex_child_turns_preserve_totals_and_flag_sleep() {
    let (dir, db) = open_db();
    // 2026-12-04T16:00:00Z == 1_796_400_000
    let base_s = parse_rfc3339_ms("2026-12-04T16:00:00.000Z") / 1000;
    let base_ms = base_s * 1000;
    set_host_timing_since(&db, base_s - 60);
    // 0..10s awake; 10..20s sleep (8s sleep inside 10s bracket -> confirmed overlap for subagent turn);
    // 20..40s awake.
    let mut tape = HostTimingTape::start(&db, base_ms, 2_000);
    tape.advance(base_ms + 10_000, 0, 2_000);
    tape.advance(base_ms + 20_000, 8_000, 2_000);
    tape.advance(base_ms + 40_000, 0, 2_000);

    // 1. Claude parent turn (0..8s, 7s active, awake) + sibling subagent transcript
    //    with the SAME turn UUID `shared-turn` (10..20s, 9s active, overlapping sleep).
    //    Total execution wall is 25s, summed active is 16s; even if summed active exceeded
    //    wall (e.g. parallel subagents), active total must stay provider-reported.
    let (claude_exec, claude_run) = setup_completed_run(&db, "claude", "claude-sonnet-4-5", base_s, base_s + 25);
    let parent_path = dir.path().join("session.jsonl");
    let subagents_dir = dir.path().join("session").join("subagents");
    std::fs::create_dir_all(&subagents_dir).unwrap();
    let subagent_path = subagents_dir.join("agent-sub1.jsonl");
    let parent_lines = [
        json!({
            "type": "user",
            "uuid": "shared-turn",
            "timestamp": "2026-12-04T16:00:01.000Z",
            "message": {"role": "user", "content": "delegate work"}
        }),
        json!({
            "type": "assistant",
            "uuid": "a-parent",
            "timestamp": "2026-12-04T16:00:08.000Z",
            "message": {
                "id": "msg-parent",
                "role": "assistant",
                "model": "claude-sonnet-4-5",
                "content": [{"type": "tool_use", "id": "t1", "name": "Agent", "input": {}}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 100, "output_tokens": 20, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0}
            }
        }),
        json!({
            "type": "system",
            "subtype": "turn_duration",
            "uuid": "td-parent",
            "durationMs": 7000,
            "timestamp": "2026-12-04T16:00:08.000Z"
        }),
    ];
    let subagent_lines = [
        json!({
            "type": "user",
            "isSidechain": true,
            "uuid": "shared-turn",
            "timestamp": "2026-12-04T16:00:10.000Z",
            "message": {"role": "user", "content": "subagent work"}
        }),
        json!({
            "type": "system",
            "isSidechain": true,
            "subtype": "turn_duration",
            "uuid": "td-sub",
            "durationMs": 22000,
            "timestamp": "2026-12-04T16:00:20.000Z"
        }),
    ];
    std::fs::write(
        &parent_path,
        parent_lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();
    std::fs::write(
        &subagent_path,
        subagent_lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();

    // 2. Codex rollout with an outer parent turn (21..35s, awake) containing a nested
    //    child turn via `turn_attribution.parent_turn_id` (23..28s, awake).
    let (codex_exec, codex_run) = setup_completed_run(&db, "codex", "gpt-6.2-sol", base_s + 20, base_s + 36);
    let codex_path = dir.path().join("codex-nested.jsonl");
    let codex_lines = [
        json!({
            "timestamp": "2026-12-04T16:00:21.000Z",
            "ordinal": 1,
            "type": "event_msg",
            "payload": {
                "type": "task_started",
                "turn_id": "outer-1",
                "root_turn_id": "outer-1",
                "turn_attribution": {
                    "turn_id": "outer-1",
                    "parent_turn_id": null,
                    "root_turn_id": "outer-1"
                }
            }
        }),
        json!({
            "timestamp": "2026-12-04T16:00:23.000Z",
            "ordinal": 2,
            "type": "event_msg",
            "payload": {
                "type": "task_started",
                "turn_id": "child-1",
                "root_turn_id": "outer-1",
                "turn_attribution": {
                    "turn_id": "child-1",
                    "parent_turn_id": "outer-1",
                    "root_turn_id": "outer-1"
                }
            }
        }),
        json!({
            "timestamp": "2026-12-04T16:00:28.000Z",
            "ordinal": 3,
            "type": "event_msg",
            "payload": {
                "type": "task_complete",
                "turn_id": "child-1",
                "root_turn_id": "outer-1",
                "duration_ms": 5000
            }
        }),
        json!({
            "timestamp": "2026-12-04T16:00:35.000Z",
            "ordinal": 4,
            "type": "event_msg",
            "payload": {
                "type": "task_complete",
                "turn_id": "outer-1",
                "root_turn_id": "outer-1",
                "duration_ms": 14000
            }
        }),
    ];
    // Verify intermediate settlement stays Open after child-1 closes while outer-1 is open.
    let mut active_check = active_time::ActiveTime::default();
    for line in &codex_lines[..3] {
        active_check.ingest(line);
    }
    assert!(
        active_check.has_open_turn(),
        "closing a nested child turn must keep settlement Open while parent turn is still open"
    );
    active_check.ingest(&codex_lines[3]);
    assert!(!active_check.has_open_turn());

    std::fs::write(
        &codex_path,
        codex_lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();

    let capture = RunCostCapture::new();
    capture
        .capture_and_persist(&db, &claude_exec, &parent_path, Some(dir.path()))
        .await
        .unwrap();
    capture
        .capture_and_persist(&db, &codex_exec, &codex_path, Some(dir.path()))
        .await
        .unwrap();

    // Parent and subagent share turn UUID without colliding thanks to transcript_scope.
    let claude_turns = db.run_turn_timings(&claude_run).unwrap();
    assert_eq!(claude_turns.len(), 2);
    assert!(
        claude_turns
            .iter()
            .any(|t| t.transcript_scope.is_empty() && !t.is_nested)
    );
    assert!(
        claude_turns
            .iter()
            .any(|t| t.transcript_scope == "subagent:agent-sub1.jsonl" && t.is_nested)
    );

    let codex_turns = db.run_turn_timings(&codex_run).unwrap();
    assert_eq!(codex_turns.len(), 2);
    let child = codex_turns.iter().find(|t| t.turn_id == "codex:child-1").unwrap();
    assert!(child.is_nested);
    assert_eq!(child.parent_turn_id.as_deref(), Some("codex:outer-1"));

    let report = build_report(&db, base_s - 5, base_s + 40);
    let dur = report.duration.expect("duration section");
    // Raw complete active keeps BOTH runs unchanged (Claude = 29_000ms > 25_000ms wall; Codex = 19_000ms > 16_000ms wall).
    assert_eq!(dur.complete_active.coverage.measured, 2);
    assert_eq!(dur.complete_active.median_ms, Some(24_000.0));
    // Sleep-clean active keeps ONLY the clean Codex execution (19_000ms) and excludes Claude (confirmed sleep on subagent).
    let sleep_clean = dur.sleep_clean_active.as_ref().expect("sleep_clean_active");
    assert_eq!(sleep_clean.coverage.measured, 1);
    assert_eq!(sleep_clean.coverage.excluded, 1);
    assert_eq!(sleep_clean.median_ms, Some(19_000.0));

    let claude_row = dur.timing.iter().find(|r| r.execution_id == claude_exec).unwrap();
    let claude_at = claude_row.active_timing.as_ref().unwrap();
    assert_eq!(claude_at.raw_active_ms, Some(29_000));
    assert_eq!(claude_at.sleep_overlap, ActiveSleepOverlap::Confirmed);
    assert_eq!(claude_at.turns_nested, 1);
    assert_eq!(claude_at.turns_sleep_overlap_confirmed, 1);
    assert_eq!(claude_at.turns_sleep_clean, 1);

    let codex_row = dur.timing.iter().find(|r| r.execution_id == codex_exec).unwrap();
    let codex_at = codex_row.active_timing.as_ref().unwrap();
    assert_eq!(codex_at.raw_active_ms, Some(19_000));
    assert_eq!(codex_at.sleep_overlap, ActiveSleepOverlap::Clean);
    assert_eq!(codex_at.turns_nested, 1);
    assert_eq!(codex_at.turns_sleep_clean, 2);

    capture.forget(&claude_exec);
    capture.forget(&codex_exec);
}

#[tokio::test]
async fn partial_sleep_bracket_marks_unknown_not_confirmed_and_not_clean() {
    let (dir, db) = open_db();
    let base_s = parse_rfc3339_ms("2026-12-04T17:00:00.000Z") / 1000;
    let base_ms = base_s * 1000;
    set_host_timing_since(&db, base_s - 60);
    // 20s bracket containing 5s of sleep; turn runs only during the first 4s (0..4s),
    // so sleep COULD have happened during 4..20s (min_overlap = 0, max_overlap = 4s).
    let mut tape = HostTimingTape::start(&db, base_ms, 2_000);
    tape.advance(base_ms + 20_000, 5_000, 2_000);

    let (exec_id, _run_id) = setup_completed_run(&db, "codex", "gpt-6.2-sol", base_s, base_s + 20);
    let path = dir.path().join("codex-partial-bracket.jsonl");
    let lines = [
        json!({
            "timestamp": "2026-12-04T17:00:00.000Z",
            "ordinal": 1,
            "type": "event_msg",
            "payload": {"type": "task_started", "turn_id": "t1"}
        }),
        json!({
            "timestamp": "2026-12-04T17:00:04.000Z",
            "ordinal": 2,
            "type": "event_msg",
            "payload": {"type": "task_complete", "turn_id": "t1", "duration_ms": 4000}
        }),
    ];
    std::fs::write(
        &path,
        lines.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n") + "\n",
    )
    .unwrap();

    let capture = RunCostCapture::new();
    capture
        .capture_and_persist(&db, &exec_id, &path, Some(dir.path()))
        .await
        .unwrap();

    let report = build_report(&db, base_s - 5, base_s + 30);
    let dur = report.duration.expect("duration section");
    assert_eq!(dur.complete_active.coverage.measured, 1);
    assert_eq!(dur.complete_active.median_ms, Some(4_000.0));
    let sleep_clean = dur.sleep_clean_active.as_ref().unwrap();
    assert_eq!(sleep_clean.coverage.measured, 0);
    assert_eq!(sleep_clean.coverage.excluded, 0);
    assert_eq!(sleep_clean.coverage.partial, 1);
    assert_eq!(sleep_clean.coverage.missing, 0);
    let summary = dur.active_timing.as_ref().unwrap();
    assert_eq!(summary.executions_sleep_overlap_unknown, 1);
    assert_eq!(summary.turns_partial_sleep_bracket, 1);
    let at = dur.timing[0].active_timing.as_ref().unwrap();
    assert_eq!(at.sleep_overlap, ActiveSleepOverlap::Unknown);
    assert!(
        at.unknown_reasons
            .contains(&ActiveTimingUnknownReason::PartialSleepBracket)
    );
    capture.forget(&exec_id);
}

#[tokio::test]
async fn hub_copy_delegation_marks_subagents_incomplete_and_truncation_replaces_stale_turns() {
    let (dir, db) = open_db();
    let base_s = parse_rfc3339_ms("2026-12-04T18:00:00.000Z") / 1000;
    let base_ms = base_s * 1000;
    set_host_timing_since(&db, base_s - 60);
    let mut tape = HostTimingTape::start(&db, base_ms, 2_000);
    tape.advance(base_ms + 30_000, 0, 2_000);

    let (exec_id, run_id) = setup_completed_run(&db, "claude", "claude-sonnet-4-5", base_s, base_s + 20);
    let path = dir.path().join("hub-copy.jsonl");
    let initial = [
        json!({
            "type": "user",
            "uuid": "u1",
            "timestamp": "2026-12-04T18:00:01.000Z",
            "message": {"role": "user", "content": "delegate"}
        }),
        json!({
            "type": "assistant",
            "uuid": "a1",
            "timestamp": "2026-12-04T18:00:03.000Z",
            "message": {
                "id": "m1",
                "role": "assistant",
                "model": "claude-sonnet-4-5",
                "content": [{"type": "tool_use", "id": "t1", "name": "Agent", "input": {}}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 10, "output_tokens": 5, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0}
            }
        }),
        json!({
            "type": "system",
            "subtype": "turn_duration",
            "uuid": "td1",
            "durationMs": 2000,
            "timestamp": "2026-12-04T18:00:03.000Z"
        }),
        json!({
            "type": "user",
            "uuid": "u2",
            "timestamp": "2026-12-04T18:00:04.000Z",
            "message": {"role": "user", "content": "second"}
        }),
        json!({
            "type": "system",
            "subtype": "turn_duration",
            "uuid": "td2",
            "durationMs": 1000,
            "timestamp": "2026-12-04T18:00:05.000Z"
        }),
    ];
    std::fs::write(
        &path,
        initial.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n") + "\n",
    )
    .unwrap();

    let capture = RunCostCapture::new();
    capture
        .capture_and_persist_from(&db, &exec_id, &path, Some(dir.path()), SubagentSource::HubCopy)
        .await
        .unwrap();

    let cap_meta = db.run_turn_timing_capture(&run_id).unwrap().expect("capture meta");
    assert!(cap_meta.subagents_incomplete);
    assert_eq!(db.run_turn_timings(&run_id).unwrap().len(), 2);

    let report = build_report(&db, base_s - 5, base_s + 30);
    let dur = report.duration.expect("duration section");
    assert_eq!(dur.complete_active.coverage.measured, 0);
    assert_eq!(dur.complete_active.coverage.partial, 1);
    assert_eq!(dur.complete_active.partial_sum_ms, Some(3_000));
    assert_eq!(dur.sleep_clean_active.as_ref().unwrap().coverage.partial, 1);
    assert!(
        dur.notes
            .iter()
            .any(|n| n.code == duration::note::ACTIVE_TURNS_INCOMPLETE)
    );

    // Truncate transcript to a single clean non-delegated turn; full_replacement must drop u2.
    let truncated = [
        json!({
            "type": "user",
            "uuid": "u1",
            "timestamp": "2026-12-04T18:00:01.000Z",
            "message": {"role": "user", "content": "simple"}
        }),
        json!({
            "type": "system",
            "subtype": "turn_duration",
            "uuid": "td1",
            "durationMs": 2000,
            "timestamp": "2026-12-04T18:00:03.000Z"
        }),
    ];
    std::fs::write(
        &path,
        truncated.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n") + "\n",
    )
    .unwrap();
    capture
        .capture_and_persist_from(&db, &exec_id, &path, Some(dir.path()), SubagentSource::Local)
        .await
        .unwrap();

    let turns_after = db.run_turn_timings(&run_id).unwrap();
    assert_eq!(turns_after.len(), 1, "truncation must remove stale u2 turn row");
    assert_eq!(turns_after[0].turn_id, "claude:u1");
    assert!(
        !db.run_turn_timing_capture(&run_id)
            .unwrap()
            .unwrap()
            .subagents_incomplete
    );
    capture.forget(&exec_id);
}

#[tokio::test]
async fn sleep_overlap_uses_each_runs_own_host_not_the_executions_latest_host() {
    let (_dir, db) = open_db();
    let base_s = parse_rfc3339_ms("2026-12-04T20:00:00.000Z") / 1000;
    let base_ms = base_s * 1000;
    set_host_timing_since(&db, base_s - 60);
    // Only the local host has a ledger: 10..20s is an 8s sleep.
    let mut tape = HostTimingTape::start(&db, base_ms, 2_000);
    tape.advance(base_ms + 10_000, 0, 2_000);
    tape.advance(base_ms + 20_000, 8_000, 2_000);
    tape.advance(base_ms + 40_000, 0, 2_000);

    // The execution's host is the local one (its latest run), but its earlier
    // run ran on a remote host with no ledger coverage at all.
    let (exec_id, early_run) = setup_completed_run(&db, "claude", "claude-sonnet-4-5", base_s, base_s + 30);
    let late_run = db
        .create_run(
            boss_protocol::CreateRunInput::builder()
                .execution_id(&exec_id)
                .agent_id("worker")
                .status("completed")
                .build(),
        )
        .unwrap()
        .id;
    let conn = rusqlite::Connection::open(db.path()).unwrap();
    conn.execute(
        "UPDATE work_runs SET host_id = 'spoke-1' WHERE id = ?1",
        params![early_run],
    )
    .unwrap();
    conn.execute(
        "UPDATE work_runs SET host_id = ?2 WHERE id = ?1",
        params![late_run, LOCAL_HOST_ID],
    )
    .unwrap();
    for run_id in [&early_run, &late_run] {
        conn.execute(
            "UPDATE work_runs SET agent_active_ms = 9000, created_at = ?2 WHERE id = ?1",
            params![run_id, base_s.to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO run_turn_timing_captures (run_id, subagents_incomplete, recorded_at) VALUES (?1, 0, '0')",
            params![run_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO run_turn_timings (run_id, transcript_scope, turn_id, provider, is_nested, status,
                 duration_ms, duration_source, start_wall_unix_ms, end_wall_unix_ms, recorded_at)
             VALUES (?1, '', 'claude:t1', 'claude', 0, 'closed_measured', 9000, 'native', ?2, ?3, '0')",
            params![run_id, base_ms + 10_500, base_ms + 19_500],
        )
        .unwrap();
    }
    drop(conn);

    let records = db.usage_records_for_window(base_s - 5, base_s + 60).unwrap();
    let overlap_of = |run_id: &str| {
        records
            .duration_runs
            .iter()
            .find(|run| run.run_id == run_id)
            .and_then(|run| run.active_timing.as_ref())
            .map(|timing| timing.sleep_overlap)
            .expect("captured run has active timing")
    };
    assert_eq!(overlap_of(&late_run), ActiveSleepOverlap::Confirmed);
    assert_ne!(
        overlap_of(&early_run),
        ActiveSleepOverlap::Confirmed,
        "the earlier remote run must not borrow the later local host's sleep ledger"
    );
    assert_ne!(overlap_of(&early_run), ActiveSleepOverlap::Clean);
}

#[tokio::test]
async fn local_delegation_with_missing_child_transcripts_is_incomplete_until_children_appear() {
    let (dir, db) = open_db();
    let base_s = parse_rfc3339_ms("2026-12-04T18:30:00.000Z") / 1000;
    let base_ms = base_s * 1000;
    set_host_timing_since(&db, base_s - 60);
    let mut tape = HostTimingTape::start(&db, base_ms, 2_000);
    tape.advance(base_ms + 30_000, 0, 2_000);

    let (exec_id, run_id) = setup_completed_run(&db, "claude", "claude-sonnet-4-5", base_s, base_s + 20);
    let path = dir.path().join("local-delegation.jsonl");
    let lines = [
        json!({
            "type": "user",
            "uuid": "u1",
            "timestamp": "2026-12-04T18:30:01.000Z",
            "message": {"role": "user", "content": "delegate"}
        }),
        json!({
            "type": "assistant",
            "uuid": "a1",
            "timestamp": "2026-12-04T18:30:03.000Z",
            "message": {
                "id": "m1",
                "role": "assistant",
                "model": "claude-sonnet-4-5",
                "content": [{"type": "tool_use", "id": "t1", "name": "Agent", "input": {}}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 10, "output_tokens": 5, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0}
            }
        }),
        json!({
            "type": "system",
            "subtype": "turn_duration",
            "uuid": "td1",
            "durationMs": 2000,
            "timestamp": "2026-12-04T18:30:03.000Z"
        }),
    ];
    std::fs::write(
        &path,
        lines.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n") + "\n",
    )
    .unwrap();

    // The subagents directory exists but is empty: child work was lost.
    let subagents_dir = dir.path().join("local-delegation").join("subagents");
    std::fs::create_dir_all(&subagents_dir).unwrap();

    let capture = RunCostCapture::new();
    capture
        .capture_and_persist_from(&db, &exec_id, &path, Some(dir.path()), SubagentSource::Local)
        .await
        .unwrap();

    assert!(
        db.run_turn_timing_capture(&run_id)
            .unwrap()
            .unwrap()
            .subagents_incomplete
    );
    let records = db.cost_records_for_window(0, i64::MAX).unwrap();
    assert_eq!(records[0].input_tokens, Some(10), "raw provider totals are preserved");

    let report = build_report(&db, base_s - 5, base_s + 30);
    let dur = report.duration.expect("duration section");
    assert_eq!(dur.complete_active.coverage.measured, 0);
    assert_eq!(dur.complete_active.coverage.partial, 1);
    assert_eq!(dur.sleep_clean_active.as_ref().unwrap().coverage.measured, 0);
    assert_eq!(dur.sleep_clean_active.as_ref().unwrap().coverage.partial, 1);

    // Child evidence appearing on a later poll clears the marker.
    std::fs::write(
        subagents_dir.join("agent-1.jsonl"),
        json!({
            "type": "assistant",
            "message": {"id": "msg-sub", "model": "claude-haiku-4-5", "usage": {"input_tokens": 7}}
        })
        .to_string()
            + "\n",
    )
    .unwrap();
    capture
        .capture_and_persist_from(&db, &exec_id, &path, Some(dir.path()), SubagentSource::Local)
        .await
        .unwrap();
    assert!(
        !db.run_turn_timing_capture(&run_id)
            .unwrap()
            .unwrap()
            .subagents_incomplete
    );
    capture.forget(&exec_id);
}

#[tokio::test]
async fn native_agy_transcript_does_not_persist_turn_timing_rows() {
    let (dir, db) = open_db();
    let base_s = parse_rfc3339_ms("2026-12-04T19:00:00.000Z") / 1000;
    let (exec_id, run_id) = setup_completed_run(&db, "agy", "gemini-3-pro", base_s, base_s + 10);
    let path = dir.path().join("transcript_full.jsonl");
    let lines = [
        json!({"type": "USER_INPUT", "step_index": 0, "timestamp": "2026-12-04T19:00:01.000Z"}),
        json!({"type": "PLANNER_RESPONSE", "step_index": 1, "source": "MODEL", "status": "DONE", "timestamp": "2026-12-04T19:00:05.000Z"}),
    ];
    std::fs::write(
        &path,
        lines.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n") + "\n",
    )
    .unwrap();

    let capture = RunCostCapture::new();
    capture
        .capture_and_persist(&db, &exec_id, &path, Some(dir.path()))
        .await
        .unwrap();

    assert!(db.run_turn_timings(&run_id).unwrap().is_empty());
    assert!(db.run_turn_timing_capture(&run_id).unwrap().is_none());
    // Also verify ActiveTime directly never exports agy turns.
    let mut at = active_time::ActiveTime::default();
    for line in &lines {
        at.ingest(line);
    }
    assert!(
        at.turn_timing_records(Path::new("").to_str().unwrap(), false)
            .is_empty()
    );
    capture.forget(&exec_id);
}
