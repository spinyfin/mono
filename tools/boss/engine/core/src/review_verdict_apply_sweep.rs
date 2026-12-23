//! Periodic reconciler for staged `review_verdict` proposals.
//!
//! Submission leaves a verdict `proposed` so GitHub probes and remediation
//! task creation do not block the worker socket. This sweep (and the
//! post-submit kick in `app::proposals`) applies those proposals: one
//! verdict/cycle update per batch, a revision while the origin PR is open,
//! or a follow-up against `main` if it has merged.

use std::sync::Arc;
use std::time::Duration;

use crate::coordinator::ExecutionCoordinator;
use crate::dispatch_events::DispatchEventSink;
use crate::work::{
    GhPrStateChecker, MergeParentComparison, PrStateChecker, PreMergeTargetFreshness, ReviewVerdictApplyStats,
    ReviewVerdictObservation, WorkDb,
};
use anyhow::Result;
use boss_feature_flags::FeatureFlagsStore;
use boss_pr_review::AlwaysOnCategoryBar;
use boss_protocol::{ProposalState, WorkerProposal};

/// Posts one comment on a PR: `(pr_url, body)`.
type CommentPoster = dyn Fn(&str, &str) -> Result<()> + Send + Sync;

/// Loads the remediation diff `(pr_url, approved_head_sha, target_sha)` for
/// finding-level merge-intent scoping.
type RemediationDiffObserver = dyn Fn(
        &str,
        &str,
        &str,
    ) -> std::result::Result<
        boss_engine_merge_intent_review::RemediationDiff,
        boss_engine_merge_intent_review::SourceError,
    > + Send
    + Sync;

/// What the apply path needs from the feature flags, resolved above storage so the work database
/// stays free of flag state.
///
/// Pre-merge automatic reviews use the raised always-on category bar (medium or above), or the
/// high bar in families treated by `review_fix_severity_bar`. The post-merge follow-up bar is a
/// separate experiment. Only a pre-merge bar posts a PR comment for findings below it.
#[derive(Clone)]
pub struct ReviewVerdictExperiments {
    feature_flags: Option<Arc<FeatureFlagsStore>>,
    comment_poster: Option<Arc<CommentPoster>>,
    max_review_cycles: usize,
    remediation_diff_observer: Option<Arc<RemediationDiffObserver>>,
}

impl Default for ReviewVerdictExperiments {
    fn default() -> Self {
        Self {
            feature_flags: None,
            remediation_diff_observer: None,
            comment_poster: None,
            max_review_cycles: boss_engine_storage_values::pool_policy::DEFAULT_MAX_REVIEW_CYCLES,
        }
    }
}

impl ReviewVerdictExperiments {
    /// Resolve experiment arms from `feature_flags`, posting the below-bar comment through `gh`.
    pub fn new(feature_flags: Arc<FeatureFlagsStore>) -> Self {
        Self {
            feature_flags: Some(feature_flags),
            comment_poster: None,
            max_review_cycles: boss_engine_storage_values::pool_policy::DEFAULT_MAX_REVIEW_CYCLES,
            remediation_diff_observer: None,
        }
    }

    /// Override the review-cycle cap used to bound post-cap findings holds.
    #[must_use]
    pub fn with_max_review_cycles(mut self, max_review_cycles: usize) -> Self {
        self.max_review_cycles = max_review_cycles;
        self
    }

    /// Post the below-bar comment through `poster` instead of `gh`.
    #[must_use]
    pub fn with_comment_poster(mut self, poster: Arc<CommentPoster>) -> Self {
        self.comment_poster = Some(poster);
        self
    }

    /// Observe the remediation diff through `observer` instead of live GitHub compare calls.
    #[must_use]
    pub fn with_remediation_diff_observer(mut self, observer: Arc<RemediationDiffObserver>) -> Self {
        self.remediation_diff_observer = Some(observer);
        self
    }

