//! Single-flight prompt queue for an ACP worker session.
//!
//! ACP worker sessions keep at most one `session/prompt` in flight at a time:
//! - Initial briefs, turn-boundary nudges, and non-urgent probes enter at
//!   [`PromptPriority::Normal`] and dispatch strictly FIFO.
//! - Interrupting probes/nudges enter at [`PromptPriority::Urgent`]. They sit
//!   ahead of queued `Normal` prompts (FIFO among `Urgent`) and signal that
//!   `session/cancel` should be sent if a turn is currently active and has not
//!   yet been cancelled.
//! - Pre-restart in-flight `session/prompt` requests reconstructed from a
//!   `boss-agent-host` journal occupy the single active slot until their
//!   JSON-RPC response arrives, preventing a restarted client from overlapping
//!   a new prompt on top of a running turn.

use boss_acp_client::schema::RequestId;

/// Scheduling priority of a prompt queued for an ACP worker session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PromptPriority {
    /// Initial brief, turn-boundary follow-ups, continuations, and non-urgent
    /// operator probes. Dispatched strictly FIFO when the session is idle.
    Normal,
    /// Interrupting probe or nudge. Placed ahead of queued `Normal` prompts
    /// and requests `session/cancel` if another turn is currently in flight.
    Urgent,
}

/// A prompt waiting in [`WorkerPromptQueue`] for the session to become idle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedPrompt {
    pub prompt_id: u64,
    pub text: String,
    pub priority: PromptPriority,
}

/// The single `session/prompt` request currently active on the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InFlightPrompt {
    pub request_id: RequestId,
    /// Local queue id when dispatched by this controller, or `None` when
    /// adopted from a pre-restart journal record during takeover.
    pub prompt_id: Option<u64>,
    pub text: Option<String>,
    /// Host journal sequence number of the `to_agent` `session/prompt` record
    /// once observed.
    pub wire_seq: Option<u64>,
}

/// Result of calling [`WorkerPromptQueue::enqueue`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnqueueOutcome {
    pub prompt_id: u64,
    /// True when the caller should send `session/cancel` for the currently
    /// active turn (an `Urgent` prompt was enqueued while a turn is active and
    /// cancel has not yet been requested for it).
    pub should_cancel_active_turn: bool,
}

/// Single-flight prompt scheduling state machine for one ACP worker session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerPromptQueue {
    next_prompt_id: u64,
    /// Queued prompts in exact dispatch order: all `Urgent` prompts in FIFO
    /// order followed by all `Normal` prompts in FIFO order.
    queued: Vec<QueuedPrompt>,
    in_flight: Option<InFlightPrompt>,
    cancel_requested: bool,
}

impl Default for WorkerPromptQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkerPromptQueue {
    pub fn new() -> Self {
        Self {
            next_prompt_id: 1,
            queued: Vec::new(),
            in_flight: None,
            cancel_requested: false,
        }
    }

    /// Prompts waiting to be dispatched, in dispatch order.
    pub fn queued(&self) -> &[QueuedPrompt] {
        &self.queued
    }

    pub fn queued_len(&self) -> usize {
        self.queued.len()
    }

    /// The single `session/prompt` currently in flight, if any.
    pub fn in_flight(&self) -> Option<&InFlightPrompt> {
        self.in_flight.as_ref()
    }

    /// True while a `session/prompt` is active on the wire.
    pub fn is_busy(&self) -> bool {
        self.in_flight.is_some()
    }

    /// True when the session is idle and at least one prompt is waiting.
    pub fn can_dispatch(&self) -> bool {
        self.in_flight.is_none() && !self.queued.is_empty()
    }

    /// True when `session/cancel` has already been requested for the active turn.
    pub fn cancel_requested(&self) -> bool {
        self.cancel_requested
    }

    /// Enqueues a prompt with the given priority.
    ///
    /// `Urgent` prompts are inserted behind existing `Urgent` prompts and ahead
    /// of all `Normal` prompts. If a turn is currently in flight and cancel has
    /// not yet been requested, [`EnqueueOutcome::should_cancel_active_turn`] is
    /// `true` and [`Self::cancel_requested`] flips to `true`.
    pub fn enqueue(&mut self, text: impl Into<String>, priority: PromptPriority) -> EnqueueOutcome {
        let prompt_id = self.next_prompt_id;
        self.next_prompt_id = self.next_prompt_id.saturating_add(1);
        let entry = QueuedPrompt {
            prompt_id,
            text: text.into(),
            priority,
        };
        match priority {
            PromptPriority::Urgent => {
                let idx = self
                    .queued
                    .iter()
                    .take_while(|existing| existing.priority == PromptPriority::Urgent)
                    .count();
                self.queued.insert(idx, entry);
            }
            PromptPriority::Normal => self.queued.push(entry),
        }
        let should_cancel_active_turn =
            priority == PromptPriority::Urgent && self.in_flight.is_some() && !self.cancel_requested;
        if should_cancel_active_turn {
            self.cancel_requested = true;
        }
        EnqueueOutcome {
            prompt_id,
            should_cancel_active_turn,
        }
    }

