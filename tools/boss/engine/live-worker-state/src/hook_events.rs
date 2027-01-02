//! Applying worker hook events to a slot in emission order, including the
//! reconciliation of events that arrive after a later one was applied.

use boss_protocol::{LiveWorkerState, SessionStartSource, WorkerActivity, WorkerEvent};

use super::declared_wait::{DeclaredWaitIdentity, is_idle_prompt_message};
use super::semantic_progress::{next_tool_condition, next_turn_condition};
use super::wait_park::{
    WaitSnapshot, note_overtaken_wait_park, note_wait_resume, observe_wait_declaration, settle_slot, wait_snapshot,
};
use super::{LiveWorkerStateRegistry, NotificationRepair, SlotEntry, SlotMeta, iso8601_utc};

/// What [`LiveWorkerStateRegistry::apply_sequenced_event`] did with an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyEventOutcome {
    /// The event was applied. `changed` reports whether any observable
    /// field moved, exactly as [`LiveWorkerStateRegistry::apply_event`]'s
    /// boolean does, so callers can keep suppressing no-op broadcasts.
    Applied { changed: bool },
    /// No entry exists for the slot — the event arrived before spawn
    /// registered it or after release. A benign drop, as before.
    NoSlot,
    /// Physical death was already confirmed; late transcript events are ignored.
    ObservedDead,
    /// The event's ingress sequence is older than the newest event already
    /// applied to the slot: the worker emitted it *before* the state the
    /// slot currently shows. Not applied.
    Stale { last_applied_seq: u64 },
}

/// Where the hook came from, beyond the event itself.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HookOrigin {
    /// Accept-order sequence; see [`LiveWorkerStateRegistry::apply_sequenced_event`].
    pub ingress_seq: Option<u64>,
    /// The hook fired inside a subagent the main session launched, not in
    /// the main session itself. A subagent keeps working after the main
    /// session's turn has ended, so its tool hooks are not evidence that the
    /// main session started a new turn.
    pub from_subagent: bool,
    /// When the spoke observed this event, in unix milliseconds. `None` means
    /// stamp activity as "now" (live local ingress).
    pub observed_at_ms: Option<i64>,
}

/// A turn boundary (`Stop`) the main session was parked behind. `seq` is
/// the boundary's ingress sequence (`None` for unsequenced ingress).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TurnBoundary {
    pub seq: Option<u64>,
}

/// Result of [`LiveWorkerStateRegistry::apply_hook_event`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HookApplied {
    pub outcome: ApplyEventOutcome,
    /// Set when this hook is proof the main session started a new turn
    /// after `TurnBoundary` — either the first main-session activity
    /// following a `Stop`, or the late `Stop` itself once main-session
    /// activity numbered above it has already been applied. This describes
    /// turn ordering, not completion of a worker-declared background job.
    pub resumed_after: Option<TurnBoundary>,
    /// A late event was refused as [`ApplyEventOutcome::Stale`] but still
    /// repaired the slot's activity (a `Notification` overtaken by its
    /// `Stop`), so the caller must treat the slot as changed.
    pub repaired: bool,
}

impl LiveWorkerStateRegistry {
    /// Apply a hook event to the state for `slot_id`. Returns `true`
    /// if the entry actually changed, so callers can suppress no-op
    /// topic pushes. Returns `false` if no entry exists for the slot
    /// (event arrived before spawn registered or after release) — the
    /// caller should treat that as a benign drop.
    ///
    /// `SessionStart` carries an optional `model` from the hook payload;
    /// when present it is treated as authoritative and overwrites the
    /// launch default stamped at spawn. When absent (Codex stdout
    /// `thread.started`, older fixtures), the launch default is retained.
    ///
    /// Unsequenced form of [`Self::apply_sequenced_event`]: the event is
    /// always applied, in arrival order. Callers whose ingress is already
    /// sequential (the Codex stdout reader, engine-synthesized events,
    /// tests) use this.
    pub fn apply_event(&self, slot_id: u8, event: &WorkerEvent) -> bool {
        matches!(
            self.apply_sequenced_event(slot_id, None, event),
            ApplyEventOutcome::Applied { changed: true }
        )
    }

