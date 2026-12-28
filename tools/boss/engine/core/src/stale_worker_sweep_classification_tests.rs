//! Pure staleness/health classification: checkpoint freshness, tool-in-flight,
//! degraded fidelity evidence, and the sweep outcome's activity counters.

use super::*;

// ─── classify_semantic_staleness ────────────────────────────────────────

// A tool call in flight is healthy however old the checkpoint is — a
// long foreground `bazel build` reports no intervening event, and
// reaping that would break real work.
#[test]
fn in_flight_tool_is_healthy_however_old_the_checkpoint() {
    let now = 10_000;
    assert_eq!(
        classify_semantic_staleness(
            SemanticToolCondition::InFlight,
            Some(&iso8601_utc(0)),
            &iso8601_utc(0),
            ProgressFidelity::Rich,
            now,
            1_000,
        ),
        SemanticStaleness::Healthy,
    );
}

#[test]
fn yielded_command_remains_protected_from_destructive_reaping() {
    assert_eq!(
        classify_semantic_staleness(
            SemanticToolCondition::Yielded,
            Some(&iso8601_utc(0)),
            &iso8601_utc(0),
            ProgressFidelity::Rich,
            10_000,
            1_000
        ),
        SemanticStaleness::Healthy,
    );
}

// A checkpoint inside the threshold is healthy regardless of tool
// condition (idle or unknown).
#[test]
fn fresh_checkpoint_is_healthy_regardless_of_tool_condition() {
    let now = 10_000;
    for tool_condition in [SemanticToolCondition::Idle, SemanticToolCondition::Unknown] {
        assert_eq!(
            classify_semantic_staleness(
                tool_condition,
                Some(&iso8601_utc(9_500)),
                &iso8601_utc(0),
                ProgressFidelity::Rich,
                now,
                1_000,
            ),
            SemanticStaleness::Healthy,
            "tool_condition={tool_condition:?}",
        );
    }
}

// A `Rich` driver whose tool condition is durably idle and whose
// checkpoint predates the threshold is stale — and this holds
// regardless of what tmux terminal signals would have said.
// `classify_semantic_staleness` never takes `window_activity` /
// `pane_current_command` as parameters, so an attached, continuously
// repainting TUI cannot mask this verdict.
#[test]
fn idle_stale_checkpoint_on_a_rich_driver_is_stale() {
    let now = 10_000;
    assert_eq!(
        classify_semantic_staleness(
            SemanticToolCondition::Idle,
            Some(&iso8601_utc(8_000)),
            &iso8601_utc(0),
            ProgressFidelity::Rich,
            now,
            1_000,
        ),
        SemanticStaleness::Stale {
            progress_at: iso8601_utc(8_000),
        },
    );
}

// A durably-unknown tool condition never reaches `Stale`, even once
// stale — there is no evidence a tool is *not* in flight, so this is
// degraded evidence, not a health verdict either way.
#[test]
fn stale_but_unknown_tool_condition_is_degraded_evidence() {
    let now = 10_000;
    assert_eq!(
        classify_semantic_staleness(
            SemanticToolCondition::Unknown,
            Some(&iso8601_utc(8_000)),
            &iso8601_utc(0),
            ProgressFidelity::Rich,
            now,
            1_000,
        ),
        SemanticStaleness::DegradedEvidence(DegradedEvidenceReason::ToolConditionUnknown),
    );
}

// No checkpoint at all (no driver event ever recorded) falls back to
// the execution's own `started_at` as the clock — fresh start is
// healthy, an old start with still no evidence is degraded.
#[test]
fn no_checkpoint_uses_started_at_as_the_fallback_clock() {
    let now = 10_000;
    assert_eq!(
        classify_semantic_staleness(
            SemanticToolCondition::Unknown,
            None,
            &iso8601_utc(9_500),
            ProgressFidelity::Rich,
            now,
            1_000,
        ),
        SemanticStaleness::Healthy,
        "a recently-started run with no checkpoint yet is still within grace",
    );
    assert_eq!(
        classify_semantic_staleness(
            SemanticToolCondition::Unknown,
            None,
            &iso8601_utc(0),
            ProgressFidelity::Rich,
            now,
            1_000,
        ),
        SemanticStaleness::DegradedEvidence(DegradedEvidenceReason::ToolConditionUnknown),
    );
}

// A driver below `Rich` fidelity is degraded evidence even when the
// tool condition durably reads idle and the checkpoint is stale — the
// local-dispatch fidelity requirement takes priority over an otherwise
// clean `Stale` read, since cadence judgement is not valid below `Rich`.
#[test]
fn fidelity_below_rich_is_degraded_evidence_even_when_idle_and_stale() {
    let now = 10_000;
    for fidelity in [ProgressFidelity::Coarse, ProgressFidelity::Minimal] {
        assert_eq!(
            classify_semantic_staleness(
                SemanticToolCondition::Idle,
                Some(&iso8601_utc(8_000)),
                &iso8601_utc(0),
                fidelity,
                now,
                1_000,
            ),
            SemanticStaleness::DegradedEvidence(DegradedEvidenceReason::FidelityBelowRich),
            "fidelity={fidelity:?}",
        );
    }
}

