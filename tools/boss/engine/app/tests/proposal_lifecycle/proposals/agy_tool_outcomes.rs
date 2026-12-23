//! No-changes declarations after recorded agy tool calls, replayed through the
//! agy progress session, the event dispatcher and the completion gate.

use super::no_op_declarations::stage_agy_events;
use super::*;
use boss_engine_driver::{AgentDriver, ProgressSessionConfig};

const SEARCH_WEB: &str = include_str!("../../../../driver/src/agy/testdata/tool_outcomes_1.6.1/search_web.jsonl");
const SCHEDULE: &str = include_str!("../../../../driver/src/agy/testdata/tool_outcomes_1.6.1/schedule.jsonl");
const BACKGROUND_COMMAND: &str =
    include_str!("../../../../driver/src/agy/testdata/tool_outcomes_1.6.1/background_command.jsonl");
const DAEMON_COMMAND: &str =
    include_str!("../../../../driver/src/agy/testdata/tool_outcomes_1.6.1/daemon_command.jsonl");
const DENIED_CALLS: &str = include_str!("../../../../driver/src/agy/testdata/tool_outcomes_1.6.1/denied_calls.jsonl");
const DAEMON_KILL_REFUSED: &str =
    include_str!("../../../../driver/src/agy/testdata/tool_outcomes_1.6.1/daemon_kill_refused.jsonl");

/// Recorded payloads up to and including the fully idle `Stop`.
fn until_idle(capture: &str) -> Vec<Value> {
    let mut events = Vec::new();
    for line in capture.lines() {
        let raw: Value = serde_json::from_str(line).expect("recorded hook payload");
        let idle = raw["hookEventName"] == "Stop" && raw["fullyIdle"] == true;
        events.push(raw);
        if idle {
            return events;
        }
    }
    panic!("capture has no idle Stop");
}

/// The denied capture, with the failure event Boss's adapter adds per denial.
fn denied_calls() -> Vec<Value> {
    until_idle(DENIED_CALLS)
        .into_iter()
        .flat_map(|raw| {
            let failure = (raw["hookEventName"] == "PreToolUse").then(|| {
                let mut failure = raw.clone();
                failure["hookEventName"] = json!("PostToolUseFailure");
                failure["error"] = json!("Boss guard denied execution");
                failure
            });
            std::iter::once(raw).chain(failure)
        })
        .collect()
}

/// Replay `recorded`, declare no changes needed, and stop.
async fn declare_after(
    state: &Arc<ServerState>,
    execution_id: &str,
    recorded: &[Value],
) -> boss_engine_completion::StopOutcome {
    let driver = boss_engine_driver::agy::AgyDriver::default();
    let mut session = driver.progress_session(&ProgressSessionConfig::default()).unwrap();
    for raw in recorded {
        stage_agy_events(state, execution_id, session.normalize_progress_events(raw).unwrap());
    }
    submitted(
        call_with_peer(
            state,
            Some(std::process::id() as libc::pid_t),
            submit_request(
                execution_id,
                ProposalKind::RunDone,
                json!({"outcome": "no_changes_needed", "summary": "Already on main"}),
            ),
        )
        .await,
    );
    state.completion_handler.on_stop(execution_id).await
}

#[tokio::test]
async fn observed_and_file_safe_calls_do_not_block_no_changes() {
    for recorded in [
        until_idle(SEARCH_WEB),
        until_idle(SCHEDULE),
        until_idle(BACKGROUND_COMMAND),
        denied_calls(),
    ] {
        let (state, _dir, execution_id, _) = live_chore_execution();
        let outcome = declare_after(&state, &execution_id, &recorded).await;
        assert!(
            matches!(outcome, boss_engine_completion::StopOutcome::NoChangesNeeded { .. }),
            "got {outcome:?}"
        );
        assert!(state.staged_unobserved_commands.list(&execution_id).is_empty());
    }
}

