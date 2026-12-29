//! Completion of a cell that issued several commands: the call stays open
//! until every command has its own terminal result, from the cell's output
//! or from a later poll of the session it yielded.
//!
//! The kill switch is `codex_batched_command_results`; off, no call carries
//! batch state and the single-result rules decide the cell as a whole.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use boss_engine_codex_rollout::batch::{Batch, CellPlan, PlannedCall, Reading, Status, printed_blocks};
use boss_engine_codex_rollout::cell::{
    CellOutcome, CellOutput, payload_session_id, write_stdin_call_count, write_stdin_session_id,
    write_stdin_session_ids_from_script,
};
use boss_engine_codex_rollout::{extract_structured_exit_code, flatten_tool_output_text};
use serde_json::Value;

use super::{
    CommandOutputKind, OpenPoll, OutputDisposition, RolloutCallTracker, RolloutToolCall, WaitBinding,
    command_output_kind, unified_exec_header,
};

static BATCHED_RESULTS_ENABLED: AtomicBool = AtomicBool::new(true);

/// Mirror the engine's `codex_batched_command_results` kill switch.
pub fn set_batched_command_results_enabled(enabled: bool) {
    BATCHED_RESULTS_ENABLED.store(enabled, Ordering::Release);
}

/// The process-wide switch, without the per-test thread override. This is
/// the value a host or spoke's replica apply actually changed.
pub fn batched_command_results_switch_enabled() -> bool {
    BATCHED_RESULTS_ENABLED.load(Ordering::Acquire)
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
    pub(super) static TEST_OVERRIDE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(Some(true)) };
}

pub(super) fn batched_command_results_enabled() -> bool {
    #[cfg(test)]
    if let Some(enabled) = TEST_OVERRIDE.get() {
        return enabled;
    }
    batched_command_results_switch_enabled()
}

