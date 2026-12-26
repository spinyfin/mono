//! Hosts the short agent run that reviews a repaired merge. What the run is
//! asked and which answers count live in `boss_engine_merge_intent_review`;
//! this adds the process, the deadline, the proposal socket and the check that
//! the reviewed head is still the PR's head.
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use async_trait::async_trait;
use boss_engine_merge_intent_review::{
    AGENT_SYSTEM_PROMPT, AcceptedReview, RepairReviewAgent, RepairReviewRequest, SubmissionRefusal,
};
use boss_engine_utility_model::UtilityTask;
use boss_feature_flags::MERGE_INTENT_REVIEW_PROPOSE_AGENT_FLAG;
use boss_protocol::{ProposalErrorCode, ProposalFieldError, ProposalKind, ProposalSubmissionError};

use super::short_propose_run::{ShortProposeRun, run_short_propose_agent};
use super::*;

/// How long one review run may take before it counts as unavailable.
/// Replaying 39 recorded repairs, the median accepted answer took about 18
/// seconds and the slowest 63.5 seconds; 4 of the 39 first runs and 8 of 91
/// runs overall exceeded the old 35-second limit. The 708 KB input, the
/// largest, went over both times. A run that passes this deadline is
/// unavailable, never a pass.
///
/// The reconcile waiting for it allows 115 seconds
/// (`RECONCILE_ONE_TIMEOUT`): this 90-second deadline, the 5-second teardown
/// margin, and the same 20 seconds the old budget left for the source fetch
/// and everything else before the review.
pub(crate) const DEADLINE: Duration = Duration::from_secs(90);

/// The [`RepairReviewAgent`] of a running engine. It is handed to the merge
/// sweep before [`ServerState`] exists and bound to it once it does; until
/// then it reports itself off.
#[derive(Default)]
pub(super) struct EngineRepairReviewAgent {
    state: OnceLock<Weak<ServerState>>,
    deadline: Option<Duration>,
}

impl EngineRepairReviewAgent {
    pub(super) fn bind(&self, state: Weak<ServerState>) {
        let _ = self.state.set(state);
    }

    #[cfg(test)]
    pub(super) fn with_deadline(state: &Arc<ServerState>, deadline: Duration) -> Self {
        let agent = Self {
            state: OnceLock::new(),
            deadline: Some(deadline),
        };
        agent.bind(Arc::downgrade(state));
        agent
    }

    fn state(&self) -> Option<Arc<ServerState>> {
        self.state.get().and_then(Weak::upgrade)
    }
}

#[async_trait]
impl RepairReviewAgent for EngineRepairReviewAgent {
    fn enabled(&self) -> bool {
        self.state()
            .is_some_and(|state| state.feature_flags.is_enabled(MERGE_INTENT_REVIEW_PROPOSE_AGENT_FLAG))
    }

    async fn review(&self, request: RepairReviewRequest) -> std::result::Result<AcceptedReview, String> {
        let state = self.state().ok_or("the engine is shutting down")?;
        let RepairReviewRequest {
            pr_url,
            binding,
            user_prompt,
            check,
        } = request;
        let owner = state
            .work_db
            .task_owning_pr(&pr_url)
            .map_err(|err| format!("could not find the task that owns {pr_url}: {err:#}"))?
            .unwrap_or_default();
        let input_json = serde_json::json!({
            "pr_url": pr_url,
            "approved_head": binding.approved_head,
            "repaired_head": binding.repaired_head,
            "comparison_digest": binding.comparison_digest,
        });
        let run = ShortProposeRun::builder()
            .label("merge-intent review")
            .kind(ProposalKind::MergeIntentReview)
            .allowed_subcommand("merge-intent-review")
            .work_item_id(&owner)
            .usage_task(UtilityTask::MergeIntentReview)
            .system_prompt(AGENT_SYSTEM_PROMPT)
            .user_prompt(user_prompt)
            // The comparison can be far larger than an argument list allows.
            .prompt_on_stdin(true)
            .input_json(input_json)
            .deadline(self.deadline.unwrap_or(DEADLINE))
            .build();
        let work_db = state.work_db.clone();
        let reviewed_pr = pr_url.clone();
        let started = std::time::Instant::now();
        let result = run_short_propose_agent(&state, run, move |canonical_json| {
            let stored_head = work_db
                .latest_observed_pr_head(&reviewed_pr)
                .map_err(|err| not_accepted(format!("could not read the PR's current head: {err:#}")))?;
            if let Some(head) = stored_head.filter(|head| *head != binding.repaired_head) {
                return Err(not_accepted(format!(
                    "the PR head moved to {head} while {} was being reviewed",
                    binding.repaired_head
                )));
            }
            check.check(canonical_json).map_err(|refusal| match refusal {
                SubmissionRefusal::NotCurrent(message) => not_accepted(message),
                SubmissionRefusal::Invalid(message) => {
                    ProposalSubmissionError::validation(vec![ProposalFieldError::new("review", message)])
                }
            })
        })
        .await;
        tracing::info!(
            %pr_url,
            elapsed_ms = started.elapsed().as_millis() as u64,
            accepted = result.is_ok(),
            "merge-intent review run finished"
        );
        result.map_err(|err| format!("{err:#}"))
    }
}

fn not_accepted(message: String) -> ProposalSubmissionError {
    ProposalSubmissionError::new(ProposalErrorCode::NotAccepted, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reconcile_budget_outlasts_the_review_deadline() {
        assert!(DEADLINE >= Duration::from_secs(90));
        assert!(
            boss_engine_merge_poller::RECONCILE_ONE_TIMEOUT
                >= DEADLINE + boss_engine_propose_agent::SUBPROCESS_TEARDOWN_MARGIN + Duration::from_secs(20),
            "the outer reconcile budget must include the deadline, teardown, and the source fetch"
        );
    }
}
