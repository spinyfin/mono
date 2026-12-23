//! Detection of unobserved tools: a Codex `command_execution` item whose
//! start record (`item.started` on the stdout dialect, a rollout
//! `function_call`/`custom_tool_call`) was observed but no matching
//! completion (`item.completed` / `function_call_output`) ever arrived
//! before the turn boundary, or an Antigravity `PreToolUse` with no
//! matching `PostToolUse` at that conversation's idle `Stop`. Reproduced for
//! Codex in probe 6 of the exit-code investigation: a shell command that
//! outlives the model's chosen `yield_time_ms` with no further polling leaves
//! `turn.completed` firing (and `codex exec` exiting 0) with no completion
//! record for the command anywhere.
//!
//! Progress-session normalisers detect the gap structurally — they already
//! correlate start/complete pairs to emit `PreToolUse`/`PostToolUse` — and
//! surface it as a `WorkerEvent::Notification` carrying
//! [`boss_engine_driver::codex::UNOBSERVED_COMMAND_MARKER`] ahead of the
//! `Stop` it precedes in the same normalised batch. The dispatcher in
//! `app/worker_events.rs` stages it here (mirroring
//! [`crate::proposal_channel_error`]'s staging pattern); `on_stop_inner`
//! consumes the staged state to file an attention item AND to refuse the
//! worker's `no-changes-needed` ("validation passed, nothing to do") claim.
//! Under the default `native_command_waiting` policy, pending commands are
//! still staged even while a declared wait (`boss propose wait`) is active:
//! a declared wait provides liveness protection only, not evidence of
//! command completion. The legacy declared-wait exemption (skipping staging
//! while a wait is active) applies only when `native_command_waiting` is
//! disabled and `end_turn_while_waiting` is enabled. See
//! `WorkerCompletionHandler::stage_unobserved_command`.
//!
//! The gate is read-and-clear for every driver (Codex and Antigravity alike). An
//! unobserved tool means Boss never actually confirmed that tool's outcome,
//! so a downstream claim resting on it is unconfirmed, not verified.
//!
//! The one exception is an Antigravity `run_command` that is still running:
//! while the `agy_running_commands_persist_no_op_block` flag is on it keeps
//! refusing until its `PostToolUse` (or a `PostToolUseFailure`) arrives.

use std::collections::HashMap;
use std::sync::Mutex;

pub use boss_engine_storage_values::attention_kinds::UNOBSERVED_COMMAND_ATTENTION_KIND;

pub use boss_engine_storage_values::attention_kinds::UNOBSERVED_COMMAND_OVERFLOW_ATTENTION_KIND;

/// Bound on distinct commands kept in the per-execution **audit trail**
/// (the list [`UnobservedCommandTracker::list`] returns for attention-item
/// filing) — caps a pathological run that abandons an unbounded number of
/// *distinct* commands rather than growing that list without limit. This is
/// a whole-session-lifetime bound on record-keeping, not a turn bound: 50
/// distinct abandoned commands across an entire multi-turn Codex session is
/// already a deeply pathological run, so the original sizing holds — what
/// was wrong (see [`UnobservedCommandTracker`]) was never this cap, it was
/// letting the list's mere non-emptiness gate `no-changes-needed` forever.
/// Hitting this cap no longer degrades that gate at all (`unresolved` below
/// is tracked independently of it) — it only stops growing the audit trail,
/// and does so loudly: [`RecordOutcome::CapExceeded`] is logged at `error`
/// and counted on [`CODEX_UNOBSERVED_COMMAND_OVERFLOW`] by the caller in
/// `app/worker_events.rs`, and [`UnobservedCommandTracker::overflowed`]
/// drives a dedicated, one-time attention item filed by
/// `detect_and_file_unobserved_command_overflow` in `completion/worker_signals.rs`.
pub const MAX_COMMANDS_PER_EXECUTION: usize = 50;