    fn severity_gate_bar(&self, db: &WorkDb, cycle_root_id: &str, pre_merge: bool) -> AlwaysOnCategoryBar {
        if pre_merge {
            return crate::completion::automatic_pre_merge_revision_bar(
                db,
                self.feature_flags.as_deref(),
                cycle_root_id,
            );
        }
        self.feature_flags.as_ref().map_or(AlwaysOnCategoryBar::Any, |flags| {
            let key = boss_feature_flags::POST_MERGE_FOLLOWUP_BAR_EXPERIMENT;
            if crate::completion::family_is_treated(db, flags, cycle_root_id, key) {
                AlwaysOnCategoryBar::HighOrAbove
            } else {
                AlwaysOnCategoryBar::Any
            }
        })
    }

    fn keep_minor_review_fix(&self) -> bool {
        self.feature_flags
            .as_ref()
            .is_some_and(|flags| flags.is_enabled(boss_feature_flags::MERGE_INTENT_KEEP_MINOR_REVIEW_FIX_FLAG))
    }

    fn post_merge_pr_metadata_followup_completion(&self) -> bool {
        self.feature_flags
            .as_ref()
            .is_none_or(|flags| flags.is_enabled(boss_feature_flags::POST_MERGE_PR_METADATA_FOLLOWUP_COMPLETION_FLAG))
    }

    fn remediation_diff_review_enabled(&self) -> bool {
        self.feature_flags
            .as_ref()
            .is_none_or(|flags| flags.is_enabled(boss_feature_flags::MERGE_INTENT_REMEDIATION_DIFF_REVIEW_FLAG))
    }

    fn observe_remediation_diff(
        &self,
        pr_url: &str,
        approved_head: &str,
        target_sha: &str,
    ) -> std::result::Result<
        boss_engine_merge_intent_review::RemediationDiff,
        boss_engine_merge_intent_review::SourceError,
    > {
        if let Some(observer) = &self.remediation_diff_observer {
            return observer(pr_url, approved_head, target_sha);
        }
        std::thread::scope(|s| {
            s.spawn(|| {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|err| {
                        boss_engine_merge_intent_review::SourceError::Fetch(format!(
                            "could not build tokio runtime for remediation diff: {err}"
                        ))
                    })?;
                rt.block_on(boss_engine_merge_intent_review::load_remediation_diff(
                    pr_url,
                    approved_head,
                    target_sha,
                ))
            })
            .join()
            .unwrap_or_else(|_| {
                Err(boss_engine_merge_intent_review::SourceError::Fetch(
                    "remediation diff worker thread panicked".to_owned(),
                ))
            })
        })
    }

    /// Best-effort: the verdict is already committed, and the comment only carries findings that
    /// were never going to block the PR.
    fn post_below_bar_comment(&self, proposal_id: &str, comment: &crate::work::ReviewVerdictBelowBarComment) {
        let result = match &self.comment_poster {
            Some(poster) => poster(&comment.pr_url, &comment.body),
            None => boss_github::gh_runner::post_pr_comment_blocking(&comment.pr_url, &comment.body),
        };
        if let Err(error) = result {
            tracing::warn!(
                proposal_id,
                pr_url = %comment.pr_url,
                ?error,
                "review-verdict apply: failed to post the below-bar findings comment",
            );
        }
    }
}

