//! Small, workspace-less short-agent runner and single-verb proposal slot.
//!
//! Used by engine-owned inference tasks (`finding-decision` and
//! `merge-intent-review`) that run a short Claude Code `-p` session on a model family alias
//! (`sonnet`) in an isolated scratch directory and accept their answer only
//! through a typed `boss propose <verb>` submission over the engine's socket.
//!
//! Reuses existing Boss execution machinery:
//! - [`boss_engine_driver::claude::noninteractive`] settings and environment
//!   scrubbing (`ANTHROPIC_API_KEY`, `CLAUDECODE`, `CLAUDE_CODE_ENTRYPOINT`
//!   unset so Claude authenticates via the local Claude Code subscription login);
//! - [`boss_engine_worker_bin`] for resolving the `boss` binary path and
//!   environment variable names; the runner writes a pinned `boss` launcher
//!   into a prepended `bin/` directory, and the `PreToolUse` guard permits only
//!   that pinned launcher (inherited `PATH` entries such as `bossctl` remain on
//!   `PATH` and are blocked by the guard);
//! - [`boss_command_runner`] process-group timeout and drop cancellation;
//! - [`boss_run_cost_capture`] Claude record decoding (`decode_claude_record`,
//!   `merge_claude_chunk`) to capture each response's id, exact resolved model,
//!   and token counts;
//! - a fail-closed `PreToolUse` hook (`guard.py`, modelled on
//!   `bg_coordinator/guard.py`) confining tools to `input.json`, `scratch/`,
//!   and the single allowed `boss propose <verb>` subcommand.

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use boss_claude_client::ReportedUsage;
use boss_protocol::{
    ProposalDecider, ProposalErrorCode, ProposalKind, ProposalState, ProposalSubmissionError, WorkerProposal,
};
use boss_run_cost_capture::{ClaudeRecord, MessageUsage, decode_claude_record, merge_claude_chunk};
use boss_shell_quote::shell_quote;
use serde_json::{Value, json};
use uuid::Uuid;

/// Default Claude model family alias requested for short propose-agent runs.
pub const DEFAULT_MODEL_ALIAS: &str = "sonnet";

/// Extra time beyond the subprocess deadline for process-group kill/reap before
/// the async safety timeout cancels the runner future.
pub const SUBPROCESS_TEARDOWN_MARGIN: Duration = Duration::from_secs(5);

const GUARD_PY: &str = include_str!("guard.py");

/// Environment variables removed from every spawned `claude` child so it uses
/// the local Claude Code subscription login and never trips nested-session
/// detection.
pub const CLAUDE_SCRUBBED_ENV_VARS: &[&str] = &["ANTHROPIC_API_KEY", "CLAUDECODE", "CLAUDE_CODE_ENTRYPOINT"];

type AcceptFn = Box<dyn Fn(&str) -> std::result::Result<(), ProposalSubmissionError> + Send + Sync>;

struct RunSlot {
    allowed_kind: ProposalKind,
    work_item_id: String,
    accepted_proposal_id: Option<String>,
    accept: AcceptFn,
}

/// Active engine-local short propose-agent runs, keyed by `run_id`.
#[derive(Clone, Default)]
pub struct ProposeRunRegistry {
    runs: Arc<Mutex<HashMap<String, RunSlot>>>,
}

impl std::fmt::Debug for ProposeRunRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProposeRunRegistry")
    }
}

/// RAII handle for one registered short propose-agent run. Dropping the ticket
/// revokes its proposal slot immediately.
pub struct ProposeRunTicket<T> {
    run_id: String,
    registry: ProposeRunRegistry,
    accepted: Arc<Mutex<Option<T>>>,
}

impl<T> ProposeRunTicket<T> {
    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    /// Take the single validated value accepted during this run, if one arrived.
    pub fn take_accepted(&self) -> Option<T> {
        self.accepted.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}

impl<T> Drop for ProposeRunTicket<T> {
    fn drop(&mut self) {
        self.registry
            .runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.run_id);
    }
}