    /// Removes and returns the next prompt eligible for dispatch, or `None` if
    /// a turn is already in flight or the queue is empty.
    pub fn pop_next_for_dispatch(&mut self) -> Option<QueuedPrompt> {
        if self.in_flight.is_some() || self.queued.is_empty() {
            return None;
        }
        Some(self.queued.remove(0))
    }

    /// Marks `prompt` as the active in-flight turn under `request_id`.
    pub fn mark_in_flight(&mut self, prompt: QueuedPrompt, request_id: RequestId) -> InFlightPrompt {
        let active = InFlightPrompt {
            request_id,
            prompt_id: Some(prompt.prompt_id),
            text: Some(prompt.text),
            wire_seq: None,
        };
        self.cancel_requested = false;
        self.in_flight = Some(active.clone());
        active
    }

    /// Re-inserts a prompt whose send failed before reaching the wire, keeping
    /// it ahead of later prompts in its priority group.
    pub fn restore_failed_dispatch(&mut self, prompt: QueuedPrompt) {
        let idx = match prompt.priority {
            PromptPriority::Urgent => 0,
            PromptPriority::Normal => self
                .queued
                .iter()
                .take_while(|existing| existing.priority == PromptPriority::Urgent)
                .count(),
        };
        self.queued.insert(idx, prompt);
    }

    /// Tracks an in-flight `session/prompt` reconstructed from a `boss-agent-host`
    /// journal on client takeover.
    pub fn track_external_in_flight(&mut self, request_id: RequestId, wire_seq: Option<u64>, cancel_requested: bool) {
        self.in_flight = Some(InFlightPrompt {
            request_id,
            prompt_id: None,
            text: None,
            wire_seq,
        });
        self.cancel_requested = cancel_requested;
    }

    /// Records the host journal sequence number once the host echoes our
    /// `to_agent` `session/prompt` request.
    pub fn note_wire_prompt_seq(&mut self, request_id: &RequestId, wire_seq: u64) {
        if let Some(active) = &mut self.in_flight
            && request_ids_equal(&active.request_id, request_id)
            && active.wire_seq.is_none()
        {
            active.wire_seq = Some(wire_seq);
        }
    }

    /// Completes the active turn when its JSON-RPC response arrives.
    pub fn note_prompt_finished(&mut self, request_id: &RequestId) -> Option<InFlightPrompt> {
        let matches = self
            .in_flight
            .as_ref()
            .is_some_and(|active| request_ids_equal(&active.request_id, request_id));
        if !matches {
            return None;
        }
        self.cancel_requested = false;
        self.in_flight.take()
    }

    /// Marks cancel requested for the active turn, returning `true` when the
    /// caller should transmit `session/cancel` on the wire (a turn is active
    /// and cancel was not already requested).
    pub fn request_cancel(&mut self) -> bool {
        if self.in_flight.is_none() || self.cancel_requested {
            return false;
        }
        self.cancel_requested = true;
        true
    }

    /// Records that `session/cancel` was observed going out on the wire.
    pub fn note_wire_cancel_sent(&mut self) {
        if self.in_flight.is_some() {
            self.cancel_requested = true;
        }
    }

    /// Removes a still-queued prompt by `prompt_id`. Never touches an in-flight
    /// prompt.
    pub fn withdraw(&mut self, prompt_id: u64) -> Option<QueuedPrompt> {
        let pos = self.queued.iter().position(|entry| entry.prompt_id == prompt_id)?;
        Some(self.queued.remove(pos))
    }

    /// Drains all queued prompts (used during close/disconnect teardown).
    pub fn drain_queued(&mut self) -> Vec<QueuedPrompt> {
        std::mem::take(&mut self.queued)
    }
}

/// Compares two ACP JSON-RPC request ids by canonical JSON representation so
/// numeric `1` never equals string `"1"`.
pub(crate) fn request_ids_equal(a: &RequestId, b: &RequestId) -> bool {
    match (serde_json::to_string(a), serde_json::to_string(b)) {
        (Ok(left), Ok(right)) => left == right,
        _ => a == b,
    }
}
