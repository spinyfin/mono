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
use boss_feature_flags::{FeatureFlagsStore, UTILITY_CALL_USAGE_RECORDING_FLAG};
use boss_protocol::{ProposalKind, ProposalSubmissionError};
use boss_work_db::utility_call_usage::UtilityCallUsageInput;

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
    let existing_socket = state
        .frontend_socket_path
        .lock()
        .expect("frontend_socket_path mutex poisoned")
        .clone();
    #[cfg(test)]
    let ephemeral_socket = match existing_socket {
        Some(_) => None,
        None => Some(EphemeralFrontendSocket::bind(Arc::clone(state))?),
    };
    #[cfg(test)]
    let socket_path = existing_socket
        .or_else(|| ephemeral_socket.as_ref().map(|s| s.path.clone()))
        .expect("socket path present");
    #[cfg(not(test))]
    let socket_path =
        existing_socket.ok_or_else(|| anyhow::anyhow!("frontend socket path not set for {label} agent"))?;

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
    let owner = Some(work_item_id.as_str());
    record_propose_agent_usage(&state.work_db, &state.feature_flags, usage_task, owner, &run.calls);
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

#[cfg(test)]
struct EphemeralFrontendSocket {
    path: PathBuf,
    _dir: tempfile::TempDir,
    accept_task: tokio::task::JoinHandle<()>,
}

#[cfg(test)]
impl EphemeralFrontendSocket {
    fn bind(state: Arc<ServerState>) -> anyhow::Result<Self> {
        let env_tmp = std::env::temp_dir();
        let base = if env_tmp.join("bfd-00000000").join("f.sock").as_os_str().len() < 96 {
            env_tmp
        } else {
            PathBuf::from("/tmp")
        };
        let dir = tempfile::Builder::new().prefix("bfd-").tempdir_in(base)?;
        let path = dir.path().join("f.sock");
        let listener = tokio::net::UnixListener::bind(&path)?;
        let accept_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let verified_pid = peer_pid(&stream).ok();
                let proc_name = super::session_end::peer_process_name(verified_pid);
                let state = Arc::clone(&state);
                tokio::spawn(async move {
                    let _ = super::frontend_connection::handle_frontend_connection_named(
                        stream,
                        state,
                        verified_pid,
                        proc_name,
                    )
                    .await;
                });
            }
        });
        Ok(Self {
            path,
            _dir: dir,
            accept_task,
        })
    }
}

#[cfg(test)]
impl Drop for EphemeralFrontendSocket {
    fn drop(&mut self) {
        self.accept_task.abort();
    }
}

fn record_propose_agent_usage(
    work_db: &WorkDb,
    flags: &FeatureFlagsStore,
    task: UtilityTask,
    owner_task_id: Option<&str>,
    calls: &[ObservedModelCall],
) {
    if !flags.is_enabled(UTILITY_CALL_USAGE_RECORDING_FLAG) {
        return;
    }
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let owner = owner_task_id.filter(|id| !id.is_empty()).map(str::to_owned);
    for call in calls {
        let Some(resolved_model) = call.resolved_model.as_deref().filter(|m| !m.is_empty()) else {
            tracing::warn!(
                utility_task = task.slug(),
                call_id = %call.call_id,
                "propose-agent usage: skipping assistant record without a resolved model"
            );
            continue;
        };
        let usage = call.usage.as_ref();
        let split_known = usage.is_some_and(|u| u.cache_creation_ttl_split_known);
        let input = UtilityCallUsageInput::builder()
            .call_id(&call.call_id)
            .utility_task(task.slug())
            .provider("anthropic")
            .model(resolved_model)
            .created_at_epoch_s(now)
            .maybe_input_tokens(usage.map(|u| u.input_tokens))
            .maybe_output_tokens(usage.map(|u| u.output_tokens))
            .maybe_cache_read_tokens(usage.map(|u| u.cache_read_tokens))
            .maybe_cache_creation_tokens(usage.and_then(|u| u.cache_creation_tokens))
            .maybe_cache_creation_5m_tokens(split_known.then(|| usage.unwrap().cache_creation_5m_tokens))
            .maybe_cache_creation_1h_tokens(split_known.then(|| usage.unwrap().cache_creation_1h_tokens))
            .maybe_owner_task_id(owner.clone())
            .build();
        if let Err(error) = work_db.record_utility_call_usage(&input) {
            tracing::warn!(
                utility_task = task.slug(),
                call_id = %call.call_id,
                ?error,
                "propose-agent usage: could not record call tokens"
            );
        }
    }
}