/// Observe the comparison above storage, before applying its owned result, under `experiments`.
pub fn apply_review_verdict_proposal_with(
    db: &WorkDb,
    proposal_id: &str,
    pr_checker: &dyn PrStateChecker,
    observe: &dyn Fn(&MergeParentComparison) -> Vec<String>,
    experiments: &ReviewVerdictExperiments,
) -> anyhow::Result<crate::work::ReviewVerdictApplication> {
    let Some(proposal) = db.worker_proposal(proposal_id)? else {
        return Ok(crate::work::ReviewVerdictApplication::default());
    };
    if proposal.kind != boss_protocol::ProposalKind::ReviewVerdict
        || proposal.state != boss_protocol::ProposalState::Proposed
    {
        return Ok(crate::work::ReviewVerdictApplication::default());
    }
    // The readiness check nudges quorum and files attention for stranded batches once.
    // Leave unready proposals for a later sweep without nudging them a second time.
    if !db.review_verdict_batch_applying(proposal_id)? {
        return Ok(crate::work::ReviewVerdictApplication::default());
    }
    let inputs = db.review_verdict_comparison(proposal_id)?;
    let head_observation_generation = db.pr_head_observation_generation(&inputs.cycle_root_id)?;
    // Freshness is decided once here and carried to storage, so `gh pr view` runs once per apply.
    let freshness = if inputs.pre_merge {
        Some(db.review_verdict_target_freshness(proposal_id, pr_checker)?)
    } else {
        None
    };
    let should_observe = match &freshness {
        Some(PreMergeTargetFreshness::Unknown) => false,
        Some(PreMergeTargetFreshness::SupersededBy(_)) => inputs.has_materialization,
        Some(PreMergeTargetFreshness::Current) | None => true,
    };
    let deletions = if should_observe {
        Some(inputs.comparison.as_ref().map(observe).unwrap_or_default())
    } else {
        None
    };
    let severity_gate_bar = experiments.severity_gate_bar(db, &inputs.cycle_root_id, inputs.pre_merge);
    let remediation_diff = if matches!(freshness, Some(PreMergeTargetFreshness::Current))
        && inputs.pre_merge
        && experiments.remediation_diff_review_enabled()
    {
        match db.review_verdict_active_remediation_scope(proposal_id)? {
            Some(scope) => {
                match experiments.observe_remediation_diff(&inputs.pr_url, &scope.approved_head_sha, &scope.target_sha)
                {
                    Ok(diff) => Some((scope.approved_head_sha, diff)),
                    Err(
                        boss_engine_merge_intent_review::SourceError::Fetch(detail)
                        | boss_engine_merge_intent_review::SourceError::MainSnapshotUnavailable(detail),
                    ) => {
                        tracing::warn!(
                            proposal_id,
                            pr_url = %inputs.pr_url,
                            approved_head = %scope.approved_head_sha,
                            target_sha = %scope.target_sha,
                            %detail,
                            "review-verdict apply: could not load remediation diff for active merge request; leaving proposal proposed for retry",
                        );
                        return Ok(crate::work::ReviewVerdictApplication::default());
                    }
                    Err(
                        boss_engine_merge_intent_review::SourceError::Incomplete(detail)
                        | boss_engine_merge_intent_review::SourceError::MainSnapshotInvalid(detail),
                    ) => {
                        tracing::warn!(
                            proposal_id,
                            pr_url = %inputs.pr_url,
                            approved_head = %scope.approved_head_sha,
                            target_sha = %scope.target_sha,
                            %detail,
                            "review-verdict apply: remediation diff compare was incomplete; failing closed to full verdict evaluation",
                        );
                        None
                    }
                }
            }
            None => None,
        }
    } else {
        None
    };
    let contains_fn = remediation_diff
        .as_ref()
        .map(|(_, diff)| move |file: &str, location: Option<&str>| diff.contains_finding(file, location));
    let policy = crate::work::ReviewVerdictApplyPolicy {
        hold_merge_intent_for_review_fix: experiments.keep_minor_review_fix(),
        remediation_finding_filter: remediation_diff.as_ref().zip(contains_fn.as_ref()).map(
            |((approved_head_sha, _), contains)| crate::work::ActiveRemediationFindingFilter {
                approved_head_sha: approved_head_sha.clone(),
                contains_finding: contains,
            },
        ),
    };
    let applied = db.apply_observed_review_verdict_proposal_reporting_with_policy_and_max_cycles(
        proposal_id,
        pr_checker,
        ReviewVerdictObservation {
            inputs,
            head_observation_generation,
            freshness,
            deletions,
            severity_gate_bar,
            post_merge_pr_metadata_followup_completion: experiments.post_merge_pr_metadata_followup_completion(),
        },
        policy,
        experiments.max_review_cycles,
    )?;
    if let Some(comment) = &applied.below_bar_comment {
        experiments.post_below_bar_comment(proposal_id, comment);
    }
    Ok(applied)
}