#[test]
fn has_activity_is_true_for_each_degraded_counter_alone_without_a_reap() {
    let setters: [fn(&mut StaleWorkerSweepOutcome); 5] = [
        |o| o.genuinely_stuck = 1,
        |o| o.terminal_probe_failed = 1,
        |o| o.tool_condition_unknown = 1,
        |o| o.fidelity_below_rich = 1,
        |o| o.dead_uncorroborated = 1,
    ];
    for set in setters {
        let mut outcome = StaleWorkerSweepOutcome::default();
        set(&mut outcome);
        assert_eq!(outcome.reaped, 0);
        assert!(
            outcome.has_activity(),
            "degraded counter alone must be activity: {outcome:?}"
        );
    }
    assert!(
        !StaleWorkerSweepOutcome::default().has_activity(),
        "an empty pass must not look like activity"
    );
}

#[test]
fn opencode_long_build_tool_call_stays_healthy_until_terminal_update() {
    use crate::driver::{AgentDriver, OpencodeBedrockDriver, ProgressSessionConfig};
    use crate::semantic_progress::next_tool_condition;
    use boss_protocol::WorkerEvent;
    use serde_json::{Value, json};

    fn acp_record(seq: u64, dir: &str, line: Value) -> Value {
        json!({
            "seq": seq,
            "ts_ms": seq * 1_000,
            "dir": dir,
            "line": line.to_string(),
            "invalid": null,
        })
    }

    let driver = OpencodeBedrockDriver::default();
    let mut session = driver
        .progress_session(&ProgressSessionConfig::default())
        .expect("opencode provides a progress session normalizer");

    let mut condition = SemanticToolCondition::Unknown;
    let started_at = iso8601_utc(0);
    let now = 10_000;
    let stale_threshold_secs = 1_800;

    // Start the ACP root session.
    assert!(
        session
            .normalize_progress_events(&acp_record(
                1,
                "to_agent",
                json!({"id": 1, "method": "session/new", "params": {"cwd": "/workspace"}}),
            ))
            .unwrap()
            .is_empty()
    );
    let start_events = session
        .normalize_progress_events(&acp_record(
            2,
            "from_agent",
            json!({"id": 1, "result": {"sessionId": "root"}}),
        ))
        .unwrap();
    assert!(matches!(start_events.as_slice(), [WorkerEvent::SessionStart { .. }]));
    for event in &start_events {
        condition = next_tool_condition(event, condition);
    }
    assert_eq!(condition, SemanticToolCondition::Unknown);

    // A long-running Bazel shell call begins -> PreToolUse -> InFlight -> Healthy.
    for (seq, call_id, terminal_status) in [(3, "build-ok", "completed"), (10, "build-fail", "failed")] {
        let pre_events = session
            .normalize_progress_events(&acp_record(
                seq,
                "from_agent",
                json!({
                    "method": "session/update",
                    "params": {
                        "sessionId": "root",
                        "update": {
                            "sessionUpdate": "tool_call",
                            "toolCallId": call_id,
                            "title": "bash",
                            "status": "in_progress",
                            "rawInput": {"command": "bazel build //...", "timeout": 7200000}
                        }
                    }
                }),
            ))
            .unwrap();
        assert!(
            matches!(pre_events.as_slice(), [WorkerEvent::PreToolUse { tool_name, .. }] if tool_name == "Bash"),
            "expected PreToolUse for {call_id}, got {pre_events:?}"
        );
        for event in &pre_events {
            condition = next_tool_condition(event, condition);
        }
        assert_eq!(condition, SemanticToolCondition::InFlight);
        assert_eq!(
            classify_semantic_staleness(
                condition,
                Some(&started_at),
                &started_at,
                ProgressFidelity::Rich,
                now,
                stale_threshold_secs,
            ),
            SemanticStaleness::Healthy,
        );

        // An intermediate in_progress update without rawInput emits no event
        // and leaves the tool in flight.
        let update_events = session
            .normalize_progress_events(&acp_record(
                seq + 1,
                "from_agent",
                json!({
                    "method": "session/update",
                    "params": {
                        "sessionId": "root",
                        "update": {
                            "sessionUpdate": "tool_call_update",
                            "toolCallId": call_id,
                            "status": "in_progress"
                        }
                    }
                }),
            ))
            .unwrap();
        assert!(
            update_events.is_empty(),
            "expected intermediate update for {call_id} to stay silent, got {update_events:?}"
        );
        assert_eq!(condition, SemanticToolCondition::InFlight);
        assert_eq!(
            classify_semantic_staleness(
                condition,
                Some(&started_at),
                &started_at,
                ProgressFidelity::Rich,
                now,
                stale_threshold_secs,
            ),
            SemanticStaleness::Healthy,
        );

        // Terminal update (completed or failed) -> PostToolUse -> Idle.
        let post_events = session
            .normalize_progress_events(&acp_record(
                seq + 2,
                "from_agent",
                json!({
                    "method": "session/update",
                    "params": {
                        "sessionId": "root",
                        "update": {
                            "sessionUpdate": "tool_call_update",
                            "toolCallId": call_id,
                            "status": terminal_status,
                            "rawOutput": {"output": "done", "metadata": {"exit": if terminal_status == "failed" { 1 } else { 0 }}}
                        }
                    }
                }),
            ))
            .unwrap();
        assert!(
            matches!(post_events.as_slice(), [WorkerEvent::PostToolUse { tool_name, .. }] if tool_name == "Bash"),
            "expected PostToolUse for {call_id} ({terminal_status}), got {post_events:?}"
        );
        for event in &post_events {
            condition = next_tool_condition(event, condition);
        }
        assert_eq!(condition, SemanticToolCondition::Idle);
        assert_eq!(
            classify_semantic_staleness(
                condition,
                Some(&started_at),
                &started_at,
                ProgressFidelity::Rich,
                now,
                stale_threshold_secs,
            ),
            SemanticStaleness::Stale {
                progress_at: started_at.clone(),
            },
        );
    }
}