#[tokio::test]
async fn running_daemon_command_blocks_repeatedly_until_post_tool_use_resolves_it() {
    use boss_engine_completion::nudge_breaker::MIN_RENUDGE_INTERVAL;
    use boss_engine_completion::tests::{StubPrDetector, TestHarness};

    let (state, _dir, execution_id, _) = live_chore_execution();
    let clock = Arc::new(std::sync::Mutex::new(std::time::Instant::now()));
    let clock_read = clock.clone();
    let TestHarness { handler, probes, .. } = TestHarness::new(state.work_db.clone(), StubPrDetector::ok(None));
    let handler = handler
        .with_staged_unobserved_commands(state.staged_unobserved_commands.clone())
        .with_now_fn(Arc::new(move || *clock_read.lock().unwrap()));

    let driver = boss_engine_driver::agy::AgyDriver::default();
    let mut session = driver.progress_session(&ProgressSessionConfig::default()).unwrap();
    let all: Vec<Value> = DAEMON_COMMAND
        .lines()
        .map(|line| serde_json::from_str(line).expect("recorded hook payload"))
        .collect();
    let idle = all
        .iter()
        .position(|raw| raw["hookEventName"] == "Stop" && raw["fullyIdle"] == true)
        .unwrap();
    for raw in &all[..=idle] {
        stage_agy_events(&state, &execution_id, session.normalize_progress_events(raw).unwrap());
    }

    for attempt in 1..=2 {
        submitted(
            call_with_peer(
                &state,
                Some(std::process::id() as libc::pid_t),
                submit_request(
                    &execution_id,
                    ProposalKind::RunDone,
                    json!({"outcome": "no_changes_needed", "summary": format!("Attempt {attempt}")}),
                ),
            )
            .await,
        );
        let outcome = handler.on_stop(&execution_id).await;
        assert_eq!(
            outcome,
            boss_engine_completion::StopOutcome::AwaitingInput,
            "attempt {attempt} must be refused while the daemon command is still running"
        );
        assert_eq!(
            state.work_db.execution_run_done_outcome(&execution_id).unwrap(),
            None,
            "attempt {attempt} declaration must be cleared on refusal"
        );
        let sent = probes.snapshot();
        assert_eq!(sent.len(), attempt, "attempt {attempt} must emit a refusal probe");
        assert!(
            sent[attempt - 1]
                .1
                .contains("tool=run_command, command=sleep 100; echo NEVER"),
            "attempt {attempt}: {}",
            sent[attempt - 1].1
        );
        *clock.lock().unwrap() += MIN_RENUDGE_INTERVAL + std::time::Duration::from_secs(1);
    }

    // Replaying the terminal PostToolUse releases the block.
    for raw in &all[idle + 1..] {
        stage_agy_events(&state, &execution_id, session.normalize_progress_events(raw).unwrap());
    }
    submitted(
        call_with_peer(
            &state,
            Some(std::process::id() as libc::pid_t),
            submit_request(
                &execution_id,
                ProposalKind::RunDone,
                json!({"outcome": "no_changes_needed", "summary": "Command ended"}),
            ),
        )
        .await,
    );
    let outcome = state.completion_handler.on_stop(&execution_id).await;
    assert!(
        matches!(outcome, boss_engine_completion::StopOutcome::NoChangesNeeded { .. }),
        "got {outcome:?}"
    );
}

#[tokio::test]
async fn disabled_running_commands_flag_restores_single_refusal() {
    let (state, _dir, execution_id, _) = live_chore_execution();
    state
        .feature_flags
        .set("agy_running_commands_persist_no_op_block", false)
        .unwrap();
    let outcome = declare_after(&state, &execution_id, &until_idle(DAEMON_COMMAND)).await;
    assert_eq!(outcome, boss_engine_completion::StopOutcome::AwaitingInput);
    assert!(state.pop_pending_probe(&execution_id).is_some());
    submitted(
        call_with_peer(
            &state,
            Some(std::process::id() as libc::pid_t),
            submit_request(
                &execution_id,
                ProposalKind::RunDone,
                json!({"outcome": "no_changes_needed", "summary": "Retry with flag off"}),
            ),
        )
        .await,
    );
    let outcome = state.completion_handler.on_stop(&execution_id).await;
    assert!(
        matches!(outcome, boss_engine_completion::StopOutcome::NoChangesNeeded { .. }),
        "got {outcome:?}"
    );
}

