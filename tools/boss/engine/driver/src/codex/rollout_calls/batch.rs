//! Completion of a cell that issued several commands: the call stays open
//! until every command has its own terminal result, from the cell's output
//! or from a later poll of the session it yielded.
//!
//! The kill switch is `codex_batched_command_results`; off, no call carries
//! batch state and the single-result rules decide the cell as a whole.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use boss_engine_codex_rollout::batch::{Batch, CellPlan, PlannedCall, Status, printed_blocks, result_status};
use boss_engine_codex_rollout::cell::{
    CellOutcome, CellOutput, payload_is_truncated_output, payload_session_id, write_stdin_call_count,
    write_stdin_session_id,
};
use boss_engine_codex_rollout::{extract_structured_exit_code, flatten_tool_output_text};
use serde_json::Value;

use super::{
    CommandOutputKind, OutputDisposition, RolloutCallTracker, RolloutToolCall, WaitBinding, command_output_kind,
    unified_exec_header,
};

static BATCHED_RESULTS_ENABLED: AtomicBool = AtomicBool::new(true);

/// Mirror the engine's `codex_batched_command_results` kill switch.
pub fn set_batched_command_results_enabled(enabled: bool) {
    BATCHED_RESULTS_ENABLED.store(enabled, Ordering::Release);
}

/// Apply the kill switch from a feature-flags file. A spoke host has no live
/// flag store, only the replica the engine pushes to it.
pub fn apply_batched_command_results_flag(path: &Path) {
    let flags = boss_feature_flags::FeatureFlagsStore::new(path.to_path_buf());
    set_batched_command_results_enabled(flags.peek_enabled(boss_feature_flags::CODEX_BATCHED_COMMAND_RESULTS_FLAG));
}