/// Outcome of [`UnobservedCommandTracker::record`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordOutcome {
    /// Newly added to the audit trail. Arms the completion-gate signal
    /// (`unresolved`) — this is a genuine abandonment the gate has not yet
    /// acted on.
    Staged,
    /// The same command text is already in the audit trail for this
    /// execution — most commonly the same cumulative signal re-observed
    /// (e.g. a duplicate hook delivery), but also reached if a later turn
    /// abandons a command with identical text to one already recorded. Does
    /// NOT arm the completion-gate signal: a redelivered notification for an
    /// abandonment the gate has already consumed must not spuriously refuse
    /// a later, genuinely clean turn's `no-changes-needed` claim. The
    /// trade-off this accepts: a command abandoned again on a later turn,
    /// using text identical to an earlier abandonment, will not re-arm the
    /// gate either — the audit trail cannot distinguish "redelivery" from
    /// "genuine re-abandonment" on command text alone.
    Duplicate,
    /// [`MAX_COMMANDS_PER_EXECUTION`] was already reached; the command is
    /// NOT added to the audit trail. The completion-gate signal
    /// (`unresolved`) is still set — overflowing the audit trail must never
    /// silently weaken the `no-changes-needed` refusal it feeds.
    CapExceeded,
}

/// One-shot gate signal: the calls abandoned since the gate last read it.
#[derive(Debug, Default)]
struct UnresolvedCalls {
    calls: Vec<String>,
    overflow: usize,
}

impl UnresolvedCalls {
    /// Holds at most [`MAX_COMMANDS_PER_EXECUTION`] names and counts the rest.
    fn push(&mut self, command: &str) {
        if self.calls.len() < MAX_COMMANDS_PER_EXECUTION {
            self.calls.push(command.to_owned());
        } else {
            self.overflow = self.overflow.saturating_add(1);
        }
    }
}

/// Per-execution state. Independent views over the same abandoned-command
/// stream, because they answer different questions with different
/// lifetimes:
///
/// - `commands` is the permanent, capped **audit trail** — every distinct
///   abandoned command this execution has ever left unobserved, for
///   [`crate::WorkerCompletionHandler::detect_and_file_unobserved_command_signal`]
///   to file (once) as an attention item. It never clears and is bounded by
///   [`MAX_COMMANDS_PER_EXECUTION`].
/// - `unresolved` is the **completion-gate signal**: the calls abandoned since
///   the gate last consumed it, non-empty exactly when it is armed. A full
///   audit trail does not stop it arming; it holds at most
///   [`MAX_COMMANDS_PER_EXECUTION`] names and counts overflow in
///   `unresolved_overflow`. See
///   [`UnobservedCommandTracker::take_unresolved_with_overflow`].
/// - `active_commands` are started Antigravity `run_command` calls that have
///   not yet received a matching `PostToolUse`. Unlike `unresolved`, they are
///   not cleared on read while persistence is enabled; they stay until
///   [`UnobservedCommandTracker::resolve_active`] removes them.
/// - `proposal_needs_observation` schedules recovery of an abandoned submission,
///   even when its command text was already recorded or the audit trail is full.
#[derive(Debug, Default)]
struct ExecutionState {
    commands: Vec<String>,
    unresolved: UnresolvedCalls,
    active_commands: Vec<String>,
    overflowed: bool,
    proposal_needs_observation: bool,
}

/// In-memory `execution_id → unobserved tools` staging map. Populated by
/// the worker-event dispatcher in `app/worker_events.rs` when a
/// `WorkerEvent::Notification` carries
/// [`boss_engine_driver::codex::UNOBSERVED_COMMAND_MARKER`]; read by
/// [`crate::WorkerCompletionHandler`]'s unobserved-tool pass
/// (the permanent audit trail, via [`Self::list`]) and its `no-changes-needed`
/// refusal gate (via [`Self::consume_unresolved`], read-and-clear).
///
/// **Why this is two views, not [`crate::proposal_channel_error::ProposalChannelErrorTracker`]'s
/// single accumulate-forever slot.** The Codex driver now runs a long-lived
/// multi-turn session (`tools/boss/docs/designs/codex-as-a-first-class-agent-driver.md`),
/// and it emits a `WorkerEvent::Stop` at *every* turn boundary
/// (`tools/boss/engine/driver/src/codex/progress.rs`'s `task_complete` /
/// `turn_aborted` arms), not once at process exit. The old reasoning — "did
/// this execution ever leave a command unobserved?" only ever gets more
/// true, never less" — was sound only when a run had exactly one `Stop`: in
/// that world "ever" and "as of the terminal Stop" were the same question.
/// Under a session with many `Stop`s it stopped being the same question: an
/// abandoned command staged on turn 1 made `has_any` (the old, single-view
/// API this replaced) permanently `true`, so it refused *every* later
/// `no-changes-needed` claim for the rest of the run — turns 2..N included,
/// however cleanly they completed, and with no way for the run to ever
/// recover trust.
///
/// The corrected question the gate must ask is scoped to what it can
/// actually vouch for: "has this run left a command unobserved *since the
/// gate last acted on that fact*?" The first `no-changes-needed` claim after
/// an abandonment is still correctly refused — Boss cannot confirm that
/// command's outcome, so it falls through to the normal produce-a-PR nudge,
/// exactly as before. What no longer happens is every *subsequent*,
/// unrelated claim inheriting that same refusal for the rest of the session.
/// This does not soften the refusal condition itself (still: an
/// unconfirmed command makes the immediately-following no-op claim
/// untrustworthy) — it only fixes which claims that condition reaches; the
/// condition itself is unchanged. The permanent audit trail (`commands`,
/// filed as attention items) is
/// unaffected and keeps every abandonment visible to a human reviewer for
/// the life of the run, regardless of how many times the gate has since
/// reset.
#[derive(Debug, Default)]
pub struct UnobservedCommandTracker {
    inner: Mutex<HashMap<String, ExecutionState>>,
}