impl ProposeRunRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a short propose-agent run allowing at most one valid submission
    /// of `allowed_kind`, validated by `validate`.
    pub fn register<T, F>(
        &self,
        allowed_kind: ProposalKind,
        work_item_id: impl Into<String>,
        validate: F,
    ) -> ProposeRunTicket<T>
    where
        T: Send + 'static,
        F: Fn(&str) -> std::result::Result<T, ProposalSubmissionError> + Send + Sync + 'static,
    {
        let run_id = format!("spr_{}", Uuid::new_v4());
        let accepted: Arc<Mutex<Option<T>>> = Arc::new(Mutex::new(None));
        let slot_out = Arc::clone(&accepted);
        let accept: AcceptFn = Box::new(move |canonical_json| {
            let value = validate(canonical_json)?;
            *slot_out.lock().unwrap_or_else(|e| e.into_inner()) = Some(value);
            Ok(())
        });
        self.runs.lock().unwrap_or_else(|e| e.into_inner()).insert(
            run_id.clone(),
            RunSlot {
                allowed_kind,
                work_item_id: work_item_id.into(),
                accepted_proposal_id: None,
                accept,
            },
        );
        ProposeRunTicket {
            run_id,
            registry: self.clone(),
            accepted,
        }
    }

    /// Like [`Self::register`], but nothing is accepted at or after
    /// `accept_until`. The clock is read on both sides of `validate`, so a
    /// submission that arrives late and one whose validation finishes late are
    /// both refused. A value accepted in time stays accepted.
    pub fn register_until<T, F>(
        &self,
        allowed_kind: ProposalKind,
        work_item_id: impl Into<String>,
        accept_until: Instant,
        validate: F,
    ) -> ProposeRunTicket<T>
    where
        T: Send + 'static,
        F: Fn(&str) -> std::result::Result<T, ProposalSubmissionError> + Send + Sync + 'static,
    {
        let refuse_if_late = move || {
            if Instant::now() < accept_until {
                return Ok(());
            }
            Err(ProposalSubmissionError::new(
                ProposalErrorCode::NotAccepted,
                "the deadline for this run has passed",
            ))
        };
        self.register(allowed_kind, work_item_id, move |canonical_json| {
            refuse_if_late()?;
            let value = validate(canonical_json)?;
            refuse_if_late()?;
            Ok(value)
        })
    }

    /// The single [`ProposalKind`] `run_id` is permitted to submit, or `None`
    /// when `run_id` is not an active short propose-agent run.
    pub fn allowed_kind(&self, run_id: &str) -> Option<ProposalKind> {
        self.runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(run_id)
            .map(|slot| slot.allowed_kind)
    }

    /// Owning work item id recorded for `run_id`, if active.
    pub fn work_item_for_run(&self, run_id: &str) -> Option<String> {
        self.runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(run_id)
            .map(|slot| slot.work_item_id.clone())
    }

    /// Judge and accept a `SubmitProposal` call if `run_id` is an active short
    /// propose-agent run. Returns `None` for ordinary `WorkExecution` callers.
    pub fn submit(
        &self,
        run_id: &str,
        kind: ProposalKind,
        canonical_json: &str,
    ) -> Option<std::result::Result<WorkerProposal, ProposalSubmissionError>> {
        let mut runs = self.runs.lock().unwrap_or_else(|e| e.into_inner());
        let slot = runs.get_mut(run_id)?;
        if kind != slot.allowed_kind {
            return Some(Err(ProposalSubmissionError::new(
                ProposalErrorCode::NotAccepted,
                format!("this short run may only submit `{}`, not `{kind}`", slot.allowed_kind),
            )));
        }
        if let Some(existing_id) = &slot.accepted_proposal_id {
            return Some(Err(ProposalSubmissionError::new(
                ProposalErrorCode::NotAccepted,
                format!("{kind} was already submitted in this run (`{existing_id}`)"),
            )));
        }
        if let Err(error) = (slot.accept)(canonical_json) {
            return Some(Err(error));
        }
        let proposal_id = format!("prp_{}", Uuid::new_v4());
        slot.accepted_proposal_id = Some(proposal_id.clone());
        let now = boss_engine_utils::epoch_time::now_epoch_secs().to_string();
        Some(Ok(WorkerProposal {
            id: proposal_id,
            execution_id: run_id.to_owned(),
            work_item_id: Some(slot.work_item_id.clone()),
            kind,
            payload_json: canonical_json.to_owned(),
            idempotency_key: String::new(),
            state: ProposalState::Applied,
            decided_by: Some(ProposalDecider::Policy),
            decision_reason: None,
            applied_ref: None,
            created_at: now.clone(),
            decided_at: Some(now),
        }))
    }
}

/// One billed model response observed in `claude -p --output-format stream-json`
/// output, carrying the exact resolved model id rather than the requested alias.
#[derive(Debug, Clone)]
pub struct ObservedModelCall {
    pub call_id: String,
    pub resolved_model: Option<String>,
    pub usage: Option<MessageUsage>,
}

impl ObservedModelCall {
    /// This call in the shape the usage ledger records. The cache TTL split is
    /// reported only when the provider gave both halves.
    pub fn to_reported_usage(&self) -> ReportedUsage {
        let usage = self.usage.as_ref();
        let split = usage.filter(|u| u.cache_creation_ttl_split_known);
        ReportedUsage {
            response_id: Some(self.call_id.clone()),
            model: self.resolved_model.clone(),
            input_tokens: usage.map(|u| u.input_tokens),
            output_tokens: usage.map(|u| u.output_tokens),
            cache_read_tokens: usage.map(|u| u.cache_read_tokens),
            cache_creation_tokens: usage.and_then(|u| u.cache_creation_tokens),
            cache_creation_5m_tokens: split.map(|u| u.cache_creation_5m_tokens),
            cache_creation_1h_tokens: split.map(|u| u.cache_creation_1h_tokens),
        }
    }
}

/// Outcome of executing one short propose-agent subprocess.
#[derive(Debug, Clone)]
pub struct ProposeAgentReport {
    pub calls: Vec<ObservedModelCall>,
    pub timed_out: bool,
    pub exit_success: bool,
    pub stderr: String,
    pub elapsed: Duration,
}

/// Launch configuration for one short propose-agent subprocess.
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub struct ProposeAgentRequest {
    #[builder(into, default = PathBuf::from("claude"))]
    pub claude_program: PathBuf,
    #[builder(into)]
    pub boss_binary: PathBuf,
    #[builder(into)]
    pub socket_path: PathBuf,
    pub run_id: String,
    pub allowed_subcommand: &'static str,
    #[builder(default = DEFAULT_MODEL_ALIAS.to_owned())]
    pub model_alias: String,
    pub system_prompt: String,
    pub user_prompt: String,
    /// Feed `user_prompt` to the child on stdin rather than as an argument, for
    /// prompts too large for the operating system's argument limit.
    #[builder(default)]
    pub prompt_on_stdin: bool,
    pub input_json: Value,
    pub deadline: Duration,
    /// Optional shared stdout buffer filled incrementally while the child runs.
    /// Callers that wrap `run_propose_agent` in an outer timeout can read this
    /// buffer after cancellation to recover observed model usage.
    pub partial_stdout: Option<Arc<Mutex<Vec<u8>>>>,
    /// Optional flag that expires the subprocess runner's own deadline through
    /// the normal group-kill and `TimedOut` report path.
    pub expire: Option<Arc<AtomicBool>>,
}