    /// [`Self::apply_event`], applied in the worker's emission order.
    ///
    /// `ingress_seq` is the accept-order sequence the events-socket accept
    /// loop stamped on the hook's connection
    /// ([`crate::events_socket::HookConnection::ingress_seq`]). Each
    /// connection is dispatched on its own task, so two hooks the worker
    /// emitted in order can reach this method in either order — and the
    /// race is not symmetric: a turn boundary persists the transcript path
    /// and captures run cost before it gets here, while a `PreToolUse`
    /// arrives almost directly. When Claude Code wakes a stopped session on
    /// its own (a background command finished) the resumed turn opens with
    /// tool hooks, no `UserPromptSubmit`; if the preceding `Stop` is still
    /// on its way, it lands *after* the `PreToolUse` and rewinds the slot to
    /// `Idle` with no tool, for as long as the next hook takes to arrive —
    /// potentially the whole of a long tool call. See worker-liveness-contract.md
    /// for what this explains and leaves unproven about the 2026-10-15 incident.
    ///
    /// So the slot remembers the newest sequence it applied, and an event
    /// numbered below it is refused as [`ApplyEventOutcome::Stale`]: it
    /// describes a state the worker has already moved past. Liveness
    /// bookkeeping for a stale event is unaffected — the ingress recorded
    /// the driver signal before calling here — and `None` always applies.
    pub fn apply_sequenced_event(
        &self,
        slot_id: u8,
        ingress_seq: Option<u64>,
        event: &WorkerEvent,
    ) -> ApplyEventOutcome {
        self.apply_hook_event(
            slot_id,
            HookOrigin {
                ingress_seq,
                from_subagent: false,
                observed_at_ms: None,
            },
            event,
        )
        .outcome
    }

    /// Ingress sequence of the newest hook applied to `slot_id`, if any.
    pub fn last_applied_ingress_seq(&self, slot_id: u8) -> Option<u64> {
        let guard = self.inner.lock().expect("registry mutex poisoned");
        guard.get(&slot_id)?.meta.last_applied_ingress_seq
    }

    /// Ingress sequence of the newest `Stop` applied to `slot_id`, if any.
    pub fn last_stop_ingress_seq(&self, slot_id: u8) -> Option<u64> {
        let guard = self.inner.lock().expect("registry mutex poisoned");
        guard.get(&slot_id)?.meta.last_stop_seq
    }

    /// Whether a permission or other blocking prompt still requires the owner.
    pub fn has_blocking_prompt(&self, slot_id: u8) -> bool {
        let guard = self.inner.lock().expect("registry mutex poisoned");
        guard.get(&slot_id).is_some_and(|entry| {
            entry.meta.blocking_prompt_pending || entry.meta.parked_activity.is_some_and(|e| e.open_question)
        })
    }

    /// [`Self::apply_sequenced_event`] with the hook's full provenance, and
    /// the turn-resume evidence the reduction produced.
    ///
    /// A *late* event is not simply discarded, because hook events are
    /// incremental transitions rather than snapshots and two of them leave
    /// state behind that later events read:
    ///
    /// - a `Notification` overtaken by the `Stop` that followed it still
    ///   turns that `Stop` into `WaitingForInput` in emission order, so the
    ///   late `Notification` repairs the slot (or sets the pending flag the
    ///   events after it did not clear);
    /// - a `Stop` overtaken by the resumed turn's tool hook still opened a
    ///   turn boundary, which is reported through
    ///   [`HookApplied::resumed_after`] without consuming the wait declared before
    ///   that boundary. Park/resume bookkeeping for a lapsed wait still
    ///   updates in ingress order, including this stale path, so a later
    ///   Stop cannot hide a human ask as `WaitOverdue`.
    ///
    /// Every other late event describes a state the worker has already left
    /// and is refused.
    pub fn apply_hook_event(&self, slot_id: u8, origin: HookOrigin, event: &WorkerEvent) -> HookApplied {
        self.apply_tool_hook_event(slot_id, origin, event, None, None)
    }

