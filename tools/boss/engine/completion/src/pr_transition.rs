//! Split out of `completion.rs`. Inherent methods on
//! [`WorkerCompletionHandler`]. Structural move only — no behavioural
//! change; see [`super`] for the handler struct, shared types, traits,
//! and free helpers this module reaches via `use super::*`.

use super::finalize_passes::RemoteCollectionResult;
use super::*;
use crate::recovery::RecoverySource;

#[derive(serde::Deserialize)]
struct BatchReviewPrView {
    #[serde(rename = "baseRefOid")]
    base_sha: String,
    #[serde(rename = "headRefOid")]
    target_sha: String,
    #[serde(default)]
    additions: Option<i64>,
    #[serde(default)]
    deletions: Option<i64>,
}

/// Shared automatic pre-merge routing: repeat rounds with a reviewed SHA use
/// one Light-tier delta reviewer. First rounds retain the full batch.
pub fn delta_rereview_decision(
    work_db: &crate::work::WorkDb,
    work_item_id: &str,
) -> boss_observation_contracts::DeltaRereviewDecision {
    let cycle_root_id = work_db.review_cycle_root_id(work_item_id);
    let (review_cycle, last_reviewed_sha) = match work_db.get_task_review_cycle_state(&cycle_root_id) {
        Ok(state) => state,
        Err(err) => {
            tracing::warn!(
                work_item_id,
                cycle_root_id,
                ?err,
                "delta_rereview_decision: failed to read review cycle state; failing closed to full batch",
            );
            return boss_observation_contracts::DeltaRereviewDecision::default();
        }
    };
    let is_repeat_round = review_cycle >= 1 && last_reviewed_sha.as_deref().is_some_and(|s| !s.is_empty());
    boss_observation_contracts::DeltaRereviewDecision {
        single_reviewer_light: is_repeat_round,
    }
}

/// Convenience boolean projection of [`delta_rereview_decision`]: `true` when
/// this automatic pre-merge review should use the single-reviewer Light-tier
/// delta re-review path.
pub fn should_use_delta_rereview(work_db: &crate::work::WorkDb, work_item_id: &str) -> bool {
    delta_rereview_decision(work_db, work_item_id).single_reviewer_light
}

/// The arm the PR family rooted at `family_root_id` holds in the experiment `key`, for a decision
/// made away from a worker launch; `None` when the experiment is not running.
///
/// A family keeps the arm it was first assigned, so that is read first: a decision made here must
/// not treat a family its launches count as control (or the reverse) because the split flag moved
/// in between. A family that has launched but holds no arm in `key` yet is assigned one now, the
/// same way a launch would, so its later launches follow this decision. A family that has not
/// launched has no first driver to assign from; it gets the arm the live flags and its bucket
/// give, and its first launch makes the assignment.
///
/// A failed read or write falls back to the flags and the bucket. While an experiment is splitting
/// that is the same arm, so the fallback cannot move a family between the comparison arms.
pub fn family_experiment_arm(
    work_db: &crate::work::WorkDb,
    feature_flags: &crate::feature_flags::FeatureFlagsStore,
    family_root_id: &str,
    key: &str,
) -> Option<crate::feature_flags::ExperimentArm> {
    let bucket = crate::work::experiment_bucket(family_root_id, key);
    // Also answers whether the experiment is running, so a stopped one writes nothing.
    let live = feature_flags.family_experiment_arm(key, None, bucket)?;
    if !feature_flags
        .is_enabled(crate::feature_flags::flags::durable_experiment_family_arms::DURABLE_EXPERIMENT_FAMILY_ARMS_FLAG)
    {
        return Some(live);
    }
    match assigned_family_arm(work_db, feature_flags, family_root_id, key) {
        Ok(assigned) => assigned.or(Some(live)),
        Err(error) => {
            tracing::warn!(
                family_root_id,
                key,
                ?error,
                "could not settle the arm the PR family holds; resolving it from the flags and the family's bucket",
            );
            Some(live)
        }
    }
}

/// The stored arm of the family in the running experiment `key`, assigning it first when the
/// family has launched without one; `None` when the family has not launched.
fn assigned_family_arm(
    work_db: &crate::work::WorkDb,
    feature_flags: &crate::feature_flags::FeatureFlagsStore,
    family_root_id: &str,
    key: &str,
) -> anyhow::Result<Option<crate::feature_flags::ExperimentArm>> {
    use crate::feature_flags::ExperimentArm;
    if let Some(held) = work_db.experiment_family_arms(family_root_id)?.get(key) {
        return Ok(ExperimentArm::parse(held));
    }
    let Some(first_driver) = work_db.experiment_family_first_driver(family_root_id)? else {
        return Ok(None);
    };
    let root_reasoning = work_db.experiment_family_root_reasoning(family_root_id)?;
    let proposed = feature_flags.resolve_family_experiment_arms(
        &first_driver,
        root_reasoning.map(boss_protocol::ReasoningMode::as_str),
        |_| None,
        // No experiment decided here has a repository requirement.
        |_| true,
        |key| crate::work::experiment_bucket(family_root_id, key),
    );
    let Some(arm) = proposed.get(key) else {
        return Ok(None);
    };
    let held = work_db.assign_experiment_family(
        family_root_id,
        &std::collections::BTreeMap::from([(key.to_owned(), arm.as_str().to_owned())]),
    )?;
    Ok(held.get(key).and_then(|arm| ExperimentArm::parse(arm)))
}

/// Whether `key` treats the PR family rooted at `family_root_id`: the arm the family holds, so
/// the decision agrees with what the family's launches record.
pub fn family_is_treated(
    work_db: &crate::work::WorkDb,
    feature_flags: &crate::feature_flags::FeatureFlagsStore,
    family_root_id: &str,
    key: &str,
) -> bool {
    family_experiment_arm(work_db, feature_flags, family_root_id, key)
        .is_some_and(crate::feature_flags::ExperimentArm::is_treated)
}

/// Fetch and freeze the target metadata before handing it to the atomic DB
/// creation path. Callers can retain the legacy path if this cannot establish
/// an immutable target SHA. Shared by `finalize_pr_transition`,
/// `maybe_enqueue_declared_delivery_reviewer`, and the merge poller's
/// deferred-admission sweep.
pub(crate) async fn enqueue_review_batch_with_mode(
    work_db: &crate::work::WorkDb,
    work_item_id: &str,
    repo_remote_url: &str,
    pr_url: &str,
    review_pool_size: usize,
    decision: boss_observation_contracts::DeltaRereviewDecision,
) -> anyhow::Result<crate::work::ReviewBatchDispatch> {
    GhReviewBatchEnqueuer
        .enqueue_guarded(
            work_db,
            work_item_id,
            repo_remote_url,
            pr_url,
            review_pool_size,
            boss_observation_contracts::ReviewAdmission {
                decision,
                eligible: None,
            },
        )
        .await?
        .ok_or_else(|| anyhow::anyhow!("unguarded review admission unexpectedly deferred"))
}

/// Shared classification and immutable target validation for automatic and explicit starts.
pub fn review_batch_input_from_metadata(
    work_db: &crate::work::WorkDb,
    work_item_id: &str,
    pr_url: &str,
    root: serde_json::Value,
) -> anyhow::Result<crate::work::ReviewBatchCreateInput> {
    let view: BatchReviewPrView = serde_json::from_value(root.clone())?;
    if view.base_sha.is_empty() || view.target_sha.is_empty() {
        anyhow::bail!("GitHub PR metadata omitted immutable base or head SHA");
    }
    let pr_number = boss_github::pr_url::pr_number_from_url(pr_url)
        .ok_or_else(|| anyhow::anyhow!("could not parse pull request number from {pr_url:?}"))?
        .try_into()
        .map_err(|_| anyhow::anyhow!("pull request number does not fit the review-batch schema"))?;
    let cycle_root_id = work_db.review_cycle_root_id(work_item_id);
    let classification = crate::pr_review::classify_pr_review_metadata(&crate::pr_review::PrReviewMetadata {
        additions: view.additions,
        changed_files: Some(boss_github::pr_files::parse_changed_file_paths(&root)),
        deletions: view.deletions,
    });
    // The already-reviewed check runs inside `create_pre_merge_review_batch_for_pool`,
    // after its ExistingBatch/LegacyExecution checks and before the admission
    // gate — not here, ahead of them — so a batch still live for this exact
    // target (a leaf verdict already recorded while the others are still
    // running) is never misreported as "this head is settled".
    let legacy_task_id = (work_item_id != cycle_root_id).then(|| work_item_id.to_owned());
    let input = crate::work::ReviewBatchCreateInput::builder()
        .cycle_root_id(cycle_root_id)
        .base_sha(view.base_sha)
        .classification(classification)
        .phase(boss_protocol::ReviewBatchPhase::PreMerge)
        .pr_number(pr_number)
        .pr_url(pr_url)
        .target_sha(view.target_sha)
        .maybe_legacy_task_id(legacy_task_id)
        .build();
    Ok(input)
}

/// Default enqueuer: fetch immutable SHAs from GitHub, then admit a batch.
///
/// It holds no feature-flag state: every trigger site computes the mode with
/// [`should_use_delta_rereview`] (via `CompletionRequests`) and passes it to
/// `enqueue_with_mode`, so the routing lives in one place. `enqueue` is the
/// full multi-leaf batch.
pub(crate) struct GhReviewBatchEnqueuer;

#[async_trait]
impl ReviewBatchEnqueuer for GhReviewBatchEnqueuer {
    async fn enqueue_guarded(
        &self,
        work_db: &crate::work::WorkDb,
        work_item_id: &str,
        repo_remote_url: &str,
        pr_url: &str,
        review_pool_size: usize,
        admission: boss_observation_contracts::ReviewAdmission<'_>,
    ) -> anyhow::Result<Option<crate::work::ReviewBatchDispatch>> {
        let root = boss_github::pr_files::fetch_pr_view_json(pr_url, "baseRefOid,headRefOid,files,additions,deletions")
            .await?;
        let mut input = review_batch_input_from_metadata(work_db, work_item_id, pr_url, root)?;
        let boss_observation_contracts::ReviewAdmission { decision, eligible } = admission;
        input.single_reviewer_light = decision.single_reviewer_light;
        if eligible.is_some_and(|check| !check()) {
            return Ok(None);
        }
        work_db
            .create_pre_merge_review_batch_for_pool(input, repo_remote_url, review_pool_size)
            .map(Some)
    }

    async fn enqueue(
        &self,
        work_db: &crate::work::WorkDb,
        work_item_id: &str,
        repo_remote_url: &str,
        pr_url: &str,
        review_pool_size: usize,
    ) -> anyhow::Result<crate::work::ReviewBatchDispatch> {
        enqueue_review_batch_with_mode(
            work_db,
            work_item_id,
            repo_remote_url,
            pr_url,
            review_pool_size,
            boss_observation_contracts::DeltaRereviewDecision::default(),
        )
        .await
    }

    async fn enqueue_with_mode(
        &self,
        work_db: &crate::work::WorkDb,
        work_item_id: &str,
        repo_remote_url: &str,
        pr_url: &str,
        review_pool_size: usize,
        decision: boss_observation_contracts::DeltaRereviewDecision,
    ) -> anyhow::Result<crate::work::ReviewBatchDispatch> {
        enqueue_review_batch_with_mode(
            work_db,
            work_item_id,
            repo_remote_url,
            pr_url,
            review_pool_size,
            decision,
        )
        .await
    }
}