/// Tracks spawned subprocess PIDs for a short propose-agent run so the engine
/// can observe and clean them up across the run lifecycle.
pub trait RunPidRegistry: Clone + Send + Sync + 'static {
    fn register_pid(&self, pid: libc::pid_t, run_id: &str);
    fn forget_run_pids(&self, run_id: &str);
}

struct WorkerPidCleanup<R: RunPidRegistry> {
    registry: R,
    run_id: String,
}

impl<R: RunPidRegistry> Drop for WorkerPidCleanup<R> {
    fn drop(&mut self) {
        self.registry.forget_run_pids(&self.run_id);
    }
}

/// Outcome of executing a registered short propose-agent run through its full
/// lifecycle (PID tracking, outer safety timeout, partial-stdout usage
/// recovery, and accepted-proposal-wins-over-timeout semantics).
pub struct ProposeRunResult<T> {
    pub accepted: Result<T>,
    pub calls: Vec<ObservedModelCall>,
}

/// Execute a registered short propose-agent run end-to-end.
///
/// Always returns observed model calls (recovering them from incremental stdout
/// on timeout or cancellation) so the caller can record usage before handling
/// `accepted`. An accepted proposal wins over a subsequent timeout or non-zero
/// exit.
pub async fn execute_propose_run<T, R>(
    pid_registry: &R,
    ticket: ProposeRunTicket<T>,
    mut req: ProposeAgentRequest,
) -> ProposeRunResult<T>
where
    T: Send + 'static,
    R: RunPidRegistry,
{
    let run_id = ticket.run_id().to_owned();
    req.run_id = run_id.clone();
    let deadline = req.deadline;
    let partial_stdout = req
        .partial_stdout
        .get_or_insert_with(|| Arc::new(Mutex::new(Vec::new())))
        .clone();
    let _pid_cleanup = WorkerPidCleanup {
        registry: pid_registry.clone(),
        run_id: run_id.clone(),
    };
    let registry_for_spawn = pid_registry.clone();
    let run_id_for_spawn = run_id.clone();

    let run_future = run_propose_agent(req, move |pid| {
        registry_for_spawn.register_pid(pid, &run_id_for_spawn);
    });
    let outcome = tokio::time::timeout(deadline.saturating_add(SUBPROCESS_TEARDOWN_MARGIN), run_future).await;

    let calls = match &outcome {
        Ok(Ok(report)) => report.calls.clone(),
        _ => {
            let captured = partial_stdout.lock().unwrap_or_else(|e| e.into_inner());
            parse_stream_json_calls(&String::from_utf8_lossy(&captured))
        }
    };

    if let Some(value) = ticket.take_accepted() {
        return ProposeRunResult {
            accepted: Ok(value),
            calls,
        };
    }

    let err = match outcome {
        Ok(Ok(report)) if report.timed_out => {
            anyhow::anyhow!("propose-agent run timed out after {}s", deadline.as_secs())
        }
        Ok(Ok(report)) => anyhow::anyhow!(
            "propose-agent finished without an accepted proposal (exit_success={}, stderr={})",
            report.exit_success,
            report.stderr.trim()
        ),
        Ok(Err(err)) => err,
        Err(_) => anyhow::anyhow!(
            "propose-agent exceeded deadline plus teardown margin ({}s)",
            deadline.saturating_add(SUBPROCESS_TEARDOWN_MARGIN).as_secs()
        ),
    };
    ProposeRunResult {
        accepted: Err(err),
        calls,
    }
}