#[tokio::test]
async fn disabled_flag_restores_the_refusal_for_denied_file_safe_calls() {
    let (state, _dir, execution_id, _) = live_chore_execution();
    state
        .feature_flags
        .set("agy_file_safe_calls_do_not_block_no_op", false)
        .unwrap();
    let outcome = declare_after(&state, &execution_id, &denied_calls()).await;
    assert_eq!(outcome, boss_engine_completion::StopOutcome::AwaitingInput);
    let probe = state.pop_pending_probe(&execution_id).expect("refusal is explained");
    for tool in ["tool=search_web", "tool=schedule"] {
        assert!(probe.text.contains(tool), "{}", probe.text);
    }
}

/// Declare no changes needed and run the Stop boundary.
async fn redeclare(state: &Arc<ServerState>, execution_id: &str) -> boss_engine_completion::StopOutcome {
    declare_after(state, execution_id, &[]).await
}

#[tokio::test]
async fn turning_the_flag_off_releases_a_run_already_refused() {
    let (state, _dir, execution_id, _) = live_chore_execution();
    let outcome = declare_after(&state, &execution_id, &until_idle(DAEMON_KILL_REFUSED)).await;
    assert_eq!(outcome, boss_engine_completion::StopOutcome::AwaitingInput);
    let probe = state.pop_pending_probe(&execution_id).expect("refusal is explained");
    for text in ["is still running", "stop file", "--outcome blocked"] {
        assert!(probe.text.contains(text), "{}", probe.text);
    }

    state
        .feature_flags
        .set("agy_running_commands_persist_no_op_block", false)
        .unwrap();
    let outcome = redeclare(&state, &execution_id).await;
    assert!(
        matches!(outcome, boss_engine_completion::StopOutcome::NoChangesNeeded { .. }),
        "got {outcome:?}"
    );
}

#[tokio::test]
async fn a_denial_reported_after_the_idle_stop_releases_the_block() {
    let (state, _dir, execution_id, _) = live_chore_execution();
    let driver = boss_engine_driver::agy::AgyDriver::default();
    let mut session = driver.progress_session(&ProgressSessionConfig::default()).unwrap();
    let recorded = until_idle(DAEMON_COMMAND);
    for raw in &recorded {
        stage_agy_events(&state, &execution_id, session.normalize_progress_events(raw).unwrap());
    }
    let mut failure = recorded
        .iter()
        .find(|raw| raw["hookEventName"] == "PreToolUse")
        .unwrap()
        .clone();
    failure["hookEventName"] = json!("PostToolUseFailure");
    failure["error"] = json!("Boss guard denied execution");
    stage_agy_events(
        &state,
        &execution_id,
        session.normalize_progress_events(&failure).unwrap(),
    );

    let outcome = redeclare(&state, &execution_id).await;
    assert!(
        matches!(outcome, boss_engine_completion::StopOutcome::NoChangesNeeded { .. }),
        "got {outcome:?}"
    );
}

#[tokio::test]
async fn a_running_command_does_not_stop_the_worker_declaring_blocked() {
    let (state, _dir, execution_id, _) = live_chore_execution();
    let outcome = declare_after(&state, &execution_id, &until_idle(DAEMON_KILL_REFUSED)).await;
    assert_eq!(outcome, boss_engine_completion::StopOutcome::AwaitingInput);

    submitted(
        call_with_peer(
            &state,
            Some(std::process::id() as libc::pid_t),
            submit_request(
                &execution_id,
                ProposalKind::RunDone,
                json!({"outcome": "blocked", "summary": "A daemon is still running"}),
            ),
        )
        .await,
    );
    let outcome = state.completion_handler.on_stop(&execution_id).await;
    assert!(
        state
            .work_db
            .execution_run_done_outcome(&execution_id)
            .unwrap()
            .is_some(),
        "the blocked declaration must stand, got {outcome:?}"
    );
    assert!(
        state.pop_pending_probe(&execution_id).is_none()
            || outcome != boss_engine_completion::StopOutcome::AwaitingInput
    );
}