#[cfg(test)]
thread_local! {
    /// Stands in for the process-wide switch on one test thread, so a test of
    /// the off state cannot change what a parallel test observes.
    pub(super) static TEST_OVERRIDE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

pub(super) fn batched_command_results_enabled() -> bool {
    #[cfg(test)]
    if let Some(enabled) = TEST_OVERRIDE.get() {
        return enabled;
    }
    BATCHED_RESULTS_ENABLED.load(Ordering::Acquire)
}

/// What a multi-call cell is, carried on its [`RolloutToolCall`].
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(in crate::codex) enum CallBatch {
    /// A cell that started several commands.
    Commands(Box<CommandBatch>),
    /// A cell that only polls sessions.
    Poll(CellPlan),
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(in crate::codex) struct CommandBatch {
    batch: Batch,
    /// The batch's own cell, once it has yielded. A `wait` on any other cell
    /// is a poll, whose blocks are not the batch script's.
    own_cell: Option<String>,
    /// Polls of these commands whose own cell yielded, by that cell's id.
    polls: BTreeMap<String, PendingPoll>,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
struct PendingPoll {
    plan: Option<CellPlan>,
    /// The session a single-session poll named.
    session: Option<String>,
    printed: Vec<String>,
}

impl CallBatch {
    pub(in crate::codex) fn from_plan(plan: CellPlan) -> Self {
        if plan.issues_commands() {
            Self::Commands(Box::new(CommandBatch {
                batch: Batch::new(plan),
                own_cell: None,
                polls: BTreeMap::new(),
            }))
        } else {
            Self::Poll(plan)
        }
    }
}

impl RolloutToolCall {
    fn command_batch(&self) -> Option<&CommandBatch> {
        match &self.batch {
            Some(CallBatch::Commands(commands)) => Some(commands),
            _ => None,
        }
    }

    fn command_batch_mut(&mut self) -> Option<&mut CommandBatch> {
        match &mut self.batch {
            Some(CallBatch::Commands(commands)) => Some(commands),
            _ => None,
        }
    }

    fn poll_plan(&self) -> Option<&CellPlan> {
        match &self.batch {
            Some(CallBatch::Poll(plan)) => Some(plan),
            _ => None,
        }
    }

    /// The structured tool response for a multi-command cell, which replaces
    /// the raw output: no single block of it speaks for the whole call.
    pub(in crate::codex) fn batch_response(&self) -> Option<Value> {
        self.command_batch()?.batch.response()
    }

    /// The commands of a partly finished batch that are still open.
    pub(super) fn open_batch_commands(&self) -> Option<String> {
        self.command_batch()?.batch.open_commands()
    }
}

impl RolloutCallTracker {
    /// Handle an output belonging to a multi-command cell or to a poll of one
    /// of its sessions. `None` for every other output.
    pub(super) fn observe_batch_output(
        &mut self,
        call_id: &str,
        output: &Value,
        parsed: Option<&CellOutput>,
        binding: Option<&WaitBinding>,
    ) -> Option<OutputDisposition> {
        let origin = match binding {
            Some(binding) => binding.origin.clone(),
            None => {
                let call = self.calls.get(call_id)?;
                if call.command_batch().is_some() {
                    call_id.to_owned()
                } else if !call.issues_command {
                    self.polled_batch_origin(call_id, output, parsed)?
                } else {
                    return None;
                }
            }
        };
        let commands = self.calls.get(&origin)?.command_batch()?;

        // Whether this output is a poll's rather than the batch cell's own.
        let pending = match binding {
            Some(binding) if commands.own_cell.as_ref() == Some(&binding.cell_id) => None,
            Some(binding) => Some(commands.polls.get(&binding.cell_id).cloned().unwrap_or_default()),
            None if origin != call_id => {
                let call = self.calls.get(call_id)?;
                Some(PendingPoll {
                    plan: call.poll_plan().cloned(),
                    session: sole_polled_session(&call.tool_input),
                    printed: Vec::new(),
                })
            }
            None => None,
        };
        let before = commands.batch.running_sessions();
        let mut commands = commands.clone();
        if let Some(binding) = binding {
            commands.polls.remove(&binding.cell_id);
        }
        self.last_call_id = Some(origin.clone());

        let mut yielded = None;
        match (parsed, pending) {
            (
                Some(CellOutput {
                    outcome: CellOutcome::Yielded { cell_id },
                    ..
                }),
                pending,
            ) => {
                let blocks = printed_blocks(output);
                match pending {
                    Some(mut poll) => {
                        commands.batch.record_body(&blocks);
                        poll.printed.extend(blocks);
                        commands.polls.insert(cell_id.clone(), poll);
                    }
                    None => {
                        commands.batch.record_yielded(&blocks);
                        commands.own_cell = Some(cell_id.clone());
                    }
                }
                self.cells.insert(cell_id.clone(), origin.clone());
                yielded = Some(cell_id.clone());
            }
            (Some(_), None) => commands.batch.complete_cell(&printed_blocks(output)),
            (Some(parsed), Some(poll)) => {
                let blocks = printed_blocks(output);
                commands.batch.record_body(&blocks);
                match &poll.plan {
                    Some(plan) => {
                        let printed: Vec<String> = poll.printed.iter().cloned().chain(blocks).collect();
                        let fallback = poll.session.as_ref().filter(|_| plan.calls.len() == 1);
                        for reading in plan.readings(&printed) {
                            if let Some(session) = reading.session_id.as_ref().or(fallback) {
                                commands.batch.observe_session(session, reading.status);
                            }
                        }
                    }
                    // An unrecognised single poll: the pre-batch rule, one
                    // structured result or a truncated one that shows an exit.
                    None => {
                        let status = serde_json::from_str::<Value>(&parsed.payload)
                            .ok()
                            .and_then(|value| result_status(&value))
                            .or_else(|| {
                                payload_is_truncated_output(&parsed.payload).then_some((None, Status::Exited(None)))
                            });
                        if let Some((seen, status)) = status
                            && let Some(session) = seen.or(poll.session)
                        {
                            commands.batch.observe_session(&session, status);
                        }
                    }
                }
            }
            // A direct (non-envelope) poll result.
            (None, Some(poll)) => {
                commands.batch.record_body(&[flatten_tool_output_text(output)]);
                if command_output_kind(output) == CommandOutputKind::Terminal
                    && let Some(session) = poll.session
                {
                    commands
                        .batch
                        .observe_session(&session, Status::Exited(direct_exit_code(output)));
                }
            }
            // The batch cell itself failed or was aborted (`Script failed`):
            // no command is known to have finished.
            (None, None) => commands.batch.record_body(&[flatten_tool_output_text(output)]),
        }

        let running = commands.batch.running_sessions();
        for session in before.iter().filter(|session| !running.contains(session)) {
            self.sessions.remove(session);
        }
        for session in &running {
            self.sessions.insert(session.clone(), origin.clone());
        }
        let done = yielded.is_none() && commands.batch.all_exited();
        if let Some(call) = self.calls.get_mut(&origin)
            && let Some(slot) = call.command_batch_mut()
        {
            *slot = commands;
        }
        if origin != call_id {
            self.calls.remove(call_id);
        }
        if let Some(cell_id) = yielded {
            return Some(OutputDisposition::StillRunning { cell_id: Some(cell_id) });
        }
        if done {
            return self.calls.remove(&origin).map(OutputDisposition::Completed);
        }
        if running.is_empty() {
            self.calls
                .get(&origin)
                .cloned()
                .map(OutputDisposition::UnconfirmedResult)
        } else {
            Some(OutputDisposition::StillRunning { cell_id: None })
        }
    }

    /// The one batch that started the sessions a poll cell reports on. `None`
    /// when they belong to no batch or to more than one call.
    fn polled_batch_origin(&self, call_id: &str, output: &Value, parsed: Option<&CellOutput>) -> Option<String> {
        let call = self.calls.get(call_id)?;
        let mut sessions: Vec<String> = write_stdin_session_id(&call.tool_input).into_iter().collect();
        if let Some(plan) = call.poll_plan() {
            sessions.extend(plan.calls.iter().filter_map(|planned| match planned {
                PlannedCall::Poll { session_id } => session_id.clone(),
                PlannedCall::Exec { .. } => None,
            }));
            let readings = plan.readings(&printed_blocks(output));
            sessions.extend(readings.into_iter().filter_map(|reading| reading.session_id));
        }
        if let Some(parsed) = parsed {
            sessions.extend(payload_session_id(&parsed.payload));
        }
        let mut origins: Vec<&String> = sessions
            .iter()
            .filter_map(|session| self.sessions.get(session))
            .collect();
        origins.sort();
        origins.dedup();
        match origins.as_slice() {
            [origin] => Some((*origin).clone()),
            _ => None,
        }
    }
}

/// The session a poll's one `write_stdin` call targets. A script with several
/// call sites names none: a result without its own id could be any of theirs.
fn sole_polled_session(tool_input: &Value) -> Option<String> {
    let script = tool_input.get("script").and_then(Value::as_str);
    if script.is_some_and(|script| write_stdin_call_count(script) != 1) {
        return None;
    }
    write_stdin_session_id(tool_input)
}

/// The exit code of a terminal non-envelope poll result, when it states one.
fn direct_exit_code(output: &Value) -> Option<i64> {
    extract_structured_exit_code(output).or_else(|| {
        let text = flatten_tool_output_text(output);
        unified_exec_header(&text)
            .lines()
            .find_map(|line| line.trim_start().strip_prefix("Process exited with code "))
            .and_then(|code| code.trim().parse().ok())
    })
}