/// Classify the original-head → repair-head diff for a CI-fix push as a
/// post-effect off the completion teardown path.
///
/// Uses `fetch_is_ancestor` to distinguish a direct stacked fix (compare
/// `original_head...repair_head` directly) from a rebased fix (compare
/// `base_ref...original_head` and `base_ref...repair_head` and isolate the
/// worker's delta so intervening base commits do not cause false negatives).
/// Fail-open: any missing outcome, unknown original head, ancestry/compare
/// error, or truncated/incomplete diff leaves the stored band-aid as
/// `unavailable` without overwriting an existing measured value.
///
/// Pure-rebase classification for `ci_repair_outcomes.exclusion` also lives
/// here (not in the reviewer-enqueue gate): identical three-dot signatures of
/// `base...original_head` and `base...repair_head` mark `exclusion = rebase`
/// for both green and red CI, ci-fix revisions, and `CiRemediation`
/// executions, independent of whether a reviewer pass is scheduled.
pub(super) async fn fill_ci_repair_bandaid_for_execution(
    work_db: &crate::work::WorkDb,
    branch_verifier: &dyn BranchVerifier,
    execution: &crate::work::WorkExecution,
    pr_url: &str,
) {
    let outcome = match work_db.ci_repair_outcome_for_execution(&execution.id) {
        Ok(Some(outcome)) => outcome,
        Ok(None) => return,
        Err(err) => {
            tracing::warn!(
                execution_id = %execution.id,
                ?err,
                "ci repair outcome: lookup failed before band-aid classification",
            );
            return;
        }
    };
    if outcome.exclusion.is_some() {
        return;
    }
    let Some(repair_head) = outcome
        .repair_head
        .as_deref()
        .map(str::trim)
        .filter(|head| !head.is_empty())
    else {
        return;
    };
    let Some(original_head) = outcome
        .original_head
        .as_deref()
        .map(str::trim)
        .filter(|head| !head.is_empty())
    else {
        return;
    };
    if original_head == repair_head {
        return;
    }
    let repo_slug = match parse_repo_slug(&execution.repo_remote_url) {
        Ok(slug) => slug,
        Err(err) => {
            tracing::warn!(
                execution_id = %execution.id,
                attempt_id = %outcome.attempt_id,
                repo_remote_url = %execution.repo_remote_url,
                ?err,
                "ci repair outcome: cannot parse repo slug for band-aid classification",
            );
            return;
        }
    };

    if maybe_mark_pure_rebase_exclusion(work_db, branch_verifier, execution, pr_url, &outcome, &repo_slug).await {
        return;
    }

    let detection = match branch_verifier
        .fetch_is_ancestor(&repo_slug, original_head, repair_head)
        .await
    {
        Ok(true) => match branch_verifier
            .fetch_compare_files_json(&repo_slug, original_head, repair_head)
            .await
        {
            Ok(json) => boss_ci_log_reader::bandaid::classify_bandaid_from_compare_files_json(&json),
            Err(err) => {
                tracing::info!(
                    execution_id = %execution.id,
                    attempt_id = %outcome.attempt_id,
                    ?err,
                    "ci repair outcome: compare for band-aid classification unavailable",
                );
                return;
            }
        },
        Ok(false) => {
            let effective_pr_url = if !pr_url.is_empty() {
                Some(pr_url)
            } else {
                execution.pr_url.as_deref()
            };
            let Some(pr_number) = effective_pr_url.and_then(pr_number_from_url) else {
                tracing::warn!(
                    execution_id = %execution.id,
                    attempt_id = %outcome.attempt_id,
                    pr_url,
                    "ci repair outcome: cannot parse PR number for rebased band-aid compare",
                );
                return;
            };
            let base_ref = match branch_verifier.fetch_pr_base_ref(&repo_slug, pr_number).await {
                Ok(base_ref) => base_ref,
                Err(err) => {
                    tracing::info!(
                        execution_id = %execution.id,
                        attempt_id = %outcome.attempt_id,
                        ?err,
                        "ci repair outcome: base ref unavailable for rebased band-aid compare",
                    );
                    return;
                }
            };
            let before_json = match branch_verifier
                .fetch_compare_files_json(&repo_slug, &base_ref, original_head)
                .await
            {
                Ok(json) => json,
                Err(err) => {
                    tracing::info!(
                        execution_id = %execution.id,
                        attempt_id = %outcome.attempt_id,
                        ?err,
                        "ci repair outcome: pre-fix base compare unavailable for rebased band-aid classification",
                    );
                    return;
                }
            };
            let after_json = match branch_verifier
                .fetch_compare_files_json(&repo_slug, &base_ref, repair_head)
                .await
            {
                Ok(json) => json,
                Err(err) => {
                    tracing::info!(
                        execution_id = %execution.id,
                        attempt_id = %outcome.attempt_id,
                        ?err,
                        "ci repair outcome: post-fix base compare unavailable for rebased band-aid classification",
                    );
                    return;
                }
            };
            let upstream = async {
                let before_base = branch_verifier
                    .fetch_merge_base(&repo_slug, &base_ref, original_head)
                    .await?;
                let after_base = branch_verifier
                    .fetch_merge_base(&repo_slug, &base_ref, repair_head)
                    .await?;
                if before_base == after_base {
                    return Ok::<_, anyhow::Error>("[]".to_owned());
                }
                branch_verifier
                    .fetch_compare_files_json(&repo_slug, &before_base, &after_base)
                    .await
            }
            .await;
            match upstream {
                Ok(upstream) => boss_ci_log_reader::bandaid::classify_bandaid_from_rebased_compares_with_upstream_json(
                    &before_json,
                    &after_json,
                    &upstream,
                ),
                Err(_) => boss_ci_log_reader::bandaid::BandaidDetection::Unavailable,
            }
        }
        Err(err) => {
            tracing::info!(
                execution_id = %execution.id,
                attempt_id = %outcome.attempt_id,
                ?err,
                "ci repair outcome: ancestry check unavailable; leaving band-aid unavailable",
            );
            return;
        }
    };

    let bandaid = match detection {
        boss_ci_log_reader::bandaid::BandaidDetection::Detected => crate::work::CiRepairBandaid::Detected,
        boss_ci_log_reader::bandaid::BandaidDetection::NotDetected => crate::work::CiRepairBandaid::NotDetected,
        boss_ci_log_reader::bandaid::BandaidDetection::Unavailable => crate::work::CiRepairBandaid::Unavailable,
    };
    if let Err(err) = work_db.set_ci_repair_bandaid(&outcome.attempt_id, bandaid) {
        tracing::warn!(
            execution_id = %execution.id,
            attempt_id = %outcome.attempt_id,
            ?err,
            "ci repair outcome: failed to store band-aid classification",
        );
    }
}

/// Same predicate as [`super::finalize_passes::pure_rebase_skip_gate`]: the
/// three-dot diff against the live PR base is byte-identical before and after
/// the worker ran. Writes `exclusion = rebase` and returns `true` so band-aid
/// classification is skipped. GitHub errors fail open (do not exclude).
async fn maybe_mark_pure_rebase_exclusion(
    work_db: &crate::work::WorkDb,
    branch_verifier: &dyn BranchVerifier,
    execution: &crate::work::WorkExecution,
    pr_url: &str,
    outcome: &crate::work::CiRepairOutcome,
    repo_slug: &str,
) -> bool {
    let Some(original_head) = outcome
        .original_head
        .as_deref()
        .map(str::trim)
        .filter(|head| !head.is_empty())
    else {
        return false;
    };
    let Some(repair_head) = outcome
        .repair_head
        .as_deref()
        .map(str::trim)
        .filter(|head| !head.is_empty())
    else {
        return false;
    };
    let effective_pr_url = if !pr_url.is_empty() {
        Some(pr_url)
    } else {
        execution.pr_url.as_deref()
    };
    let Some(pr_number) = effective_pr_url.and_then(pr_number_from_url) else {
        return false;
    };
    let base_ref = match branch_verifier.fetch_pr_base_ref(repo_slug, pr_number).await {
        Ok(base_ref) => base_ref,
        Err(err) => {
            tracing::info!(
                execution_id = %execution.id,
                attempt_id = %outcome.attempt_id,
                ?err,
                "ci repair outcome: base ref unavailable for rebase exclusion",
            );
            return false;
        }
    };
    let before = match branch_verifier
        .fetch_diff_signature(repo_slug, &base_ref, original_head)
        .await
    {
        Ok(sig) => sig,
        Err(err) => {
            tracing::info!(
                execution_id = %execution.id,
                attempt_id = %outcome.attempt_id,
                ?err,
                "ci repair outcome: pre-head diff signature unavailable for rebase exclusion",
            );
            return false;
        }
    };
    let after = match branch_verifier
        .fetch_diff_signature(repo_slug, &base_ref, repair_head)
        .await
    {
        Ok(sig) => sig,
        Err(err) => {
            tracing::info!(
                execution_id = %execution.id,
                attempt_id = %outcome.attempt_id,
                ?err,
                "ci repair outcome: post-head diff signature unavailable for rebase exclusion",
            );
            return false;
        }
    };
    if before != after {
        return false;
    }
    if let Err(err) = work_db.mark_ci_repair_outcome_excluded(
        &outcome.attempt_id,
        crate::work::CiRepairExclusion::Rebase,
        Some(repair_head),
    ) {
        tracing::warn!(
            execution_id = %execution.id,
            attempt_id = %outcome.attempt_id,
            ?err,
            "ci repair outcome: failed to record rebase exclusion",
        );
        return false;
    }
    true
}

impl WorkerCompletionHandler {
    /// Spawn [`fill_ci_repair_bandaid_for_execution`] as a fire-and-forget
    /// post-effect off the completion teardown path.
    pub(super) fn spawn_ci_repair_bandaid_fill(&self, execution: &crate::work::WorkExecution, pr_url: &str) {
        let work_db = Arc::clone(&self.work_db);
        let branch_verifier = Arc::clone(&self.branch_verifier);
        let execution = execution.clone();
        let pr_url = pr_url.to_owned();
        boss_task_scope::spawn(async move {
            fill_ci_repair_bandaid_for_execution(&work_db, branch_verifier.as_ref(), &execution, &pr_url).await;
        });
    }

    /// Stop hook path, `"pr_recheck"` for the merge-poller's
    /// fallback sweep — so operators can see which path closed a
    /// given chore.
    /// Map a PR-transition call-site `source` (and any staged-URL origin still
    /// in the cache) to the canonical `work_executions.completion_source` value.
    fn completion_source_for_pr_transition(
        &self,
        execution_id: &str,
        pr_url: &str,
        source: &'static str,
    ) -> &'static str {
        use crate::pr_url_capture::StagedPrUrlOrigin;
        use boss_protocol::execution_completion_source as cs;