fn write_readonly(path: &Path, contents: &[u8]) -> Result<()> {
    fs::write(path, contents).with_context(|| format!("writing {}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o444))
        .with_context(|| format!("setting read-only mode on {}", path.display()))?;
    Ok(())
}

fn provision_run_dir(
    dir: &Path,
    boss_binary: &Path,
    allowed_subcommand: &str,
    input_json: &Value,
) -> Result<(PathBuf, PathBuf, PathBuf, PathBuf)> {
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    let scratch = dir.join("scratch");
    fs::create_dir_all(&scratch)?;
    fs::set_permissions(&scratch, fs::Permissions::from_mode(0o700))?;

    let bin_dir = dir.join("bin");
    fs::create_dir_all(&bin_dir)?;
    let ready_path = bin_dir.join(".ready");
    let boss_launcher = bin_dir.join("boss");
    // Wait briefly for `on_spawn` to finish registering the child PID in
    // `WorkerRegistry` before forwarding the first `boss propose` socket call.
    let launcher_script = format!(
        "#!/bin/sh\n\
         tries=0\n\
         while [ ! -f {} ] && [ \"$tries\" -lt 200 ]; do\n\
           sleep 0.01\n\
           tries=$((tries + 1))\n\
         done\n\
         exec {} \"$@\"\n",
        shell_quote(&ready_path.display().to_string()),
        shell_quote(&boss_binary.display().to_string()),
    );
    fs::write(&boss_launcher, launcher_script)?;
    fs::set_permissions(&boss_launcher, fs::Permissions::from_mode(0o755))?;

    write_readonly(&dir.join("input.json"), &serde_json::to_vec_pretty(input_json)?)?;

    write_readonly(
        &dir.join(boss_engine_shell_guard::GUARD_COMMON_PY_FILENAME),
        boss_engine_shell_guard::GUARD_COMMON_PY.as_bytes(),
    )?;
    let guard_py = dir.join("guard.py");
    write_readonly(&guard_py, GUARD_PY.as_bytes())?;
    write_readonly(
        &dir.join("guard.json"),
        &serde_json::to_vec(&json!({
            "allowed_subcommand": allowed_subcommand,
            "boss_bin": boss_launcher,
        }))?,
    )?;

    let hook_cmd = format!("python3 {}", shell_quote(&guard_py.display().to_string()));
    let mut settings = json!({
        "crossSessionInbound": "refuse",
        "hooks": {
            "PreToolUse": [{
                "matcher": ".*",
                "hooks": [{"type": "command", "command": hook_cmd}],
            }],
        },
        "permissions": {
            "defaultMode": "default",
            "denyInsteadOfPrompting": true,
        },
    });
    boss_engine_driver::claude::noninteractive::apply_settings(&mut settings);
    let settings_path = dir.join("settings.json");
    write_readonly(&settings_path, &serde_json::to_vec_pretty(&settings)?)?;

    Ok((bin_dir, boss_launcher, ready_path, settings_path))
}

fn decode_result_model_usage(value: &Value) -> Vec<ObservedModelCall> {
    if value.get("type").and_then(Value::as_str) != Some("result") {
        return Vec::new();
    }
    let Some(models) = value.get("modelUsage").and_then(Value::as_object) else {
        return Vec::new();
    };
    let id_prefix = value
        .get("uuid")
        .or_else(|| value.get("session_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("result");
    let mut keys: Vec<&String> = models.keys().collect();
    keys.sort();
    let mut out = Vec::new();
    for key in keys {
        let Some(obj) = models.get(key).and_then(Value::as_object) else {
            continue;
        };
        let resolved = obj
            .get("canonicalModel")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|m| !m.is_empty() && *m != boss_run_cost_capture::SYNTHETIC_MODEL)
            .or_else(|| {
                let k = key.trim();
                (!k.is_empty() && k != boss_run_cost_capture::SYNTHETIC_MODEL).then_some(k)
            });
        let Some(resolved_model) = resolved else {
            continue;
        };
        let cache_creation = boss_run_cost_capture::field(obj.get("cacheCreationInputTokens"));
        let has_5m = obj.contains_key("cacheCreationEphemeral5mInputTokens");
        let has_1h = obj.contains_key("cacheCreationEphemeral1hInputTokens");
        let usage = MessageUsage::builder()
            .input_tokens(boss_run_cost_capture::field(obj.get("inputTokens")))
            .output_tokens(boss_run_cost_capture::field(obj.get("outputTokens")))
            .cache_read_tokens(boss_run_cost_capture::field(obj.get("cacheReadInputTokens")))
            .cache_creation_tokens(cache_creation)
            .cache_creation_5m_tokens(boss_run_cost_capture::field(
                obj.get("cacheCreationEphemeral5mInputTokens"),
            ))
            .cache_creation_1h_tokens(boss_run_cost_capture::field(
                obj.get("cacheCreationEphemeral1hInputTokens"),
            ))
            .cache_creation_ttl_split_known(cache_creation == 0 || (has_5m && has_1h))
            .build();
        out.push(ObservedModelCall {
            call_id: format!("{id_prefix}:{resolved_model}"),
            resolved_model: Some(resolved_model.to_owned()),
            usage: Some(usage),
        });
    }
    out
}

/// Decode `claude -p --output-format stream-json --verbose` stdout into
/// [`ObservedModelCall`] entries carrying exact resolved model ids and token
/// totals.
///
/// Prefers the terminal `"type": "result"` record's `modelUsage` breakdown when
/// present because Claude Code emits intermediate `"type": "assistant"` chunks
/// before `message_delta` carries the final `output_tokens`. Falls back to
/// deduplicated `"type": "assistant"` records when the process ended (for
/// example on timeout) before emitting a result summary.
pub fn parse_stream_json_calls(stdout: &str) -> Vec<ObservedModelCall> {
    let mut result_calls: Vec<ObservedModelCall> = Vec::new();
    let mut order: Vec<String> = Vec::new();
    let mut by_id: HashMap<String, (Option<String>, Option<MessageUsage>)> = HashMap::new();
    for line in stdout.lines() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let from_result = decode_result_model_usage(&value);
        if !from_result.is_empty() {
            result_calls = from_result;
            continue;
        }
        if let Some(ClaudeRecord::Assistant {
            message_id,
            model,
            usage,
            ..
        }) = decode_claude_record(&value)
        {
            let entry = by_id.entry(message_id.clone()).or_insert_with(|| {
                order.push(message_id);
                (None, None)
            });
            if model.is_some() {
                entry.0 = model;
            }
            merge_claude_chunk(&mut entry.1, usage);
        }
    }
    if !result_calls.is_empty() {
        return result_calls;
    }
    order
        .into_iter()
        .filter_map(|call_id| {
            let (resolved_model, usage) = by_id.remove(&call_id)?;
            Some(ObservedModelCall {
                call_id,
                resolved_model,
                usage,
            })
        })
        .collect()
}

/// Resolve the engine's `boss` CLI binary for short propose-agent runs.
pub fn resolve_boss_binary() -> Result<PathBuf> {
    let engine_path = std::env::current_exe().unwrap_or_default();
    let workspace_dir = std::env::var_os(boss_engine_worker_bin::BUILD_WORKSPACE_DIRECTORY_ENV).map(PathBuf::from);
    let env_override = std::env::var_os(boss_engine_worker_bin::BOSS_CLI_BIN_ENV).map(PathBuf::from);
    let boss_bin_dir = std::env::var_os(boss_engine_worker_bin::BOSS_BIN_DIR_ENV).map(PathBuf::from);
    if let Some(path) = boss_engine_worker_bin::resolve_boss_cli(
        &engine_path,
        workspace_dir.as_deref(),
        env_override.as_deref(),
        boss_bin_dir.as_deref(),
    ) {
        return Ok(fs::canonicalize(&path).unwrap_or(path));
    }
    anyhow::bail!("could not resolve engine-owned `boss` binary for short propose-agent run")
}

/// Run a short workspace-less `claude -p` session in an isolated scratch
/// directory. `register_pid` is called synchronously with the spawned process
/// group root PID before the pinned `boss` launcher forwards any proposal.
pub async fn run_propose_agent<F>(req: ProposeAgentRequest, register_pid: F) -> Result<ProposeAgentReport>
where
    F: FnOnce(libc::pid_t) + Send + 'static,
{
    let started = Instant::now();
    let run_dir = tempfile::Builder::new()
        .prefix("boss-propose-agent-")
        .tempdir()
        .context("creating isolated propose-agent directory")?;
    let (bin_dir, boss_launcher, ready_path, settings_path) = provision_run_dir(
        run_dir.path(),
        &req.boss_binary,
        req.allowed_subcommand,
        &req.input_json,
    )?;

    let inherited_path = std::env::var("PATH").unwrap_or_default();
    let scoped_path = if inherited_path.is_empty() {
        bin_dir.display().to_string()
    } else {
        format!("{}:{inherited_path}", bin_dir.display())
    };

    let stdin = if req.prompt_on_stdin {
        let path = run_dir.path().join("prompt.txt");
        write_readonly(&path, req.user_prompt.as_bytes())?;
        Stdio::from(fs::File::open(&path).with_context(|| format!("opening {}", path.display()))?)
    } else {
        Stdio::null()
    };
    let mut command = Command::new(&req.claude_program);
    command.arg("-p");
    if !req.prompt_on_stdin {
        command.arg(&req.user_prompt);
    }
    command
        .args([
            "--output-format",
            "stream-json",
            "--verbose",
            "--model",
            &req.model_alias,
            "--tools",
            "Read,Write,Edit,Bash",
            "--disallowedTools",
            "AskUserQuestion,EnterPlanMode,ExitPlanMode",
            "--permission-mode",
            "default",
            "--permission-prompts",
            "none",
            "--no-session-persistence",
            "--setting-sources",
            "",
            "--settings",
            &settings_path.display().to_string(),
            "--strict-mcp-config",
            "--disable-slash-commands",
            "--system-prompt",
            &req.system_prompt,
        ])
        .current_dir(run_dir.path())
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("DISABLE_AUTOUPDATER", "1")
        .env("CLAUDE_CODE_DISABLE_FEEDBACK_SURVEY", "1")
        .env("BOSS_RUN_ID", &req.run_id)
        .env("BOSS_SOCKET_PATH", &req.socket_path)
        .env("BOSS_BIN", &boss_launcher)
        .env("BOSS_WORKER_BIN_DIR", &bin_dir)
        .env("PATH", scoped_path);
    for key in CLAUDE_SCRUBBED_ENV_VARS {
        command.env_remove(key);
    }

    let deadline = req.deadline;
    let partial_stdout = req.partial_stdout.unwrap_or_else(|| Arc::new(Mutex::new(Vec::new())));
    let partial_stdout_runner = Arc::clone(&partial_stdout);
    let expire = req.expire;
    let cancel = boss_command_runner::CancelHandle::default();
    let guard = cancel.guard();
    let spawn_cancel = cancel.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        let mut register_pid = Some(register_pid);
        boss_command_runner::output_blocking_timeout_in_group_with_partial_stdout_and_expire(
            &mut command,
            deadline,
            partial_stdout_runner,
            expire,
            |pid| {
                spawn_cancel.on_spawn(pid);
                if let Some(cb) = register_pid.take() {
                    cb(pid as libc::pid_t);
                }
                let _ = fs::write(&ready_path, b"1\n");
            },
            || spawn_cancel.before_reap(),
        )
    })
    .await
    .context("joining propose-agent blocking runner")?;
    drop(guard);

    match outcome {
        Ok(output) => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            Ok(ProposeAgentReport {
                calls: parse_stream_json_calls(&stdout),
                timed_out: false,
                exit_success: output.status.success(),
                stderr,
                elapsed: started.elapsed(),
            })
        }
        Err(err) if err.kind() == std::io::ErrorKind::TimedOut => {
            let captured = partial_stdout.lock().unwrap_or_else(|e| e.into_inner());
            let stdout = String::from_utf8_lossy(&captured);
            Ok(ProposeAgentReport {
                calls: parse_stream_json_calls(&stdout),
                timed_out: true,
                exit_success: false,
                stderr: String::new(),
                elapsed: started.elapsed(),
            })
        }
        Err(err) => Err(anyhow::Error::new(err).context("spawning short propose-agent subprocess")),
    }
}