    /// Apply a boundary with its provider call identity. A completion only
    /// closes that call, even when sibling tools finish out of order.
    /// `agent_id` is the native agent that emitted the hook, carried beside
    /// the call id so batch close can match one agent's calls.
    pub fn apply_tool_hook_event(
        &self,
        slot_id: u8,
        origin: HookOrigin,
        event: &WorkerEvent,
        call_id: Option<&str>,
        agent_id: Option<&str>,
    ) -> HookApplied {
        let ingress_seq = origin.ingress_seq;
        // Resolved before `inner` is locked: the source has its own lock and
        // must never be taken while the slot map is held.
        let wait_source = self.wait_source();
        let activity_evidence = matches!(event, WorkerEvent::Stop { .. } | WorkerEvent::Notification { .. })
            .then(|| self.get(slot_id))
            .flatten()
            .map(|state| {
                let evidence = self
                    .parked_activity_source()
                    .and_then(|source| source.evidence(&state.run_id, boss_engine_utils::epoch_time::now_epoch_secs()));
                (state.run_id, evidence)
            });
        let mut guard = self.inner.lock().expect("registry mutex poisoned");
        let now_secs = boss_engine_utils::epoch_time::now_epoch_secs();
        // The wire state and the per-slot bookkeeping this arm reads and
        // writes now live in one entry, so a single lookup reaches both;
        // `SlotEntry`'s fields split-borrow without a second map access.
        let Some(SlotEntry { state, meta }) = guard.get_mut(&slot_id) else {
            return HookApplied {
                outcome: ApplyEventOutcome::NoSlot,
                resumed_after: None,
                repaired: false,
            };
        };
        if let Some((run_id, evidence)) = activity_evidence
            && run_id == state.run_id
        {
            meta.parked_activity = evidence;
        }
        if meta.observed_dead {
            return HookApplied {
                outcome: ApplyEventOutcome::ObservedDead,
                resumed_after: None,
                repaired: false,
            };
        }
        // Late hooks cannot rewind semantic state, but their ingress still
        // proves the worker is acting. Stop only establishes a delivery
        // boundary. A Notification is a permission prompt or idle notice,
        // not work, so it must not restart the declaration silence clock.
        if !matches!(event, WorkerEvent::Stop { .. } | WorkerEvent::Notification { .. }) {
            meta.declaration_activity_at = Some(iso8601_utc(now_secs));
        }
        if let Some(ingress_seq) = ingress_seq {
            if matches!(
                event,
                WorkerEvent::Stop { .. } | WorkerEvent::PreToolUse { .. } | WorkerEvent::SessionEnd { .. }
            ) {
                meta.pending_clear_seqs.insert(ingress_seq);
            }
            if let Some(last_applied_seq) = meta.last_applied_ingress_seq
                && last_applied_seq > ingress_seq
            {
                tracing::info!(
                    slot_id,
                    run_id = %state.run_id,
                    event = worker_event_name(event),
                    ingress_seq,
                    last_applied_seq,
                    activity = state.activity.as_str(),
                    current_tool = state.current_tool.as_deref().unwrap_or("-"),
                    "live-state registry: a hook event arrived behind a newer one; \
                     the slot already reflects what the worker did after it",
                );
                let snapshot = wait_snapshot(&wait_source, &state.run_id, now_secs);
                observe_wait_declaration(meta, snapshot);
                let (resumed_after, mut repaired) =
                    reconcile_late_event(state, meta, ingress_seq, event, origin, snapshot);
                if matches!(event, WorkerEvent::Stop { .. }) && !origin.from_subagent {
                    meta.open_tools.end_earlier_turn(ingress_seq);
                    state.current_tool = meta.open_tools.current_tool();
                    if let Some(condition) = meta.open_tools.condition() {
                        meta.semantic_tool_condition = condition;
                    }
                }
                // Parallel boundaries are deltas, not snapshots. A newer sibling
                // hook does not supersede this call's start or completion.
                if (call_id.is_some()
                    || matches!(
                        event,
                        WorkerEvent::PostToolUse { .. } | WorkerEvent::PostToolBatch { .. }
                    ))
                    && meta.last_stop_seq.is_none_or(|stop| ingress_seq > stop)
                    && matches!(
                        event,
                        WorkerEvent::PreToolUse { .. }
                            | WorkerEvent::PostToolUse { .. }
                            | WorkerEvent::PostToolBatch { .. }
                    )
                {
                    let before_tool = state.current_tool.clone();
                    let before_condition = meta.semantic_tool_condition;
                    meta.open_tools.apply(event, call_id, origin.ingress_seq, agent_id);
                    meta.open_tools.stamp_started(
                        origin
                            .observed_at_ms
                            .filter(|ms| *ms > 0)
                            .map(|ms| ms.div_euclid(1000).min(now_secs))
                            .unwrap_or(now_secs),
                    );
                    state.current_tool = meta.open_tools.current_tool();
                    meta.semantic_tool_condition = meta
                        .open_tools
                        .condition()
                        .unwrap_or(super::semantic_progress::SemanticToolCondition::Idle);
                    if state.current_tool != before_tool || meta.semantic_tool_condition != before_condition {
                        repaired = true;
                    }
                }
                if repaired && matches!(state.activity, WorkerActivity::Idle | WorkerActivity::WaitingForInput) {
                    settle_slot(state, meta, state.activity, snapshot);
                }

                return HookApplied {
                    outcome: ApplyEventOutcome::Stale { last_applied_seq },
                    resumed_after,
                    repaired,
                };
            }
            meta.last_applied_ingress_seq = Some(ingress_seq);
        }
        let snapshot = wait_snapshot(&wait_source, &state.run_id, now_secs);
        observe_wait_declaration(meta, snapshot);
        let resumed_after = record_turn_progress(meta, ingress_seq, event, origin, snapshot.identity.as_ref());
        let before = state.clone();

        // A replayed hook carries the time the host saw it. Both the display
        // stamp and the liveness checkpoint use that time, so draining a
        // backlog after an outage does not make a worker that died during the
        // outage look freshly active. A spoke clock ahead of the hub is
        // clamped to now: the checkpoint is monotonic and must not be pinned
        // in the future.
        let event_secs = origin
            .observed_at_ms
            .filter(|ms| *ms > 0)
            .map(|ms| ms.div_euclid(1000).min(now_secs))
            .unwrap_or(now_secs);
        let event_time = iso8601_utc(event_secs);
        state.last_event_at = Some(event_time.clone());
        // Driver-originated only: this method is the hook/JSONL ingress.
        // Engine-synthesized display stamps (`mark_stalled_spawns`,
        // `mark_errored`) never reach here, so they cannot advance the
        // semantic checkpoint. The checkpoint never moves backwards.
        if !matches!(event, WorkerEvent::Notification { .. })
            && meta
                .semantic_progress_at
                .as_deref()
                .is_none_or(|current| current < event_time.as_str())
        {
            meta.semantic_progress_at = Some(event_time);
        }
        meta.open_tools.apply(event, call_id, origin.ingress_seq, agent_id);
        meta.open_tools.stamp_started(event_secs);
        meta.semantic_tool_condition = meta.open_tools.condition().unwrap_or_else(|| {
            if matches!(
                event,
                WorkerEvent::PreToolUse { .. } | WorkerEvent::PostToolUse { .. } | WorkerEvent::PostToolBatch { .. }
            ) {
                super::semantic_progress::SemanticToolCondition::Idle
            } else {
                next_tool_condition(event, meta.semantic_tool_condition)
            }
        });
        // A subagent's tool hooks say nothing about the main session's turn:
        // they can land after the main session's `Stop`, and counting them
        // would reopen a turn that has genuinely ended.
        let subagent_tool_event = origin.from_subagent
            && matches!(
                event,
                WorkerEvent::PreToolUse { .. } | WorkerEvent::PostToolUse { .. } | WorkerEvent::PostToolBatch { .. }
            );
        if !subagent_tool_event {
            meta.semantic_turn_condition = next_turn_condition(event, meta.semantic_turn_condition);
        }
        // Any hook event is proof the worker's session is responsive
        // again — clear a stale recovery banner regardless of which
        // event arrived, so real progress after a nudge is never
        // shadowed by "recovering from API error …".
        state.recovery_status = None;
        state.recovery_resume_at = None;

        match event {
            WorkerEvent::SessionStart { source, model, .. } => {
                // Keep `model` updated for readers such as bossctl and kanban
                // card details, while recording `observed_model` separately so
                // the pane header knows a driver/harness actually confirmed it.
                // Empty/None leaves both unchanged rather than promoting the
                // launch fallback.
                if let Some(model) = model {
                    let trimmed = model.trim();
                    if !trimmed.is_empty() {
                        state.model = trimmed.to_owned();
                        state.observed_model = Some(trimmed.to_owned());
                    }
                }
                // SessionStart with source=resume keeps the existing
                // activity when the slot has already left Spawning
                // (worker is resuming mid-life, not spawning fresh). For
                // Startup — and for any SessionStart that arrives while
                // still Spawning — leave Spawning for Idle: the session
                // is alive. SessionStart alone does not start a turn;
                // Working arrives on UserPromptSubmit / PreToolUse.
                if state.activity == WorkerActivity::Spawning
                    && matches!(
                        source,
                        SessionStartSource::Startup
                            | SessionStartSource::Clear
                            | SessionStartSource::Compact
                            | SessionStartSource::Other
                    )
                {
                    state.activity = WorkerActivity::Idle;
                }
                // Resume deliberately leaves Spawning alone so reattach /
                // spawn-ack proof-of-life can stamp last_event_at without
                // claiming the worker is past spawn. The stale-activity
                // timer ([`Self::downgrade_stale_activity`]) then moves
                // Spawning → Idle once last_event_at ages out, instead of
                // silently advertising "spawning" after events.sock
                // degrades and no further hooks arrive.
            }
            WorkerEvent::UserPromptSubmit { .. } => {
                meta.tool_completed_since_prompt = false;
                state.activity = WorkerActivity::Working;
                state.current_tool = None;
                meta.blocking_prompt_pending = false;
                meta.blocking_prompt_call_id = None;
            }
            WorkerEvent::PreToolUse { .. } => {
                state.activity = WorkerActivity::Working;
                state.current_tool = meta.open_tools.current_tool();
                meta.notification_pending = false;
                meta.notification_pending_seq = None;
                meta.blocking_prompt_pending = false;
                meta.blocking_prompt_call_id = None;
            }
            WorkerEvent::PostToolUse { .. } | WorkerEvent::PostToolBatch { .. } => {
                state.current_tool = meta.open_tools.current_tool();
                state.last_tool_ended_at = state.last_event_at.clone();
                if !origin.from_subagent {
                    meta.tool_completed_since_prompt = true;
                    let clears_prompt = match (event, meta.blocking_prompt_call_id.as_deref()) {
                        (WorkerEvent::PostToolUse { .. }, Some(target)) => call_id == Some(target),
                        (WorkerEvent::PostToolUse { .. }, None) => !meta.open_tools.has_open_main_call(),
                        (WorkerEvent::PostToolBatch { agent_id: None, .. }, _) => agent_id.is_none(),
                        _ => false,
                    };
                    if meta.blocking_prompt_pending && clears_prompt {
                        meta.blocking_prompt_pending = false;
                        meta.blocking_prompt_call_id = None;
                        meta.notification_pending = false;
                        meta.notification_pending_seq = None;
                    }
                }
                // Don't flip to Idle here — Stop is the authoritative
                // turn boundary. Worker may chain multiple tools.
                state.activity = WorkerActivity::Working;
            }
            WorkerEvent::ToolPoll { .. } | WorkerEvent::ModelProgress { .. } => {}
            WorkerEvent::Notification { message, .. } => {
                // Only trust this as an "awaiting human input" signal when
                // the run's driver declared `Capability::AwaitingInputSignal`
                // (see `set_awaiting_input_capable`). Absent that — a
                // driver that doesn't back the signal, or emitted one it
                // shouldn't have — leave activity untouched rather than
                // guess: this is one of two places the "don't fake
                // WaitingForInput" contract is enforced, the other being
                // `mark_stalled_spawns`'s own `awaiting_input_capable` check.
                if meta.awaiting_input_capable {
                    let blocking = !is_idle_prompt_message(message);
                    state.current_tool = None;
                    meta.notification_pending = true;
                    meta.notification_pending_seq = ingress_seq;
                    if blocking {
                        meta.blocking_prompt_pending = true;
                        meta.blocking_prompt_call_id = meta.open_tools.latest_main_call_id();
                    }
                    // A parked worker's own declared wait decides whether an
                    // idle prompt is a human's problem.
                    settle_slot(state, meta, WorkerActivity::WaitingForInput, snapshot);
                }
            }
            WorkerEvent::Stop { .. } => {
                meta.notification_pending_seq = None;
                let was_pending = std::mem::take(&mut meta.notification_pending);
                // Not taken: a blocking prompt outlives the `Stop` that parks
                // the worker on it, so the periodic wait pass keeps leaving it
                // alone. The next turn (`UserPromptSubmit` / `PreToolUse`)
                // clears it. `settle_slot` still reads `blocking_prompt_pending`.
                state.current_tool = None;
                let raw = if was_pending {
                    WorkerActivity::WaitingForInput
                } else {
                    WorkerActivity::Idle
                };
                if meta.awaiting_input_capable || meta.parked_activity.is_some() {
                    settle_slot(state, meta, raw, snapshot);
                } else {
                    state.activity = raw;
                }
            }
            WorkerEvent::SessionEnd { .. } => {
                state.activity = WorkerActivity::Terminated;
                // Deliberately does NOT clear `current_tool`. On the normal
                // path `Stop` has already cleared it, so preserving it here
                // is a no-op. On the ABNORMAL path — a `SessionEnd` that
                // arrives while a `PreToolUse` is still unbalanced — the
                // unbalanced tool is the single most valuable piece of
                // evidence the engine holds: the worker was mid-tool when
                // the session claimed to end, so the claim is contradicted
                // by the worker's own hook stream and the process is very
                // likely still running. `husk_pane_sweep` reads exactly
                // this field (via
                // [`crate::husk_pane_sweep::live_process_evidence`]) before
                // it kills a pane's process, and clearing it here erased
                // the contradiction at precisely the moment it mattered.
                //
                // 2026-07-26: six live workers received a synchronized
                // `SessionEnd { reason: "other" }` burst inside 250ms while
                // their `claude` processes kept running (three were inside a
                // multi-minute foreground `bazel` build, so no further hook
                // was ever going to arrive). This arm flipped all six to
                // `Terminated` and wiped their in-flight tool; 107 seconds
                // later the husk sweep retired five of them, killing live
                // work. Keeping `current_tool` is what lets the corroboration
                // guard see through a `SessionEnd` the process did not honor.
                meta.notification_pending = false;
                meta.notification_pending_seq = None;
                meta.blocking_prompt_pending = false;
                meta.blocking_prompt_call_id = None;
            }
        }

        if state.activity != WorkerActivity::Terminated || matches!(event, WorkerEvent::SessionEnd { .. }) {
            meta.inferred_terminated = false;
            meta.activity_before_termination = None;
        }

        // These timestamps are stamped on hook ingress, including events
        // that leave the observable worker state unchanged. Compare a copy
        // with their prior values restored so only another field makes the
        // broadcast-dedup gate report a change.
        let mut comparable_after = state.clone();
        comparable_after.last_event_at = before.last_event_at.clone();
        comparable_after.last_tool_ended_at = before.last_tool_ended_at.clone();
        HookApplied {
            outcome: ApplyEventOutcome::Applied {
                changed: before != comparable_after,
            },
            resumed_after,
            repaired: false,
        }
    }
}

