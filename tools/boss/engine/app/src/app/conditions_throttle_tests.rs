//! `driver_throttling_storm`: raised from Bedrock throttle telemetry, flag-gated, auto-clearing.

use std::io::Write;

use super::*;

/// Append one telemetry row per element of `rows` (`status`, `streak`) to a run's sidecar,
/// stamped just before `now_ms`.
fn write_rows(path: &std::path::Path, now_ms: i64, rows: &[(u16, u32)]) {
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    for (index, (status, streak)) in rows.iter().enumerate() {
        let ts_ms = now_ms - 1_000 + index as i64;
        writeln!(
            file,
            "{{\"ts_ms\":{ts_ms},\"status\":{status},\"attempt\":{},\"streak\":{streak},\"backoff_ms\":2000,\"x-amzn-requestid\":\"req-{index}\"}}",
            streak.saturating_sub(1)
        )
        .unwrap();
    }
}

fn tail_run(state: &ServerState, path: &std::path::Path) {
    state
        .bedrock_throttle
        .sync_runs(&[("run-1".to_owned(), path.to_path_buf())]);
    state
        .bedrock_throttle
        .poll(boss_engine_utils::epoch_time::now_epoch_secs() * 1000, |_| false);
}

fn storm_conditions(state: &ServerState) -> Vec<EngineCondition> {
    build_current_conditions(state)
        .into_iter()
        .filter(|condition| condition.kind == ConditionKind::DriverThrottlingStorm)
        .collect()
}

#[tokio::test]
async fn healthy_solo_throttling_raises_no_storm_condition() {
    let (state, dir) = super::super::tests::test_server_state();
    let path = dir.path().join("throttle-events.jsonl");
    let now_ms = boss_engine_utils::epoch_time::now_epoch_secs() * 1000;
    // Roughly the measured healthy baseline: isolated 429s, each recovered at once.
    write_rows(
        &path,
        now_ms,
        &[
            (200, 0),
            (429, 1),
            (200, 0),
            (200, 0),
            (429, 1),
            (429, 2),
            (200, 0),
            (200, 0),
        ],
    );
    tail_run(&state, &path);
    assert!(storm_conditions(&state).is_empty());
}

#[tokio::test]
async fn long_streak_raises_a_driver_scoped_storm_and_flag_off_withdraws_it() {
    let (state, dir) = super::super::tests::test_server_state();
    let path = dir.path().join("throttle-events.jsonl");
    let now_ms = boss_engine_utils::epoch_time::now_epoch_secs() * 1000;
    write_rows(&path, now_ms, &[(429, 1), (429, 2), (429, 3), (429, 4), (429, 5)]);
    tail_run(&state, &path);

    let storms = storm_conditions(&state);
    assert_eq!(storms.len(), 1);
    assert_eq!(storms[0].scope, ConditionScope::Driver(DRIVER_SLUG_BEDROCK.into()));
    assert!(
        storms[0].evidence.contains("5 consecutive HTTP 429s"),
        "{}",
        storms[0].evidence
    );
    assert!(
        storms[0].evidence.contains("x-amzn-requestid req-4"),
        "{}",
        storms[0].evidence
    );
    assert!(
        storms[0].evidence.contains("1 Bedrock run(s) live"),
        "{}",
        storms[0].evidence
    );
    assert!(
        storms[0]
            .recommended_handling
            .contains("steps Bedrock's adaptive concurrency cap down toward 1"),
        "{}",
        storms[0].recommended_handling
    );

    state.feature_flags.set(BEDROCK_THROTTLE_TELEMETRY_FLAG, false).unwrap();
    assert!(storm_conditions(&state).is_empty());
    state.feature_flags.set(BEDROCK_THROTTLE_TELEMETRY_FLAG, true).unwrap();
    assert_eq!(storm_conditions(&state).len(), 1);
}

#[tokio::test]
async fn storm_does_not_touch_work_db_concurrency_state() {
    let (state, dir) = super::super::tests::test_server_state();
    let before = state.work_db.driver_availability().unwrap();
    let path = dir.path().join("throttle-events.jsonl");
    let now_ms = boss_engine_utils::epoch_time::now_epoch_secs() * 1000;
    write_rows(
        &path,
        now_ms,
        &[(429, 1), (429, 2), (429, 3), (429, 4), (429, 5), (429, 6)],
    );
    tail_run(&state, &path);
    assert_eq!(storm_conditions(&state).len(), 1);
    let after = state.work_db.driver_availability().unwrap();
    assert_eq!(format!("{before:?}"), format!("{after:?}"));
}
