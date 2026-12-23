//! Per-command accounting for a cell that issues several shell commands.
//!
//! The harness reports one output for the whole cell, holding one block per
//! `text()` call. Which command a block belongs to is read statically from
//! the script ([`script::plan_cell_script`]); a result that cannot be tied
//! to a command that way is never counted, and its command stays open.

mod script;

pub use script::{CellPlan, PlannedCall, has_multiple_command_calls, plan_cell_script};

/// Static classification of a cell script's command / poll structure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CellScriptPlan {
    /// A script whose calls and printed blocks were statically planned.
    Planned(CellPlan),
    /// A script with two or more command-starting call sites (or one command
    /// plus a `write_stdin` targeting a literal session id) whose shape could
    /// not be statically planned. No single result may complete it.
    UnplannedMultiCommand,
}

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::cell::parse_cell_output;

/// Marker on the synthesized tool response for a multi-command cell. It lets
/// consumers that gate on a single command's exit status (PR-URL capture)
/// tell a batch response from an ordinary failed command, whose nonzero
/// status really does make its output unreliable.
pub const BATCH_RESPONSE_MARKER: &str = "boss_batched";

/// Whether `value` is the synthesized tool response for a multi-command cell.
pub fn is_batch_response(value: &Value) -> bool {
    value
        .get(BATCH_RESPONSE_MARKER)
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// What one result block says about a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Status {
    Running,
    /// `None` when the command is known to have exited but not with what.
    Exited(Option<i64>),
}

/// One result tied to the call that produced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reading {
    /// Index into [`CellPlan::calls`].
    pub call: usize,
    pub session_id: Option<String>,
    pub status: Status,
    /// The unwrapped result belonging to this call.
    pub output: Value,
}

/// The blocks a cell's script printed: the output content blocks without the
/// harness header. A single-string output is split into the consecutive JSON
/// documents it holds, when that is all it holds.
pub fn printed_blocks(output: &Value) -> Vec<String> {
    let after_header = |text: &str| parse_cell_output(text).map(|cell| cell.payload);
    match output {
        Value::Array(blocks) => {
            let mut texts = blocks
                .iter()
                .filter_map(|block| block.get("text").and_then(Value::as_str).or_else(|| block.as_str()));
            let Some(first) = texts.next() else {
                return Vec::new();
            };
            let lead = after_header(first).unwrap_or_else(|| first.to_owned());
            std::iter::once(lead)
                .filter(|lead| !lead.is_empty())
                .chain(texts.map(str::to_owned))
                .collect()
        }
        Value::String(text) => {
            let payload = after_header(text).unwrap_or_else(|| text.clone());
            let documents: Result<Vec<Value>, _> = serde_json::Deserializer::from_str(&payload).into_iter().collect();
            match documents {
                Ok(documents) => documents.iter().map(Value::to_string).collect(),
                Err(_) => vec![payload],
            }
        }
        _ => Vec::new(),
    }
}