/// Bookkeeping for the turn lifecycle, run for every event that is applied.
/// Returns the boundary the main session just resumed from, if any.
fn record_turn_progress(
    meta: &mut SlotMeta,
    seq: Option<u64>,
    event: &WorkerEvent,
    origin: HookOrigin,
    identity: Option<&DeclaredWaitIdentity>,
) -> Option<TurnBoundary> {
    let keep_newest = |slot: &mut Option<u64>| {
        if seq.is_some() {
            *slot = seq;
        }
    };
    match event {
        WorkerEvent::Stop { .. } => {
            keep_newest(&mut meta.last_stop_seq);
            meta.open_turn_boundary = Some(TurnBoundary { seq });
            None
        }
        WorkerEvent::ToolPoll { .. } | WorkerEvent::ModelProgress { .. } | WorkerEvent::SessionEnd { .. } => None,
        WorkerEvent::UserPromptSubmit { .. }
        | WorkerEvent::PreToolUse { .. }
        | WorkerEvent::PostToolUse { .. }
        | WorkerEvent::PostToolBatch { .. } => {
            if origin.from_subagent {
                return None;
            }
            keep_newest(&mut meta.last_main_activity_seq);
            note_wait_resume(meta, seq, identity);
            meta.open_turn_boundary.take()
        }
        WorkerEvent::SessionStart { .. } | WorkerEvent::Notification { .. } => None,
    }
}