/// Publish committed review state before waking the PR's merge continuation.
pub async fn notify_review_readiness_changed(
    publisher: &dyn boss_execution_contracts::ExecutionPublisher,
    candidate: &crate::work::PendingMergeCheck,
) {
    publisher
        .publish_work_item_changed(
            &candidate.product_id,
            &candidate.work_item_id,
            "pr_review_verdict_applied",
        )
        .await;
    publisher.request_pr_reconcile(&candidate.pr_url).await;
}

pub fn observe_merge_parent_deletions(input: &MergeParentComparison) -> Vec<String> {
    crate::merge_parent_deletion::compute_merged_parent_deletions_blocking(
        &input.repo_slug,
        &input.head_before,
        &input.base_sha,
        &input.head_after,
    )
}

/// Apply every still-`proposed` `review_verdict`. Safe to call
/// redundantly: a proposal already applied is skipped, and the
/// `pr_review:` created_via key plus the batch/proposal unique indexes
/// make rematerialisation a no-op.
pub(crate) fn apply_pending_review_verdicts_with(
    db: &WorkDb,
    pr_checker: &dyn PrStateChecker,
    observe: &dyn Fn(&MergeParentComparison) -> Vec<String>,
    experiments: &ReviewVerdictExperiments,
) -> Result<ReviewVerdictApplyStats> {
    let pending = db.list_proposed_review_verdicts()?;
    let mut stats = ReviewVerdictApplyStats::default();
    for proposal in pending {
        match apply_review_verdict_proposal_with(db, &proposal.id, pr_checker, observe, experiments) {
            Ok(created) => {
                stats.attentions.extend(created.attentions);
                stats.changed_prs.extend(created.changed_pr);
                // A successful apply can also return no remediation
                // for a proposal it deliberately left `proposed` for
                // retry (e.g. the batch hasn't reached `applying` yet)
                // and for a proposal that landed `superseded` in the
                // materialise-to-commit window. Re-check the row's own
                // state rather than trusting the call's `Ok`/`Err`
                // split, so `applied` means `ProposalState::Applied`.
                match db.worker_proposal(&proposal.id) {
                    Ok(Some(WorkerProposal {
                        state: ProposalState::Applied,
                        ..
                    })) => {
                        stats.applied += 1;
                        if created.remediation_id.is_some() {
                            stats.created_work += 1;
                        }
                    }
                    Ok(Some(WorkerProposal {
                        state: ProposalState::Superseded,
                        ..
                    })) => {
                        stats.superseded += 1;
                    }
                    _ => {}
                }
            }
            Err(error) => {
                stats.failed += 1;
                tracing::warn!(
                    proposal_id = %proposal.id,
                    ?error,
                    "review-verdict apply failed; leaving the proposal proposed for retry",
                );
            }
        }
    }
    Ok(stats)
}

/// Cadence for the crash-recovery pass. Fresh submissions are applied
/// immediately from the proposal handler; this interval only covers
/// engine restarts and a failed first attempt.
pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(10);

impl crate::sweep_loop::SweepOutcome for ReviewVerdictApplyStats {
    fn has_activity(&self) -> bool {
        self.applied > 0 || self.failed > 0 || self.superseded > 0
    }

    fn log(&self) {
        tracing::info!(
            applied = self.applied,
            failed = self.failed,
            created_work = self.created_work,
            superseded = self.superseded,
            "review-verdict apply sweep: applied staged review_verdict proposals",
        );
    }
}

/// Spawn a tokio task that runs [`run_one_pass`] forever at `interval`.
pub fn spawn_loop(
    work_db: Arc<WorkDb>,
    coordinator: Arc<ExecutionCoordinator>,
    dispatch_events: Arc<dyn DispatchEventSink>,
    interval: Duration,
    experiments: ReviewVerdictExperiments,
    publisher: Arc<dyn boss_execution_contracts::ExecutionPublisher>,
) -> tokio::task::JoinHandle<()> {
    crate::sweep_loop::spawn_work_sweep_loop(
        work_db,
        coordinator,
        dispatch_events,
        interval,
        move |work_db, coordinator, _dispatch_events| {
            Box::pin(run_one_pass(
                work_db,
                coordinator,
                experiments.clone(),
                publisher.clone(),
            ))
        },
    )
}