        let staged_origin = self.staged_pr_urls.origin_for(execution_id, pr_url);
        match source {
            PR_CREATED_PROPOSAL_STOP_SOURCE | PR_CREATED_PROPOSAL_RECHECK_SOURCE => cs::PROPOSAL,
            "stop_staged" => match staged_origin {
                Some(StagedPrUrlOrigin::Artifact) => cs::PR_ARTIFACT,
                Some(StagedPrUrlOrigin::DriverProse) => cs::DONE_PROSE,
                _ => cs::STOP_STAGED,
            },
            "pr_recheck_staged" => match staged_origin {
                Some(StagedPrUrlOrigin::Artifact) => cs::PR_ARTIFACT,
                Some(StagedPrUrlOrigin::DriverProse) => cs::DONE_PROSE,
                _ => cs::PR_RECHECK_STAGED,
            },
            "stop_driver_fallback" => cs::DONE_PROSE,
            "stop_sha_delta" => cs::STOP_SHA_DELTA,
            "stop" => cs::STOP_PR_DETECT,
            "pr_recheck_sha_delta" => cs::PR_RECHECK_SHA_DELTA,
            "pr_recheck" => cs::PR_RECHECK_DETECT,
            "stop_conflict_cleared" => cs::STOP_CONFLICT_CLEARED,
            "stop_ci_cleared" => cs::STOP_CI_CLEARED,
            "metadata_only_fix" | "pr_recheck_metadata" => cs::METADATA_ONLY_FIX,
            "stop_satisfied_merged" => cs::STOP_SATISFIED_MERGED,
            "stop_satisfied_clean" => cs::STOP_SATISFIED_CLEAN,
            "run_undeclared_pr" => cs::RUN_UNDECLARED_PR,
            other => other,
        }
    }

    pub(super) async fn finalize_pr_transition(
        &self,
        execution_id: &str,
        pr_url: String,
        target: WorkerPrCompletionTarget,
        source: &'static str,
    ) -> StopOutcome {
        self.finalize_pr_transition_guarded(execution_id, pr_url, target, source, None)
            .await
    }

    pub(super) async fn finalize_pr_transition_guarded(
        &self,
        execution_id: &str,
        pr_url: String,
        target: WorkerPrCompletionTarget,
        source: &'static str,
        eligible: Option<&(dyn Fn() -> bool + Send + Sync)>,
    ) -> StopOutcome {
        // Read once and reuse below for the reviewer-enqueue check, so both
        // spots agree on the same execution snapshot instead of racing two
        // independent reads. Captured before `record_worker_pr_completion`
        // below nulls `workspace_path` in the same transaction that
        // terminalizes the execution — this IS the path that terminalizes a
        // parked-live (`waiting_human` / `running`) execution on PR success,
        // so it owns driver teardown. A failed execution lookup is retryable:
        // no teardown or PR transition may run without enforcing the guards.
        let execution = match self.work_db.get_execution(execution_id) {
            Ok(execution) => execution,
            Err(err) => {
                tracing::warn!(execution_id, ?err, "pr completion: execution lookup failed; retrying");
                return StopOutcome::DbError;
            }
        };
        if let Some(conflict) = self.foreign_pr_binding_conflict(&execution, &pr_url) {
            return self
                .refuse_foreign_pr_binding(&execution, &pr_url, &conflict, source)
                .await;
        }
        let recovery_source = RecoverySource::from_finalize_source(source);
        let at_stop = source == "metadata_only_fix" || source.starts_with("stop");
        // A run that completion authority does not cover must not be judged
        // by the base guards below: they park it, or fail it and release its
        // slot when the PR already merged. Defer it to the declaration
        // backstop first. The probe has no accounting side effects, and it is
        // always granted with `pr_inference_recovery_only` off.
        if self
            .completion_authority(&execution, recovery_source, eligible)
            .is_err()
        {
            if let Some(outcome) = self.unapproved_plan_outcome(execution_id, &pr_url, target, source) {
                return outcome;
            }
            if let Err(outcome) = on_heap(|| {
                self.enforce_completion_authority(&execution, &pr_url, recovery_source, eligible, at_stop, false)
            })
            .await
            {
                return outcome;
            }
        }
        // Revisions and already-bound PRs skip the default-branch policy.
        // A new bind of an open PR parks for a retarget; a new bind of a
        // PR merged into a non-default base fails the execution instead,
        // because that PR can no longer be retargeted. Closed-unmerged
        // still skips the guard at this layer.
        if matches!(target, WorkerPrCompletionTarget::Done) {
            if let Some(outcome) = self.guard_merged_pr_base(&execution, &pr_url).await {
                return outcome;
            }
        } else if let Some(outcome) = self.guard_pr_base(&execution, &pr_url).await {
            return outcome;
        }
        let workspace_path = execution.workspace_path.clone();

        let mut target = target;
        let mut merged = matches!(target, WorkerPrCompletionTarget::Done);

        if let Some(outcome) = self.unapproved_plan_outcome(execution_id, &pr_url, target, source) {
            return outcome;
        }

        let mut accepted_contribution = None;
        // Reject undeclared PR-state completion before admitting reviewers or
        // writing any other completion side effect. The final transition
        // repeats this check after every external await below.
        if let Err(outcome) = on_heap(|| {
            self.enforce_completion_authority(&execution, &pr_url, recovery_source, eligible, at_stop, false)
        })
        .await
        {
            return outcome;
        }

        // incident-004 AI-3: a revision may terminalize to PendingReview /
        // InReview only with an explicit associated change (head SHA moved
        // attributably, or observed PR metadata mutation) or an explicit
        // nothing-to-do outcome. Silence after a mid-turn reap — no push,
        // no metadata marker, no no-changes-needed — must not read as
        // review-ready. Couples the existing `sha_unchanged` observation
        // (reviewer noop skip) to status success; runs before mid-turn
        // reap accounting so a refused finalize never looks like a reap.
        if !merged
            && matches!(target, WorkerPrCompletionTarget::InReview)
            && execution.kind == ExecutionKind::RevisionImplementation
        {
            match self
                .evaluate_revision_review_contribution(execution_id, &execution, &pr_url, source)
                .await
            {
                RevisionReviewGate::Allow(reason) => {
                    accepted_contribution = Some(reason.clone());
                    if reason == RevisionContributionReason::Indeterminate {
                        tracing::warn!(
                            execution_id,
                            pr_url = %pr_url,
                            source,
                            contribution = reason.as_str(),
                            "revision contribution gate: allowing InReview terminalization with \
                             NO usable SHA-delta / metadata / no-op evidence — contribution was \
                             never established (missing baseline or head fetch failed)",
                        );
                    } else {
                        tracing::info!(
                            execution_id,
                            pr_url = %pr_url,
                            source,
                            contribution = reason.as_str(),
                            "revision contribution gate: allowing InReview terminalization",
                        );
                    }
                }
                RevisionReviewGate::Refuse { reason } => {
                    tracing::warn!(
                        execution_id,
                        pr_url = %pr_url,
                        source,
                        refuse_reason = reason,
                        "revision contribution gate: refusing InReview / PendingReview \
                         terminalization — no head movement, no metadata-fix confirmation, and \
                         no explicit no-changes-needed (couples sha_unchanged to status success; \
                         incident-004 AI-3)",
                    );
                    return StopOutcome::AwaitingInput;
                }
            }
        }

        // Contribution verification can await GitHub too. Revalidate before
        // conflict handling can stamp a head or fail a conflicting revision.
        if let Err(outcome) = on_heap(|| {
            self.enforce_completion_authority(&execution, &pr_url, recovery_source, eligible, at_stop, false)
        })
        .await
        {
            return outcome;
        }

        // Every PR-terminalization source funnels through here, so this is
        // the one place that can prevent a recheck or Stop race from reaping
        // a worker that is still mid-turn. Read BEFORE
        // `begin_teardown`/`finish_worker_teardown` can release the pane and
        // clear the live-state slot out from under this check.
        // Probe authority without accounting side effects. An undeclared
        // recovery deferral must reach enforcement below, without reporting
        // a reap or losing the declaration-backstop intent. Legacy and
        // authorized completions retain the original mid-turn guard order.
        if self.observed_mid_turn(execution_id)
            && self
                .completion_authority(&execution, RecoverySource::from_finalize_source(source), eligible)
                .is_ok()
        {
            // The undeclared-PR backstop never closes a mid-turn worker: it
            // defers (retryably) rather than entering the horizon below. A
            // subagent's tool hooks can show `Working` after the main turn
            // ended, which its eligibility check alone does not catch.
            if source == "run_undeclared_pr" || eligible.is_some_and(|check| !check()) {
                return Self::undeclared_close_deferred();
            }
            if self.should_defer_mid_turn_pr_completion(execution_id, source) {
                tracing::info!(
                    execution_id,
                    source,
                    kind = %execution.kind,
                    "pr completion: worker is still mid-turn; deferring terminalization to its activity boundary",
                );
                return StopOutcome::AwaitingInput;
            }
            self.record_mid_turn_reap(&execution, source).await;
        }

        let mut verified_head = None;
        if !merged {
            // Keep the delivery future out of the Stop dispatch stack frame.
            match on_heap(|| {
                self.conflict_delivery_decision_after_contribution(
                    &execution,
                    Some(&pr_url),
                    super::conflict_delivery_gate::ConflictDeliveryMode {
                        is_no_op: false,
                        contribution: accepted_contribution.as_ref(),
                        source: recovery_source,
                        eligible,
                        at_stop,
                        recheck_authority: true,
                    },
                )
            })
            .await
            {
                ConflictDeliveryDecision::Failed(outcome) | ConflictDeliveryDecision::Unsettled(outcome) => {
                    return outcome;
                }
                ConflictDeliveryDecision::Merged => {
                    target = WorkerPrCompletionTarget::Done;
                    merged = true;
                }
                ConflictDeliveryDecision::ClosedUnmerged => {
                    target = WorkerPrCompletionTarget::DoneUnmerged;
                }
                ConflictDeliveryDecision::Proceed { verified_head: head } => verified_head = head,
            }
        }

        // Refuse before admitting reviewers or stamping the contributed head.
        // The terminal write repeats this check inside its transaction.
        if !matches!(
            target,
            WorkerPrCompletionTarget::Done | WorkerPrCompletionTarget::DoneUnmerged
        ) && let Err(err) = self
            .work_db
            .as_ref()
            .clone()
            .with_design_plan_completion_gate(self.feature_flags.is_enabled("design_plan_completion_gate"))
            .require_project_plan_for_completion(execution_id)
        {
            if err.is::<crate::work::ProjectPlanMissing>() {
                return self.stop_for_missing_project_plan(execution_id, &err).await;
            }
            tracing::error!(execution_id, ?err, "pr completion: failed to check project plan");
            return StopOutcome::DbError;
        }

        // The commit this run produced, captured before any durable reviewer
        // enqueue or terminalization write. A revision keeps the commit
        // GitHub already confirmed for this run (Stop stamp, or the
        // mergeability answer) rather than a later snapshot of the branch.
        // Other kinds still snapshot the current PR head; a transient `gh`
        // failure or an unparseable URL must not block PR completion.
        let pr_head_after = if execution.kind == ExecutionKind::RevisionImplementation {
            match self.revision_produced_commit(execution_id, &pr_url, verified_head) {
                Some(head) => Some(head),
                None => self.fetch_pr_head_after(&execution, &pr_url).await,
            }
        } else {
            self.fetch_pr_head_after(&execution, &pr_url).await
        };

        if let Err(outcome) = on_heap(|| {
            self.enforce_completion_authority(&execution, &pr_url, recovery_source, eligible, at_stop, false)
        })
        .await
        {
            return outcome;
        }
        if eligible.is_some_and(|check| !check()) {
            return Self::undeclared_close_deferred();
        }

        // The head of the batch a revision is about to be held for. The hold
        // is released by the review of exactly that head, so it is recorded
        // on the run with the write that takes the hold: see
        // `super::revision_review_hold`.
        let mut review_hold_head: Option<String> = None;

        // A revision's review hold rests on a head. When neither the read
        // above nor the Stop boundary's own stamp has one, this completion
        // cannot say which review the push would be held for, and a hold
        // taken anyway is one nothing releases. It fails here, before
        // anything is admitted, the way a declared delivery does. Every
        // other kind keeps the fail-open behaviour described above. The
        // hold is keyed on the head.
        if !merged
            && matches!(target, WorkerPrCompletionTarget::InReview)
            && pr_head_after.is_none()
            && self.enable_revision_triggered_reviews
            && execution.kind == ExecutionKind::RevisionImplementation
            && !super::run_done_declaration::review_skipped_before_hold(
                &self.work_db,
                &self.feature_flags,
                &execution.work_item_id,
                self.max_review_cycles,
            )
            && !matches!(
                self.work_db.get_revision_stop_contributed_head(execution_id),
                Ok(Some(ref stamped)) if !stamped.is_empty()
            )
        {
            return self.fail_delivery_with_unreadable_head(&execution, &pr_url).await;
        }

        // For reviewer-triggering executions with a fresh
        // (non-merged) PR, try to enqueue an independent reviewer pass
        // instead of immediately advancing to human Review.
        // This also checks the cycle bound first — if review_cycle has
        // already reached max_review_cycles, skip the reviewer and proceed
        // to InReview with a sticky attention item for the human.
        // If the pr_review execution cannot be created (DB error), fall back
        // to the normal InReview path so the task is never left stuck.
        let mut noop_skip_for_merge_intent: Option<(String, String, &'static str)> = None;
        let mut kick_reviewer = false;
        let enqueued_reviewer = if !merged && matches!(target, WorkerPrCompletionTarget::InReview) {
            match &execution {
                // A parked row atrophies: the run that was in flight when the
                // owner parked it records its PR and advances to `in_review`,
                // with no AI review; scheduling it after un-park is part of the
                // un-park reconciliation (design section 1.5).
                producing
                    if super::run_done_declaration::reviewer_suppressed_by_park(
                        &self.work_db,
                        &producing.work_item_id,
                    ) =>
                {
                    tracing::info!(
                        execution_id,
                        work_item_id = %producing.work_item_id,
                        trigger = source,
                        "row is parked: advancing to in_review without a reviewer pass",
                    );
                    false
                }
                producing
                    if should_enqueue_reviewer_for_primary(&producing.kind)
                        || (producing.kind == ExecutionKind::RevisionImplementation
                            && self.enable_revision_triggered_reviews) =>
                {
                    // 2026-07-01 revision-review experiment: distinguish the
                    // trigger for logging/observability (kill-switch gates
                    // only the revision arm above; a primary push is always
                    // reviewed).
                    let trigger = if producing.kind == ExecutionKind::RevisionImplementation {
                        "revision_push"
                    } else {
                        "primary_push"
                    };
                    // Read cycle state once — used by both
                    // the no-op gate and the cycle-bound check below.
                    // Tracked on the review-cycle root (chain root for a
                    // revision, the task itself otherwise) so cycle-bound and
                    // no-op-skip state accumulates across the whole revision
                    // chain instead of resetting on every fresh revision task
                    // row — see `WorkDb::review_cycle_root_id`.
                    let max_cycles = self.max_review_cycles;
                    let cycle_root_id = self.work_db.review_cycle_root_id(&producing.work_item_id);
                    let (review_cycle, last_reviewed_sha) =
                        match self.work_db.get_task_review_cycle_state(&cycle_root_id) {
                            Ok(state) => state,
                            Err(err) => {
                                // Fail open: treat as cycle=0, no prior SHA so both
                                // gates pass through (don't skip on uncertainty).
                                tracing::warn!(
                                    execution_id,
                                    work_item_id = %producing.work_item_id,
                                    cycle_root_id,
                                    ?err,
                                    "could not read review_cycle; assuming bound not reached",
                                );
                                (0i64, None)
                            }
                        };

                    // No-op / trivial-diff skip gate. Runs before
                    // the cycle-bound check so a pure rebase doesn't consume a
                    // cycle slot or surface an attention item.
                    //
                    // `check_pure_rebase_skip` runs first: it is keyed off the
                    // conflict/CI-fix attempt row rather than
                    // `review_cycle`/`last_reviewed_sha`, so it also catches a
                    // pure rebase that lands before the PR's very first review
                    // — a case `check_noop_skip_outcome`'s rule 1 always treats as
                    // "never skip" (right for genuinely new content, wrong for
                    // a rebase that contributes none). It is a no-op for any
                    // producer that isn't a conflict-resolution / CI-fix push.
                    let pure_rebase_gate = self.check_pure_rebase_skip(&pr_url, producing, &cycle_root_id).await;
                    let post_head_hint = pure_rebase_gate.post_head.as_deref().or(pr_head_after.as_deref());
                    let skip_baseline = if super::run_done_declaration::merge_request_authorizes_review(
                        &self.work_db,
                        &self.feature_flags,
                        &cycle_root_id,
                        post_head_hint,
                    ) {
                        last_reviewed_sha
                    } else {
                        super::single_review_pass::delivery_baseline(
                            &self.work_db,
                            &self.feature_flags,
                            producing,
                            &cycle_root_id,
                            last_reviewed_sha,
                        )
                    };
                    let noop_skip = match pure_rebase_gate.skip_reason {
                        Some(reason) => super::finalize_passes::NoopSkipOutcome {
                            reason: Some(reason),
                            head_sha: pure_rebase_gate.post_head.clone(),
                        },
                        None => {
                            self.check_noop_skip_outcome(
                                &pr_url,
                                producing,
                                review_cycle,
                                skip_baseline.as_deref(),
                                pure_rebase_gate.post_head,
                            )
                            .await
                        }
                    };
                    if let Err(outcome) = on_heap(|| {
                        self.enforce_completion_authority(
                            &execution,
                            &pr_url,
                            recovery_source,
                            eligible,
                            at_stop,
                            false,
                        )
                    })
                    .await
                    {
                        return outcome;
                    }
                    let skip_head_sha = noop_skip.head_sha.as_deref().or(pr_head_after.as_deref());
                    let merge_request_authorizes = super::run_done_declaration::merge_request_authorizes_review(
                        &self.work_db,
                        &self.feature_flags,
                        &cycle_root_id,
                        skip_head_sha,
                    );

                    if let Some(skip_reason) = noop_skip.reason {
                        let settle = self.feature_flags.is_enabled("review_skip_settlement");
                        let baseline = if settle {
                            super::review_skip::clean_skip_baseline(
                                self.branch_verifier.as_ref(),
                                &producing.repo_remote_url,
                                &pr_url,
                                skip_reason,
                                skip_baseline.as_deref(),
                                skip_head_sha,
                            )
                            .await
                        } else {
                            None
                        };
                        if let Err(outcome) = on_heap(|| {
                            self.enforce_completion_authority(
                                &execution,
                                &pr_url,
                                recovery_source,
                                eligible,
                                at_stop,
                                false,
                            )
                        })
                        .await
                        {
                            return outcome;
                        }
                        tracing::info!(
                            execution_id,
                            work_item_id = %producing.work_item_id,
                            skip_reason,
                            trigger,
                            "pr_review noop skip: advancing to in_review without reviewer pass",
                        );
                        if let Err(err) = super::review_skip::record_skip(
                            &self.work_db,
                            settle,
                            execution_id,
                            &cycle_root_id,
                            skip_head_sha,
                            skip_reason,
                            baseline.as_deref(),
                        ) {
                            tracing::warn!(
                                execution_id,
                                cycle_root_id,
                                ?err,
                                "failed to record skipped_noop verdict on chain root",
                            );
                        }
                        if let Some(head) = skip_head_sha {
                            noop_skip_for_merge_intent = Some((cycle_root_id.clone(), head.to_string(), skip_reason));
                        }
                        false
                    } else if !merge_request_authorizes
                        && super::single_review_pass::exempts_execution(
                            &self.work_db,
                            &self.feature_flags,
                            producing,
                            &cycle_root_id,
                        )
                    {
                        // A cycle limit of one for this family: recorded like
                        // the cap, without the unresolved-findings attention.
                        tracing::info!(
                            execution_id,
                            work_item_id = %producing.work_item_id,
                            trigger,
                            "single_review_pass: not reviewing the review-fix revision",
                        );
                        if let Err(err) = super::review_skip::record_skip(
                            &self.work_db,
                            self.feature_flags.is_enabled("review_skip_settlement"),
                            execution_id,
                            &cycle_root_id,
                            skip_head_sha,
                            boss_work_db::ReviewSkipReason::CycleCap.as_str(),
                            None,
                        ) {
                            tracing::warn!(
                                execution_id,
                                cycle_root_id,
                                ?err,
                                "failed to record single_review_pass skip on chain root",
                            );
                        }
                        false
                    } else {
                        // Cycle bound check.
                        let cycle_bound_reached = !merge_request_authorizes && (review_cycle as usize) >= max_cycles;

                        if cycle_bound_reached {
                            tracing::info!(
                                execution_id,
                                work_item_id = %producing.work_item_id,
                                max_review_cycles = max_cycles,
                                trigger,
                                "pr_review cycle bound reached; skipping reviewer \
                                 and advancing to in_review",
                            );
                            if let Err(err) = super::review_skip::record_skip(
                                &self.work_db,
                                self.feature_flags.is_enabled("review_skip_settlement"),
                                execution_id,
                                &cycle_root_id,
                                skip_head_sha,
                                boss_work_db::ReviewSkipReason::CycleCap.as_str(),
                                None,
                            ) {
                                tracing::warn!(
                                    execution_id,
                                    cycle_root_id,
                                    ?err,
                                    "failed to record skipped_cycle_cap verdict on chain root",
                                );
                            }
                            // Surface a sticky attention item so the human can see
                            // the cycle limit was hit when they open the PR card.
                            let _ = self.work_db.create_attention_item(CreateAttentionItemInput {
                                work_item_id: Some(producing.work_item_id.clone()),
                                kind: "pr_review_cycle_bound".to_owned(),
                                title: format!("Automated reviewer: cycle limit ({max_cycles}) reached"),
                                body_markdown: format!(
                                    "The automated reviewer completed {max_cycles} \
                                     cycle(s) on this PR without resolving all findings. \
                                     The PR has been advanced to human Review.\n\n\
                                     See the most recent revision task for the outstanding \
                                     findings from the last automated review cycle."
                                ),
                                execution_id: None,
                                status: None,
                                resolved_at: None,
                            });
                            false
                        } else if self
                            .work_db
                            .has_open_major_deferred_scope_question(&producing.work_item_id)
                            .unwrap_or(false)
                        {
                            tracing::info!(
                                execution_id,
                                work_item_id = %producing.work_item_id,
                                trigger,
                                "major deferred-scope question is open: persisting review obligation until the owner answers",
                            );
                            file_admission_deferred_attention(&self.work_db, &producing.work_item_id, &pr_url);
                            false
                        } else {
                            // Dedup-and-insert atomically, closing the race where
                            // two independent completion triggers (the Stop-hook path
                            // and the merge-poller's `pr_recheck` sweep) each observe
                            // the producing execution as not-yet-terminal around the
                            // same moment and would otherwise both enqueue a `pr_review`
                            // execution for the same unchanged head sha.
                            let decision = delta_rereview_decision(&self.work_db, &producing.work_item_id);
                            let admission_eligible = || {
                                eligible.is_none_or(|check| check())
                                    && self.completion_authority(&execution, recovery_source, eligible).is_ok()
                            };
                            match self
                                .review_batch_enqueuer
                                .enqueue_guarded(
                                    &self.work_db,
                                    &producing.work_item_id,
                                    &producing.repo_remote_url,
                                    &pr_url,
                                    self.review_pool_size,
                                    boss_observation_contracts::ReviewAdmission {
                                        decision,
                                        eligible: Some(&admission_eligible),
                                    },
                                )
                                .await
                            {
                                Ok(None) => {
                                    if let Err(outcome) = on_heap(|| {
                                        self.enforce_completion_authority(
                                            &execution,
                                            &pr_url,
                                            recovery_source,
                                            eligible,
                                            at_stop,
                                            false,
                                        )
                                    })
                                    .await
                                    {
                                        return outcome;
                                    }
                                    return Self::undeclared_close_deferred();
                                }
                                Ok(Some(crate::work::ReviewBatchDispatch::Created { batch, executions })) => {
                                    tracing::info!(
                                        execution_id,
                                        batch_id = %batch.id,
                                        leaf_executions = executions.len(),
                                        pr_url = %pr_url,
                                        producing_kind = %producing.kind,
                                        trigger,
                                        "review batch leaf executions enqueued; holding producing task for reviewer pass",
                                    );
                                    kick_reviewer = true;
                                    if producing.kind == ExecutionKind::RevisionImplementation {
                                        review_hold_head = Some(batch.target_sha.clone());
                                    }
                                    true
                                }
                                Ok(Some(crate::work::ReviewBatchDispatch::ExistingBatch { batch, executions })) => {
                                    let decided = matches!(
                                        batch.status,
                                        boss_protocol::ReviewBatchStatus::Completed
                                            | boss_protocol::ReviewBatchStatus::Failed
                                    );
                                    if decided && producing.kind == ExecutionKind::RevisionImplementation {
                                        // Another row's admission created the batch
                                        // for this head and it has already reached
                                        // its decision. A hold taken now would wait
                                        // for a decision that is not coming, so the
                                        // revision goes to `in_review` as a batch's
                                        // decision would have sent it.
                                        tracing::info!(
                                            execution_id,
                                            batch_id = %batch.id,
                                            batch_status = %batch.status,
                                            target_sha = %batch.target_sha,
                                            pr_url = %pr_url,
                                            "review batch for this head has already reached its decision; \
                                             advancing the revision to in_review without a hold",
                                        );
                                        false
                                    } else {
                                        tracing::info!(
                                            execution_id,
                                            batch_id = %batch.id,
                                            leaf_executions = executions.len(),
                                            pr_url = %pr_url,
                                            "review batch already enqueued for immutable target",
                                        );
                                        if producing.kind == ExecutionKind::RevisionImplementation {
                                            review_hold_head = Some(batch.target_sha.clone());
                                        }
                                        true
                                    }
                                }
                                Ok(Some(crate::work::ReviewBatchDispatch::LegacyExecution(review_exec))) => {
                                    tracing::info!(
                                        execution_id,
                                        review_execution_id = %review_exec.id,
                                        pr_url = %pr_url,
                                        "legacy reviewer already owns this target; preserving mode separation",
                                    );
                                    true
                                }
                                Ok(Some(crate::work::ReviewBatchDispatch::AdmissionDeferred)) => {
                                    tracing::info!(
                                        execution_id,
                                        pr_url = %pr_url,
                                        "pre-merge review admission deferred (pool full, or held by focus / \
                                         all-spawns pause); holding the task pending review — the deferred-\
                                         admission sweep retries once a reservation is free and the PR may \
                                         dispatch",
                                    );
                                    file_admission_deferred_attention(&self.work_db, &producing.work_item_id, &pr_url);
                                    true
                                }
                                Ok(Some(crate::work::ReviewBatchDispatch::AlreadyReviewed)) => {
                                    tracing::info!(
                                        execution_id,
                                        pr_url = %pr_url,
                                        "current head already has an informative review verdict; holding the \
                                         task pending review — the deferred-admission sweep advances it to \
                                         in_review on the next pass without dispatching another reviewer",
                                    );
                                    // File the same marker a deferral would, so the
                                    // candidate query's marker arm surfaces this hold
                                    // on the very next sweep pass rather than waiting
                                    // out the 10-minute staleness cutoff — matching
                                    // what the log line above actually promises.
                                    file_admission_deferred_attention(&self.work_db, &producing.work_item_id, &pr_url);
                                    true
                                }
                                Err(error) => {
                                    if let Err(outcome) = on_heap(|| {
                                        self.enforce_completion_authority(
                                            &execution,
                                            &pr_url,
                                            recovery_source,
                                            eligible,
                                            at_stop,
                                            false,
                                        )
                                    })
                                    .await
                                    {
                                        return outcome;
                                    }
                                    if eligible.is_some_and(|check| !check()) {
                                        return Self::undeclared_close_deferred();
                                    }
                                    tracing::warn!(
                                        execution_id,
                                        ?error,
                                        "failed to create immutable review batch; using legacy reviewer path",
                                    );
                                    // The failed `enqueue_review_batch` call could not resolve the
                                    // current target SHA, so we cannot probe `review_batch_for_target`
                                    // directly. Instead check for any non-terminal pre_merge batch
                                    // already open for this cycle root: if one exists, a legacy
                                    // execution here would let old-mode and batch-mode finalizers act
                                    // on the same target, which must never happen.
                                    match self.work_db.review_batches_for_cycle_root(&producing.work_item_id) {
                                        Err(error) => {
                                            // Fail safe, not fail open: a query error must never be
                                            // read as "no live batch exists", or this fallback would
                                            // mint a legacy reviewer on top of a batch it simply
                                            // failed to see, recreating the double-ownership this
                                            // guard exists to prevent. Leaving the target alone this
                                            // pass is recoverable — the next `pr_recheck` sweep
                                            // retries the same check.
                                            tracing::warn!(
                                                execution_id,
                                                ?error,
                                                pr_url = %pr_url,
                                                "failed to query existing review batches for cycle root; \
                                                 skipping legacy reviewer this pass to avoid double ownership",
                                            );
                                            true
                                        }
                                        Ok(batches) => {
                                            let existing_batch = batches.into_iter().find(|batch| {
                                                batch.phase == boss_protocol::ReviewBatchPhase::PreMerge
                                                    && !matches!(
                                                        batch.status,
                                                        boss_protocol::ReviewBatchStatus::Completed
                                                            | boss_protocol::ReviewBatchStatus::Failed
                                                    )
                                            });
                                            if let Some(batch) = existing_batch {
                                                tracing::info!(
                                                    execution_id,
                                                    batch_id = %batch.id,
                                                    batch_target_sha = %batch.target_sha,
                                                    pr_url = %pr_url,
                                                    "a live pre_merge batch is open for this cycle root (target \
                                                     SHA unknown after the failed fetch); skipping the legacy \
                                                     reviewer to preserve mode separation — the next \
                                                     pr_recheck pass will create a batch for the current head \
                                                     if needed",
                                                );
                                                true
                                            } else {
                                                match self.work_db.create_pr_review_execution_dedup(
                                                    &producing.work_item_id,
                                                    &producing.repo_remote_url,
                                                ) {
                                                    Ok((review_exec, _)) => {
                                                        kick_reviewer = true;
                                                        tracing::info!(
                                                            execution_id,
                                                            review_execution_id = %review_exec.id,
                                                            "legacy reviewer enqueued after batch metadata \
                                                             failure",
                                                        );
                                                        true
                                                    }
                                                    Err(legacy_error)
                                                        if legacy_error
                                                            .is::<crate::work::LiveReviewBatchOwnsCycle>() =>
                                                    {
                                                        true
                                                    }
                                                    Err(legacy_error) => {
                                                        tracing::warn!(
                                                            execution_id,
                                                            ?legacy_error,
                                                            "failed to create legacy reviewer after batch \
                                                             metadata failure",
                                                        );
                                                        false
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    } // closes the `} else {` for the noop skip gate
                }
                _ => false, // non-reviewer-triggering execution; advance to in_review as normal
            }
        } else {
            false
        };

        let effective_target = if enqueued_reviewer {
            WorkerPrCompletionTarget::PendingReview
        } else {
            target
        };

        // Point the revision at the head of the batch it is about to be held
        // for, before the write that takes the hold. The Stop boundary's own
        // stamp is a separate read of the head: it can be missing (the read
        // failed) or name an earlier head than the one admission just read,
        // and a hold keyed on either is one this batch's decision would not
        // release.
        let review_hold_head = review_hold_head.filter(|_| enqueued_reviewer);
        let holds_revision = enqueued_reviewer && execution.kind == ExecutionKind::RevisionImplementation;
        // When admission named no batch (it was deferred, or the pull request
        // could not be read), a hold the Stop boundary did not stamp falls
        // back to the head the run finished at, so a batch admitted for that
        // head by any other path still releases the revision.
        let stamped_at_stop = holds_revision
            && matches!(
                self.work_db.get_revision_stop_contributed_head(execution_id),
                Ok(Some(ref stamped)) if !stamped.is_empty()
            );
        let head_to_record = match review_hold_head.as_deref() {
            Some(head) => Some(head),
            None if holds_revision && !stamped_at_stop => pr_head_after.as_deref(),
            None => None,
        };

        // Final-transition authority gate. Every GitHub read and guarded
        // reviewer admission is behind this point; a
        // worker that was live at discovery but declared in the meantime is
        // honored, and one that appeared during the awaits is not reaped.
        // Authority runs before the eligible guard so a late wait or hold is
        // recorded as a deferred recovery rather than a silent undeclared close.
        let recovery_authority = match on_heap(|| {
            self.enforce_completion_authority(&execution, &pr_url, recovery_source, eligible, at_stop, true)
        })
        .await
        {
            Ok(authority) => authority,
            Err(outcome) => return outcome,
        };

        if eligible.is_some_and(|check| !check()) {
            return Self::undeclared_close_deferred();
        }

        if let Some(head) = head_to_record
            && let Err(err) = self.work_db.set_revision_stop_contributed_head(execution_id, head)
        {
            tracing::warn!(
                execution_id,
                head,
                ?err,
                "pr completion: failed to record the head this revision is held for",
            );
        }

        if kick_reviewer {
            self.publisher.kick_scheduler();
        }

        // Mark the teardown in flight BEFORE the write that terminalizes
        // this execution. From here until `finish_worker_teardown` drops
        // the guard, `terminal_work_sweep` can see that this pane already
        // has an owner and must not reclaim it — without the mark, the
        // window between "row is terminal" and "pane is gone" is exactly
        // that sweep's reap precondition, and on 2026-07-30 it reaped and
        // SIGKILLed live workers inside it. Dropped automatically on both
        // early returns below.
        let teardown = self.begin_teardown(execution_id);

        let completion_source = self.completion_source_for_pr_transition(execution_id, &pr_url, source);
        let record_started = std::time::Instant::now();
        let completion = match self
            .work_db
            .as_ref()
            .clone()
            .with_design_plan_completion_gate(self.feature_flags.is_enabled("design_plan_completion_gate"))
            .record_worker_pr_completion_with_extras(
                execution_id,
                &pr_url,
                effective_target,
                crate::work::WorkerPrCompletionExtras::builder()
                    .maybe_pr_head_after(pr_head_after.as_deref())
                    .completion_source(completion_source)
                    .build(),
            ) {
            Ok(Some(completion)) => completion,
            Ok(None) => {
                self.spawn_ci_repair_bandaid_fill(&execution, &pr_url);
                return StopOutcome::AlreadyTerminal;
            }
            Err(err) if err.is::<crate::work::ProjectPlanMissing>() => {
                return self.stop_for_missing_project_plan(execution_id, &err).await;
            }
            Err(err) if err.is::<crate::work::ReviewRemediationIncomplete>() => {
                return self.stop_for_missing_review_outcomes(execution_id, &err).await;
            }
            Err(err) => {
                tracing::error!(execution_id, source, ?err, "pr completion: failed to record");
                return StopOutcome::DbError;
            }
        };
        self.record_recovery_completed(recovery_authority, execution_id, &pr_url);
        tracing::info!(
            execution_id,
            source,
            target = ?effective_target,
            pr_head_after = pr_head_after.as_deref().unwrap_or("(unread)"),
            review_hold_head = review_hold_head.as_deref().unwrap_or("(none)"),
            elapsed_ms = record_started.elapsed().as_millis(),
            "pr completion: execution terminalized; teardown in flight",
        );
        // The batch was admitted before the completion write, so it can have
        // reached its decision in between, while the run was still live and
        // its decision could not find the revision. Settling after the write
        // releases the revision in that case.
        let released_by_settling = match review_hold_head.as_deref() {
            Some(head) => {
                super::revision_review_hold::settle_revision_hold(
                    &self.work_db,
                    self.publisher.as_ref(),
                    &completion.execution.work_item_id,
                    head,
                    source,
                )
                .await
            }
            None => false,
        };
        let enqueued_reviewer = enqueued_reviewer && !released_by_settling;
        self.reconcile_review_guide_source_for_execution(
            execution_id,
            &pr_url,
            crate::work::PrSourceCaptureTrigger::Completion,
        );
        // Clear the staged URL now that the DB write succeeded.
        // Deliberately ordered after `record_worker_pr_completion` so a
        // failed DB write leaves the cache intact for the worker's next
        // Stop. For primary implementations the next merge-poller sweep
        // also retries from this URL; a revision's sweep defers instead,
        // while its worker is observed mid-turn within
        // `staged_pr_mid_turn_defer_secs` of `staged_at` — once that horizon
        // expires (or the worker is not observed live), it recovers from
        // the exact head stamped by the Stop that observed the push (see
        // `revision_stop_contributed_head` and `recheck_for_pr`'s exact-head
        // gate).
        self.staged_pr_urls.forget(execution_id);
        // The worker contributed a PR — reset any accumulated nudge
        // count so a later unrelated nudge cycle starts clean.
        self.nudge_breaker.forget(execution_id);
        self.build_wait_tracker.forget(execution_id);
        self.background_children_tracker.forget(execution_id);
        self.hold_registry.release(execution_id);
        // Stop → pr_transition termination path: the call above just moved
        // the execution to `completed` (see `record_worker_pr_completion`),
        // so this path owns the whole teardown — pane, driver state, cube
        // lease, in that order. See `super::teardown` for why the ordering
        // is what it is (in particular why driver teardown must not run
        // while the worker process may still be alive).
        self.finish_worker_teardown(
            execution_id,
            &completion.execution.work_item_id,
            completion.released_lease_id.as_deref(),
            workspace_path.as_deref().map(std::path::Path::new),
            source,
            teardown,
        )
        .await;
        let binding_mismatch = completion.binding_mismatch;
        if binding_mismatch {
            self.note_stale_merge_binding_mismatch(
                &completion.execution,
                work_item_pr_url(&completion.work_item),
                &pr_url,
                source,
            )
            .await;
            merged = false;
        }
        let product_id = completion.work_item.product_id().to_string();
        let work_item_id = work_item_id(&completion.work_item);
        let publish_reason = match (merged, source) {
            (true, "pr_recheck") => "worker_pr_merged_recheck",
            (false, "pr_recheck") => "worker_pr_completed_recheck",
            (true, _) => "worker_pr_merged",
            (false, _) => "worker_pr_completed",
        };
        self.publisher
            .publish(
                &completion.execution.id,
                &completion.execution.work_item_id,
                completion.execution.status.as_str(),
                publish_reason,
            )
            .await;
        self.publisher
            .publish_work_item_changed(&product_id, &work_item_id, publish_reason)
            .await;
        if !merged && !binding_mismatch {
            if let Some((cycle_root_id, skip_head, skip_reason)) = noop_skip_for_merge_intent.as_ref()
                && self
                    .feature_flags
                    .is_enabled(boss_feature_flags::MERGE_INTENT_REVIEW_FIX_SETTLEMENT_FLAG)
                && let Err(err) = self.work_db.approve_merge_intent_after_trivial_review_fix_skip(
                    cycle_root_id,
                    &pr_url,
                    skip_head,
                    Some(*skip_reason),
                    self.feature_flags
                        .is_enabled(boss_feature_flags::MERGE_INTENT_KEEP_MINOR_REVIEW_FIX_FLAG),
                    self.feature_flags
                        .is_enabled(boss_feature_flags::MERGE_INTENT_DELTA_AI_REVIEW_FLAG),
                )
            {
                tracing::warn!(
                    execution_id = %completion.execution.id,
                    cycle_root_id,
                    ?err,
                    "pr_transition: failed to continue held merge request after trivial review-fix skip",
                );
            }
            self.publisher.request_pr_reconcile(&pr_url).await;
        }
        self.spawn_ci_repair_bandaid_fill(&completion.execution, &pr_url);
        // Doc-link auto-population. Two independent pointers:
        //  - every leaf work item -> the TASK's own `doc_*` pointer
        //    (`design_detector::on_task_doc_pr_*`). Independent of kind.
        //  - design tasks WITH a project (and design_postmortem) ALSO
        //    populate the PROJECT's `design_doc_*` pointer
        //    (`design_detector::on_design_pr_*`). That is a separate
        //    concept; this change does not merge the two.
        // The routing decision is logged ABOVE the per-branch dispatch so a
        // skip/proceed is ALWAYS visible without entering a gated block.
        // Detector errors are logged inside the detector — they must not
        // surface here because they'd mask the successful PR transition.
        //
        // `design_postmortem` completions skip the generic best-effort
        // followups mechanism entirely (see the guard below) in favour of
        // the mandatory, stronger `postmortem_followups` path — computed
        // once here so both spots agree on the kind check.
        let is_design_postmortem = matches!(
            &completion.work_item,
            WorkItem::Task(t) | WorkItem::Chore(t) if t.kind == TaskKind::DesignPostmortem
        );
        if let WorkItem::Task(ref task) | WorkItem::Chore(ref task) = completion.work_item {
            let produces_project_design =
                matches!(task.kind, TaskKind::Design | TaskKind::DesignPostmortem) && task.project_id.is_some();
            let decision = if produces_project_design {
                "per-task-doc+project-design-doc"
            } else {
                "per-task-doc"
            };
            tracing::info!(
                execution_id,
                work_item_id = %task.id,
                kind = %task.kind,
                project_id = ?task.project_id,
                merged,
                decision,
                "doc-detection: routing PR completion"
            );

            if merged && !binding_mismatch {
                // Worker merged directly during its session; the detector
                // fetches base_ref_name from the PR (unknown here).
                self.collaborators
                    .design_detection
                    .on_task_doc_pr_merged(&self.work_db, &task.id, &task.product_id, &pr_url, None)
                    .await;
            } else if !binding_mismatch {
                self.collaborators
                    .design_detection
                    .on_task_doc_pr_detected(&self.work_db, &task.id, &task.product_id, &pr_url)
                    .await;
            }
            // The earlier `publish_work_item_changed` above ran BEFORE
            // this detector call, so the client's refetch it triggers
            // can race the doc-pointer write and land the doc link
            // absent — leaving it visible only when some later,
            // unrelated event happens to refetch the tree. Publish a
            // second invalidation now that the pointer write (or its
            // no-op) has actually completed, mirroring the manual
            // `boss task set-doc` path (`app/work_items.rs`, reason
            // `task_doc_pointer_set`).
            self.publisher
                .publish_work_item_runtime_changed(&task.product_id, &task.id, "task_doc_pointer_set")
                .await;
        }

        // Per-project design-doc pointer + design-doc questions pipeline:
        // `kind=design` tasks WITH a project, and `kind=design_postmortem`
        // tasks (always project-scoped) which re-sync the same pointer
        // after editing the project's existing design doc.
        if let WorkItem::Task(ref task) | WorkItem::Chore(ref task) = completion.work_item
            && matches!(task.kind, TaskKind::Design | TaskKind::DesignPostmortem)
            && let Some(ref project_id) = task.project_id
        {
            if merged && !binding_mismatch {
                // Worker merged directly during its session; update
                // the branch to main (base_ref_name unknown here,
                // so the detector will fetch it from the PR).
                self.collaborators
                    .design_detection
                    .on_design_pr_merged(&self.work_db, &task.id, &task.product_id, project_id, &pr_url, None)
                    .await;

                // Postmortem-surfaced uncompleted work must become real
                // task rows, not a mention in the doc — see
                // `postmortem_followups` for why this is a stronger,
                // mandatory-artifact path distinct from the generic
                // best-effort followups artifact below (which is
                // skipped entirely for this kind, see that block).
                if task.kind == TaskKind::DesignPostmortem {
                    // Collect the remote worker's postmortem-followups artifact
                    // before reading it, mirroring the review pass —
                    // a remote postmortem worker's artifact otherwise sits
                    // uncollected and unreaped on the host. Best-effort: a
                    // collection failure here does not block the PR
                    // transition — `reconcile_postmortem_followups` already
                    // treats a missing/malformed artifact as an
                    // operator-visible error on the postmortem task itself,
                    // which still fires correctly when the read below simply
                    // finds nothing.
                    if let RemoteCollectionResult::Failed { host_id, reason } = self
                        .collect_remote_structured_output(
                            &completion.execution,
                            crate::structured_output::StructuredOutputKind::PostmortemFollowups,
                        )
                        .await
                    {
                        tracing::warn!(
                            execution_id,
                            host_id = %host_id,
                            error = %reason,
                            "postmortem followups: remote structured-output collection failed; \
                             continuing without the artifact",
                        );
                    }
                    crate::postmortem_followups::reconcile_postmortem_followups(
                        &self.work_db,
                        &task.id,
                        &task.product_id,
                        project_id,
                        execution_id,
                        Some(&self.structured_output_dir),
                        &self.feature_flags,
                    )
                    .await;
                }
            } else if !binding_mismatch {
                self.collaborators
                    .design_detection
                    .on_design_pr_detected(&self.work_db, &task.id, &task.product_id, project_id, &pr_url)
                    .await;
            }
            // See the matching comment on the per-task doc branch above:
            // the earlier `publish_work_item_changed` predates this
            // detector's pointer write, so publish a follow-up
            // invalidation now that it has actually landed.
            self.publisher
                .publish_work_item_changed(&task.product_id, &task.id, "design_doc_pointer_set")
                .await;

            // Attentions creation pipeline (design: attentions.md).
            // Only open design-doc question groups while the design PR is
            // still open: once the design PR merges, the merged doc is the
            // answer and existing open question groups are resolved instead.
            if !merged {
                let questions_result = self
                    .collaborators
                    .attentions_detection
                    .reconcile_design_doc_questions(&self.work_db, &task.id, project_id, &pr_url, merged)
                    .await;
                if let Some((ref group, ref created)) = questions_result {
                    self.publish_attentions_created(group, created).await;
                } else if self.feature_flags.is_enabled("attentions_questions_backstop") {
                    // Primary found no manifest; fall back to the extraction
                    // backstop which reads the doc's "Risks / open questions"
                    // section (flagged `confidence_source = extracted`).
                    if let Some((group, created)) = self
                        .collaborators
                        .attentions_detection
                        .extract_doc_questions_backstop(&self.work_db, &task.id, project_id, &pr_url, merged)
                        .await
                    {
                        self.publish_attentions_created(&group, &created).await;
                    }
                }
            }
        }

        // Followups: any completing implementation worker may surface
        // out-of-scope follow-on work. PRIMARY: a `followup_task` proposal —
        // `boss propose followup-task` already upserted the member into the
        // `followup` attention group synchronously at submission time
        // (`crate::work::proposal_apply::stage_followup_task_in_transaction`).
        // FALLBACK (counted when `followup_proposals_seam` is on): the
        // engine-owned structured-output artifact (a `FollowupEntry` JSON
        // array). A no-op when the artifact is absent; idempotent across
        // re-runs via the store's content dedup. Worker transcripts are not
        // scanned.
        //
        // Follow-ups are inherently multi-item — a worker may mix
        // `boss propose followup-task` with the artifact for items the CLI
        // call did not cover — so this is NOT a single execution-scoped
        // skip-or-run gate: [`WorkDb::reconcile_attentions`]' member-level
        // `content_key` dedup (keyed on `proposed_name` for the `followup`
        // kind) already runs against every existing member of the group,
        // proposal-staged members included, so the artifact read lands only
        // the entries a proposal did not already stage.
        //
        // Skipped for `design_postmortem`: its worker prompt never asks for
        // a `FollowupEntry`-shaped artifact (only the stronger
        // `postmortem_followups` schema above), so this would only ever
        // find nothing (or, if reusing the same artifact path, fail to
        // parse it as `FollowupEntry` and log spurious noise).
        if !is_design_postmortem {
            let followup_proposals_first = self.feature_flags.is_enabled("worker_proposals")
                && self.feature_flags.is_enabled("followup_proposals_seam");
            // Same generalisation as the postmortem branch above: collect a
            // remote worker's Followups artifact before reading it. Best
            // effort — followups are optional by design (module doc on
            // `reconcile_task_followups`), so a collection failure here must
            // never block the PR transition; it just continues without the
            // artifact.
            if let RemoteCollectionResult::Failed { host_id, reason } = self
                .collect_remote_structured_output(
                    &completion.execution,
                    crate::structured_output::StructuredOutputKind::Followups,
                )
                .await
            {
                tracing::warn!(
                    execution_id,
                    host_id = %host_id,
                    error = %reason,
                    "followups: remote structured-output collection failed; continuing without the artifact",
                );
            }
            let followups_result = self
                .collaborators
                .attentions_detection
                .reconcile_task_followups(
                    &self.work_db,
                    &work_item_id,
                    execution_id,
                    Some(&self.structured_output_dir),
                )
                .await;
            if let Some((ref group, ref created)) = followups_result {
                if followup_proposals_first {
                    for _ in created {
                        self.record_followup_fallback_hit(&completion.execution, "reconcile_task_followups");
                    }
                }
                self.publish_attentions_created(group, created).await;
            }
        }
        // Reap every engine-owned structured-output artifact this execution
        // produced (followups, PR URL) regardless of outcome — they live in
        // the system temp dir, but delete eagerly rather than waiting on OS
        // reaping.
        crate::structured_output::clear_all(&self.structured_output_dir, execution_id);

        if binding_mismatch {
            StopOutcome::PrDetected { pr_url }
        } else if merged {
            tracing::info!(
                execution_id,
                work_item_id = %work_item_id,
                pr_url = %pr_url,
                source,
                "pr completion: PR already merged; moved work item to done"
            );
            StopOutcome::PrMerged { pr_url }
        } else if matches!(target, WorkerPrCompletionTarget::DoneUnmerged) {
            tracing::info!(execution_id, work_item_id = %work_item_id, pr_url = %pr_url, source,
                "pr completion: PR closed without merging; moved work item to done");
            StopOutcome::PrDetected { pr_url }
        } else if enqueued_reviewer {
            tracing::info!(
                execution_id,
                work_item_id = %work_item_id,
                pr_url = %pr_url,
                source,
                "pr completion: PR detected; reviewer enqueued — \
                 producing task held in active pending review pass",
            );
            StopOutcome::ReviewerEnqueued { pr_url }
        } else {
            tracing::info!(
                execution_id,
                work_item_id = %work_item_id,
                pr_url = %pr_url,
                source,
                "pr completion: PR detected; moved work item to in_review"
            );
            // Pre-fetch CI status so the Review card has a real icon from
            // the first frame. The fetch is fire-and-forget: if it fails or
            // the probe is slow the UI falls back to the in-progress default
            // and the merge-poller sweep picks it up on its next pass.
            let probe = self.merge_probe.clone();
            let work_db = self.work_db.clone();
            let writer = self.pr_poll_state_writer.clone();
            let candidate = PendingMergeCheck {
                work_item_id: work_item_id.clone(),
                product_id: product_id.clone(),
                pr_url: pr_url.clone(),
            };
            boss_task_scope::spawn(async move {
                match probe.probe(&candidate.pr_url).await {
                    Ok(lifecycle_probe) => {
                        writer
                            .update_pr_poll_state(&work_db, &candidate, &lifecycle_probe, "completion")
                            .await;
                    }
                    Err(err) => {
                        tracing::debug!(
                            work_item_id = %candidate.work_item_id,
                            ?err,
                            "pr completion: on-transition CI pre-fetch failed; \
                             merge poller will retry on next sweep",
                        );
                    }
                }
            });
            StopOutcome::PrDetected { pr_url }
        }
    }

    /// A design task (or design-PR revision) with a submitted project plan
    /// that requires editorial review cannot complete through the guarded
    /// boundary (Stop, metadata gate, merge-poller recheck, or the
    /// undeclared-close backstop) until editorial review approves it.
    /// Returning `AwaitingInput` keeps the execution and its worker live so
    /// review findings can be delivered over the probe queue. The merge
    /// poller's mark-merged path applies the same shared policy in
    /// `observe_chore_pr_merged_with_plan_gate`; the explicit
    /// `run_done --outcome delivered` path relies on the submission-time
    /// refusal in `apply_run_done`.
    fn unapproved_plan_outcome(
        &self,
        execution_id: &str,
        pr_url: &str,
        target: WorkerPrCompletionTarget,
        source: &'static str,
    ) -> Option<StopOutcome> {
        if matches!(target, WorkerPrCompletionTarget::DoneUnmerged) {
            return None;
        }
        match self.work_db.unapproved_project_plan_blocker_for_execution(
            execution_id,
            self.feature_flags.is_enabled("background_coordinator"),
        ) {
            Ok(Some(reason)) => {
                tracing::info!(
                    execution_id,
                    pr_url = %pr_url,
                    target = ?target,
                    source,
                    reason = %reason,
                    "pr completion: deferring design completion while stored project plan awaits editorial approval",
                );
                Some(StopOutcome::AwaitingInput)
            }
            Ok(None) => None,
            Err(err) => {
                // Fail closed: an unreadable plan must not let an
                // unreviewed design complete. Retry through the normal
                // DB-error path rather than treating it as approved.
                tracing::error!(
                    execution_id,
                    pr_url = %pr_url,
                    target = ?target,
                    source,
                    ?err,
                    "pr completion: could not read stored project plan; refusing completion",
                );
                Some(StopOutcome::DbError)
            }
        }
    }

    /// True when the live-state registry reports [`boss_protocol::WorkerActivity::Working`]
    /// for `execution_id`'s slot right now — i.e. the worker is mid-turn,
    /// not between turns. `WaitingForInput` is deliberately treated as
    /// parked rather than mid-turn: it can represent a pending notification
    /// after Stop, so treating it as active could retain a genuinely parked
    /// worker for the full staged-recheck horizon. Returns `false` when no
    /// registry is wired (unit tests) or the run has no live slot: an
    /// unobservable execution is never reported as mid-turn, so this
    /// undercounts rather than fabricating reaps.
    pub(super) fn observed_mid_turn(&self, execution_id: &str) -> bool {
        use boss_protocol::WorkerActivity;

        self.live_worker_states
            .as_ref()
            .and_then(|registry| registry.activity_for_run(execution_id))
            .is_some_and(|activity| activity == WorkerActivity::Working)
    }

    /// Whether a mid-turn PR finalization must defer. Every source is
    /// bounded so a wedged-but-alive worker (`WorkerActivity::Working` never
    /// decays via `downgrade_stale_activity`, and `stale_worker_sweep` skips
    /// slots with a tool in flight) cannot leave the execution active forever.
    ///
    /// - Staged recheck measures the horizon from
    ///   [`crate::pr_url_capture::StagedPrUrlEntry::staged_at`].
    /// - Every other source (detector, `stop_satisfied_clean`, …) measures
    ///   the same [`Self::staged_pr_mid_turn_defer_secs`] horizon from
    ///   `LiveWorkerState::last_event_at`, falling back to the execution's
    ///   `started_at`. Once the horizon expires, finalization proceeds and
    ///   [`Self::record_mid_turn_reap`] fires.
    fn should_defer_mid_turn_pr_completion(&self, execution_id: &str, source: &str) -> bool {
        if source == "pr_recheck_staged" {
            return self.should_defer_staged_pr_recheck(execution_id);
        }
        self.should_defer_mid_turn_within_activity_horizon(execution_id)
    }

    /// True while the mid-turn activity anchor is still inside the shared
    /// deferral horizon. Anchor preference: live-state `last_event_at`, then
    /// execution `started_at`. Missing/unparseable anchors fail open (do not
    /// defer) so terminalization cannot hang without a clock.
    fn should_defer_mid_turn_within_activity_horizon(&self, execution_id: &str) -> bool {
        let horizon_secs = self.staged_pr_mid_turn_defer_secs.max(0);
        if horizon_secs == 0 {
            return false;
        }
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let anchor_epoch = self
            .live_worker_states
            .as_ref()
            .and_then(|registry| registry.last_event_at_for_run(execution_id))
            .and_then(|ts| boss_engine_utils::iso8601::parse_iso8601_to_epoch(&ts))
            .or_else(|| {
                self.work_db.get_execution(execution_id).ok().and_then(|execution| {
                    execution
                        .started_at
                        .as_deref()
                        .and_then(boss_engine_utils::iso8601::parse_iso8601_to_epoch)
                })
            });
        match anchor_epoch {
            Some(epoch) => now.saturating_sub(epoch) < horizon_secs,
            None => false,
        }
    }

    /// Fetch the current PR head. Last resort for a revision whose run has
    /// no GitHub-confirmed commit yet; forensic snapshot for other kinds.
    /// Parse failures and `gh` errors log at WARN and return `None` so
    /// terminalization still proceeds.
    pub(super) async fn fetch_pr_head_after(
        &self,
        execution: &crate::work::WorkExecution,
        pr_url: &str,
    ) -> Option<String> {
        let repo_slug = match parse_repo_slug(&execution.repo_remote_url) {
            Ok(repo_slug) => repo_slug,
            Err(err) => {
                tracing::warn!(
                    execution_id = %execution.id,
                    pr_url,
                    ?err,
                    "pr completion: cannot parse repo slug for pr_head_after; recording None",
                );
                return None;
            }
        };
        let Some(pr_number) = pr_number_from_url(pr_url) else {
            tracing::warn!(
                execution_id = %execution.id,
                pr_url,
                "pr completion: cannot parse PR number for pr_head_after; recording None",
            );
            return None;
        };
        match self
            .branch_verifier
            .fetch_pr_head_oid_fresh(&repo_slug, pr_number)
            .await
        {
            Ok(head) => Some(head),
            Err(err) => {
                tracing::warn!(
                    execution_id = %execution.id,
                    pr_url,
                    ?err,
                    "pr completion: fresh pr_head_after read failed; recording None",
                );
                None
            }
        }
    }

    /// Record when a mid-turn finalization proceeds past its deferral horizon:
    /// bump the aggregate and per-source counters and, for revision
    /// implementations, file a sticky attention item on the execution. This
    /// is the explicit escape hatch for a wedged mid-tool worker that never
    /// reaches Stop — not a successful clean-boundary teardown.
    ///
    /// Deliberately does not touch [`crate::live_worker_state::LiveWorkerStateRegistry::release_slot`]'s
    /// own `activity` log line — that remains the forensic record this
    /// only adds a first-class signal alongside, per the postmortem's
    /// explicit forbidden-workaround list.
    async fn record_mid_turn_reap(&self, execution: &crate::work::WorkExecution, source: &'static str) {
        MID_TURN_REAP_TOTAL.inc(&self.metrics);
        self.metrics.counter_inc_by_dynamic(
            &format!("completion.mid_turn_reap.{source}.count"),
            "PR-completion finalizations on this source that observed the producing execution \
             mid-turn (activity=working) rather than idle at finalize time.",
            1,
        );
        tracing::warn!(
            execution_id = %execution.id,
            work_item_id = %execution.work_item_id,
            source,
            "pr completion: finalizing via {source} while producing execution is mid-turn \
             (activity=working) — worker will be reaped before its remaining turn runs",
        );
        if execution.kind != ExecutionKind::RevisionImplementation {
            return;
        }
        let body = format!(
            "The engine finalized this execution's PR via `{source}` while the worker's live \
             activity was still `working` — it had not reached its own Stop boundary. The pane \
             is being torn down immediately after this, so any remaining steps in the worker's \
             current turn (unpushed commits, PR description/comment updates, etc.) will not run.\n\n\
             See tools/boss/docs/postmortems/incident-004-live-revision-workers-reaped-mid-turn.md \
             for the incident this class of reap comes from."
        );
        if let Err(err) = self
            .file_execution_attention(
                execution,
                MID_TURN_REAP_ATTENTION_KIND,
                "Worker reaped mid-turn during PR-completion finalize",
                body,
            )
            .await
        {
            tracing::warn!(
                execution_id = %execution.id,
                ?err,
                "mid-turn reap: failed to file attention item",
            );
        }
    }

    /// Push an `AttentionCreated` event per newly-created member on the
    /// owning product's work-tree topic so the Notifications window and the
    /// design-doc viewer live-update (mirrors the `CreateAttention` RPC
    /// handler). No-op for an empty `created` set.
    pub(super) async fn publish_attentions_created(&self, group: &AttentionGroup, created: &[Attention]) {
        for attention in created {
            self.publisher
                .publish_frontend_event_on_product(
                    &group.product_id,
                    FrontendEvent::AttentionCreated {
                        attention: attention.clone(),
                        group: group.clone(),
                    },
                )
                .await;
        }
    }

    /// Read the newest *Applied* `pr_created` proposal and return its URL
    /// only after verifying the execution branch or revision chain-root
    /// binding. `on_stop_inner`/`recheck_for_pr` then short-circuit the
    /// staging-cache / driver-prose / cold-reconstruction ladder and
    /// finalize from that durable row, which survives an engine restart
    /// between the worker's `cube pr create`/`cube pr update` and this
    /// Stop — unlike the in-memory `StagedPrUrlCache` the primary path
    /// reads.
    ///
    /// [`crate::work::proposal_apply::apply_pr_created`] validates URL shape
    /// and repository at submission time. This read independently verifies
    /// the URL still belongs to the work item (any primary-execution branch,
    /// including a predecessor's, or the resolved chain-root PR for a
    /// revision) before returning it, matching the legacy staged-URL path's
    /// safety boundary.
    ///
    /// Returns `(None, row_existed)` when no operative `pr_created`
    /// proposal is available — the caller then runs the legacy ladder and,
    /// if that ladder actually finalizes, records its fallback hit.
    /// `row_existed` mirrors
    /// [`super::finalize_passes::WorkerCompletionHandler::automation_outcome_from_proposal`]'s
    /// discipline: `false` when no `pr_created` proposal row exists at all
    /// (or the lookup itself errored — fail open to the legacy ladder
    /// rather than silently dropping finalization), `true` when a row
    /// exists but was left in a state this read cannot use.
    ///
    /// A `Rejected` row never changed binding state, so it must not
    /// supersede an earlier `Applied` declaration: the sequence "declare
    /// PR #1 (`Applied`) → declare a conflicting PR #2 (`Rejected`)"
    /// still has a usable URL. [`crate::work::WorkDb::list_worker_proposals_for_execution`]
    /// orders by `created_at DESC`; this read takes the newest `Applied`
    /// row, not merely `proposals.first()`.
    pub(super) async fn pr_created_from_proposal(
        &self,
        execution: &crate::work::WorkExecution,
    ) -> (Option<String>, bool) {
        let (url, row_existed) = match self.applied_pr_created_report(execution) {
            Ok(report) => report,
            Err(err) => {
                tracing::warn!(execution_id = %execution.id, ?err, "could not read PR proposal evidence");
                return (None, false);
            }
        };
        let url = match url {
            Some(url) if self.pr_created_url_matches_execution(execution, &url).await => Some(url),
            _ => None,
        };
        (url, row_existed)
    }

    /// Read durable applied evidence separately from network association checks.
    /// A rejected retry must not hide an earlier accepted report.
    pub(super) fn applied_pr_created_report(
        &self,
        execution: &crate::work::WorkExecution,
    ) -> anyhow::Result<(Option<String>, bool)> {
        let execution_id = &execution.id;
        let proposals = self
            .work_db
            .list_worker_proposals_for_execution(execution_id, ProposalKind::PrCreated)?;
        let row_existed = !proposals.is_empty();
        let Some(applied) = proposals.iter().find(|p| p.state == ProposalState::Applied) else {
            if let Some(latest) = proposals.first() {
                if latest.state == ProposalState::Rejected {
                    tracing::info!(
                        execution_id,
                        proposal_id = %latest.id,
                        state = %latest.state,
                        reason = latest.decision_reason.as_deref().unwrap_or("no reason recorded"),
                        "pr_created_proposals_seam: newest pr_created proposal was rejected at submission \
                         and no Applied row remains; no usable PR report",
                    );
                } else {
                    tracing::warn!(
                        execution_id,
                        proposal_id = %latest.id,
                        state = %latest.state,
                        "pr_created_proposals_seam: newest pr_created proposal is unexpectedly not \
                         Applied/Rejected and no Applied row remains; no usable PR report",
                    );
                }
            }
            return Ok((None, row_existed));
        };

        match serde_json::from_str::<PrCreatedProposalPayload>(&applied.payload_json) {
            Ok(payload) => Ok((Some(payload.pr_url), true)),
            Err(err) => {
                tracing::warn!(
                    execution_id,
                    proposal_id = %applied.id,
                    ?err,
                    "pr_created_proposals_seam: Applied pr_created proposal payload_json did not \
                     deserialize; no usable PR report",
                );
                Ok((None, true))
            }
        }
    }

    /// Apply the same execution-to-PR association rule used by the staged
    /// URL path before trusting a durable worker declaration. A proposal is
    /// not authority to rebind a task: it must name a primary-execution
    /// branch of this work item (this execution or a predecessor), or, for
    /// a revision, the chain root's already-bound PR.
    async fn pr_created_url_matches_execution(&self, execution: &crate::work::WorkExecution, pr_url: &str) -> bool {
        matches!(
            self.check_pr_url_deliverable(execution, pr_url, "pr_created_proposals_seam")
                .await,
            PrUrlDeliverable::Associated { .. }
        )
    }
}

#[cfg(test)]
mod already_reviewed_at_head_tests {
    use crate::test_support::{create_test_chore_manual, create_test_product};
    use crate::work::{
        CreateExecutionInput, REVIEW_GATE_OUTCOME_COMPLETED_CLEAN, REVIEW_GATE_OUTCOME_GAVE_UP, ReviewVerdictInput,
        WorkDb,
    };
    use boss_protocol::ExecutionKind;

    fn insert_verdict(db: &WorkDb, work_item_id: &str, head_sha: &str, gate_outcome: &'static str) {
        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(work_item_id.to_owned())
                    .kind(ExecutionKind::PrReview)
                    .build(),
            )
            .unwrap();
        WorkDb::insert_review_verdict_in_tx(
            &db.connect().unwrap(),
            &execution.id,
            work_item_id,
            &ReviewVerdictInput {
                head_sha: Some(head_sha.to_owned()),
                findings_count: 0,
                revision_warranted: false,
                gate_outcome,
            },
        )
        .unwrap();
    }

    fn already_reviewed_at_head(db: &WorkDb, work_item_id: &str, target_sha: &str) -> bool {
        WorkDb::already_reviewed_at_head_in_tx(&db.connect().unwrap(), work_item_id, target_sha).unwrap()
    }

    /// A legacy reviewer's completed, informative verdict — keyed by the
    /// task itself — matches when its head sha is the current target sha.
    #[test]
    fn matches_a_legacy_verdict_keyed_by_the_task() {
        let dir = tempfile::tempdir().unwrap();
        let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
        let product = create_test_product(&db);
        let task = create_test_chore_manual(&db, product.id, "already-reviewed-legacy");
        insert_verdict(&db, &task.id, "head-sha", REVIEW_GATE_OUTCOME_COMPLETED_CLEAN);

        assert!(already_reviewed_at_head(&db, &task.id, "head-sha"));
        assert!(
            !already_reviewed_at_head(&db, &task.id, "some-other-sha"),
            "a verdict for a different head must not match"
        );
    }

    /// A batch leaf's verdict is keyed by the cycle root; passing that id
    /// (as callers now do — see [`enqueue_review_batch`]) matches.
    #[test]
    fn matches_a_batch_leaf_verdict_keyed_by_the_cycle_root() {
        let dir = tempfile::tempdir().unwrap();
        let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
        let product = create_test_product(&db);
        let root = create_test_chore_manual(&db, product.id, "cycle-root");
        insert_verdict(&db, &root.id, "head-sha", REVIEW_GATE_OUTCOME_COMPLETED_CLEAN);

        assert!(already_reviewed_at_head(&db, &root.id, "head-sha"));
    }

    /// A non-informative outcome (e.g. `gave_up`) is not positive evidence
    /// of anything and must not suppress a fresh reviewer pass.
    #[test]
    fn does_not_match_a_non_informative_verdict() {
        let dir = tempfile::tempdir().unwrap();
        let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
        let product = create_test_product(&db);
        let task = create_test_chore_manual(&db, product.id, "gave-up");
        insert_verdict(&db, &task.id, "head-sha", REVIEW_GATE_OUTCOME_GAVE_UP);

        assert!(!already_reviewed_at_head(&db, &task.id, "head-sha"));
    }
}

#[cfg(test)]
mod observation_seam_tests {
    use super::fixtures::{PR, lifecycle_probe};
    use super::*;
    use crate::test_support::*;
    use boss_work_db::WorkDbTestCreators;
    use tokio::sync::{Mutex, Notify};

    struct PrefetchProbe {
        fail: bool,
        called: Notify,
    }

    #[async_trait]
    impl MergeProbe for PrefetchProbe {
        async fn probe(&self, pr_url: &str) -> Result<PrLifecycleProbe> {
            assert_eq!(pr_url, PR);
            self.called.notify_one();
            if self.fail {
                anyhow::bail!("probe unavailable");
            }
            Ok(lifecycle_probe())
        }
    }

    #[derive(Default)]
    struct RecordingWriter {
        calls: Mutex<Vec<(PendingMergeCheck, String, String)>>,
        called: Notify,
    }

    #[async_trait]
    impl PrPollStateWriter for RecordingWriter {
        async fn update_pr_poll_state(
            &self,
            db: &WorkDb,
            candidate: &PendingMergeCheck,
            probe: &PrLifecycleProbe,
            caller: &str,
        ) {
            // The asynchronous pre-fetch must run after the transition commits.
            let item = serde_json::to_value(db.get_work_item(&candidate.work_item_id).unwrap()).unwrap();
            assert_eq!(item["status"], "in_review");
            self.calls
                .lock()
                .await
                .push((candidate.clone(), caller.into(), probe.url.clone()));
            self.called.notify_one();
        }
    }

    async fn check_completion_prefetch(fail: bool) {
        let (dir, db) = open_db_arc();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, product.id.clone(), "PR pre-fetch");
        let execution = create_ready_chore_execution(&db, chore.id.clone());
        let (execution, run) = db
            .start_execution_run(
                &execution.id,
                "worker",
                "mono",
                "lease",
                "workspace",
                dir.path().to_str().unwrap(),
            )
            .unwrap();
        finish_run_worker_pane_alive(&db, &execution.id, &run.id, None);
        let writer = Arc::new(RecordingWriter::default());
        let probe = Arc::new(PrefetchProbe {
            fail,
            called: Notify::new(),
        });
        let handler = super::super::tests::integration_handler(db.clone(), PR)
            .with_max_review_cycles(0)
            .with_merge_probe(probe.clone())
            .with_pr_poll_state_writer(writer.clone());
        let outcome = handler
            .finalize_pr_transition(&execution.id, PR.into(), WorkerPrCompletionTarget::InReview, "stop")
            .await;
        assert_eq!(outcome, StopOutcome::PrDetected { pr_url: PR.into() });
        tokio::time::timeout(Duration::from_secs(5), probe.called.notified())
            .await
            .unwrap();
        if fail {
            // This current-thread test resumes after the probe's immediate error
            // return and its caller's error arm have completed in the same poll.
            assert!(writer.calls.lock().await.is_empty());
        } else {
            tokio::time::timeout(Duration::from_secs(5), writer.called.notified())
                .await
                .unwrap();
            let calls = writer.calls.lock().await;
            assert_eq!(calls.len(), 1);
            let (candidate, caller, url) = &calls[0];
            assert_eq!(candidate.work_item_id, chore.id);
            assert_eq!(candidate.product_id, product.id);
            assert_eq!(candidate.pr_url, PR);
            assert_eq!(caller, "completion");
            assert_eq!(url, PR);
        }
    }

    #[derive(Default)]
    struct RecordingBatchEnqueuer {
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl ReviewBatchEnqueuer for RecordingBatchEnqueuer {
        async fn enqueue(
            &self,
            db: &WorkDb,
            work_item_id: &str,
            repo_remote_url: &str,
            pr_url: &str,
            review_pool_size: usize,
        ) -> anyhow::Result<crate::work::ReviewBatchDispatch> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let input = review_batch_input_from_metadata(
                db,
                work_item_id,
                pr_url,
                serde_json::json!({
                    "baseRefOid": "base-sha",
                    "headRefOid": "head-sha",
                    "files": [{"path": "src/lib.rs"}],
                    "additions": 12,
                    "deletions": 3
                }),
            )?;
            db.create_pre_merge_review_batch_for_pool(input, repo_remote_url, review_pool_size)
        }
    }

    /// Exercise the parked and unparked fixture.
    async fn check_parked_completion(park: bool) {
        let (dir, db) = open_db_arc();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, product.id.clone(), "parked completion");
        let execution = create_ready_chore_execution(&db, chore.id.clone());
        let (execution, run) = db
            .start_execution_run(
                &execution.id,
                "worker",
                "mono",
                "lease",
                "workspace",
                dir.path().to_str().unwrap(),
            )
            .unwrap();
        finish_run_worker_pane_alive(&db, &execution.id, &run.id, None);
        if park {
            db.park_work_item_as_actor(&chore.id, true, Some("not now"), "human")
                .unwrap();
        }
        let flags = Arc::new(crate::feature_flags::FeatureFlagsStore::new(
            dir.path().join("feature-flags.toml"),
        ));
        flags.load().unwrap();
        flags.set("pr_inference_recovery_only", false).unwrap();
        let enqueuer = Arc::new(RecordingBatchEnqueuer::default());
        let handler = super::super::tests::integration_handler(db.clone(), PR)
            .with_feature_flags(flags)
            .with_review_batch_enqueuer(enqueuer.clone());
        let outcome = handler
            .finalize_pr_transition(&execution.id, PR.into(), WorkerPrCompletionTarget::InReview, "stop")
            .await;
        let has_reviewer = db
            .list_executions(Some(&chore.id))
            .unwrap()
            .iter()
            .any(|execution| execution.kind == ExecutionKind::PrReview);
        let batches = db.review_batches_for_cycle_root(&chore.id).unwrap();
        assert_eq!(
            enqueuer.calls.load(std::sync::atomic::Ordering::Relaxed),
            usize::from(!park),
            "only an unparked row may call the batch enqueuer"
        );
        if park {
            assert_eq!(outcome, StopOutcome::PrDetected { pr_url: PR.into() });
            assert!(!has_reviewer, "a parked row must not get a pr_review execution");
            assert!(batches.is_empty(), "a parked row must not get a review batch");
            let status = match db.get_work_item(&chore.id).unwrap() {
                WorkItem::Task(t) | WorkItem::Chore(t) => t.status,
                other => panic!("expected a task/chore, got {other:?}"),
            };
            assert_eq!(status, boss_protocol::TaskStatus::InReview);
        } else {
            assert_eq!(outcome, StopOutcome::ReviewerEnqueued { pr_url: PR.into() });
            assert_eq!(batches.len(), 1, "control: admission creates a review batch");
        }
    }

    #[tokio::test]
    async fn parked_row_completion_schedules_no_review_batch() {
        check_parked_completion(false).await;
        check_parked_completion(true).await;
    }

    #[tokio::test]
    async fn eligible_completion_with_open_deferred_scope_question_files_marker_without_enqueueing() {
        let (dir, db) = open_db_arc();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, product.id.clone(), "open question completion");
        let execution = create_ready_chore_execution(&db, chore.id.clone());
        let (execution, run) = db
            .start_execution_run(
                &execution.id,
                "worker",
                "mono",
                "lease",
                "workspace",
                dir.path().to_str().unwrap(),
            )
            .unwrap();
        finish_run_worker_pane_alive(&db, &execution.id, &run.id, None);
        open_major_deferred_question(&db, &execution.id, &chore.id);
        let flags = Arc::new(crate::feature_flags::FeatureFlagsStore::new(
            dir.path().join("feature-flags.toml"),
        ));
        flags.load().unwrap();
        flags.set("pr_inference_recovery_only", false).unwrap();
        let enqueuer = Arc::new(RecordingBatchEnqueuer::default());
        let handler = super::super::tests::integration_handler(db.clone(), PR)
            .with_feature_flags(flags)
            .with_review_batch_enqueuer(enqueuer.clone());
        let outcome = handler
            .finalize_pr_transition(&execution.id, PR.into(), WorkerPrCompletionTarget::InReview, "stop")
            .await;
        assert_eq!(outcome, StopOutcome::PrDetected { pr_url: PR.into() });
        assert_eq!(
            enqueuer.calls.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "an open deferred-scope question must not enqueue a reviewer"
        );
        let markers = admission_deferred_markers(&db, &chore.id);
        assert_eq!(markers.len(), 1);
        assert_eq!(
            markers[0].title,
            "Review held until you answer the deferred-scope question"
        );
    }

    #[tokio::test]
    async fn ineligible_revision_with_open_deferred_scope_question_does_not_file_a_marker() {
        let workspace = tempfile::tempdir().unwrap();
        let (_dir, db, _product_id, revision_id, execution_id) =
            crate::tests::revision_fixture(workspace.path(), PR, "head-before");
        open_major_deferred_question(&db, &execution_id, &revision_id);
        let flags = Arc::new(crate::feature_flags::FeatureFlagsStore::new(
            workspace.path().join("feature-flags.toml"),
        ));
        flags.load().unwrap();
        flags.set("pr_inference_recovery_only", false).unwrap();
        let enqueuer = Arc::new(RecordingBatchEnqueuer::default());
        let handler = super::super::tests::integration_handler(db.clone(), PR)
            .with_feature_flags(flags)
            .with_review_batch_enqueuer(enqueuer.clone());
        let outcome = handler
            .finalize_pr_transition(&execution_id, PR.into(), WorkerPrCompletionTarget::InReview, "stop")
            .await;
        assert_eq!(outcome, StopOutcome::PrDetected { pr_url: PR.into() });
        assert_eq!(
            enqueuer.calls.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "revision-triggered reviews are off, so this run is ineligible"
        );
        assert!(
            admission_deferred_markers(&db, &revision_id).is_empty(),
            "an ineligible revision must not persist a review obligation"
        );
        let parent_id = match db.get_work_item(&revision_id).unwrap() {
            WorkItem::Task(task) | WorkItem::Chore(task) => task.parent_task_id.expect("revision has a parent"),
            other => panic!("expected revision task, got {other:?}"),
        };
        assert!(
            admission_deferred_markers(&db, &parent_id).is_empty(),
            "an ineligible revision must not persist a review obligation on the origin"
        );
    }

    #[tokio::test]
    async fn completion_prefetch_calls_writer_after_in_review_transition() {
        check_completion_prefetch(false).await;
    }

    #[tokio::test]
    async fn completion_prefetch_does_not_write_after_probe_failure() {
        check_completion_prefetch(true).await;
    }

    #[tokio::test]
    async fn design_completion_defers_while_stored_plan_unapproved_with_run_done_seam_off() {
        let (dir, db) = open_db_arc();
        let product = create_test_product(&db);
        let project = db
            .create_project(boss_protocol::CreateProjectInput {
                product_id: product.id.clone(),
                name: "Editorial gate".into(),
                description: None,
                goal: None,
                autostart: true,
                no_design_task: false,
                design_reasoning_effort_xhigh: false,
            })
            .unwrap();
        let design = db
            .list_tasks(&product.id, Some(&project.id), None, false)
            .unwrap()
            .into_iter()
            .find(|t| t.kind == boss_protocol::TaskKind::Design)
            .unwrap();
        let execution = db
            .create_execution(
                crate::work::CreateExecutionInput::builder()
                    .work_item_id(design.id.clone())
                    .kind(ExecutionKind::ProjectDesign)
                    .status(boss_protocol::ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        let (execution, run) = db
            .start_execution_run(
                &execution.id,
                "worker",
                "mono",
                "lease",
                "workspace",
                dir.path().to_str().unwrap(),
            )
            .unwrap();
        finish_run_worker_pane_alive(&db, &execution.id, &run.id, None);
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_url = ?2, pr_head_sha = 'head-1' WHERE id = ?1",
                rusqlite::params![design.id, PR],
            )
            .unwrap();

        let plan = boss_protocol::ProjectPlan {
            entries: vec![boss_protocol::ProjectPlanEntry {
                handle: Some("unit".into()),
                title: "Implement feature".into(),
                kind: boss_protocol::TaskKind::ProjectTask,
                deliverables: vec!["Ship feature".into()],
                likely_changed_files: vec!["src/lib.rs".into()],
                estimated_changed_files: 1,
                estimated_changed_lines: 80,
                generated_deletions: None,
                effort: boss_protocol::EffortLevel::Small,
                reasoning: "Single capability.".into(),
                description: "Implement it.".into(),
                ordinal: Some(1),
                deferred: false,
            }],
            edges: vec![],
            merge_order_hints: vec![],
            confidence: boss_protocol::Confidence::High,
            notes: "Clean.".into(),
        };
        let payload = boss_protocol::ProjectPlanProposalPayload {
            design_task_id: design.id.clone(),
            submitted_execution_id: execution.id.clone(),
            pr_url: Some(PR.into()),
            pr_head_sha: Some("head-1".into()),
            plan,
        };
        db.submit_worker_proposal_with_apply_flags(
            crate::work::SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &design.id,
                kind: boss_protocol::ProposalKind::ProjectPlan,
                payload_json: &serde_json::to_string(&payload).unwrap(),
                idempotency_key: "plan-gate-1",
            },
            crate::work::ProposalApplyFlags::default().with_background_coordinator(true),
        )
        .unwrap()
        .unwrap();

        // Explicit rollback keeps the historical declaration-free completion path.
        let flags = Arc::new(crate::feature_flags::FeatureFlagsStore::new(
            dir.path().join("feature-flags.toml"),
        ));
        flags.load().unwrap();
        flags.set("background_coordinator", true).unwrap();
        flags.set("worker_terminal_protocol", false).unwrap();
        flags.set("run_done_proposals_seam", false).unwrap();

        let handler = super::super::tests::integration_handler(db.clone(), PR).with_feature_flags(flags);

        // Both InReview (Stop/recheck) and Done (merged-PR) transitions defer
        // while the stored plan is pending editorial review, keeping the worker live.
        let stop_outcome = handler
            .finalize_pr_transition(&execution.id, PR.into(), WorkerPrCompletionTarget::InReview, "stop")
            .await;
        assert_eq!(stop_outcome, StopOutcome::AwaitingInput);
        let merged_outcome = handler
            .finalize_pr_transition(
                &execution.id,
                PR.into(),
                WorkerPrCompletionTarget::Done,
                "stop_satisfied_merged",
            )
            .await;
        assert_eq!(merged_outcome, StopOutcome::AwaitingInput);
        assert_eq!(
            db.get_execution(&execution.id).unwrap().status,
            boss_protocol::ExecutionStatus::Running,
            "worker execution must remain live while editorial review is pending"
        );

        // Approve editorial review -> completion now proceeds.
        let event = db.get_active_gatekeeper_event_for_item(&design.id).unwrap().unwrap();
        db.mark_gatekeeper_event_evaluating(&event.id, Some("bg-tok")).unwrap();
        let binding = boss_work_db::gatekeeper_guard::GatekeeperBinding {
            event_id: event.id,
            spawn_token: "bg-tok".into(),
        };
        db.resolve_structured_gatekeeper_event(
            &binding,
            &boss_protocol::GatekeeperOutcome {
                situation: "Plan ready.".into(),
                decision: "Approve.".into(),
                reason: "All criteria met.".into(),
                actions: vec!["Approved.".into()],
            },
            boss_protocol::GatekeeperResolution::ProjectPlanReview {
                verdict: boss_protocol::ProjectPlanReviewVerdict::Approve,
                findings: vec![],
                question: None,
            },
        )
        .unwrap();

        let after_approval = handler
            .finalize_pr_transition(&execution.id, PR.into(), WorkerPrCompletionTarget::InReview, "stop")
            .await;
        assert!(
            matches!(
                after_approval,
                StopOutcome::PrDetected { .. } | StopOutcome::ReviewerEnqueued { .. }
            ),
            "expected completion after editorial approval, got {after_approval:?}"
        );
        assert_eq!(
            db.get_execution(&execution.id).unwrap().completion_source.as_deref(),
            Some(boss_protocol::execution_completion_source::STOP_PR_DETECT)
        );
    }

    #[tokio::test]
    async fn finalize_pr_transition_records_distinct_completion_sources() {
        use crate::pr_url_capture::StagedPrUrlOrigin;
        use boss_protocol::execution_completion_source as cs;

        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("state.db")).unwrap());
        let product = db
            .create_product(
                crate::work::CreateProductInput::builder()
                    .name("CompletionSourceProduct")
                    .repo_remote_url("git@github.com:spinyfin/mono.git")
                    .build(),
            )
            .unwrap();

        let cases: &[(&str, Option<StagedPrUrlOrigin>, &str)] = &[
            (crate::PR_CREATED_PROPOSAL_STOP_SOURCE, None, cs::PROPOSAL),
            (crate::PR_CREATED_PROPOSAL_RECHECK_SOURCE, None, cs::PROPOSAL),
            ("stop_staged", Some(StagedPrUrlOrigin::Artifact), cs::PR_ARTIFACT),
            ("stop_staged", Some(StagedPrUrlOrigin::DriverProse), cs::DONE_PROSE),
            ("stop_staged", Some(StagedPrUrlOrigin::Hook), cs::STOP_STAGED),
            ("pr_recheck_staged", Some(StagedPrUrlOrigin::Artifact), cs::PR_ARTIFACT),
            (
                "pr_recheck_staged",
                Some(StagedPrUrlOrigin::DriverProse),
                cs::DONE_PROSE,
            ),
            (
                "pr_recheck_staged",
                Some(StagedPrUrlOrigin::Hook),
                cs::PR_RECHECK_STAGED,
            ),
            ("stop_driver_fallback", None, cs::DONE_PROSE),
            ("stop_sha_delta", None, cs::STOP_SHA_DELTA),
            ("stop", None, cs::STOP_PR_DETECT),
            ("pr_recheck", None, cs::PR_RECHECK_DETECT),
            ("run_undeclared_pr", None, cs::RUN_UNDECLARED_PR),
        ];

        for (index, &(source, origin, expected)) in cases.iter().enumerate() {
            let chore = db
                .create_chore(
                    crate::work::CreateChoreInput::builder()
                        .product_id(product.id.clone())
                        .name(format!("Case {index} ({source})"))
                        .autostart(false)
                        .build(),
                )
                .unwrap();
            let execution = db
                .create_execution(
                    boss_protocol::CreateExecutionInput::builder()
                        .work_item_id(chore.id.clone())
                        .kind(ExecutionKind::ChoreImplementation)
                        .status(ExecutionStatus::Ready)
                        .build(),
                )
                .unwrap();
            db.start_execution_run(
                &execution.id,
                "worker-1",
                "repo-1",
                &format!("lease-{index}"),
                &format!("ws-{index}"),
                "/tmp/ws",
            )
            .unwrap();

            let pr_url = format!("https://github.com/spinyfin/mono/pull/{}", 500 + index);
            let handler = super::super::tests::integration_handler(Arc::clone(&db), &pr_url);
            if let Some(origin) = origin {
                handler
                    .staged_pr_urls
                    .record_command_observation_with_origin(&execution.id, &pr_url, true, origin);
            }
            let outcome = handler
                .finalize_pr_transition(&execution.id, pr_url, WorkerPrCompletionTarget::InReview, source)
                .await;
            assert!(
                matches!(
                    outcome,
                    StopOutcome::PrDetected { .. } | StopOutcome::ReviewerEnqueued { .. }
                ),
                "case {source}/{origin:?} failed: {outcome:?}"
            );
            let stored = db.get_execution(&execution.id).unwrap();
            assert_eq!(stored.status, ExecutionStatus::Completed);
            assert_eq!(
                stored.completion_source.as_deref(),
                Some(expected),
                "unexpected completion_source for {source}/{origin:?}"
            );
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod fixtures {
    use super::*;
    use boss_observation_contracts::PrReviewState;

    pub const PR: &str = "https://github.com/spinyfin/mono/pull/42";

    pub fn lifecycle_probe() -> PrLifecycleProbe {
        PrLifecycleProbe::builder()
            .url(PR)
            .state(PrLifecycleState::Open(boss_observation_contracts::OpenPrStatus::clean()))
            .labels(Vec::new())
            .review(PrReviewState::Required)
            .build()
    }
}
