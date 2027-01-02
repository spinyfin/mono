//! Background prose generation, separate from question answer effects and DB locks.
use std::sync::Arc;
use std::time::Duration;

use boss_engine_utility_model::UtilityTask;
use boss_feature_flags::FINDING_DECISION_PROPOSE_AGENT_FLAG;
use boss_protocol::{FindingDecisionProposalPayload, ProposalErrorCode, ProposalKind, ProposalSubmissionError};

use super::short_propose_run::{ShortProposeRun, run_short_propose_agent};
use super::*;

pub(super) fn spawn(state: Arc<ServerState>) -> tokio::task::JoinHandle<()> {
    use boss_engine_callback_loops as callbacks;
    let discover = Arc::new(tokio::sync::Mutex::new(true));
    callbacks::spawn_fixed(
        callbacks::Tokio,
        callbacks::Callback::named("finding_decision"),
        callbacks::FixedTimer::ticks(Duration::from_secs(5))
            .missed_tick_behavior(tokio::time::MissedTickBehavior::Skip),
        move || {
            let state = state.clone();
            let discover = discover.clone();
            async move {
                let mut discover = discover.lock().await;
                if let Err(err) = prepare(&state, *discover).await {
                    tracing::warn!(%err, "finding decision preparation failed; retrying next pass");
                } else {
                    *discover = false;
                }
                callbacks::CallbackOutcome::completed()
            }
        },
    )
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
    prepare_inner(
        state,
        discover,
        deadline,
        #[cfg(test)]
        None,
        #[cfg(test)]
        None,
    )
    .await
}

#[cfg(test)]
pub(super) async fn prepare_with_trigger(
    state: &Arc<ServerState>,
    discover: bool,
    hang_guard: Duration,
    deadline_expire: Arc<std::sync::atomic::AtomicBool>,
    observed_stdout: Arc<std::sync::Mutex<Vec<u8>>>,
) -> anyhow::Result<()> {
    prepare_inner(
        state,
        discover,
        hang_guard,
        Some(deadline_expire),
        Some(observed_stdout),
    )
    .await
}

async fn prepare_inner(
    state: &Arc<ServerState>,
    discover: bool,
    deadline: Duration,
    #[cfg(test)] mut deadline_expire: Option<Arc<std::sync::atomic::AtomicBool>>,
    #[cfg(test)] observed_stdout: Option<Arc<std::sync::Mutex<Vec<u8>>>>,
) -> anyhow::Result<()> {
    let queue = if discover {
        state.work_db.prepare_finding_decisions()?
    } else {
        state.work_db.prepare_queued_finding_decisions()?
    };
    for mut pending in queue {
        let result = explain(
            state,
            &mut pending,
            deadline,
            #[cfg(test)]
            deadline_expire.take(),
            #[cfg(test)]
            observed_stdout.clone(),
        )
        .await;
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
    #[cfg(test)] deadline_expire: Option<Arc<std::sync::atomic::AtomicBool>>,
    #[cfg(test)] observed_stdout: Option<Arc<std::sync::Mutex<Vec<u8>>>>,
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
    explain_via_propose_agent(
        state,
        pending,
        remaining,
        #[cfg(test)]
        deadline_expire,
        #[cfg(test)]
        observed_stdout,
    )
    .await
}

async fn explain_via_propose_agent(
    state: &Arc<ServerState>,
    pending: &boss_work_db::finding_decision::PendingDecision,
    deadline: Duration,
    #[cfg(test)] deadline_expire: Option<Arc<std::sync::atomic::AtomicBool>>,
    #[cfg(test)] observed_stdout: Option<Arc<std::sync::Mutex<Vec<u8>>>>,
) -> anyhow::Result<boss_protocol::OperatorQuestion> {
    let expected_question_id = pending.question_id.clone();
    let original = pending.original.clone();
    let context = pending.context.clone();
    let input_json = boss_finding_decision::agent_input(&pending.question_id, &pending.original, &pending.context);
    let user_prompt = boss_finding_decision::compose_agent_user_prompt(&pending.question_id, &input_json);
    let builder = ShortProposeRun::builder()
        .label("finding decision")
        .kind(ProposalKind::FindingDecision)
        .allowed_subcommand("finding-decision")
        .work_item_id(&pending.owner_task_id)
        .usage_task(UtilityTask::FindingDecision)
        .system_prompt(boss_finding_decision::AGENT_SYSTEM_PROMPT)
        .user_prompt(user_prompt)
        .input_json(input_json)
        .deadline(deadline);
    #[cfg(test)]
    let builder = builder
        .maybe_expire(deadline_expire)
        .maybe_partial_stdout(observed_stdout);
    let request = builder.build();
    run_short_propose_agent(state, request, move |canonical_json| {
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
    })
    .await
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
