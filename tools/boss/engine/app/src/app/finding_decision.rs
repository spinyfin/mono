//! Background prose generation, separate from question answer effects and DB locks.
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use boss_engine_propose_agent::{
    ObservedModelCall, ProposeAgentRequest, parse_stream_json_calls, resolve_boss_binary, run_propose_agent,
};
use boss_engine_utility_model::UtilityTask;
use boss_feature_flags::{FINDING_DECISION_PROPOSE_AGENT_FLAG, FeatureFlagsStore, UTILITY_CALL_USAGE_RECORDING_FLAG};
use boss_protocol::{FindingDecisionProposalPayload, ProposalErrorCode, ProposalKind, ProposalSubmissionError};
use boss_work_db::utility_call_usage::UtilityCallUsageInput;

use super::*;

/// Extra time beyond the subprocess deadline for process-group kill/reap before
/// the async safety timeout cancels the runner future.
const SUBPROCESS_TEARDOWN_MARGIN: Duration = Duration::from_secs(5);

pub(super) fn spawn(state: Arc<ServerState>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut discover = true;
        loop {
            interval.tick().await;
            // Scan for pre-upgrade questions once; later passes only read queued rows.
            if let Err(err) = prepare(&state, discover).await {
                tracing::warn!(%err, "finding decision preparation failed; retrying next pass");
            } else {
                discover = false;
            }
        }
    })
}

pub(super) async fn prepare(state: &Arc<ServerState>, discover: bool) -> anyhow::Result<()> {
    let deadline = Duration::from_secs(boss_work_db::finding_decision::EXPLAIN_DEADLINE_SECS as u64);
    prepare_with_deadline(state, discover, deadline).await
}

pub(super) async fn prepare_with_deadline(
    state: &Arc<ServerState>,
    discover: bool,
    deadline: Duration,
) -> anyhow::Result<()> {
    let queue = if discover {
        state.work_db.prepare_finding_decisions()?
    } else {
        state.work_db.prepare_queued_finding_decisions()?
    };
    for mut pending in queue {
        let result = explain(state, &mut pending, deadline).await;
        let question = match result {
            Ok(question) => question,
            Err(err) => {
                tracing::warn!(
                    question_id = %pending.question_id,
                    %err,
                    "finding decision: falling back to original wording after explanation failure"
                );
                pending.original.clone()
            }
        };
        if state.work_db.finish_finding_decision(&pending, &question)? {
            publish_work_invalidation(
                state,
                "",
                "",
                vec![work_product_topic(&pending.product_id)],
                "finding_decision_explained",
                Some(pending.product_id),
                vec![pending.work_item_id],
            )
            .await;
        }
    }
    Ok(())
}

async fn explain(
    state: &Arc<ServerState>,
    pending: &mut boss_work_db::finding_decision::PendingDecision,
    deadline: Duration,
) -> anyhow::Result<boss_protocol::OperatorQuestion> {
    let overall_deadline = tokio::time::Instant::now() + deadline;
    let snapshot_budget = overall_deadline
        .saturating_duration_since(tokio::time::Instant::now())
        .min(Duration::from_secs(30));
    fill_pr_snapshot(pending, snapshot_budget).await;
    let remaining = overall_deadline.saturating_duration_since(tokio::time::Instant::now());
    if !state.feature_flags.is_enabled(FINDING_DECISION_PROPOSE_AGENT_FLAG) {
        return match tokio::time::timeout(
            remaining,
            boss_finding_decision::explain_for_owner(
                state.utility_model.as_ref(),
                &pending.original,
                &pending.context,
                Some(&pending.owner_task_id),
            ),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => anyhow::bail!("finding decision explanation timed out after {}s", deadline.as_secs()),
        };
    }
    explain_via_propose_agent(state, pending, remaining).await
}

struct WorkerPidCleanup {
    registry: boss_engine_runtime::worker_registry::WorkerRegistry,
    run_id: String,
}

