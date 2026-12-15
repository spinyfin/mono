//! Which native turns consumed a Boss prompt admission, and which `user`
//! records still wait for a turn.
//!
//! The prompt hook counts every prompt it passes in `input-admission.json`
//! before Kiro proceeds, and KAS logs each hook run as a
//! `ContextualHookInvoked` record ahead of the prompt's `user` record and
//! `turn_start`. Two native shapes have no matching admission:
//!
//! - Kiro can start notification turns without passing the prompt hook, so
//!   the turn count exceeds the admission count for the rest of the session.
//!   A notification that does pass the hook consumes an admission just like
//!   typed input: the hook counts successful admissions, not engine writes.
//! - Cancelling a turn can leave a blank `user` record that no turn consumes.
//!
//! Neither is pending input. Treating them as pending made the settle check
//! fail forever, so no engine pane write could land again.

use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ConsumptionEvent {
    /// Byte offset in parent `messages.jsonl` where this prompt consumption was recorded.
    pub offset_bytes: u64,
    /// Whether this consumption was attributed to a prompt admission at the
    /// moment it arrived (either preceded by an unconsumed completed hook pass,
    /// or observed before the transcript logged any prompt-hook passes).
    pub attributed: bool,
}

#[derive(Clone, Debug, Default, bon::Builder)]
#[builder(on(String, into))]
pub(super) struct NativeAdmission {
    /// Logged prompt-hook passes no `turn_start` has consumed yet.
    unconsumed_passes: u64,
    /// Logged prompt-hook passes (exit code 0).
    pub hook_passes: u64,
    /// Logged prompt-hook completions (exit code 0, or `status == "completed"` with omitted exit code).
    pub completed_hook_passes: u64,
    /// Completed prompt-hook passes not yet consumed by a `turn_start` or mid-turn steer `user` record.
    unconsumed_completed_passes: u64,
    /// Logged prompt-hook refusals (any non-zero exit code).
    pub hook_refusals: u64,
    /// The latest prompt hook refused the next user record; consumed once.
    #[builder(default)]
    refused_next_prompt: bool,
    /// The pending unstarted prompt was explicitly refused, with no older pending input.
    #[builder(default)]
    pub pending_refused_prompt: bool,
    /// New turns that started with no unconsumed logged prompt-hook pass.
    /// Counted only once the transcript has shown that it logs passes;
    /// without that evidence every turn is assumed to be admitted.
    pub self_started: u64,
    /// New turns that started with no unconsumed completed prompt-hook pass.
    pub self_started_with_completed: u64,
    /// Prompts folded mid-turn into an already active native turn (Steer mode).
    pub steered_admissions: u64,
    /// A `user` record carrying prompt text that no `turn_start` has consumed.
    pub pending_prompt: bool,
    /// A `user` record written while no turn was active that still awaits its `turn_start`.
    pub pending_unstarted_prompt: bool,
    /// `user` records with no prompt text, never treated as pending input.
    pub blank_user_records: u64,
    /// Ordered native prompt-consumption events (`turn_start` or mid-turn steer `user`).
    #[builder(default)]
    pub consumption_events: Vec<ConsumptionEvent>,
}

impl NativeAdmission {
    /// Observe one parent-session payload. `new_turn` is the ledger's verdict
    /// that a `turn_start` allocated a new generation.
    #[cfg(test)]
    pub fn observe(&mut self, payload: &Value, new_turn: bool) {
        self.observe_at(payload, new_turn, false, 0);
    }

    /// Observe one parent-session payload at `offset_bytes`, knowing whether a
    /// parent native turn was already active before this record.
    pub fn observe_at(&mut self, payload: &Value, new_turn: bool, active_before: bool, offset_bytes: u64) {
        match payload["type"].as_str() {
            Some("ContextualHookInvoked") if is_prompt_hook(payload) => {
                self.refused_next_prompt = payload["exitCode"].as_i64().is_some_and(|code| code != 0);
                match payload["exitCode"].as_i64() {
                    Some(0) => {
                        self.hook_passes += 1;
                        self.unconsumed_passes += 1;
                        self.completed_hook_passes += 1;
                        self.unconsumed_completed_passes += 1;
                    }
                    Some(_) => self.hook_refusals += 1,
                    None if payload["status"].as_str() == Some("completed") => {
                        self.completed_hook_passes += 1;
                        self.unconsumed_completed_passes += 1;
                    }
                    None => {}
                }
            }
            Some("user") if has_prompt_text(&payload["content"]) => {
                self.pending_refused_prompt =
                    self.refused_next_prompt && !active_before && !self.pending_unstarted_prompt;
                self.refused_next_prompt = false;
                self.pending_prompt = true;
                if active_before {
                    // Mid-turn steering folds into the active generation without
                    // emitting a separate `turn_start`; the active turn's own
                    // `turn_end` bounds completion.
                    let hook_logged = self.unconsumed_completed_passes > 0;
                    let attributed = hook_logged || self.completed_hook_passes == 0;
                    if hook_logged {
                        self.unconsumed_completed_passes -= 1;
                        self.steered_admissions += 1;
                    }
                    self.consumption_events.push(ConsumptionEvent {
                        offset_bytes,
                        attributed,
                    });
                } else {
                    self.pending_unstarted_prompt = true;
                }
            }
            Some("user") => {
                self.refused_next_prompt = false;
                self.blank_user_records += 1;
            }
            Some("turn_start") if new_turn => {
                self.refused_next_prompt = false;
                self.pending_refused_prompt = false;
                self.pending_prompt = false;
                self.pending_unstarted_prompt = false;
                if self.unconsumed_passes > 0 {
                    self.unconsumed_passes -= 1;
                } else if self.hook_passes > 0 {
                    self.self_started += 1;
                }
                let hook_logged = self.unconsumed_completed_passes > 0;
                let attributed = hook_logged || self.completed_hook_passes == 0;
                if hook_logged {
                    self.unconsumed_completed_passes -= 1;
                } else if self.completed_hook_passes > 0 {
                    self.self_started_with_completed += 1;
                }
                self.consumption_events.push(ConsumptionEvent {
                    offset_bytes,
                    attributed,
                });
            }
            _ => {}
        }
    }