/// Apply every still-proposed `review_verdict`. Kicks the scheduler when
/// a revision or follow-up was created so it does not wait for the next
/// heartbeat.
pub async fn run_one_pass(
    work_db: &WorkDb,
    coordinator: Arc<ExecutionCoordinator>,
    experiments: ReviewVerdictExperiments,
    publisher: Arc<dyn boss_execution_contracts::ExecutionPublisher>,
) -> ReviewVerdictApplyStats {
    let work_db_clone = work_db.clone();
    let stats = match tokio::task::spawn_blocking(move || {
        apply_pending_review_verdicts_with(
            &work_db_clone,
            &GhPrStateChecker,
            &observe_merge_parent_deletions,
            &experiments,
        )
    })
    .await
    {
        Ok(Ok(stats)) => stats,
        Ok(Err(error)) => {
            tracing::warn!(
                ?error,
                "review-verdict apply sweep: apply query failed; skipping this pass"
            );
            ReviewVerdictApplyStats::default()
        }
        Err(error) => {
            tracing::warn!(
                ?error,
                "review-verdict apply sweep: apply task joined with error; skipping this pass"
            );
            ReviewVerdictApplyStats::default()
        }
    };
    publisher.publish_attention_batch(&stats.attentions).await;
    for candidate in &stats.changed_prs {
        notify_review_readiness_changed(publisher.as_ref(), candidate).await;
    }
    if stats.created_work > 0 {
        coordinator.kick();
    }
    stats
}

#[cfg(test)]
mod observation_tests {
    use super::*;
    use crate::test_support::{create_active_chore, create_product, open_db};
    use crate::work::{
        ConflictResolutionInsertInput, FakePrStateChecker, PrOpenState, ReviewBatchCreateInput,
        ReviewBatchMemberCreateInput, SubmitWorkerProposalInput,
    };
    use boss_protocol::{
        CreateExecutionInput, ExecutionKind, ExecutionStatus, ProposalKind, ReviewBatchMemberRole,
        ReviewBatchMemberStatus, ReviewBatchPhase, ReviewClassification, ReviewLanguageBucket, ReviewProfile,
    };