#[cfg(test)]
mod lifecycle_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::ProposalFieldError;

    #[test]
    fn registry_enforces_single_kind_retry_after_invalid_duplicate_rejection_and_drop_cleanup() {
        let registry = ProposeRunRegistry::new();
        let ticket = registry.register(ProposalKind::FindingDecision, "task_owner", |raw| {
            if raw.contains("\"valid\":true") {
                Ok(raw.to_owned())
            } else {
                Err(ProposalSubmissionError::validation(vec![ProposalFieldError::new(
                    "decisions[0].choice",
                    "invalid choice",
                )]))
            }
        });
        let run_id = ticket.run_id().to_owned();
        assert_eq!(registry.allowed_kind(&run_id), Some(ProposalKind::FindingDecision));
        assert_eq!(registry.work_item_for_run(&run_id).as_deref(), Some("task_owner"));
        assert!(
            registry
                .submit("exec_ordinary", ProposalKind::FindingDecision, "{}")
                .is_none()
        );

        // Wrong ProposalKind is refused without consuming the slot.
        let wrong_kind = registry
            .submit(&run_id, ProposalKind::Blocked, r#"{"reason":"no"}"#)
            .unwrap()
            .unwrap_err();
        assert_eq!(wrong_kind.code, ProposalErrorCode::NotAccepted);

        // Invalid submission returns field-level errors and allows retry.
        let invalid = registry
            .submit(&run_id, ProposalKind::FindingDecision, r#"{"valid":false}"#)
            .unwrap()
            .unwrap_err();
        assert_eq!(invalid.code, ProposalErrorCode::ValidationFailed);
        assert_eq!(invalid.field_errors[0].field, "decisions[0].choice");

        // Corrected retry in the same run succeeds.
        let accepted = registry
            .submit(&run_id, ProposalKind::FindingDecision, r#"{"valid":true,"n":1}"#)
            .unwrap()
            .unwrap();
        assert_eq!(accepted.kind, ProposalKind::FindingDecision);
        assert_eq!(accepted.state, ProposalState::Applied);

        // Any duplicate submission in the same run is rejected and keeps the first answer.
        let dup = registry
            .submit(&run_id, ProposalKind::FindingDecision, r#"{"valid":true,"n":2}"#)
            .unwrap()
            .unwrap_err();
        assert_eq!(dup.code, ProposalErrorCode::NotAccepted);
        assert!(dup.message.contains(&accepted.id), "{}", dup.message);
        assert_eq!(ticket.take_accepted().as_deref(), Some(r#"{"valid":true,"n":1}"#));

        drop(ticket);
        assert_eq!(registry.allowed_kind(&run_id), None);
    }

    #[test]
    fn nothing_is_accepted_once_the_deadline_has_passed() {
        let registry = ProposeRunRegistry::new();
        let submit = |ticket: &ProposeRunTicket<()>| {
            registry
                .submit(ticket.run_id(), ProposalKind::MergeIntentReview, "{}")
                .unwrap()
        };

        // The submission arrives after the new 90-second deadline.
        let late: ProposeRunTicket<()> =
            registry.register_until(ProposalKind::MergeIntentReview, "task", Instant::now(), |_| Ok(()));
        assert_eq!(submit(&late).unwrap_err().code, ProposalErrorCode::NotAccepted);
        assert!(late.take_accepted().is_none());

        // Thirty-five seconds into that 90-second run, 55 seconds remain, so
        // an answer the old limit would have refused is accepted.
        let thirty_five_seconds: ProposeRunTicket<()> = registry.register_until(
            ProposalKind::MergeIntentReview,
            "task",
            Instant::now() + Duration::from_secs(90 - 35),
            |_| Ok(()),
        );
        submit(&thirty_five_seconds).unwrap();
        assert!(thirty_five_seconds.take_accepted().is_some());

        // It arrives in time, but validating it outlasts the deadline.
        let accept_until = Instant::now() + Duration::from_millis(200);
        let slow: ProposeRunTicket<()> =
            registry.register_until(ProposalKind::MergeIntentReview, "task", accept_until, move |_| {
                std::thread::sleep(accept_until.saturating_duration_since(Instant::now()));
                Ok(())
            });
        assert_eq!(submit(&slow).unwrap_err().code, ProposalErrorCode::NotAccepted);
        assert!(slow.take_accepted().is_none());

        let in_time: ProposeRunTicket<()> = registry.register_until(
            ProposalKind::MergeIntentReview,
            "task",
            Instant::now() + Duration::from_secs(60),
            |_| Ok(()),
        );
        submit(&in_time).unwrap();
        assert!(in_time.take_accepted().is_some());
    }

    #[test]
    fn guard_py_allows_only_input_scratch_and_single_propose_subcommand() {
        let dir = tempfile::tempdir().unwrap();
        let fake_boss = dir.path().join("real-boss");
        fs::write(&fake_boss, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&fake_boss, fs::Permissions::from_mode(0o755)).unwrap();

        let run_dir = dir.path().join("run");
        fs::create_dir_all(&run_dir).unwrap();
        let (bin_dir, boss_launcher, _, _) =
            provision_run_dir(&run_dir, &fake_boss, "finding-decision", &json!({"ok": true})).unwrap();

        let inherited_path = std::env::var("PATH").unwrap_or_default();
        let scoped_path = if inherited_path.is_empty() {
            bin_dir.display().to_string()
        } else {
            format!("{}:{inherited_path}", bin_dir.display())
        };
        let check = |payload: Value| -> String {
            let mut child = Command::new("python3")
                .arg(run_dir.join("guard.py"))
                .env("PATH", &scoped_path)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            std::io::Write::write_all(
                child.stdin.as_mut().unwrap(),
                serde_json::to_string(&payload).unwrap().as_bytes(),
            )
            .unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success());
            let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
            parsed["hookSpecificOutput"]["permissionDecision"]
                .as_str()
                .unwrap()
                .to_owned()
        };

        assert_eq!(
            check(json!({"tool_name": "Read", "tool_input": {"file_path": "input.json"}})),
            "allow"
        );
        assert_eq!(
            check(json!({"tool_name": "Write", "tool_input": {"file_path": "scratch/decisions.json"}})),
            "allow"
        );
        assert_eq!(
            check(json!({"tool_name": "Write", "tool_input": {"file_path": "input.json"}})),
            "deny"
        );
        assert_eq!(
            check(json!({"tool_name": "Read", "tool_input": {"file_path": "/etc/hosts"}})),
            "deny"
        );
        assert_eq!(
            check(json!({"tool_name": "Read", "tool_input": {"file_path": "guard.py"}})),
            "deny"
        );
        assert_eq!(
            check(json!({"tool_name": "Grep", "tool_input": {"path": "input.json"}})),
            "deny"
        );
        assert_eq!(
            check(json!({
                "tool_name": "Bash",
                "tool_input": {"command": "\"$BOSS_BIN\" propose finding-decision --question-id oq_1 --file scratch/decisions.json"}
            })),
            "allow"
        );
        assert_eq!(
            check(json!({
                "tool_name": "Bash",
                "tool_input": {"command": format!("{} propose finding-decision --question-id oq_1 --file scratch/decisions.json", shell_quote(&boss_launcher.display().to_string()))}
            })),
            "allow"
        );
        // Bare `boss` (vulnerable to login-shell PATH shadowing), other propose verbs,
        // --list, --socket, shell chaining, and outside file paths are denied.
        for forbidden in [
            "boss propose finding-decision --question-id oq_1 --file scratch/decisions.json",
            "\"$BOSS_BIN\" propose blocked --reason stuck",
            "\"$BOSS_BIN\" propose --list",
            "\"$BOSS_BIN\" propose finding-decision --question-id oq_1 --file /etc/passwd",
            "\"$BOSS_BIN\" propose finding-decision --socket /tmp/other.sock --question-id oq_1 --file scratch/decisions.json",
            "\"$BOSS_BIN\" task list",
            "gh pr view 1",
            "\"$BOSS_BIN\" propose finding-decision --question-id oq_1 --file scratch/decisions.json && ls",
        ] {
            assert_eq!(
                check(json!({"tool_name": "Bash", "tool_input": {"command": forbidden}})),
                "deny",
                "expected deny for `{forbidden}`"
            );
        }
    }

    #[test]
    fn parse_stream_json_prefers_result_model_usage_for_final_output_tokens() {
        let stream = [
            r#"{"type":"assistant","message":{"id":"msg_1","model":"claude-sonnet-5-6","usage":{"input_tokens":2,"output_tokens":17,"cache_creation_input_tokens":859,"cache_read_input_tokens":3222}}}"#,
            r#"{"type":"result","uuid":"res-uuid-1","session_id":"sess-1","modelUsage":{"claude-sonnet-5-6":{"inputTokens":10,"outputTokens":1038,"cacheReadInputTokens":21044,"cacheCreationInputTokens":1786,"cacheCreationEphemeral5mInputTokens":0,"cacheCreationEphemeral1hInputTokens":1786,"canonicalModel":"claude-sonnet-5-6"}}}"#,
        ]
        .join("\n");
        let calls = parse_stream_json_calls(&stream);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].call_id, "res-uuid-1:claude-sonnet-5-6");
        assert_eq!(calls[0].resolved_model.as_deref(), Some("claude-sonnet-5-6"));
        let usage = calls[0].usage.as_ref().unwrap();
        assert_eq!(usage.input_tokens, 10);
        assert_eq!(usage.output_tokens, 1038);
        assert_eq!(usage.cache_read_tokens, 21044);
        assert_eq!(usage.cache_creation_tokens, Some(1786));
        assert_eq!(usage.cache_creation_5m_tokens, 0);
        assert_eq!(usage.cache_creation_1h_tokens, 1786);
        assert!(usage.cache_creation_ttl_split_known);
    }

    #[test]
    fn parse_stream_json_extracts_exact_resolved_models_and_deduplicates_chunks() {
        let stream = [
            r#"{"type":"assistant","message":{"id":"msg_1","model":"<synthetic>","usage":{"input_tokens":0,"output_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}"#,
            r#"{"type":"assistant","message":{"id":"msg_2","model":"claude-sonnet-5-5","usage":{"input_tokens":120,"output_tokens":10,"cache_creation_input_tokens":400,"cache_read_input_tokens":1000,"cache_creation":{"ephemeral_5m_input_tokens":400,"ephemeral_1h_input_tokens":0}}}}"#,
            r#"{"type":"assistant","message":{"id":"msg_2","model":"claude-sonnet-5-5","usage":{"input_tokens":120,"output_tokens":95,"cache_creation_input_tokens":400,"cache_read_input_tokens":1000,"cache_creation":{"ephemeral_5m_input_tokens":400,"ephemeral_1h_input_tokens":0}}}}"#,
            r#"{"type":"assistant","message":{"id":"msg_3","model":"claude-sonnet-5-5","usage":{"input_tokens":15,"output_tokens":30,"cache_creation_input_tokens":0,"cache_read_input_tokens":1520}}}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"num_turns":2}"#,
        ]
        .join("\n");
        let calls = parse_stream_json_calls(&stream);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].call_id, "msg_2");
        assert_eq!(calls[0].resolved_model.as_deref(), Some("claude-sonnet-5-5"));
        let u0 = calls[0].usage.as_ref().unwrap();
        assert_eq!(u0.input_tokens, 120);
        assert_eq!(u0.output_tokens, 95);
        assert_eq!(u0.cache_creation_tokens, Some(400));
        assert_eq!(u0.cache_creation_5m_tokens, 400);
        assert_eq!(u0.cache_read_tokens, 1000);
        assert_eq!(calls[1].call_id, "msg_3");
        assert_eq!(calls[1].usage.as_ref().unwrap().output_tokens, 30);
    }

    #[tokio::test]
    async fn run_propose_agent_passes_sonnet_alias_scrubs_api_key_and_kills_process_group_on_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let fake_boss = dir.path().join("fake-boss");
        fs::write(&fake_boss, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&fake_boss, fs::Permissions::from_mode(0o755)).unwrap();

        let fake_claude = dir.path().join("fake-claude");
        fs::write(
            &fake_claude,
            "#!/bin/sh\n\
             if [ -n \"${ANTHROPIC_API_KEY+x}\" ]; then echo 'leaked ANTHROPIC_API_KEY' >&2; exit 2; fi\n\
             case \" $* \" in\n\
               *' --model sonnet '*) ;;\n\
               *) echo \"missing --model sonnet: $*\" >&2; exit 3 ;;\n\
             esac\n\
             case \" $* \" in\n\
               *' --setting-sources  '*) ;;\n\
               *) echo \"missing --setting-sources empty: $*\" >&2; exit 4 ;;\n\
             esac\n\
             printf '%s\\n' '{\"type\":\"assistant\",\"message\":{\"id\":\"msg_ok\",\"model\":\"claude-sonnet-5-5\",\"usage\":{\"input_tokens\":50,\"output_tokens\":25,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0}}}'\n",
        )
        .unwrap();
        fs::set_permissions(&fake_claude, fs::Permissions::from_mode(0o755)).unwrap();

        let registered = Arc::new(Mutex::new(None));
        let reg_clone = Arc::clone(&registered);
        let report = run_propose_agent(
            ProposeAgentRequest::builder()
                .claude_program(&fake_claude)
                .boss_binary(&fake_boss)
                .socket_path(dir.path().join("engine.sock"))
                .run_id("spr_test")
                .allowed_subcommand("finding-decision")
                .system_prompt("sys")
                .user_prompt("usr")
                .input_json(json!({"q": 1}))
                .deadline(Duration::from_secs(5))
                .build(),
            move |pid| {
                *reg_clone.lock().unwrap() = Some(pid);
            },
        )
        .await
        .unwrap();
        assert!(report.exit_success, "stderr={}", report.stderr);
        assert!(!report.timed_out);
        assert!(registered.lock().unwrap().unwrap() > 0);
        assert_eq!(report.calls.len(), 1);
        assert_eq!(report.calls[0].resolved_model.as_deref(), Some("claude-sonnet-5-5"));

        // Timeout kills both the spawned process and any background grandchild,
        // while preserving assistant usage already emitted on stdout.
        let pid_file = dir.path().join("grandchild.pid");
        let slow_claude = dir.path().join("slow-claude");
        fs::write(
            &slow_claude,
            format!(
                "#!/bin/sh\n\
                 printf '%s\\n' '{{\"type\":\"assistant\",\"message\":{{\"id\":\"msg_timeout\",\"model\":\"claude-sonnet-5-5\",\"usage\":{{\"input_tokens\":75,\"output_tokens\":12,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0}}}}}}'\n\
                 sleep 60 & echo $! > {}\n\
                 wait\n",
                shell_quote(&pid_file.display().to_string())
            ),
        )
        .unwrap();
        fs::set_permissions(&slow_claude, fs::Permissions::from_mode(0o755)).unwrap();
        let timed_out = run_propose_agent(
            ProposeAgentRequest::builder()
                .claude_program(&slow_claude)
                .boss_binary(&fake_boss)
                .socket_path(dir.path().join("engine.sock"))
                .run_id("spr_slow")
                .allowed_subcommand("finding-decision")
                .system_prompt("sys")
                .user_prompt("usr")
                .input_json(json!({}))
                .deadline(Duration::from_millis(300))
                .build(),
            |_| {},
        )
        .await
        .unwrap();
        assert!(timed_out.timed_out);
        assert_eq!(timed_out.calls.len(), 1);
        assert_eq!(timed_out.calls[0].call_id, "msg_timeout");
        assert_eq!(timed_out.calls[0].resolved_model.as_deref(), Some("claude-sonnet-5-5"));
        let usage = timed_out.calls[0].usage.as_ref().unwrap();
        assert_eq!(usage.input_tokens, 75);
        assert_eq!(usage.output_tokens, 12);
        let grandchild: i32 = fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while unsafe { libc::kill(grandchild, 0) == 0 } && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(unsafe { libc::kill(grandchild, 0) != 0 }, "grandchild survived timeout");
    }

    #[tokio::test]
    async fn run_propose_agent_feeds_a_prompt_beyond_the_argument_limit_on_stdin() {
        let dir = tempfile::tempdir().unwrap();
        let received = dir.path().join("received.txt");
        let fake_claude = dir.path().join("fake-claude");
        fs::write(
            &fake_claude,
            format!("#!/bin/sh\ncat > {}\n", shell_quote(&received.display().to_string())),
        )
        .unwrap();
        fs::set_permissions(&fake_claude, fs::Permissions::from_mode(0o755)).unwrap();
        // Larger than both the macOS `ARG_MAX` and the Linux per-argument limit.
        let prompt = "x".repeat(2 * 1024 * 1024);

        let report = run_propose_agent(
            ProposeAgentRequest::builder()
                .claude_program(&fake_claude)
                .boss_binary(&fake_claude)
                .socket_path(dir.path().join("engine.sock"))
                .run_id("spr_stdin")
                .allowed_subcommand("merge-intent-review")
                .system_prompt("sys")
                .user_prompt(prompt.clone())
                .prompt_on_stdin(true)
                .input_json(json!({}))
                .deadline(Duration::from_secs(30))
                .build(),
            |_| {},
        )
        .await
        .unwrap();

        assert!(report.exit_success, "stderr={}", report.stderr);
        assert_eq!(fs::read_to_string(&received).unwrap(), prompt);
    }
}