    /// Native turns that consumed a prompt admission, out of `turns` total.
    pub fn admitted_turns(&self, turns: u64) -> u64 {
        turns.saturating_sub(self.self_started)
    }

    /// Reconcile `admitted` hook admissions against recorded pre-admission
    /// transcript byte offsets and native prompt-consumption events.
    ///
    /// Each recorded byte offset in `admitted_at_bytes` must match a distinct
    /// native consumption event (`turn_start` or mid-turn steer `user`) written
    /// at or after that offset. Any untracked admissions (for example, test
    /// fixtures or pre-upgrade state files without `admitted_at_bytes`) fall
    /// back to unused attributed consumption events.
    pub fn consumed_admissions(&self, admitted: u64, admitted_at_bytes: &[u64]) -> u64 {
        let tracked_len = admitted_at_bytes.len().min(admitted as usize);
        let tracked = &admitted_at_bytes[..tracked_len];
        let mut used = vec![false; self.consumption_events.len()];
        let mut cursor = 0usize;
        let mut matched_offsets = 0u64;
        for &admitted_offset in tracked {
            while cursor < self.consumption_events.len()
                && self.consumption_events[cursor].offset_bytes < admitted_offset
            {
                cursor += 1;
            }
            if cursor < self.consumption_events.len() {
                used[cursor] = true;
                matched_offsets += 1;
                cursor += 1;
            } else {
                break;
            }
        }
        let untracked = admitted.saturating_sub(tracked_len as u64);
        if untracked == 0 {
            return matched_offsets;
        }
        let unused_matching = self
            .consumption_events
            .iter()
            .enumerate()
            .filter(|(idx, event)| !used[*idx] && event.attributed)
            .count() as u64;
        matched_offsets + unused_matching.min(untracked)
    }

    pub fn detail(&self) -> String {
        format!(
            "prompt-hook passes: {}; completed hook passes: {}; unconsumed hook passes: {}; prompt-hook refusals: {}; \
             self-started turns: {}; steered admissions: {}; pending native prompt: {}; pending unstarted prompt: {}; \
             blank user records: {}",
            self.hook_passes,
            self.completed_hook_passes,
            self.unconsumed_passes,
            self.hook_refusals,
            self.self_started,
            self.steered_admissions,
            self.pending_prompt,
            self.pending_unstarted_prompt,
            self.blank_user_records
        )
    }
}

fn is_prompt_hook(payload: &Value) -> bool {
    matches!(
        payload["name"].as_str(),
        Some("boss-UserPromptSubmit" | "UserPromptSubmit")
    )
}

/// A blank `user` record alone is not evidence of pending input. An admitted
/// blank prompt is still held by the separate hook-admission count until its
/// turn starts; cancellation residue has no such admission.
fn has_prompt_text(content: &Value) -> bool {
    match content {
        Value::String(text) => !text.trim().is_empty(),
        Value::Array(parts) => parts
            .iter()
            .any(|part| part["text"].as_str().is_some_and(|text| !text.trim().is_empty())),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pass() -> Value {
        json!({"type":"ContextualHookInvoked", "name":"boss-UserPromptSubmit", "status":"completed", "exitCode":0})
    }

    fn user(text: &str) -> Value {
        json!({"type":"user", "content":[{"type":"text", "text":text}]})
    }

    fn start() -> Value {
        json!({"type":"turn_start"})
    }

    #[test]
    fn turns_without_a_logged_prompt_hook_pass_are_self_started() {
        let mut admission = NativeAdmission::default();
        for (payload, new_turn) in [(pass(), false), (user("brief"), false), (start(), true)] {
            admission.observe(&payload, new_turn);
        }
        assert_eq!((admission.self_started, admission.admitted_turns(1)), (0, 1));
        for (payload, new_turn) in [(user("Background job ended"), false), (start(), true)] {
            admission.observe(&payload, new_turn);
        }
        assert_eq!((admission.self_started, admission.admitted_turns(2)), (1, 1));
        assert!(!admission.pending_prompt);
    }

    #[test]
    fn a_transcript_that_never_logged_a_pass_attributes_every_turn() {
        let mut admission = NativeAdmission::default();
        admission.observe(
            &json!({"type":"ContextualHookInvoked", "name":"boss-UserPromptSubmit", "exitCode":2}),
            false,
        );
        admission.observe(&start(), true);
        admission.observe(&start(), true);
        assert_eq!(admission.admitted_turns(2), 2);
        assert_eq!(admission.hook_refusals, 1);
    }

    #[test]
    fn only_prompt_text_is_pending_and_a_replayed_start_does_not_consume_it() {
        let mut admission = NativeAdmission::default();
        for blank in [
            user(""),
            user("  "),
            json!({"type":"user", "content":[]}),
            json!({"type":"user"}),
        ] {
            admission.observe(&blank, false);
        }
        assert!(!admission.pending_prompt);
        assert_eq!(admission.blank_user_records, 4);
        admission.observe(&json!({"type":"user", "content":"queued"}), false);
        admission.observe(&start(), false);
        assert!(admission.pending_prompt);
        admission.observe(&start(), true);
        assert!(!admission.pending_prompt);
    }
}