impl UnobservedCommandTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Stage one abandoned command for `execution_id`. Arms
    /// [`Self::consume_unresolved`] for this execution on
    /// [`RecordOutcome::Staged`] and [`RecordOutcome::CapExceeded`] — both
    /// are a genuine abandonment the gate has not yet acted on, and the gate
    /// signal is uncapped so [`RecordOutcome::CapExceeded`] must never weaken
    /// it. Deliberately does NOT arm the gate on [`RecordOutcome::Duplicate`]:
    /// the audit trail never clears, so a redelivered notification for an
    /// abandonment the gate already consumed would otherwise spuriously
    /// refuse a later, genuinely clean turn's `no-changes-needed` claim —
    /// see [`RecordOutcome::Duplicate`]'s doc for the trade-off this accepts.
    /// Appends to the capped audit trail unless the command text is already
    /// present or [`MAX_COMMANDS_PER_EXECUTION`] is reached.
    pub fn record(&self, execution_id: &str, command: &str) -> RecordOutcome {
        let mut guard = self.inner.lock().expect("UnobservedCommandTracker mutex poisoned");
        let state = guard.entry(execution_id.to_owned()).or_default();
        // Independent of audit deduplication: the same proposal retry can
        // be abandoned again on a later turn.
        // An agy message is a description of the call, not a command line, so
        // it never schedules proposal recovery.
        if !command.starts_with(boss_engine_driver::agy::REFUSED_TOOL_PREFIX)
            && crate::proposal_channel_error::is_boss_propose_submit_command(&serde_json::json!({"command": command}))
        {
            state.proposal_needs_observation = true;
        }
        if state.commands.iter().any(|existing| existing == command) {
            return RecordOutcome::Duplicate;
        }
        if state.commands.len() >= MAX_COMMANDS_PER_EXECUTION {
            state.overflowed = true;
            state.unresolved.push(command);
            return RecordOutcome::CapExceeded;
        }
        state.commands.push(command.to_owned());
        state.unresolved.push(command);
        RecordOutcome::Staged
    }

    /// Record a started Antigravity `run_command` that has not yet received a
    /// matching `PostToolUse`. Unlike [`Self::record`], its block persists
    /// across [`Self::take_unresolved`] reads until [`Self::resolve_active`]
    /// removes the matching call.
    pub fn record_active(&self, execution_id: &str, command: &str) -> RecordOutcome {
        let mut guard = self.inner.lock().expect("UnobservedCommandTracker mutex poisoned");
        let state = guard.entry(execution_id.to_owned()).or_default();
        if !command.starts_with(boss_engine_driver::agy::REFUSED_TOOL_PREFIX)
            && crate::proposal_channel_error::is_boss_propose_submit_command(&serde_json::json!({"command": command}))
        {
            state.proposal_needs_observation = true;
        }
        if !state.active_commands.iter().any(|existing| existing == command) {
            state.active_commands.push(command.to_owned());
            // Also armed one-shot, so turning persistence off leaves exactly
            // one refusal per call.
            state.unresolved.push(command);
        }
        if state.commands.iter().any(|existing| existing == command) {
            return RecordOutcome::Duplicate;
        }
        if state.commands.len() >= MAX_COMMANDS_PER_EXECUTION {
            state.overflowed = true;
            return RecordOutcome::CapExceeded;
        }
        state.commands.push(command.to_owned());
        RecordOutcome::Staged
    }

    /// Release a previously recorded active command after its matching
    /// `PostToolUse` arrives, dropping any refusal it still had armed.
    /// Returns `true` when the call was active.
    pub fn resolve_active(&self, execution_id: &str, command: &str) -> bool {
        let mut guard = self.inner.lock().expect("UnobservedCommandTracker mutex poisoned");
        let Some(state) = guard.get_mut(execution_id) else {
            return false;
        };
        let before = state.active_commands.len();
        state.active_commands.retain(|existing| existing != command);
        let resolved = state.active_commands.len() < before;
        if resolved {
            state.unresolved.calls.retain(|existing| existing != command);
        }
        resolved
    }

    /// Whether `execution_id` still has a running call holding the gate.
    pub fn has_active(&self, execution_id: &str) -> bool {
        self.inner
            .lock()
            .expect("UnobservedCommandTracker mutex poisoned")
            .get(execution_id)
            .is_some_and(|state| !state.active_commands.is_empty())
    }

    /// Whether proposal recovery still needs to reach the worker.
    pub fn has_unobserved_proposal(&self, execution_id: &str) -> bool {
        self.inner
            .lock()
            .expect("UnobservedCommandTracker mutex poisoned")
            .get(execution_id)
            .is_some_and(|state| state.proposal_needs_observation)
    }

    /// Consume proposal recovery independently of the capped audit trail
    /// and the no-op evidence gate.
    pub fn take_unobserved_proposal(&self, execution_id: &str) -> bool {
        let mut guard = self.inner.lock().expect("UnobservedCommandTracker mutex poisoned");
        guard
            .get_mut(execution_id)
            .is_some_and(|state| std::mem::take(&mut state.proposal_needs_observation))
    }

    /// Every abandoned command staged for `execution_id`, oldest first,
    /// bounded at [`MAX_COMMANDS_PER_EXECUTION`]. Does not clear — callers
    /// dedupe against already-filed attentions instead, so this can be
    /// consulted safely on every Stop of a run.
    pub fn list(&self, execution_id: &str) -> Vec<String> {
        self.inner
            .lock()
            .expect("UnobservedCommandTracker mutex poisoned")
            .get(execution_id)
            .map(|state| state.commands.clone())
            .unwrap_or_default()
    }

    /// Whether the audit trail for `execution_id` has ever overflowed
    /// [`MAX_COMMANDS_PER_EXECUTION`] — drives the one-time overflow
    /// attention item filed by `detect_and_file_unobserved_command_overflow`
    /// in `completion/worker_signals.rs`.
    /// Sticky (never clears): the operator-visible record that this
    /// execution abandoned more distinct commands than Boss keeps a written
    /// trail for must survive even after the trail itself stops growing.
    pub fn overflowed(&self, execution_id: &str) -> bool {
        self.inner
            .lock()
            .expect("UnobservedCommandTracker mutex poisoned")
            .get(execution_id)
            .is_some_and(|state| state.overflowed)
    }

    /// Read-and-clear for every driver, Antigravity included: Antigravity
    /// panes are multi-turn sessions that emit an idle `Stop` on every turn,
    /// and a Boss guard denial (a `PreToolUse` `deny` verdict) produces the
    /// same refused-tool signal as any other refusal, so a run-long latch
    /// would permanently disable `no-changes-needed` after one routine
    /// denial. The permanent audit trail and attention items keep every
    /// refusal visible regardless.
    ///
    /// Has an abandoned command been staged for
    /// `execution_id` since the last call to this method (or since the
    /// execution's first staged command, if this is the first call)? This is
    /// the `no-changes-needed` refusal gate's signal — see the type-level
    /// doc for why it must self-clear rather than latch for the life of the
    /// run.
    ///
    /// **Stated decision: this clears on being *read*, not on positive
    /// evidence that the intervening turn's correlation pipeline is
    /// healthy again.** The driver surfaces abandonment as a point-in-time
    /// notification (`WorkerEvent::Notification` carrying
    /// `UNOBSERVED_COMMAND_MARKER`), not an ongoing per-turn health signal —
    /// there is no "this turn's commands all completed cleanly" fact
    /// available to gate the clear on. The consequence: a refusal also
    /// consumes the worker's `no-changes-needed` declaration, so (except for a
    /// running command, see the module doc) the worker
    /// only has to declare again (a fresh `propose done`) to get the claim
    /// accepted, with Boss no better informed about the original
    /// abandoned command's outcome than at the first refusal. That is a
    /// weaker guarantee than "the run demonstrated it recovered," but it is
    /// still strictly better than the permanent latch this replaced (see
    /// above), and gating on real per-turn health evidence would require the
    /// Codex progress normaliser to emit a new "turn completed with every
    /// started command observed completing" fact — out of scope for this
    /// self-clearing-signal change. The permanent, ungated audit trail (see
    /// [`Self::list`]) is the durable record for a human reviewer regardless
    /// of how the gate itself behaves.
    pub fn consume_unresolved(&self, execution_id: &str) -> bool {
        !self.take_unresolved(execution_id).is_empty()
    }

    /// [`Self::consume_unresolved`], returning the abandoned calls so a refusal
    /// can name them. Empty when the gate is not armed.
    pub fn take_unresolved(&self, execution_id: &str) -> Vec<String> {
        self.take_unresolved_with_overflow(execution_id, true).0
    }

    /// [`Self::take_unresolved`], also returning how many one-shot unresolved
    /// calls exceeded [`MAX_COMMANDS_PER_EXECUTION`] and were omitted from the
    /// returned list. With `persist_active`, running commands are included
    /// without being cleared; they persist until [`Self::resolve_active`]
    /// removes them. Without it they are forgotten here, so only a call the
    /// gate has not yet reported still refuses, once. The caller reads the
    /// kill switch on every call, so turning it off releases a stuck run.
    pub fn take_unresolved_with_overflow(&self, execution_id: &str, persist_active: bool) -> (Vec<String>, usize) {
        let mut guard = self.inner.lock().expect("UnobservedCommandTracker mutex poisoned");
        let Some(state) = guard.get_mut(execution_id) else {
            return (Vec::new(), 0);
        };
        let unresolved = std::mem::take(&mut state.unresolved);
        let mut calls = unresolved.calls;
        let overflow = unresolved.overflow;
        if persist_active {
            for active in &state.active_commands {
                if !calls.iter().any(|existing| existing == active) {
                    calls.push(active.clone());
                }
            }
        } else {
            state.active_commands.clear();
        }
        (calls, overflow)
    }
}