/// Capture text from a batch, unwrapping each shell result independently.
/// Preserve diagnostics that are not structured result chunks.
pub fn capture_text(response: &Value) -> Option<String> {
    if !is_batch_response(response) {
        return None;
    }
    let blocks = response.get("output_blocks").and_then(Value::as_array);
    let fallback;
    let texts = if let Some(blocks) = blocks {
        blocks.iter().filter_map(Value::as_str).collect::<Vec<_>>()
    } else {
        fallback = printed_blocks(&Value::String(response.get("output")?.as_str()?.to_owned()));
        fallback.iter().map(String::as_str).collect()
    };
    Some(
        texts
            .into_iter()
            .map(|block| {
                serde_json::from_str::<Value>(block)
                    .ok()
                    .and_then(|value| value.get("output").and_then(Value::as_str).map(str::to_owned))
                    .unwrap_or_else(|| block.to_owned())
            })
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

/// The status a structured harness result reports, with its session id.
/// `None` for anything that is not a command result.
pub fn result_status(value: &Value) -> Option<(Option<String>, Status)> {
    let session_id = match value.get("session_id") {
        Some(Value::String(text)) => Some(text.clone()),
        Some(Value::Number(number)) => Some(number.to_string()),
        _ => None,
    };
    let exit_code = value
        .get("exit_code")
        .or_else(|| value.get("metadata")?.get("exit_code"))
        .and_then(crate::parse_exit_code_value);
    match exit_code {
        Some(code) => Some((session_id, Status::Exited(Some(code)))),
        None if session_id.is_some() || value.get("chunk_id").is_some() => Some((session_id, Status::Running)),
        None => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum CommandState {
    /// No result attributable to this command has been seen.
    Unaccounted,
    Running(String),
    Exited(Option<i64>),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct BatchCommand {
    command: Option<String>,
    state: CommandState,
}

/// Progress of one multi-command cell.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Batch {
    plan: CellPlan,
    commands: Vec<BatchCommand>,
    /// Blocks the cell itself has printed, across yields.
    printed: Vec<String>,
    /// Every block seen for these commands, for the completion's body.
    body: Vec<String>,
}

impl Batch {
    /// `plan` must list only command-issuing calls.
    pub fn new(plan: CellPlan) -> Self {
        let commands = plan
            .calls
            .iter()
            .map(|call| BatchCommand {
                command: match call {
                    PlannedCall::Exec { command } => command.clone(),
                    PlannedCall::Poll { .. } => None,
                },
                state: CommandState::Unaccounted,
            })
            .collect();
        Self {
            plan,
            commands,
            printed: Vec::new(),
            body: Vec::new(),
        }
    }

    /// Record blocks towards the completion's body.
    pub fn record_body(&mut self, blocks: &[String]) {
        self.body.extend_from_slice(blocks);
    }

    /// Record blocks the batch's own cell printed before yielding.
    pub fn record_yielded(&mut self, blocks: &[String]) {
        self.printed.extend_from_slice(blocks);
        self.record_body(blocks);
    }

    /// The batch's own cell completed: attribute everything it printed.
    pub fn complete_cell(&mut self, blocks: &[String]) {
        self.record_yielded(blocks);
        for reading in self.plan.readings(&self.printed) {
            let Some(command) = self.commands.get_mut(reading.call) else {
                continue;
            };
            if matches!(command.state, CommandState::Exited(_)) {
                continue;
            }
            match (reading.status, reading.session_id) {
                (Status::Exited(code), _) => command.state = CommandState::Exited(code),
                (Status::Running, Some(session)) => command.state = CommandState::Running(session),
                (Status::Running, None) => {}
            }
        }
    }

    /// A later poll of `session_id` reported `status`. Only the command that
    /// yielded that session is affected.
    pub fn observe_session(&mut self, session_id: &str, status: Status) {
        let Status::Exited(code) = status else {
            return;
        };
        for command in &mut self.commands {
            if matches!(&command.state, CommandState::Running(session) if session == session_id) {
                command.state = CommandState::Exited(code);
            }
        }
    }

    /// Sessions of the commands still running.
    pub fn running_sessions(&self) -> Vec<String> {
        self.commands
            .iter()
            .filter_map(|command| match &command.state {
                CommandState::Running(session) => Some(session.clone()),
                _ => None,
            })
            .collect()
    }

    pub fn all_exited(&self) -> bool {
        self.commands
            .iter()
            .all(|command| matches!(command.state, CommandState::Exited(_)))
    }

    /// How many commands have a terminal result. The driver compares this
    /// before and after one output record to tell whether the record carried
    /// a newly finished command.
    pub fn exited_count(&self) -> usize {
        self.commands
            .iter()
            .filter(|command| matches!(command.state, CommandState::Exited(_)))
            .count()
    }

    /// The commands not yet exited, one per line, when that is a strict and
    /// fully named subset of the cell's commands.
    pub fn open_commands(&self) -> Option<String> {
        let open: Vec<_> = self
            .commands
            .iter()
            .filter(|command| !matches!(command.state, CommandState::Exited(_)))
            .collect();
        if open.is_empty() || open.len() == self.commands.len() {
            return None;
        }
        let named: Option<Vec<&str>> = open.iter().map(|command| command.command.as_deref()).collect();
        Some(named?.join("\n"))
    }

    /// The batch's results so far as one structured tool response: the first
    /// nonzero exit code if any command failed, zero only when every command
    /// exited zero, and no exit code otherwise. `None` before any output.
    pub fn response(&self) -> Option<Value> {
        if self.body.is_empty() {
            return None;
        }
        let output = self.body.join("\n");
        let codes = self.commands.iter().filter_map(|command| match command.state {
            CommandState::Exited(code) => code,
            _ => None,
        });
        let failed = codes.clone().find(|code| *code != 0);
        let all_known = codes.count() == self.commands.len();
        let mut response = json!({"output": output, "output_blocks": self.body});
        response[BATCH_RESPONSE_MARKER] = json!(true);
        if let Some(exit_code) = failed.or(all_known.then_some(0)) {
            response["exit_code"] = json!(exit_code);
        }
        Some(response)
    }
}

#[cfg(test)]
mod tests;
