//! Whether an idle-looking slot is proof that its turn ended.
//!
//! A cancelled turn on some drivers (Grok, Agy) produces no `Stop` hook. The
//! engine watches the driver's own session record for the cancellation
//! instead, and if none appears within the settle window it synthesizes a
//! `Stop` so the slot cannot pin at `Working` forever
//! ([`boss_engine_runtime::interrupt_recovery`]).
//!
//! That fallback is a guess made for liveness. An interrupt that never took
//! looks exactly the same as one whose record went missing, so the idle slot
//! it leaves behind must not be read back as confirmation that the interrupt
//! worked. This module keeps the two apart:
//!
//! * a pane that visibly still runs its turn vetoes the synthesized `Stop`;
//! * otherwise the run is remembered as "idle on no evidence" until the
//!   driver reports something real, and [`ServerState::slot_turn_ended`]
//!   refuses to treat that idleness as a confirmed turn end.

use std::collections::HashSet;
use std::sync::Mutex;

use boss_engine_runtime::interrupt_recovery::InterruptRecoveryOutcome;
use boss_protocol::{StopReason, WorkerEvent};

use super::ServerState;

/// Runs whose slot was last parked by a synthesized `Stop`.
#[derive(Debug, Default)]
pub(super) struct UnprovenTurnEnds(Mutex<HashSet<String>>);

impl UnprovenTurnEnds {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn mark(&self, run_id: &str) {
        self.lock().insert(run_id.to_owned());
    }

    pub(super) fn forget(&self, run_id: &str) {
        self.lock().remove(run_id);
    }

    fn contains(&self, run_id: &str) -> bool {
        self.lock().contains(run_id)
    }

    /// A real, current main-session event replaces the guess.
    ///
    /// Only an event the live-state reducer actually applied counts. A stale
    /// hook describes a state the worker already left, and a subagent's hook
    /// says nothing about the main session's turn. `ToolPoll` and
    /// `ModelProgress` are progress-only: they leave activity untouched, so
    /// treating them as proof would let a still-running worker's own output
    /// turn a synthesized idle into a confirmed turn end. The synthesized
    /// `Stop` travels the same path and must not clear the mark it was
    /// dispatched with; a notification says nothing about the turn.
    pub(super) fn observe_event(&self, run_id: &str, event: &WorkerEvent, applied: bool, from_subagent: bool) {
        if !applied || from_subagent {
            return;
        }
        let real_turn_evidence = matches!(
            event,
            WorkerEvent::SessionStart { .. }
                | WorkerEvent::UserPromptSubmit { .. }
                | WorkerEvent::PreToolUse { .. }
                | WorkerEvent::PostToolUse { .. }
                | WorkerEvent::PostToolBatch { .. }
                | WorkerEvent::Stop {
                    stop_reason: StopReason::Completed | StopReason::AwaitingInput | StopReason::Other,
                    ..
                }
                | WorkerEvent::SessionEnd { .. }
        );
        if real_turn_evidence {
            self.forget(run_id);
        }
    }
}

/// What a worker's screen says about its turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PaneTurn {
    /// One of the driver's busy markers is on screen.
    Running,
    /// The driver's prompt is on screen and no busy marker is.
    Ended,
    /// The screen could not be read, or shows neither.
    Unknown,
}

impl ServerState {
    /// Whether `run_id`'s slot is at its prompt on evidence, as opposed to
    /// having been parked there by a timeout.
    pub(super) async fn slot_turn_ended(&self, run_id: &str, slot_id: u8) -> bool {
        self.pane_typed_input_activity(slot_id)
            .is_some_and(boss_protocol::WorkerActivity::accepts_typed_input)
            && (!self.unproven_turn_ends.contains(run_id)
                || !self
                    .feature_flags
                    .is_enabled(boss_feature_flags::OBSERVED_TURN_END_CONFIRMATION_FLAG)
                || self.pane_text_shows_turn_ended(run_id).await)
    }

    /// Decide whether interrupt recovery may park the slot, recording how
    /// much the resulting turn end is worth. See the module docs.
    pub(super) async fn admit_recovered_turn_end(&self, run_id: &str, outcome: InterruptRecoveryOutcome) -> bool {
        let observed = match outcome {
            InterruptRecoveryOutcome::Observed => true,
            _ if !self
                .feature_flags
                .is_enabled(boss_feature_flags::OBSERVED_TURN_END_CONFIRMATION_FLAG) =>
            {
                return true;
            }
            _ => match self.pane_turn(run_id).await {
                // Keep the mark while the post-veto observer watches for a
                // late cancellation. It has no effect on `slot_turn_ended`
                // while the slot is Working, and a real driver event clears
                // it through `observe_event`.
                PaneTurn::Running => {
                    self.unproven_turn_ends.mark(run_id);
                    return false;
                }
                PaneTurn::Ended => true,
                PaneTurn::Unknown => false,
            },
        };
        if observed {
            self.unproven_turn_ends.forget(run_id);
        } else {
            self.unproven_turn_ends.mark(run_id);
        }
        true
    }