impl Drop for WorkerPidCleanup {
    fn drop(&mut self) {
        self.registry.forget_run_pids(&self.run_id);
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

async fn explain_via_propose_agent(
    state: &Arc<ServerState>,
    pending: &boss_work_db::finding_decision::PendingDecision,
    deadline: Duration,
) -> anyhow::Result<boss_protocol::OperatorQuestion> {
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
        existing_socket.ok_or_else(|| anyhow::anyhow!("frontend socket path not set for finding decision agent"))?;

    let expected_question_id = pending.question_id.clone();
    let original = pending.original.clone();
    let context = pending.context.clone();
    let ticket = state.propose_runs.register(
        ProposalKind::FindingDecision,
        &pending.owner_task_id,
        move |canonical_json| {
            let payload: FindingDecisionProposalPayload = serde_json::from_str(canonical_json).map_err(|err| {
                ProposalSubmissionError::new(
                    ProposalErrorCode::ValidationFailed,
                    format!("invalid finding_decision payload: {err}"),
                )
            })?;
            if payload.question_id != expected_question_id {
                return Err(ProposalSubmissionError::new(
                    ProposalErrorCode::NotAccepted,
                    format!(
                        "this run was started for finding batch `{expected_question_id}`, not `{}`",
                        payload.question_id
                    ),
                ));
            }
            boss_finding_decision::validate_and_apply(&original, &payload.decisions, &context)
                .map_err(ProposalSubmissionError::validation)
        },
    );

    let run_id = ticket.run_id().to_owned();
    let _pid_cleanup = WorkerPidCleanup {
        registry: state.worker_registry.clone(),
        run_id: run_id.clone(),
    };
    let input_json = boss_finding_decision::agent_input(&pending.question_id, &pending.original, &pending.context);
    let user_prompt = boss_finding_decision::compose_agent_user_prompt(&pending.question_id, &input_json);
    let claude_program = state
        .propose_agent_program
        .clone()
        .unwrap_or_else(|| PathBuf::from("claude"));
    let registry_for_spawn = state.worker_registry.clone();
    let run_id_for_spawn = run_id.clone();
    let partial_stdout = Arc::new(Mutex::new(Vec::new()));
    let partial_stdout_for_req = Arc::clone(&partial_stdout);

    let run_future = run_propose_agent(
        ProposeAgentRequest::builder()
            .claude_program(claude_program)
            .boss_binary(boss_binary)
            .socket_path(socket_path)
            .run_id(&run_id)
            .allowed_subcommand("finding-decision")
            .system_prompt(boss_finding_decision::AGENT_SYSTEM_PROMPT)
            .user_prompt(user_prompt)
            .input_json(input_json)
            .deadline(deadline)
            .partial_stdout(partial_stdout_for_req)
            .build(),
        move |pid| {
            registry_for_spawn.register(pid, &run_id_for_spawn);
        },
    );
    let outcome = tokio::time::timeout(deadline.saturating_add(SUBPROCESS_TEARDOWN_MARGIN), run_future).await;

    let observed_calls = match &outcome {
        Ok(Ok(report)) => report.calls.clone(),
        _ => {
            let captured = partial_stdout.lock().unwrap_or_else(|e| e.into_inner());
            parse_stream_json_calls(&String::from_utf8_lossy(&captured))
        }
    };
    record_propose_agent_usage(
        &state.work_db,
        &state.feature_flags,
        UtilityTask::FindingDecision,
        Some(&pending.owner_task_id),
        &observed_calls,
    );

    if let Some(question) = ticket.take_accepted() {
        return Ok(question);
    }

    match outcome {
        Ok(Ok(report)) if report.timed_out => {
            anyhow::bail!("finding decision agent run timed out after {}s", deadline.as_secs())
        }
        Ok(Ok(report)) => anyhow::bail!(
            "finding decision agent finished without an accepted proposal (exit_success={}, stderr={})",
            report.exit_success,
            report.stderr.trim()
        ),
        Ok(Err(err)) => Err(err),
        Err(_) => anyhow::bail!(
            "finding decision agent exceeded deadline plus teardown margin ({}s)",
            deadline.saturating_add(SUBPROCESS_TEARDOWN_MARGIN).as_secs()
        ),
    }
}

pub(super) fn record_propose_agent_usage(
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

async fn fill_pr_snapshot(pending: &mut boss_work_db::finding_decision::PendingDecision, timeout: Duration) {
    if !pending.context["pr_title"].is_null() && !pending.context["pr_description"].is_null() {
        return;
    }
    let Some(url) = pending.context["pr_url"]
        .as_str()
        .filter(|url| !url.is_empty())
        .map(str::to_owned)
    else {
        tracing::warn!(
            question_id = %pending.question_id,
            "finding decision: PR snapshot unavailable; explaining with available context"
        );
        return;
    };
    match tokio::time::timeout(timeout, boss_github::pr_files::fetch_pr_view_json(&url, "title,body")).await {
        Ok(Ok(metadata)) if metadata["title"].is_string() && metadata["body"].is_string() => {
            pending.context["pr_title"] = metadata["title"].clone();
            pending.context["pr_description"] = metadata["body"].clone();
        }
        Ok(Ok(_)) => tracing::warn!(
            question_id = %pending.question_id,
            "finding decision: PR metadata incomplete; explaining with available context"
        ),
        Ok(Err(err)) => tracing::warn!(
            question_id = %pending.question_id,
            %err,
            "finding decision: PR metadata fetch failed; explaining with available context"
        ),
        Err(_) => tracing::warn!(
            question_id = %pending.question_id,
            "finding decision: PR metadata fetch timed out; explaining with available context"
        ),
    }
}