    /// A conflict-resolution PR with a staged clean verdict whose batch is `supervising` and not yet advanced.
    fn stage_conflict_resolution_verdict(db: &WorkDb) -> (String, WorkerProposal) {
        let product = create_product(db);
        let root = create_active_chore(db, &product, "merge resolution review");
        let pr_url = "https://github.com/acme/widget/pull/9";
        db.connect().unwrap().execute(
            "UPDATE tasks SET pr_url = ?2, status = 'in_review', repo_remote_url = 'https://github.com/acme/widget' WHERE id = ?1",
            rusqlite::params![root, pr_url],
        ).unwrap();
        let conflict = db
            .insert_conflict_resolution(ConflictResolutionInsertInput {
                product_id: product,
                work_item_id: root.clone(),
                pr_url: pr_url.to_owned(),
                pr_number: 9,
                head_branch: "feature".to_owned(),
                base_branch: "main".to_owned(),
                base_sha_at_trigger: Some("base".to_owned()),
                head_sha_before: Some("before".to_owned()),
            })
            .unwrap()
            .unwrap();
        db.mark_conflict_resolution_succeeded(&conflict.id, Some("head"))
            .unwrap();
        let supervisor = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(root.clone())
                    .kind(ExecutionKind::PrReview)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        let classification = ReviewClassification::builder()
            .changed_files(vec!["src/lib.rs".to_owned()])
            .complexity_flags(vec![])
            .has_production_code(true)
            .metadata_missing(vec![])
            .production_languages(vec![ReviewLanguageBucket::Rust])
            .profile(ReviewProfile::Light)
            .subsystem_buckets(vec!["engine".to_owned()])
            .additions(1)
            .deletions(1)
            .build();
        let (batch, _) = db
            .create_review_batch(
                ReviewBatchCreateInput::builder()
                    .cycle_root_id(root.clone())
                    .base_sha("base")
                    .classification(classification)
                    .phase(ReviewBatchPhase::PreMerge)
                    .pr_number(9)
                    .pr_url(pr_url)
                    .target_sha("head")
                    .build(),
                &[ReviewBatchMemberCreateInput::builder()
                    .attempt(1)
                    .provider_effort("medium")
                    .requested_driver("claude")
                    .resolved_model("test-model")
                    .role(ReviewBatchMemberRole::Supervisor)
                    .status(ReviewBatchMemberStatus::Pending)
                    .execution_id(supervisor.id.clone())
                    .build()],
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE pr_review_batches SET status = 'supervising' WHERE id = ?1",
                [&batch.id],
            )
            .unwrap();
        let payload = serde_json::json!({"batch_id": batch.id, "verdict": {
            "batch_id": batch.id, "pr_url": pr_url, "target_sha": "head", "phase": "pre_merge",
            "summary": "Clean review", "revision_warranted": false, "findings": [], "contradictions": []
        }})
        .to_string();
        let proposal = db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &supervisor.id,
                work_item_id: &root,
                kind: ProposalKind::ReviewVerdict,
                payload_json: &payload,
                idempotency_key: "verdict",
            })
            .unwrap()
            .unwrap()
            .proposal;
        (root, proposal)
    }

    #[tokio::test]
    async fn committed_repair_review_publishes_the_card_and_requests_its_pr_immediately() {
        let (_dir, db) = open_db();
        let (root, proposal) = stage_conflict_resolution_verdict(&db);
        let checker = FakePrStateChecker::always(PrOpenState::Open).with_head_sha("head");
        let applied = apply_review_verdict_proposal_with(
            &db,
            &proposal.id,
            &checker,
            &|_| vec![],
            &ReviewVerdictExperiments::default(),
        )
        .unwrap();
        let candidate = applied.changed_pr.expect("committed review has a notification");
        assert_eq!(candidate.work_item_id, root);
        let publisher = crate::test_support::RecordingPublisher::default();
        notify_review_readiness_changed(&publisher, &candidate).await;
        assert_eq!(
            *publisher.pr_reconcile_requests.lock().await,
            vec![candidate.pr_url.clone()]
        );
        assert!(
            publisher
                .events
                .lock()
                .await
                .iter()
                .any(|(_, id, reason)| id == &root && reason == "pr_review_verdict_applied")
        );
        let repeated = apply_review_verdict_proposal_with(
            &db,
            &proposal.id,
            &checker,
            &|_| vec![],
            &ReviewVerdictExperiments::default(),
        )
        .unwrap();
        assert!(
            repeated.changed_pr.is_none(),
            "an already committed verdict does not wake again"
        );
    }

    /// Counts the GitHub head lookups a sweep pass makes.
    struct CountingChecker {
        inner: FakePrStateChecker,
        inspects: std::sync::atomic::AtomicUsize,
    }

    impl crate::work::PrStateChecker for CountingChecker {
        fn check(&self, pr_url: &str) -> anyhow::Result<PrOpenState> {
            self.inner.check(pr_url)
        }

        fn inspect(&self, pr_url: &str) -> anyhow::Result<crate::work::PrInspect> {
            self.inspects.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.inspect(pr_url)
        }
    }

    #[test]
    fn a_stranded_batch_spends_no_github_calls_on_a_sweep_pass() {
        let (_dir, db) = open_db();
        let (root, proposal) = stage_conflict_resolution_verdict(&db);
        // The batch regresses after the verdict was staged, so the quorum nudge cannot advance it.
        db.connect()
            .unwrap()
            .execute(
                "UPDATE pr_review_batches SET status = 'failed' WHERE cycle_root_id = ?1",
                [&root],
            )
            .unwrap();
        let checker = CountingChecker {
            inner: FakePrStateChecker::always(PrOpenState::Open).with_head_sha("head"),
            inspects: Default::default(),
        };
        let observed = std::sync::atomic::AtomicUsize::new(0);

        let created = apply_review_verdict_proposal_with(
            &db,
            &proposal.id,
            &checker,
            &|_| {
                observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                vec![]
            },
            &ReviewVerdictExperiments::default(),
        )
        .unwrap();

        assert_eq!(created.remediation_id, None);
        assert_eq!(checker.inspects.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(observed.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(
            db.worker_proposal(&proposal.id).unwrap().unwrap().state,
            ProposalState::Proposed
        );
        assert!(
            db.list_attention_items_for_work_item(&root)
                .unwrap()
                .iter()
                .any(|item| item.kind == crate::work::REVIEW_VERDICT_BATCH_NOT_APPLYING_ATTENTION_KIND)
        );
    }

    #[test]
    fn an_applying_verdict_inspects_the_live_head_once() {
        let (_dir, db) = open_db();
        let (_root, proposal) = stage_conflict_resolution_verdict(&db);
        let checker = CountingChecker {
            inner: FakePrStateChecker::always(PrOpenState::Open).with_head_sha("head"),
            inspects: Default::default(),
        };

        apply_review_verdict_proposal_with(
            &db,
            &proposal.id,
            &checker,
            &|_| vec![],
            &ReviewVerdictExperiments::default(),
        )
        .unwrap();

        assert_eq!(checker.inspects.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            db.worker_proposal(&proposal.id).unwrap().unwrap().state,
            ProposalState::Applied
        );
    }

    #[test]
    fn a_comparison_changed_during_observation_is_retried_and_the_owned_deletions_hold_the_root() {
        let (_dir, db) = open_db();
        let (root, proposal) = stage_conflict_resolution_verdict(&db);
        let checker = FakePrStateChecker::always(PrOpenState::Open).with_head_sha("head");

        let error = apply_review_verdict_proposal_with(
            &db,
            &proposal.id,
            &checker,
            &|input| {
                assert_eq!(input.repo_slug, "acme/widget");
                assert_eq!(
                    (&*input.head_before, &*input.base_sha, &*input.head_after),
                    ("before", "base", "head")
                );
                // Re-entering storage here also proves the service holds no connection lock.
                db.connect()
                    .unwrap()
                    .execute(
                        "UPDATE tasks SET repo_remote_url = 'https://github.com/acme/renamed' WHERE id = ?1",
                        [&root],
                    )
                    .unwrap();
                vec!["src/lib.rs".to_owned()]
            },
            &ReviewVerdictExperiments::default(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("comparison changed during observation"));
        assert_eq!(
            db.worker_proposal(&proposal.id).unwrap().unwrap().state,
            ProposalState::Proposed
        );
        assert!(
            matches!(db.get_work_item(&root).unwrap(), boss_protocol::WorkItem::Chore(task) if task.status == boss_protocol::TaskStatus::InReview)
        );

        apply_review_verdict_proposal_with(
            &db,
            &proposal.id,
            &checker,
            &|input| {
                assert_eq!(input.repo_slug, "acme/renamed");
                vec!["src/lib.rs".to_owned()]
            },
            &ReviewVerdictExperiments::default(),
        )
        .unwrap();
        assert!(
            matches!(db.get_work_item(&root).unwrap(), boss_protocol::WorkItem::Chore(task) if task.status == boss_protocol::TaskStatus::Blocked)
        );
        assert!(
            db.list_attention_items_for_work_item(&root)
                .unwrap()
                .iter()
                .any(|item| item.kind == crate::merge_parent_deletion::SIGNOFF_ATTENTION_KIND && item.status == "open")
        );
        assert_eq!(
            db.worker_proposal(&proposal.id).unwrap().unwrap().state,
            ProposalState::Applied
        );
    }
}