/// What a multi-call cell is, carried on its [`RolloutToolCall`].
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(in crate::codex) enum CallBatch {
    /// A cell that started several commands.
    Commands(Box<CommandBatch>),
    /// A cell that only polls sessions.
    Poll(CellPlan),
    /// A cell with multiple call sites (including mixed `exec_command` +
    /// `write_stdin` scripts) whose script could not be statically planned.
    /// No single result may complete it.
    UnplannedCommands,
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

    pub(super) fn is_unplanned_commands(&self) -> bool {
        matches!(self.batch, Some(CallBatch::UnplannedCommands))
    }

    pub(super) fn has_running_batch_sessions(&self) -> bool {
        self.command_batch()
            .is_some_and(|commands| !commands.batch.running_sessions().is_empty())
    }

    pub(super) fn has_command_batch(&self) -> bool {
        matches!(self.batch, Some(CallBatch::Commands(_) | CallBatch::UnplannedCommands))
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

enum PollTarget {
    SingleOrigin(String),
    MultiOrPartial { untracked: Vec<String> },
    Untracked,
}

impl RolloutCallTracker {
    pub(in crate::codex) fn has_running_batch_sessions(&self, call_id: &str) -> bool {
        self.calls
            .get(call_id)
            .is_some_and(RolloutToolCall::has_running_batch_sessions)
    }

    pub(in crate::codex) fn poll_plan_for_output(
        &self,
        call_id: &str,
    ) -> Option<(boss_engine_codex_rollout::batch::CellPlan, Option<String>, Vec<String>)> {
        let origin = self
            .waits
            .get(call_id)
            .map(|binding| binding.origin.as_str())
            .unwrap_or(call_id);
        let call = self.calls.get(origin)?;
        let plan = call.poll_plan()?.clone();
        let fallback = sole_polled_session(&call.tool_input);
        Some((plan, fallback, call.poll_printed.clone()))
    }

    /// Handle an output belonging to a multi-command cell or to a poll of one
    /// of its sessions. `None` for every other output.
    pub(super) fn observe_batch_output(
        &mut self,
        call_id: &str,
        output: &Value,
        parsed: Option<&CellOutput>,
        binding: Option<&WaitBinding>,
    ) -> Option<OutputDisposition> {
        // A planned poll that touched several origins keeps its own call as
        // the origin of the cell it yielded. Route the wait's output back
        // through the same multi-origin reading instead of letting the
        // single-result correlator see a payload it cannot attribute.
        if let Some(binding) = binding {
            let poll = self.calls.get(&binding.origin).and_then(|call| {
                (call.multi_origin_poll && call.poll_plan().is_some()).then(|| {
                    let untracked = match &call.open_poll {
                        Some(OpenPoll::Session(session)) => vec![session.clone()],
                        _ => Vec::new(),
                    };
                    (binding.origin.clone(), untracked)
                })
            });
            if let Some((origin, untracked)) = poll {
                return Some(self.observe_multi_or_partial_poll(&origin, output, parsed, untracked));
            }
        }
        let origin = match binding {
            Some(binding) => binding.origin.clone(),
            None => {
                let call = self.calls.get(call_id)?;
                if call.has_command_batch() {
                    call_id.to_owned()
                } else if !call.issues_command {
                    match self.classify_poll_target(call_id, output, parsed) {
                        PollTarget::SingleOrigin(origin) => origin,
                        PollTarget::MultiOrPartial { untracked } => {
                            return Some(self.observe_multi_or_partial_poll(call_id, output, parsed, untracked));
                        }
                        PollTarget::Untracked => return None,
                    }
                } else {
                    return None;
                }
            }
        };
        if self
            .calls
            .get(&origin)
            .is_some_and(RolloutToolCall::is_unplanned_commands)
        {
            return Some(self.observe_unplanned_commands(&origin, parsed, binding));
        }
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
        let exited_before = commands.batch.exited_count();
        let mut commands = commands.clone();
        let removed_poll = binding.and_then(|binding| commands.polls.remove(&binding.cell_id));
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
            (Some(_), Some(poll)) => {
                let blocks = printed_blocks(output);
                commands.batch.record_body(&blocks);
                if let Some(plan) = &poll.plan {
                    let printed: Vec<String> = poll.printed.iter().cloned().chain(blocks).collect();
                    let fallback = poll.session.as_ref().filter(|_| plan.calls.len() == 1);
                    for reading in plan.readings(&printed) {
                        if let Some(session) = reading.session_id.as_ref().or(fallback) {
                            commands.batch.observe_session(session, reading.status);
                        }
                    }
                }
                // Without a plan we cannot prove the script printed the whole
                // result rather than a projected stdout field (`r.output`), so
                // leave the polled session open.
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
        let rearmed_cell = if yielded.is_none() && !running.is_empty() {
            binding.map(|binding| {
                self.cells.insert(binding.cell_id.clone(), origin.clone());
                if commands.own_cell.as_ref() != Some(&binding.cell_id)
                    && let Some(poll) = removed_poll
                {
                    commands.polls.insert(binding.cell_id.clone(), poll);
                }
                binding.cell_id.clone()
            })
        } else {
            None
        };
        let finished_result = exited_before < commands.batch.exited_count();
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
        if running.is_empty() || finished_result {
            // A completed cell that finished at least one command still owes
            // its output to capture / denial scanning, even while a sibling
            // keeps the call open. The session bindings were re-armed above.
            self.calls
                .get(&origin)
                .cloned()
                .map(OutputDisposition::UnconfirmedResult)
        } else {
            Some(OutputDisposition::StillRunning { cell_id: rearmed_cell })
        }
    }

    /// An unplanned multi-call command cell: never let a single result
    /// complete it. Keep the call open and re-arm any consumed wait binding.
    fn observe_unplanned_commands(
        &mut self,
        origin: &str,
        parsed: Option<&CellOutput>,
        binding: Option<&WaitBinding>,
    ) -> OutputDisposition {
        self.last_call_id = Some(origin.to_owned());
        if let Some(CellOutput {
            outcome: CellOutcome::Yielded { cell_id },
            ..
        }) = parsed
        {
            self.cells.insert(cell_id.clone(), origin.to_owned());
            return OutputDisposition::StillRunning {
                cell_id: Some(cell_id.clone()),
            };
        }
        if let Some(binding) = binding {
            self.cells.insert(binding.cell_id.clone(), origin.to_owned());
        }
        let call = self.calls.get(origin).expect("origin call exists").clone();
        OutputDisposition::UnconfirmedResult(call)
    }

    /// A poll touching multiple tracked origins (at least one with batch
    /// state), or a tracked batch plus an untracked session. A fully planned
    /// poll is authoritative about which session each result belongs to, so
    /// apply every reading to its origin and keep only readings with no
    /// certain session unapplied. The poll call itself stays open when a
    /// session is untracked.
    fn observe_multi_or_partial_poll(
        &mut self,
        call_id: &str,
        output: &Value,
        parsed: Option<&CellOutput>,
        untracked: Vec<String>,
    ) -> OutputDisposition {
        self.last_call_id = Some(call_id.to_owned());
        if let Some(call) = self.calls.get_mut(call_id) {
            call.multi_origin_poll = true;
            if let Some(first_untracked) = untracked.first() {
                call.open_poll = Some(OpenPoll::Session(first_untracked.clone()));
            }
        }
        if let Some(CellOutput {
            outcome: CellOutcome::Yielded { cell_id },
            ..
        }) = parsed
        {
            if let Some(call) = self.calls.get_mut(call_id) {
                call.poll_printed.extend(printed_blocks(output));
            }
            self.cells.insert(cell_id.clone(), call_id.to_owned());
            return OutputDisposition::StillRunning {
                cell_id: Some(cell_id.clone()),
            };
        }
        let mut results = Vec::new();
        if matches!(
            parsed,
            Some(CellOutput {
                outcome: CellOutcome::Completed,
                ..
            })
        ) && let Some((plan, already_printed)) = self
            .calls
            .get(call_id)
            .and_then(|call| call.poll_plan().map(|plan| (plan.clone(), call.poll_printed.clone())))
        {
            let printed: Vec<String> = already_printed.into_iter().chain(printed_blocks(output)).collect();
            results = self.apply_poll_readings(plan.readings(&printed));
        }
        let call = if untracked.is_empty() {
            self.calls.remove(call_id).expect("poll call exists")
        } else {
            self.calls.get(call_id).expect("poll call exists").clone()
        };
        if !results.is_empty() {
            return OutputDisposition::Origins(results);
        }
        OutputDisposition::UnconfirmedResult(call)
    }

    /// Apply readings and return every affected origin with its own output,
    /// retaining still-running origins for subsequent polls.
    fn apply_poll_readings(&mut self, readings: Vec<Reading>) -> Vec<(RolloutToolCall, Value)> {
        let mut origins: BTreeMap<String, Vec<Reading>> = BTreeMap::new();
        for reading in readings {
            if let Some(origin) = reading
                .session_id
                .as_ref()
                .and_then(|session| self.sessions.get(session))
            {
                origins.entry(origin.clone()).or_default().push(reading);
            }
        }
        let mut results = Vec::new();
        for (origin, readings) in origins {
            let Some(call) = self.calls.get_mut(&origin) else {
                continue;
            };
            let (response, done, running) = if let Some(commands) = call.command_batch_mut() {
                for reading in &readings {
                    commands.batch.record_body(&[reading.output.to_string()]);
                    if let Some(session) = &reading.session_id {
                        commands.batch.observe_session(session, reading.status);
                    }
                }
                (
                    commands.batch.response(),
                    commands.batch.all_exited(),
                    commands.batch.running_sessions(),
                )
            } else {
                let done = readings
                    .iter()
                    .any(|reading| matches!(reading.status, Status::Exited(_)));
                (readings.last().map(|reading| reading.output.clone()), done, Vec::new())
            };
            if let Some(response) = response {
                results.push((call.clone(), response));
            }
            let sessions = self.sessions.entries_in_order();
            for (session, mapped) in sessions {
                if mapped == origin && (done || (call.has_command_batch() && !running.contains(&session))) {
                    self.sessions.remove(&session);
                }
            }
            if done {
                self.calls.remove(&origin);
            }
        }
        results
    }

    /// Classify which origin(s) a poll cell references.
    fn classify_poll_target(&self, call_id: &str, output: &Value, parsed: Option<&CellOutput>) -> PollTarget {
        let Some(call) = self.calls.get(call_id) else {
            return PollTarget::Untracked;
        };
        let mut sessions: Vec<String> = write_stdin_session_id(&call.tool_input).into_iter().collect();
        if let Some(script) = call.tool_input.get("script").and_then(Value::as_str) {
            sessions.extend(write_stdin_session_ids_from_script(script));
        }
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
        sessions.sort();
        sessions.dedup();
        let mut origins: Vec<String> = Vec::new();
        let mut untracked: Vec<String> = Vec::new();
        for session in &sessions {
            match self.sessions.get(session) {
                Some(origin) => {
                    if !origins.contains(origin) {
                        origins.push(origin.clone());
                    }
                }
                None => untracked.push(session.clone()),
            }
        }
        if origins.is_empty() {
            return PollTarget::Untracked;
        }
        if origins.len() == 1 && untracked.is_empty() {
            return PollTarget::SingleOrigin(origins.into_iter().next().expect("one origin"));
        }
        // Only intercept multi-origin / partial polls when at least one
        // affected origin carries batch state.
        let touches_batch = origins
            .iter()
            .any(|origin| self.calls.get(origin).is_some_and(RolloutToolCall::has_command_batch));
        if touches_batch {
            PollTarget::MultiOrPartial { untracked }
        } else {
            PollTarget::Untracked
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
