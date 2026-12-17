//! A completion park must survive the real cadence reap deadline.
use super::*;
use crate::structured_output;
use boss_engine_completion::StopOutcome;
use boss_engine_completion::tests::{StubBranchVerifier, StubPrDetector, TestHarness, fixture};
use std::time::{Duration, Instant};

#[tokio::test]
async fn completed_tool_without_stop_is_asked_parked_and_survives_the_stale_sweep() {
    let workspace = tempfile::tempdir().unwrap();
    let (_db_dir, db, _, chore, execution) = fixture(workspace.path());
    let output = tempfile::tempdir().unwrap();
    std::fs::write(
        structured_output::path_for(
            output.path(),
            &execution,
            structured_output::StructuredOutputKind::PrUrl,
        ),
        r#"{"pr_url":"https://github.com/spinyfin/mono/pull/7001"}"#,
    )
    .unwrap();
    let flags_dir = tempfile::tempdir().unwrap();
    let flags = Arc::new(crate::feature_flags::FeatureFlagsStore::new(
        flags_dir.path().join("flags.toml"),
    ));
    flags.load().unwrap();
    for flag in [
        "worker_proposals",
        "run_done_proposals_seam",
        "run_done_stuck_run_backstop",
    ] {
        flags.set(flag, true).unwrap();
    }
    let states = Arc::new(LiveWorkerStateRegistry::new());
    register_slot(&states, 1, &execution, &chore);
    drive_to_working_idle(&states, 1);
    let clock = Arc::new(StdMutex::new(Instant::now()));
    let now_fn = {
        let clock = clock.clone();
        Arc::new(move || *clock.lock().unwrap())
    };
    let mut harness = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    harness.handler = harness
        .handler
        .with_structured_output_dir(output.path().to_path_buf())
        .with_live_worker_states(states.clone())
        .with_feature_flags(flags.clone())
        .with_now_fn(now_fn)
        .with_branch_verifier(StubBranchVerifier::ok(&format!("boss/{execution}")));
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let ask_after = 1200;
    // A minute short of the bar: the clock has one-second resolution, so a
    // one-second margin asks early whenever a second ticks over mid-test.
    states.set_declaration_activity_at_for_test(1, iso8601_utc(now - ask_after + 60));
    harness.handler.recheck_for_pr(&execution).await;
    assert!(harness.probes.snapshot().is_empty());
    states.set_declaration_activity_at_for_test(1, iso8601_utc(now - ask_after - 1));
    assert!(matches!(
        harness.handler.recheck_for_pr(&execution).await,
        StopOutcome::AwaitingRunDoneDeclaration { .. }
    ));
    assert_eq!(harness.probes.without_turn_boundary_asks(), 1);
    *clock.lock().unwrap() += Duration::from_secs(300);
    assert!(matches!(
        harness.handler.recheck_for_pr(&execution).await,
        StopOutcome::RunUndeclaredParked { .. }
    ));
    assert!(db.execution_run_undeclared(&execution).unwrap());

    // Advance all durable activity beyond the real 30-minute cadence bar.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET started_at = ?2 WHERE id = ?1",
            rusqlite::params![execution, (now - 3600).to_string()],
        )
        .unwrap();
    states.set_last_event_at_for_test(1, iso8601_utc(now - DEFAULT_STALE_THRESHOLD_SECS - 60));
    states.set_last_tool_ended_at_for_test(1, iso8601_utc(now - DEFAULT_STALE_THRESHOLD_SECS - 60));
    let coordinator = make_coordinator(db.clone(), 1);
    coordinator.worker_pool().claim_worker(&execution, None).await;
    let reaper = RecordingReaper::new(coordinator.clone());
    let cube = RecordingCube::default();
    let holds = HoldRegistry::new();
    let sink = RecordingDispatchEventSink::new();
    for enabled in [true, false] {
        flags.set("run_done_stuck_run_backstop", enabled).unwrap();
        let result = run_one_pass_with_policy(
            &db,
            &states,
            None,
            coordinator.clone(),
            &sink,
            StaleWorkerSweepControls {
                reaper: &reaper,
                hold_registry: &holds,
                cube_client: &cube,
            },
            StaleWorkerSweepPolicy {
                timing: StaleWorkerSweepTiming {
                    thresholds: StaleWorkerThresholds {
                        stale_threshold_secs: DEFAULT_STALE_THRESHOLD_SECS,
                        auto_reap_threshold_secs: DEFAULT_AUTO_REAP_THRESHOLD_SECS,
                    },
                    startup_grace_secs: STALE_GRACE_SECS,
                },
                preserve_undeclared: flags.is_enabled("run_done_stuck_run_backstop"),
            },
        )
        .await;
        if enabled {
            let parked = db.get_execution(&execution).unwrap();
            assert_eq!(parked.status, ExecutionStatus::WaitingHuman);
            assert_eq!(parked.cube_lease_id.as_deref(), Some("lease-1"));
            assert!(parked.finished_at.is_none());
            assert_eq!(result.reaped, 0);
            assert!(reaper.reaped().is_empty());
            assert!(cube.force_release_calls().is_empty());
            assert!(
                coordinator
                    .worker_pool()
                    .claimed_execution_ids()
                    .await
                    .contains(&execution)
            );
            assert_eq!(states.snapshot().len(), 1);
            assert!(harness.pane.calls.lock().await.is_empty());
        } else {
            assert_eq!(
                result.reaped,
                1,
                "disabling the switch restores the stale reap: {result:?}; states={:?}",
                states.snapshot()
            );
            assert_eq!(db.get_execution(&execution).unwrap().status, ExecutionStatus::Orphaned);
            assert_eq!(reaper.reaped().len(), 1);
        }
    }
}
