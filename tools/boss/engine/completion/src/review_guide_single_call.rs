//! Run a review guide as one direct model call (the `review_guide_single_call`
//! experiment).
//!
//! Admission ([`crate::review_guide_capture`]) decides, per PR family, whether a
//! new attempt is written by an agent session or by one call through the
//! utility-model path. A single-call attempt is started in the database
//! (`running`, no execution, driver `utility_model`) and picked up here:
//! [`SingleCallGuides`] claims each pending attempt in process, builds the
//! prompt from the stored source packet and the task context, makes the call,
//! validates the reply against the same packet, and publishes or fails the
//! attempt through the same fence the agent path uses.
//!
//! Nothing about the attempt lives only in memory. The claim set only stops one
//! process running an attempt twice; after a restart the pending query hands
//! unfinished attempts back and they run again.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use boss_claude_client::{CallConfig, Message, MessagesRequest};
use boss_engine_utility_model::{UtilityTask, provider};
use boss_execution_contracts::ExecutionPublisher;
use boss_metrics::Registry;
use boss_work_db::PrReviewGuideAttempt;

use crate::feature_flags::{
    ExperimentArm, FeatureFlagsStore, REVIEW_GUIDE_CONCISE_FORMAT_FLAG, REVIEW_GUIDE_SINGLE_CALL_EXPERIMENT,
};
use crate::review_guide_wait::ReviewGuideWaits;
use crate::work::{PublishReviewGuideOutcome, WorkDb};

/// Output budget of one call. A guide runs a few thousand words; this leaves
/// room for the worked example and the excerpts without letting a runaway
/// reply bill for the model's maximum.
const MAX_OUTPUT_TOKENS: u32 = 16_000;

/// Per-attempt timeout. A full-length reply takes minutes to stream.
const CALL_TIMEOUT: Duration = Duration::from_secs(600);

/// The arm `root_task_id`'s PR family draws in `review_guide_single_call`, or
/// `None` when the experiment is not running or the family cannot be resolved.
pub fn review_guide_single_call_arm(
    work_db: &WorkDb,
    feature_flags: &FeatureFlagsStore,
    root_task_id: &str,
) -> Option<ExperimentArm> {
    crate::review_guide_capture::family_arm(
        work_db,
        feature_flags,
        root_task_id,
        REVIEW_GUIDE_SINGLE_CALL_EXPERIMENT,
    )
}

/// The model a new attempt for `root_task_id` should be written by, when the
/// family is treated and the utility-model path can serve the call; `None`
/// keeps the agent session. A family with no usable credential is not treated
/// at all, rather than admitted and failed.
pub fn single_call_model(work_db: &WorkDb, feature_flags: &FeatureFlagsStore, root_task_id: &str) -> Option<String> {
    if review_guide_single_call_arm(work_db, feature_flags, root_task_id) != Some(ExperimentArm::Treatment) {
        return None;
    }
    match provider().resolve(UtilityTask::ReviewGuide) {
        Ok(call) => Some(call.model),
        Err(error) => {
            tracing::warn!(
                root_task_id,
                %error,
                "{REVIEW_GUIDE_SINGLE_CALL_EXPERIMENT}: no utility-model credential; the guide stays on the agent session",
            );
            None
        }
    }
}

/// What one call produced.
#[derive(Debug, Clone)]
pub struct GuideCompletion {
    pub text: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub model: String,
}

/// The model call, as a seam so the runner is testable without a network.
#[async_trait]
pub trait GuideModel: Send + Sync {
    async fn complete(&self, system: &str, prompt: &str) -> Result<GuideCompletion, String>;
}

/// The production [`GuideModel`]: the utility-model seam resolves endpoint,
/// model and credential; `boss_claude_client` sends the request.
#[derive(Debug, Default, Clone, Copy)]
pub struct UtilityGuideModel;

#[async_trait]
impl GuideModel for UtilityGuideModel {
    async fn complete(&self, system: &str, prompt: &str) -> Result<GuideCompletion, String> {
        let call = provider()
            .resolve(UtilityTask::ReviewGuide)
            .map_err(|error| format!("no utility-model credential for the review guide: {error}"))?;
        let request = MessagesRequest::builder()
            .model(call.model.clone())
            .max_tokens(MAX_OUTPUT_TOKENS)
            .system(system)
            .messages(vec![Message::user(prompt)])
            .build();
        let config = CallConfig::new(CALL_TIMEOUT).with_endpoint(call.endpoint.clone());
        let response = boss_claude_client::send_messages(&call.api_key, &request, &config)
            .await
            .map_err(|error| format!("the review-guide model call failed: {error}"))?;
        let usage = response.usage();
        let text = response
            .first_text()
            .filter(|text| !text.trim().is_empty())
            .ok_or_else(|| "the review-guide model call returned no text".to_owned())?
            .to_owned();
        Ok(GuideCompletion {
            text,
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            model: call.model,
        })
    }
}