crate::register_counter!(
    CODEX_UNOBSERVED_COMMAND,
    "codex.unobserved_command",
    "A Codex command_execution item.started (or rollout function_call) was observed with no \
     matching completion before the turn boundary; the worker's completion claims for that run \
     are treated as unconfirmed.",
);

crate::register_counter!(
    CODEX_UNOBSERVED_COMMAND_OVERFLOW,
    "codex.unobserved_command_overflow",
    "A Codex execution abandoned more than MAX_COMMANDS_PER_EXECUTION distinct commands in one \
     run; the audit trail stopped growing (the no-changes-needed refusal gate is unaffected — it \
     does not depend on this cap).",
);

/// Register the unobserved-command counter handles with `registry`. Called
/// from `metrics_init::init_all` at engine startup.
pub fn register_metrics(registry: &crate::metrics::Registry) {
    registry.register_counter(&CODEX_UNOBSERVED_COMMAND);
    registry.register_counter(&CODEX_UNOBSERVED_COMMAND_OVERFLOW);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proposal_recovery_rearms_independently_of_audit_and_no_op_gate() {
        let tracker = UnobservedCommandTracker::new();
        let command = "\"$BOSS_BIN\" propose done --outcome delivered";
        tracker.record("exec_1", command);
        assert!(tracker.take_unobserved_proposal("exec_1"));
        assert!(!tracker.take_unobserved_proposal("exec_1"));
        assert!(tracker.consume_unresolved("exec_1"));
        assert_eq!(tracker.record("exec_1", command), RecordOutcome::Duplicate);
        assert!(tracker.take_unobserved_proposal("exec_1"));
        assert!(!tracker.consume_unresolved("exec_1"));
        for i in 0..MAX_COMMANDS_PER_EXECUTION {
            tracker.record("exec_2", &format!("cmd-{i}"));
        }
        assert_eq!(tracker.record("exec_2", command), RecordOutcome::CapExceeded);
        assert!(tracker.take_unobserved_proposal("exec_2"));
        assert!(!tracker.take_unobserved_proposal("exec_other"));
        tracker.record("exec_3", "echo 'boss propose done'");
        tracker.record("exec_3", "bazel test //tools/boss/engine/...");
        assert!(!tracker.take_unobserved_proposal("exec_3"));
        let agy_propose = format!(
            "{}conversation=c, call=1, tool=run_command, command=boss propose done --outcome delivered",
            boss_engine_driver::agy::REFUSED_TOOL_PREFIX
        );
        tracker.record("exec_agy", &agy_propose);
        assert!(
            !tracker.take_unobserved_proposal("exec_agy"),
            "an agy call description is not a command line and must not schedule proposal recovery"
        );
    }

    #[test]
    fn active_commands_persist_until_resolved_and_overflow_is_counted() {
        let tracker = UnobservedCommandTracker::new();
        let active = format!(
            "{}conversation=c, call=1, tool=run_command, command=sleep 100",
            boss_engine_driver::agy::REFUSED_TOOL_PREFIX
        );
        assert_eq!(tracker.record_active("exec_1", &active), RecordOutcome::Staged);
        assert_eq!(tracker.take_unresolved("exec_1"), vec![active.clone()]);
        assert_eq!(
            tracker.take_unresolved("exec_1"),
            vec![active.clone()],
            "active command must stay blocking across repeated reads"
        );
        assert!(!tracker.resolve_active("exec_1", "other-call"));
        assert!(tracker.resolve_active("exec_1", &active));
        assert!(tracker.take_unresolved("exec_1").is_empty());

        for i in 0..(MAX_COMMANDS_PER_EXECUTION + 7) {
            tracker.record("exec_overflow", &format!("cmd-{i}"));
        }
        let (calls, overflow) = tracker.take_unresolved_with_overflow("exec_overflow", true);
        assert_eq!(calls.len(), MAX_COMMANDS_PER_EXECUTION);
        assert_eq!(overflow, 7);
        assert_eq!(
            tracker.take_unresolved_with_overflow("exec_overflow", true),
            (vec![], 0)
        );
    }

    #[test]
    fn turning_persistence_off_releases_reported_calls_and_refuses_unreported_ones_once() {
        let tracker = UnobservedCommandTracker::new();
        tracker.record_active("reported", "sleep 100");
        assert_eq!(tracker.take_unresolved_with_overflow("reported", true).0, ["sleep 100"]);
        assert!(tracker.take_unresolved_with_overflow("reported", false).0.is_empty());
        assert!(!tracker.has_active("reported"));

        tracker.record_active("unreported", "sleep 100");
        assert_eq!(
            tracker.take_unresolved_with_overflow("unreported", false).0,
            ["sleep 100"]
        );
        assert!(tracker.take_unresolved_with_overflow("unreported", false).0.is_empty());

        tracker.record_active("resolved", "sleep 100");
        assert!(tracker.resolve_active("resolved", "sleep 100"));
        assert!(tracker.take_unresolved_with_overflow("resolved", true).0.is_empty());
    }

    #[test]
    fn refused_tools_clear_on_read_without_weakening_the_bounded_audit_or_other_runs() {
        let tracker = UnobservedCommandTracker::new();
        for i in 0..MAX_COMMANDS_PER_EXECUTION {
            tracker.record("agy", &format!("{}{i}", boss_engine_driver::agy::REFUSED_TOOL_PREFIX));
        }
        assert!(tracker.consume_unresolved("agy"));
        assert!(!tracker.consume_unresolved("agy"));
        assert!(!tracker.consume_unresolved("other"));
        assert_eq!(tracker.record("agy", "overflow"), RecordOutcome::CapExceeded);
        assert_eq!(tracker.list("agy").len(), MAX_COMMANDS_PER_EXECUTION);
        assert!(tracker.overflowed("agy"));
        assert!(tracker.consume_unresolved("agy"));
        assert_eq!(
            tracker.record("agy", &format!("{}0", boss_engine_driver::agy::REFUSED_TOOL_PREFIX)),
            RecordOutcome::Duplicate
        );
        assert!(!tracker.consume_unresolved("agy"));
    }

    #[test]
    fn records_and_lists_distinct_commands() {
        let tracker = UnobservedCommandTracker::new();
        assert_eq!(tracker.record("exec_1", "sleep 999"), RecordOutcome::Staged);
        assert_eq!(tracker.record("exec_1", "curl slow-endpoint"), RecordOutcome::Staged);
        assert_eq!(tracker.list("exec_1"), vec!["sleep 999", "curl slow-endpoint"]);
    }

    #[test]
    fn duplicate_command_is_not_restaged() {
        let tracker = UnobservedCommandTracker::new();
        assert_eq!(tracker.record("exec_1", "sleep 999"), RecordOutcome::Staged);
        assert_eq!(tracker.record("exec_1", "sleep 999"), RecordOutcome::Duplicate);
        assert_eq!(tracker.list("exec_1"), vec!["sleep 999"]);
    }

    #[test]
    fn list_never_clears() {
        let tracker = UnobservedCommandTracker::new();
        tracker.record("exec_1", "sleep 999");
        assert_eq!(tracker.list("exec_1"), vec!["sleep 999"]);
        assert_eq!(
            tracker.list("exec_1"),
            vec!["sleep 999"],
            "a second read must see the same state"
        );
    }

    #[test]
    fn per_execution_cap_bounds_the_audit_trail_loudly() {
        let tracker = UnobservedCommandTracker::new();
        for i in 0..MAX_COMMANDS_PER_EXECUTION {
            assert_eq!(tracker.record("exec_1", &format!("cmd-{i}")), RecordOutcome::Staged);
        }
        assert!(!tracker.overflowed("exec_1"));
        assert_eq!(tracker.record("exec_1", "cmd-overflow"), RecordOutcome::CapExceeded);
        assert_eq!(tracker.list("exec_1").len(), MAX_COMMANDS_PER_EXECUTION);
        assert!(
            tracker.overflowed("exec_1"),
            "hitting the cap must be an operator-visible, sticky fact"
        );
    }

    #[test]
    fn cap_exceeded_still_arms_the_completion_gate() {
        let tracker = UnobservedCommandTracker::new();
        for i in 0..MAX_COMMANDS_PER_EXECUTION {
            tracker.record("exec_1", &format!("cmd-{i}"));
        }
        assert!(tracker.consume_unresolved("exec_1"));
        assert_eq!(tracker.record("exec_1", "cmd-overflow"), RecordOutcome::CapExceeded);
        assert!(
            tracker.consume_unresolved("exec_1"),
            "an audit-trail overflow must not silently weaken the no-changes-needed refusal gate"
        );
    }

    #[test]
    fn consume_unresolved_self_clears() {
        let tracker = UnobservedCommandTracker::new();
        assert!(
            !tracker.consume_unresolved("exec_1"),
            "nothing staged yet — the gate must not fire on an unknown execution"
        );
        tracker.record("exec_1", "sleep 999");
        assert!(
            tracker.consume_unresolved("exec_1"),
            "the first read after staging must see the unresolved command"
        );
        assert!(
            !tracker.consume_unresolved("exec_1"),
            "a second read with nothing new staged since must NOT re-refuse — this is exactly \
             the multi-turn-session bug: a command abandoned once must not permanently refuse \
             every later no-changes-needed claim for the rest of the run"
        );
        assert!(
            !tracker.consume_unresolved("exec_2"),
            "unrelated execution must be unaffected"
        );
    }

    #[test]
    fn duplicate_hook_delivery_does_not_rearm_a_consumed_gate() {
        let tracker = UnobservedCommandTracker::new();
        assert_eq!(tracker.record("exec_1", "sleep 999"), RecordOutcome::Staged);
        assert!(
            tracker.consume_unresolved("exec_1"),
            "the original abandonment is consumed by the gate"
        );
        assert_eq!(
            tracker.record("exec_1", "sleep 999"),
            RecordOutcome::Duplicate,
            "a redelivered notification for the same command text is a duplicate"
        );
        assert!(
            !tracker.consume_unresolved("exec_1"),
            "a duplicate hook delivery for an already-consumed abandonment must not spuriously \
             refuse a later, genuinely clean turn's no-changes-needed claim"
        );
    }

    #[test]
    fn consume_unresolved_rearms_on_a_later_turn() {
        let tracker = UnobservedCommandTracker::new();
        tracker.record("exec_1", "sleep 999");
        assert!(tracker.consume_unresolved("exec_1"), "turn 1's abandonment is consumed");
        assert!(
            !tracker.consume_unresolved("exec_1"),
            "turn 2 completed cleanly — no new abandonment since the last consume"
        );
        tracker.record("exec_1", "curl slow-endpoint");
        assert!(
            tracker.consume_unresolved("exec_1"),
            "turn 3 abandoned a new command — the gate must fire again"
        );
    }
}
