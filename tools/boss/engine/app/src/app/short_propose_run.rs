//! One short agent run that answers through a single `boss propose` verb,
//! shared by every engine-owned decision that uses one.
use std::path::PathBuf;
use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex;
use std::time::{Duration, Instant};

use boss_engine_propose_agent::{
    ObservedModelCall, ProposeAgentRequest, RunPidRegistry, execute_propose_run, resolve_boss_binary,
};
use boss_engine_utility_model::UtilityTask;
use boss_protocol::{ProposalKind, ProposalSubmissionError};

use super::*;

/// What one short run is asked and allowed to do.
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(super) struct ShortProposeRun {
    /// Names the decision in errors and logs.
    pub label: &'static str,
    pub kind: ProposalKind,
    pub allowed_subcommand: &'static str,
    pub work_item_id: String,
    pub usage_task: UtilityTask,
    pub system_prompt: String,
    pub user_prompt: String,
    #[builder(default)]
    pub prompt_on_stdin: bool,
    pub input_json: serde_json::Value,
    pub deadline: Duration,
    /// Test hook: expires the subprocess runner's own deadline through the
    /// normal group-kill and `TimedOut` report path.
    #[cfg(test)]
    pub expire: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// Test hook: receives the child's stdout as it is produced.
    #[cfg(test)]
    pub partial_stdout: Option<Arc<Mutex<Vec<u8>>>>,
}

/// Run `request` and return the value `validate` built from the accepted
/// submission. A run that ends any other way is an error.
pub(super) async fn run_short_propose_agent<T, F>(
    state: &Arc<ServerState>,
    request: ShortProposeRun,
    validate: F,
) -> anyhow::Result<T>
where
    T: Send + 'static,
    F: Fn(&str) -> std::result::Result<T, ProposalSubmissionError> + Send + Sync + 'static,
{
    let ShortProposeRun {
        label,
        kind,
        allowed_subcommand,
        work_item_id,
        usage_task,
        system_prompt,
        user_prompt,
        prompt_on_stdin,
        input_json,
        deadline,
        #[cfg(test)]
        expire,
        #[cfg(test)]
        partial_stdout,
    } = request;
    let boss_binary = resolve_boss_binary()?;
    let socket_path = state
        .frontend_socket_path
        .lock()
        .expect("frontend_socket_path mutex poisoned")
        .clone()
        .ok_or_else(|| anyhow::anyhow!("frontend socket path not set for {label} agent"))?;

    // The teardown margin is for reaping the process, not for answering.
    let ticket = state
        .propose_runs
        .register_until(kind, &work_item_id, Instant::now() + deadline, validate);
    let claude_program = state
        .propose_agent_program
        .clone()
        .unwrap_or_else(|| PathBuf::from("claude"));
    let builder = ProposeAgentRequest::builder()
        .claude_program(claude_program)
        .boss_binary(boss_binary)
        .socket_path(socket_path)
        .run_id(ticket.run_id())
        .allowed_subcommand(allowed_subcommand)
        .system_prompt(system_prompt)
        .user_prompt(user_prompt)
        .prompt_on_stdin(prompt_on_stdin)
        .input_json(input_json)
        .deadline(deadline);
    #[cfg(test)]
    let builder = builder.maybe_partial_stdout(partial_stdout).maybe_expire(expire);
    let request = builder.build();
    let run = execute_propose_run(&WorkerPidRegistry(state.worker_registry.clone()), ticket, request).await;
    let reported_calls: Vec<_> = run.calls.iter().map(ObservedModelCall::to_reported_usage).collect();
    boss_engine_utility_usage::record_propose_agent_usage(
        &state.work_db,
        &state.feature_flags,
        usage_task,
        Some(work_item_id.as_str()),
        &reported_calls,
    );
    run.accepted.map_err(|err| {
        let detail = format!("{err:#}");
        match detail.strip_prefix("propose-agent ") {
            Some(rest) => anyhow::anyhow!("{label} agent {rest}"),
            None => anyhow::anyhow!("{label} agent run failed: {detail}"),
        }
    })
}

#[derive(Clone)]
struct WorkerPidRegistry(boss_engine_runtime::worker_registry::WorkerRegistry);

impl RunPidRegistry for WorkerPidRegistry {
    fn register_pid(&self, pid: libc::pid_t, run_id: &str) {
        self.0.register(pid, run_id);
    }

    fn forget_run_pids(&self, run_id: &str) {
        self.0.forget_run_pids(run_id);
    }
}