/// Pending single-call attempts claimed by this process, plus the model they
/// are sent to.
#[derive(Clone)]
pub(crate) struct SingleCallGuides {
    claimed: Arc<Mutex<HashSet<String>>>,
    pub(crate) model: Arc<dyn GuideModel>,
}

impl Default for SingleCallGuides {
    fn default() -> Self {
        Self {
            claimed: Arc::default(),
            model: Arc::new(UtilityGuideModel),
        }
    }
}

impl SingleCallGuides {
    fn claim(&self, attempt_id: &str) -> bool {
        self.claimed.lock().unwrap().insert(attempt_id.to_owned())
    }

    fn release(&self, attempt_id: &str) {
        self.claimed.lock().unwrap().remove(attempt_id);
    }
}

/// Everything a spawned run needs, owned, so the run outlives the caller.
#[derive(Clone, bon::Builder)]
pub(crate) struct SingleCallContext {
    pub(crate) work_db: Arc<WorkDb>,
    pub(crate) publisher: Arc<dyn ExecutionPublisher>,
    pub(crate) waits: ReviewGuideWaits,
    pub(crate) metrics: Arc<Registry>,
    pub(crate) guides: SingleCallGuides,
    pub(crate) feature_flags: Arc<FeatureFlagsStore>,
}

impl SingleCallContext {
    /// Start a task for every pending single-call attempt this process has not
    /// already claimed. Returns the spawned tasks so a test can await them.
    pub(crate) fn run_pending(&self) -> Vec<tokio::task::JoinHandle<()>> {
        let pending = match self.work_db.pending_single_call_pr_review_guide_attempts() {
            Ok(pending) => pending,
            Err(error) => {
                tracing::warn!(?error, "review-guide single call: could not list pending attempts");
                return Vec::new();
            }
        };
        pending
            .into_iter()
            .filter(|attempt| self.guides.claim(&attempt.id))
            .map(|attempt| {
                let context = self.clone();
                boss_task_scope::spawn(async move {
                    let id = attempt.id.clone();
                    let published = context.run_attempt(&attempt).await;
                    context.finish(&attempt, published).await;
                    context.guides.release(&id);
                })
            })
            .collect()
    }

