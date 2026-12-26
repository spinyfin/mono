//! Diagnostic warning for a silent driver, between tool calls or inside one
//! that has outlived [`OPEN_TOOL_HANG_LIMIT_SECS`].
//!
//! Thresholds come from the October 2026 driver timing sample documented in
//! worker-liveness-contract.md. The diagnostic itself is non-destructive;
//! `hung_wait_probe` escalates and recovers a worker only after repeated
//! wait-probe delivery failures when `hung_wait_probe_retry_escalate` is on.

use crate::driver::ProgressFidelity;
use crate::semantic_progress::{SemanticProgressCheckpoint, SemanticToolCondition, SemanticTurnCondition};
use boss_protocol::{LiveWorkerState, WorkerActivity};

pub const FIRST_RESPONSE_SECS: i64 = 600;
pub const NEXT_RESPONSE_SECS: i64 = 900;
/// Silence after which a foreground call still in flight is asked about. Over
/// twice the longest tool call in the timing sample (2,991 seconds), and equal
/// to the longest wait a worker can declare in one go.
pub const OPEN_TOOL_HANG_LIMIT_SECS: i64 = 2 * 60 * 60;

/// Threshold (seconds) before a silent in-turn worker is flagged as hung.
pub fn hang_threshold_secs(checkpoint: Option<&SemanticProgressCheckpoint>, signals: HungSignals) -> i64 {
    let yielded = checkpoint.is_some_and(|c| c.tool_condition == SemanticToolCondition::Yielded);
    if yielded || signals.tool_completed_since_prompt {
        NEXT_RESPONSE_SECS
    } else {
        FIRST_RESPONSE_SECS
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct HungSignals {
    pub held: bool,
    pub has_active_wait: bool,
    pub has_blocking_tool_poll: bool,
    pub tool_completed_since_prompt: bool,
    /// The `bounded_tool_hang_probe` flag: ask about a foreground call that
    /// has been silent past [`OPEN_TOOL_HANG_LIMIT_SECS`].
    pub bound_open_tools: bool,
}

pub fn hung_since(
    state: &LiveWorkerState,
    checkpoint: Option<&SemanticProgressCheckpoint>,
    fidelity: ProgressFidelity,
    signals: HungSignals,
    now: i64,
) -> Option<String> {
    let threshold = hang_threshold_secs(checkpoint, signals);
    let checkpoint = checkpoint?;
    let yielded = checkpoint.tool_condition == SemanticToolCondition::Yielded;
    if signals.held
        || signals.has_active_wait
        || signals.has_blocking_tool_poll
        || state.wait_reason.is_some()
        || state.activity != WorkerActivity::Working
    {
        return None;
    }
    // A call in flight is healthy only up to a limit, whatever the driver's
    // fidelity and even if a restart lost the turn state. This only ever leads
    // to a question; the stale-worker reap still treats the call as busy.
    if signals.bound_open_tools && checkpoint.tool_condition == SemanticToolCondition::InFlight {
        let since = boss_engine_utils::iso8601::parse_iso8601_to_epoch(&checkpoint.progress_at)?;
        return (now.saturating_sub(since) >= OPEN_TOOL_HANG_LIMIT_SECS).then(|| checkpoint.progress_at.clone());
    }
    if state.current_tool.is_some() && !yielded {
        return None;
    }
    if checkpoint.turn_condition != SemanticTurnCondition::InTurn {
        return None;
    }
    // Yielded commands stay protected from destructive stale-worker reaping.
    // For this warning only, control has returned to the model. The shared
    // classifier uses a strict cutoff; subtract one second for this inclusive boundary.
    match crate::stale_worker_sweep::classify_semantic_staleness(
        if yielded {
            SemanticToolCondition::Idle
        } else {
            checkpoint.tool_condition
        },
        Some(&checkpoint.progress_at),
        &checkpoint.progress_at,
        fidelity,
        now,
        threshold - 1,
    ) {
        crate::stale_worker_sweep::SemanticStaleness::Stale { progress_at } => Some(progress_at),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_prompt_resets_the_completed_tool_threshold() {
        use crate::live_worker_state::LiveWorkerStateRegistry;
        use boss_protocol::WorkerEvent;
        let registry = LiveWorkerStateRegistry::new();
        registry.register_spawn(1, "run", "codex", 0, None);
        registry.apply_event(
            1,
            &WorkerEvent::PostToolUse {
                session_id: "s".into(),
                tool_name: "Bash".into(),
                tool_input: serde_json::Value::Null,
                tool_response: serde_json::Value::Null,
            },
        );
        assert!(registry.tool_completed_since_prompt(1));
        let watermark = registry.activity_watermark_for_run("run");
        assert!(watermark.is_some());
        registry.apply_event(
            1,
            &WorkerEvent::UserPromptSubmit {
                session_id: "s".into(),
                prompt: "next".into(),
            },
        );
        assert!(!registry.tool_completed_since_prompt(1));
        assert_eq!(registry.activity_watermark_for_run("run"), watermark);
        registry.apply_hook_event(
            1,
            crate::live_worker_state::HookOrigin {
                ingress_seq: None,
                from_subagent: true,
                observed_at_ms: None,
            },
            &WorkerEvent::PostToolUse {
                session_id: "child".into(),
                tool_name: "Bash".into(),
                tool_input: serde_json::Value::Null,
                tool_response: serde_json::Value::Null,
            },
        );
        assert!(!registry.tool_completed_since_prompt(1));
    }

    #[test]
    fn yielded_result_waits_for_model_but_next_poll_is_exempt() {
        use crate::live_worker_state::LiveWorkerStateRegistry;
        use boss_protocol::WorkerEvent;
        let registry = LiveWorkerStateRegistry::new();
        registry.register_spawn(1, "run", "codex", 0, None);
        registry.apply_event(
            1,
            &WorkerEvent::PreToolUse {
                session_id: "s".into(),
                tool_name: "Bash".into(),
                tool_input: serde_json::Value::Null,
            },
        );
        registry.apply_event(
            1,
            &WorkerEvent::ToolPoll {
                session_id: "s".into(),
                awaiting_model: true,
            },
        );
        let mut checkpoint = registry.semantic_progress_for_slot(1).unwrap();
        assert_eq!(checkpoint.tool_condition, SemanticToolCondition::Yielded);
        checkpoint.progress_at = crate::live_worker_state::iso8601_utc(1000);
        let now = 1000;
        assert!(
            hung_since(
                &registry.get(1).unwrap(),
                Some(&checkpoint),
                ProgressFidelity::Rich,
                HungSignals {
                    tool_completed_since_prompt: registry.tool_completed_since_prompt(1),
                    ..Default::default()
                },
                now + 899
            )
            .is_none()
        );
        assert!(
            hung_since(
                &registry.get(1).unwrap(),
                Some(&checkpoint),
                ProgressFidelity::Rich,
                HungSignals {
                    tool_completed_since_prompt: registry.tool_completed_since_prompt(1),
                    ..Default::default()
                },
                now + 900
            )
            .is_some()
        );
        registry.apply_event(
            1,
            &WorkerEvent::ToolPoll {
                session_id: "s".into(),
                awaiting_model: false,
            },
        );
        assert!(
            hung_since(
                &registry.get(1).unwrap(),
                registry.semantic_progress_for_slot(1).as_ref(),
                ProgressFidelity::Rich,
                HungSignals {
                    tool_completed_since_prompt: registry.tool_completed_since_prompt(1),
                    ..Default::default()
                },
                now + 900
            )
            .is_none()
        );
    }

    #[test]
    fn actual_model_output_clears_a_warning_without_balancing_a_running_tool() {
        use crate::live_worker_state::LiveWorkerStateRegistry;
        use boss_protocol::WorkerEvent;
        let registry = LiveWorkerStateRegistry::new();
        registry.register_spawn(1, "run", "codex", 0, None);
        registry.seed_semantic_progress(
            1,
            &SemanticProgressCheckpoint {
                progress_at: crate::live_worker_state::iso8601_utc(1000),
                tool_condition: SemanticToolCondition::Idle,
                turn_condition: SemanticTurnCondition::InTurn,
            },
        );
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let classify = || {
            hung_since(
                &registry.get(1).unwrap(),
                registry.semantic_progress_for_slot(1).as_ref(),
                ProgressFidelity::Rich,
                HungSignals {
                    tool_completed_since_prompt: registry.tool_completed_since_prompt(1),
                    ..Default::default()
                },
                now,
            )
        };
        assert!(classify().is_some());
        registry.apply_event(1, &WorkerEvent::ModelProgress { session_id: "s".into() });
        assert!(classify().is_none());
        registry.apply_event(
            1,
            &WorkerEvent::PreToolUse {
                session_id: "s".into(),
                tool_name: "Bash".into(),
                tool_input: serde_json::Value::Null,
            },
        );
        registry.apply_event(1, &WorkerEvent::ModelProgress { session_id: "s".into() });
        assert_eq!(
            registry.semantic_progress_for_slot(1).unwrap().tool_condition,
            SemanticToolCondition::InFlight
        );
        assert_eq!(registry.get(1).unwrap().current_tool.as_deref(), Some("Bash"));
    }

    #[test]
    fn warns_at_the_measured_boundary_and_protects_tools_and_waits() {
        let mut state = LiveWorkerState::new_spawning(1, "run", "model", 0, None);
        state.activity = WorkerActivity::Working;
        let mut checkpoint = SemanticProgressCheckpoint {
            progress_at: crate::live_worker_state::iso8601_utc(1000),
            tool_condition: SemanticToolCondition::Idle,
            turn_condition: SemanticTurnCondition::InTurn,
        };
        let classify = |state: &LiveWorkerState, checkpoint: &SemanticProgressCheckpoint, completed, now| {
            hung_since(
                state,
                Some(checkpoint),
                ProgressFidelity::Rich,
                HungSignals {
                    tool_completed_since_prompt: completed,
                    ..Default::default()
                },
                now,
            )
        };
        assert!(classify(&state, &checkpoint, false, 1599).is_none());
        assert!(classify(&state, &checkpoint, false, 1600).is_some());
        assert!(classify(&state, &checkpoint, true, 1899).is_none());
        assert!(classify(&state, &checkpoint, true, 1900).is_some());
        checkpoint.tool_condition = SemanticToolCondition::InFlight;
        assert!(classify(&state, &checkpoint, true, 10000).is_none());
        checkpoint.tool_condition = SemanticToolCondition::Idle;
        state.wait_reason = Some("long build".into());
        assert!(classify(&state, &checkpoint, true, 10000).is_none());
        state.wait_reason = None;
        assert!(
            hung_since(
                &state,
                Some(&checkpoint),
                ProgressFidelity::Rich,
                HungSignals {
                    held: true,
                    tool_completed_since_prompt: true,
                    ..Default::default()
                },
                10000,
            )
            .is_none()
        );
        assert!(
            hung_since(
                &state,
                Some(&checkpoint),
                ProgressFidelity::Rich,
                HungSignals {
                    has_active_wait: true,
                    tool_completed_since_prompt: true,
                    ..Default::default()
                },
                10000,
            )
            .is_none()
        );
        assert!(
            hung_since(
                &state,
                Some(&checkpoint),
                ProgressFidelity::Rich,
                HungSignals {
                    has_blocking_tool_poll: true,
                    tool_completed_since_prompt: true,
                    ..Default::default()
                },
                10000,
            )
            .is_none()
        );
        checkpoint.progress_at = crate::live_worker_state::iso8601_utc(9999);
        assert!(classify(&state, &checkpoint, true, 10000).is_none());
        checkpoint.turn_condition = SemanticTurnCondition::Ended;
        assert!(classify(&state, &checkpoint, true, 20000).is_none());
    }
}
