//! A delivery token identifies an observed idle boundary, not a display label.
use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitResumeToken {
    progress_at: Option<String>,
    main_activity_seq: Option<u64>,
    stop_seq: Option<u64>,
}

impl LiveWorkerStateRegistry {
    /// Restored semantic checkpoints count as observations. Unknown turns,
    /// permission prompts, active tools, and held slots never authorize a wake.
    pub fn wait_resume_token(&self, run_id: &str) -> Option<WaitResumeToken> {
        let guard = self.inner.lock().expect("registry mutex poisoned");
        let mut entries = guard.values().filter(|entry| entry.state.run_id == run_id);
        let entry = entries.next()?;
        if entries.next().is_some()
            || entry.state.activity.is_terminal()
            || entry.state.held
            || entry.meta.blocking_prompt_pending
            || entry.meta.semantic_turn_condition != SemanticTurnCondition::Ended
            || entry.meta.semantic_tool_condition != SemanticToolCondition::Idle
        {
            return None;
        }
        Some(WaitResumeToken {
            progress_at: entry.meta.semantic_progress_at.clone(),
            main_activity_seq: entry.meta.last_main_activity_seq,
            stop_seq: entry.meta.last_stop_seq,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_idle_ended_checkpoint_authorizes_a_fallback() {
        for (turn, tool, allowed) in [
            (SemanticTurnCondition::Ended, SemanticToolCondition::Idle, true),
            (SemanticTurnCondition::InTurn, SemanticToolCondition::Idle, false),
            (SemanticTurnCondition::Ended, SemanticToolCondition::InFlight, false),
            (SemanticTurnCondition::Ended, SemanticToolCondition::Yielded, false),
            (SemanticTurnCondition::Unknown, SemanticToolCondition::Idle, false),
        ] {
            let states = LiveWorkerStateRegistry::new();
            states.register_spawn(1, "run", "codex", 0, None);
            states.seed_semantic_progress(
                1,
                &SemanticProgressCheckpoint {
                    progress_at: "2026-12-18T05:33:31Z".into(),
                    tool_condition: tool,
                    turn_condition: turn,
                },
            );
            assert_eq!(
                states.wait_resume_token("run").is_some(),
                allowed,
                "{turn:?} / {tool:?}"
            );
        }
    }

    #[test]
    fn a_permission_prompt_never_authorizes_a_wait_fallback() {
        let states = LiveWorkerStateRegistry::new();
        states.register_spawn(1, "run", "claude", 0, None);
        states.apply_event(
            1,
            &boss_protocol::WorkerEvent::Stop {
                session_id: "s".into(),
                stop_reason: boss_protocol::StopReason::Completed,
                stop_hook_active: false,
            },
        );
        assert!(states.wait_resume_token("run").is_some());
        states.apply_event(
            1,
            &boss_protocol::WorkerEvent::Notification {
                session_id: "s".into(),
                message: "Claude needs your permission to use Bash".into(),
            },
        );
        assert!(states.wait_resume_token("run").is_none());
    }
}