    /// Run one attempt to a terminal state. Returns whether a guide was
    /// published.
    async fn run_attempt(&self, attempt: &PrReviewGuideAttempt) -> bool {
        match self.work_db.get_pr_review_guide_attempt(&attempt.id) {
            Ok(Some(stored)) if stored.status == "running" => {}
            Ok(_) => return false,
            Err(error) => {
                tracing::warn!(attempt_id = %attempt.id, ?error, "review-guide single call: could not re-read the attempt");
                return false;
            }
        }
        let capture = match self
            .work_db
            .get_pr_review_guide_comparison_by_id(&attempt.comparison_id)
        {
            Ok(Some(capture)) => capture,
            Ok(None) => return self.fail(attempt, "the comparison this attempt was generated from is gone"),
            Err(error) => return self.fail(attempt, &format!("could not load the comparison: {error:#}")),
        };
        let packet = &capture.packet;
        let context = match self.work_db.review_guide_task_context(
            &capture.root_task_id,
            &packet.canonical_pr_url,
            &packet.head_sha,
        ) {
            Ok(context) => context,
            Err(error) => {
                return self.fail(
                    attempt,
                    &format!(
                        "the orientation context for {} is unavailable: {error:#}",
                        packet.canonical_pr_url
                    ),
                );
            }
        };
        let screenshots = match self.work_db.review_guide_screenshot_manifest(&capture.root_task_id) {
            Ok(screenshots) => screenshots,
            Err(error) => return self.fail(attempt, &format!("could not load the screenshot manifest: {error:#}")),
        };
        // The format was fixed when the attempt was admitted.
        let format = boss_review_guide::GuideFormat::for_single_call_version(&attempt.prompt_version);
        let prompt = boss_review_guide::render_single_call_prompt_in(format, packet, &context, &screenshots);

        let mut prompt = prompt;
        let mut total_input_tokens = 0;
        let mut total_output_tokens = 0;
        let (validated, completion) = {
            let mut result = None;
            for generation in 0..2 {
                let completion = match self
                    .guides
                    .model
                    .complete(format.single_call_instructions(), &prompt)
                    .await
                {
                    Ok(completion) => completion,
                    Err(error) => return self.fail(attempt, &error),
                };
                total_input_tokens += completion.input_tokens;
                total_output_tokens += completion.output_tokens;
                let usage = serde_json::json!({
                    "input_tokens": total_input_tokens,
                    "output_tokens": total_output_tokens,
                    "model": completion.model,
                    "prompt_version": attempt.prompt_version,
                });
                if let Err(error) = self
                    .work_db
                    .record_pr_review_guide_attempt_usage(&attempt.id, &usage.to_string())
                {
                    tracing::warn!(attempt_id = %attempt.id, ?error, "review-guide single call: could not record usage");
                }

                let verdict_policy = boss_review_guide::VerdictPolicy::from_concise_enabled(
                    self.feature_flags.is_enabled(REVIEW_GUIDE_CONCISE_FORMAT_FLAG),
                );
                let validated = match boss_review_guide::validate_single_call_output(
                    &completion.text,
                    packet,
                    verdict_policy,
                ) {
                    Ok(validated) => validated,
                    Err(issues) => {
                        let detail = issues.iter().map(ToString::to_string).collect::<Vec<_>>().join("; ");
                        if generation == 0
                            && issues.iter().any(|issue| {
                                matches!(
                                    issue,
                                    boss_review_guide::GuideValidationIssue::VagueChangeReference { .. }
                                )
                            })
                        {
                            prompt.push_str(&format!("\n\nThe previous reply was rejected: {detail}. Regenerate the entire guide with concrete references. Do not strip or mechanically rewrite the labels.\n\nRejected reply:\n{}", completion.text));
                            continue;
                        }
                        return self.fail(attempt, &format!("the reply was not a valid guide: {detail}"));
                    }
                };
                result = Some((validated, completion));
                break;
            }
            let Some(result) = result else {
                return self.fail(attempt, "guide regeneration did not produce a reply");
            };
            result
        };
        match self
            .work_db
            .publish_pr_review_guide_version(&attempt.id, &validated.markdown, &completion.text)
        {
            Ok(PublishReviewGuideOutcome::Published(_)) => true,
            Ok(other) => {
                tracing::info!(attempt_id = %attempt.id, ?other, "review-guide single call: finished without publishing");
                false
            }
            Err(error) => self.fail(attempt, &format!("could not publish the review guide: {error:#}")),
        }
    }

    /// Record a failure on the attempt. Always returns `false` (not published).
    fn fail(&self, attempt: &PrReviewGuideAttempt, reason: &str) -> bool {
        tracing::warn!(attempt_id = %attempt.id, reason, "review-guide single call: attempt failed");
        if let Err(error) = self.work_db.fail_pr_review_guide_attempt(&attempt.id, reason) {
            tracing::error!(attempt_id = %attempt.id, ?error, "review-guide single call: could not record the failure");
        }
        false
    }

    /// Settle open-to-guide waits and refresh the owning card, as the agent
    /// path's finalizer does once an attempt is terminal.
    async fn finish(&self, attempt: &PrReviewGuideAttempt, published: bool) {
        self.waits.finish(&self.metrics, attempt, published);
        match self.work_db.root_task_id_for_review_guide_series(&attempt.series_id) {
            Ok(Some(root_task_id)) => {
                crate::execution_publisher::notify_review_guide_changed(
                    &self.work_db,
                    &self.publisher,
                    &root_task_id,
                    if published {
                        "review_guide_ready"
                    } else {
                        "review_guide_failed"
                    },
                )
                .await;
            }
            Ok(None) => tracing::warn!(
                attempt_id = %attempt.id,
                "review-guide single call: series has no root task; skipping card refresh",
            ),
            Err(error) => tracing::warn!(
                attempt_id = %attempt.id,
                ?error,
                "review-guide single call: failed to resolve the root task for the card refresh",
            ),
        }
    }
}

#[cfg(test)]
#[path = "review_guide_single_call_tests.rs"]
mod tests;