    /// Whether a post-veto recovery observer should keep watching `run_id`.
    ///
    /// A real driver event clears the unproven mark, and teardown forgets it.
    /// Either means this observer no longer owns the run's turn-end verdict,
    /// so it must not later dispatch a synthesized `Stop` over that evidence.
    pub(super) fn interrupt_recovery_should_continue(&self, run_id: &str) -> bool {
        self.worker_registry.slot_for_run(run_id).is_some()
            && !self.execution_is_terminal(run_id)
            && self.unproven_turn_ends.contains(run_id)
    }

    /// Whether the worker pane for `run_id` positively shows that its turn
    /// is over.
    ///
    /// The second, independent read of "did the turn end" — the same literals
    /// the app's pane monitor screen-scrapes.
    ///
    /// A `true` here is a **positive** reading, never merely an absence of
    /// evidence: the pane must show one of the driver's prompt prefixes *and*
    /// none of its busy markers. Answering `true` on an empty or unreadable
    /// capture is the same class of mistake as reporting a probe delivered
    /// because a successful `send-keys` returned `Ok` — it would have the
    /// engine typing into a turn that never stopped, which is exactly what
    /// confirming exists to prevent. So every uncertainty answers `false`:
    ///
    /// * a pane with no tmux identity has no capture path here, so the
    ///   live-activity signal decides alone;
    /// * a driver that declares no pane-monitor spec, no busy markers, or no
    ///   prompt prefixes — there is nothing to read positively;
    /// * a capture that fails, or comes back blank.
    pub(crate) async fn pane_text_shows_turn_ended(&self, run_id: &str) -> bool {
        self.pane_turn(run_id).await == PaneTurn::Ended
    }

    /// Whether the worker's own TUI shows submitted text it has not yet given
    /// to the model. `false` when the pane cannot be read.
    pub(super) async fn pane_shows_queued_input(&self, run_id: &str) -> bool {
        self.capture_driver_pane(run_id)
            .await
            .is_some_and(|(driver, text)| driver.pane_shows_queued_input(&text))
    }

    async fn pane_turn(&self, run_id: &str) -> PaneTurn {
        let Some((driver, text)) = self.capture_driver_pane(run_id).await else {
            return PaneTurn::Unknown;
        };
        let Some(spec) = driver.pane_monitor_spec() else {
            return PaneTurn::Unknown;
        };
        if spec.busy_markers.is_empty() || spec.prompt_prefixes.is_empty() {
            return PaneTurn::Unknown;
        }
        let lowered = text.to_lowercase();
        if spec
            .busy_markers
            .iter()
            .any(|marker| lowered.contains(&marker.to_lowercase()))
        {
            return PaneTurn::Running;
        }
        let at_prompt = text.lines().any(|line| {
            spec.prompt_prefixes
                .iter()
                .any(|prefix| line.trim_start().starts_with(prefix))
        });
        if at_prompt { PaneTurn::Ended } else { PaneTurn::Unknown }
    }

    async fn capture_driver_pane(
        &self,
        run_id: &str,
    ) -> Option<(std::sync::Arc<dyn boss_engine_driver::AgentDriver>, String)> {
        let session_name = self.worker_registry.pane_for_run(run_id)?.tmux_session_name?;
        let driver = boss_engine_completion::driver_transcript::driver_for_spawned_execution(&self.work_db, run_id)?;
        let tmux = self.tmux_for_pane_delivery(run_id).ok()?;
        let text = tmux.capture_pane(&session_name).await.ok()?;
        (!text.trim().is_empty()).then_some((driver, text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stop(stop_reason: StopReason) -> WorkerEvent {
        WorkerEvent::Stop {
            session_id: "s".to_owned(),
            stop_hook_active: false,
            stop_reason,
        }
    }

    #[test]
    fn a_synthesized_stop_keeps_its_own_mark_and_a_real_boundary_clears_it() {
        let ends = UnprovenTurnEnds::default();
        ends.mark("run");
        ends.observe_event("run", &stop(StopReason::Interrupted), true, false);
        assert!(ends.contains("run"));
        ends.observe_event("other", &stop(StopReason::Completed), true, false);
        assert!(ends.contains("run"), "another run's boundary proves nothing here");
        ends.observe_event("run", &stop(StopReason::Completed), true, false);
        assert!(!ends.contains("run"));
    }

    #[test]
    fn only_applied_current_main_session_events_clear_the_mark() {
        let ends = UnprovenTurnEnds::default();
        let progress = |ends: &UnprovenTurnEnds, event: &WorkerEvent| {
            ends.mark("run");
            ends.observe_event("run", event, true, false);
            assert!(ends.contains("run"), "{event:?} is not turn-end evidence");
        };
        progress(
            &ends,
            &WorkerEvent::ToolPoll {
                session_id: "s".into(),
                awaiting_model: true,
            },
        );
        progress(&ends, &WorkerEvent::ModelProgress { session_id: "s".into() });
        progress(
            &ends,
            &WorkerEvent::Notification {
                session_id: "s".into(),
                message: "idle".into(),
            },
        );
        ends.mark("run");
        ends.observe_event("run", &stop(StopReason::Completed), false, false);
        assert!(ends.contains("run"), "a stale or unapplied event proves nothing");
        ends.observe_event("run", &stop(StopReason::Completed), true, true);
        assert!(
            ends.contains("run"),
            "a subagent event proves nothing about the main session"
        );
    }
}