/// What a late (stale) event still contributes. Returns the boundary it
/// proves the main session resumed from, and whether it repaired the slot.
fn reconcile_late_event(
    state: &mut LiveWorkerState,
    meta: &mut SlotMeta,
    seq: u64,
    event: &WorkerEvent,
    origin: HookOrigin,
    snapshot: WaitSnapshot,
) -> (Option<TurnBoundary>, bool) {
    match event {
        WorkerEvent::Stop { .. } => {
            let repaired = consume_late_notification(state, meta, seq);
            let boundary = TurnBoundary { seq: Some(seq) };
            if meta.last_main_activity_seq.is_some_and(|main| main > seq) {
                note_overtaken_wait_park(meta, seq, snapshot);
                return (Some(boundary), repaired);
            }
            // Only subagent hooks have been applied since: the main session
            // is still behind this boundary, and its next hook resumes it.
            let newest = meta
                .open_turn_boundary
                .and_then(|open| open.seq)
                .map_or(seq, |open| open.max(seq));
            meta.open_turn_boundary = Some(TurnBoundary { seq: Some(newest) });
            (None, repaired)
        }
        WorkerEvent::ToolPoll { .. } | WorkerEvent::ModelProgress { .. } => (None, false),
        WorkerEvent::SessionEnd { .. } => (None, consume_late_notification(state, meta, seq)),
        WorkerEvent::Notification { message, .. } if meta.awaiting_input_capable => {
            match meta
                .pending_clear_seqs
                .range((std::ops::Bound::Excluded(seq), std::ops::Bound::Unbounded))
                .next()
                .copied()
            {
                // In emission order this `Notification` was consumed by the
                // event at `clear`. If that was the newest `Stop` and nothing
                // has applied since, the `Stop` produced `Idle` for want of
                // this `Notification`: it should have been `WaitingForInput`.
                Some(clear) if clear > seq => {
                    let stop_is_newest =
                        meta.last_stop_seq == Some(clear) && meta.last_applied_ingress_seq == Some(clear);
                    if stop_is_newest
                        && matches!(
                            state.activity,
                            WorkerActivity::Idle
                                | WorkerActivity::WaitingForInput
                                | WorkerActivity::WaitingOnWork
                                | WorkerActivity::WaitOverdue
                        )
                    {
                        meta.blocking_prompt_pending |= !is_idle_prompt_message(message);
                        state.activity = WorkerActivity::WaitingForInput;
                        state.current_tool = None;
                        meta.notification_repair = Some(NotificationRepair {
                            notification_seq: seq,
                            stop_seq: clear,
                        });
                        return (None, true);
                    }
                    (None, false)
                }
                // Nothing applied since has cleared it: it is still pending
                // for the `Stop` that ends this turn.
                _ => {
                    meta.notification_pending = true;
                    meta.notification_pending_seq = Some(seq);
                    meta.blocking_prompt_pending |= !is_idle_prompt_message(message);
                    (None, false)
                }
            }
        }
        WorkerEvent::UserPromptSubmit { .. }
        | WorkerEvent::PreToolUse { .. }
        | WorkerEvent::PostToolUse { .. }
        | WorkerEvent::PostToolBatch { .. }
            if !origin.from_subagent =>
        {
            let mut repaired =
                matches!(event, WorkerEvent::PreToolUse { .. }) && consume_late_notification(state, meta, seq);
            meta.last_main_activity_seq = Some(meta.last_main_activity_seq.map_or(seq, |last| last.max(seq)));
            note_wait_resume(meta, Some(seq), snapshot.identity.as_ref());
            let resumed = meta
                .open_turn_boundary
                .filter(|boundary| boundary.seq.is_none_or(|stop| seq > stop));
            if resumed.is_some() {
                meta.open_turn_boundary = None;
            }
            if matches!(
                state.activity,
                WorkerActivity::Idle
                    | WorkerActivity::WaitingForInput
                    | WorkerActivity::WaitingOnWork
                    | WorkerActivity::WaitOverdue
            ) && meta.last_stop_seq.is_some_and(|stop| stop > seq)
            {
                let raw = if state.activity == WorkerActivity::WaitingForInput || meta.blocking_prompt_pending {
                    WorkerActivity::WaitingForInput
                } else {
                    WorkerActivity::Idle
                };
                let before = state.activity;
                settle_slot(state, meta, raw, snapshot);
                repaired |= before != state.activity;
            }
            (resumed, repaired)
        }
        _ => (None, false),
    }
}

/// A clearing hook (`Stop`, `PreToolUse`, `SessionEnd`) that arrives late
/// consumes every `Notification` emitted before it that is still waiting on
/// a consumer, including one that was reduced earlier in its absence:
///
/// - a pending flag set by a notification numbered below `seq` is dropped;
/// - a repair to `WaitingForInput` made on the strength of a later `Stop` is
///   undone, provided that `Stop` is still the newest thing applied and the
///   slot is still where the repair left it. Returns `true` in that case so
///   the caller mirrors the durable status back.
///
/// A notification numbered above `seq` is untouched.
fn consume_late_notification(state: &mut LiveWorkerState, meta: &mut SlotMeta, seq: u64) -> bool {
    if meta.notification_pending && meta.notification_pending_seq.is_some_and(|pending| pending < seq) {
        meta.notification_pending = false;
        meta.notification_pending_seq = None;
        meta.blocking_prompt_pending = false;
        meta.blocking_prompt_call_id = None;
    }
    let Some(repair) = meta.notification_repair else {
        return false;
    };
    if repair.notification_seq >= seq || seq >= repair.stop_seq {
        return false;
    }
    meta.notification_repair = None;
    meta.blocking_prompt_pending = false;
    meta.blocking_prompt_call_id = None;
    if state.activity == WorkerActivity::WaitingForInput && meta.last_applied_ingress_seq == Some(repair.stop_seq) {
        state.activity = WorkerActivity::Idle;
        return true;
    }
    false
}

/// Hook event name for log lines — the payload's `hook_event_name`, not
/// the full event (a `PreToolUse` carries the whole tool input).
fn worker_event_name(event: &WorkerEvent) -> &'static str {
    match event {
        WorkerEvent::SessionStart { .. } => "SessionStart",
        WorkerEvent::UserPromptSubmit { .. } => "UserPromptSubmit",
        WorkerEvent::PreToolUse { .. } => "PreToolUse",
        WorkerEvent::PostToolUse { .. } => "PostToolUse",
        WorkerEvent::PostToolBatch { .. } => "PostToolBatch",
        WorkerEvent::Stop { .. } => "Stop",
        WorkerEvent::Notification { .. } => "Notification",
        WorkerEvent::ToolPoll { .. } => "ToolPoll",
        WorkerEvent::ModelProgress { .. } => "ModelProgress",
        WorkerEvent::SessionEnd { .. } => "SessionEnd",
    }
}
