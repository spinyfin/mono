//! Asynchronous application of staged `review_verdict` proposals.
//!
//! Submission only stages the verdict (member reported, batch → `applying`,
//! proposal stays `proposed`). This module records one `pr_review_verdicts`
//! row per batch, increments the review cycle once, and materializes either
//! a revision (open origin), a follow-up against `main` (merged origin), or
//! clean advancement to human Review. The proposal id is the materialisation
//! idempotency key.

use crate::*;
use boss_protocol::{
    CreateRevisionInput, ProposalKind, ProposalState, ReasoningMode, ReviewVerdictProposalPayload, WorkerProposal,
};

pub use boss_engine_storage_values::attention_kinds::{
    REVIEW_HELD_BACK_REJECTIONS_ATTENTION_KIND, REVIEW_VERDICT_BATCH_NOT_APPLYING_ATTENTION_KIND,
};

/// Immutable GitHub compare inputs loaded by storage and observed by the review service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeParentComparison {
    pub repo_slug: String,
    pub head_before: String,
    pub base_sha: String,
    pub head_after: String,
}

#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct ReviewVerdictComparisonInputs {
    pub proposal_id: String,
    /// The review-cycle root (the PR family) the batch belongs to. The service keys a family's
    /// experiment arm on it.
    pub cycle_root_id: String,
    pub target_sha: String,
    pub pr_url: String,
    pub pre_merge: bool,
    pub has_materialization: bool,
    pub comparison: Option<MergeParentComparison>,
}

/// The observation is fenced against the proposal, reviewed head and comparison inputs on apply.
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub struct ReviewVerdictObservation {
    pub inputs: ReviewVerdictComparisonInputs,
    /// Freshness of a pre-merge target, decided once by the service. `None` for a post-merge
    /// batch, whose target cannot move.
    pub freshness: Option<PreMergeTargetFreshness>,
    /// Stored observation generation captured before fetching the live head.
    pub head_observation_generation: i64,
    pub deletions: Option<Vec<String>>,
    /// Phase-selected severity policy resolved from the family's experiment arm.
    /// Medium applies only before merge; high is an experiment arm in either phase.
    pub severity_gate_bar: boss_pr_review::AlwaysOnCategoryBar,
    /// When false, post-merge follow-up briefs keep the historical
    /// provenance-plus-revision instructions instead of the description-only
    /// or mixed origin-PR-edit brief.
    pub post_merge_pr_metadata_followup_completion: bool,
}

#[derive(bon::Builder)]
struct ReviewFindingsMaterialization<'a> {
    origin_task: &'a Task,
    cycle_root_id: &'a str,
    created_via: &'a str,
    title: &'a str,
    instructions: &'a str,
    post_cap_release_max_cycles: Option<usize>,
}

/// What one apply pass did beyond the remediation it may have minted.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReviewVerdictApplication {
    /// PR whose readiness changed in the committed verdict.
    pub changed_pr: Option<crate::PendingMergeCheck>,
    /// Attentions from committed writes, for post-commit frontend publication.
    pub attentions: Vec<(boss_protocol::Attention, boss_protocol::AttentionGroup)>,
    /// The remediation work item the verdict minted or already had, if any.
    pub remediation_id: Option<String>,
    /// Findings a raised revision bar stopped from minting a revision, rendered as the one PR
    /// comment that carries them. `None` unless this pass applied a verdict the bar changed.
    pub below_bar_comment: Option<ReviewVerdictBelowBarComment>,
}

/// The PR comment that carries findings below the revision bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewVerdictBelowBarComment {
    pub pr_url: String,
    pub body: String,
}

/// Which PR head observation (if any) to record with a landed pre-merge verdict.
enum VerdictHeadUpdate<'a> {
    /// Confirmed current by a non-stale pre-merge verdict apply (`superseding_head` is `None`).
    Current(&'a str, i64),
    /// A superseding PR head observed when this verdict is recorded as `stale_head`. May come
    /// from a newer batch's `target_sha` or a live `pr_checker.inspect` observation; only recorded
    /// when an active merge request authorises it and no newer batch exists (confirming it came
    /// from live inspection).
    StaleSuperseding(&'a str, i64),
}

/// Side-effects recorded with a landed review verdict.
#[derive(bon::Builder)]
struct ReviewVerdictCommitExtras<'a> {
    remediating_task_id: Option<&'a str>,
    #[builder(default)]
    has_blocking_in_pr_revision: bool,
    #[builder(default)]
    extra_orphan_ids: &'a [String],
    #[builder(default)]
    held_back_finding_ids: &'a [String],
    held_back_attention_body: Option<&'a str>,
    head_update: Option<VerdictHeadUpdate<'a>>,
}

/// Finding-level remediation-diff filter resolved above storage when a standing
/// non-automatic merge request is active on an automatic remediation head
/// (`approved_head_sha` -> `target_sha`).
pub struct ActiveRemediationFindingFilter<'a> {
    pub approved_head_sha: String,
    /// Returns `true` when `(file, location)` falls inside the remediation's
    /// own diff between `approved_head_sha` and `target_sha`.
    pub contains_finding: &'a (dyn Fn(&str, Option<&str>) -> bool + Send + Sync),
}

/// Policy options evaluated above storage for [`WorkDb::apply_observed_review_verdict_proposal_reporting_with_policy`].
#[derive(Default)]
pub struct ReviewVerdictApplyPolicy<'a> {
    pub remediation_finding_filter: Option<ActiveRemediationFindingFilter<'a>>,
}

/// Count from one apply pass.
#[derive(Debug, Default, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct ReviewVerdictApplyStats {
    #[builder(default)]
    pub changed_prs: Vec<crate::PendingMergeCheck>,
    /// Attentions from committed writes, for post-commit frontend publication.
    pub attentions: Vec<(boss_protocol::Attention, boss_protocol::AttentionGroup)>,
    pub applied: usize,
    pub failed: usize,
    pub created_work: usize,
    /// Proposals this pass observed as `superseded` (a later verdict for
    /// the same batch won). Distinct from `applied` and from `failed`.
    pub superseded: usize,
}

/// Result of comparing a pre-merge batch's frozen target with the PR head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreMergeTargetFreshness {
    /// The target is the live head.
    Current,
    /// The head has moved to this SHA.
    SupersededBy(String),
    /// The live head could not be determined.
    Unknown,
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Read the status-write generation before making a live head request.
    pub fn pr_head_observation_generation(&self, task_id: &str) -> Result<i64> {
        Ok(self.connect()?.query_row(
            "SELECT pr_head_observation_generation FROM tasks WHERE id = ?1",
            [task_id],
            |row| row.get(0),
        )?)
    }

    /// Reviewed heads awaiting CI need full probes even outside the active product.
    pub fn list_reviewed_heads_awaiting_ci(&self) -> Result<Vec<PendingMergeCheck>> {
        let upkeep = crate::parking::upkeep_eligible_task_sql("t");
        self.query_pending_merge_checks(&format!(
            "t.status = 'in_review' AND t.pr_head_sha = t.last_reviewed_sha
             AND t.pr_head_sha IS NOT NULL AND (t.ci_required_state IS NULL OR t.ci_required_state = 'in_progress')
             AND {upkeep}",
        ))
    }

    /// Apply a staged verdict and return its remediation, below-bar comment,
    /// and committed attentions for the caller to publish.
    pub fn apply_observed_review_verdict_proposal_reporting(
        &self,
        proposal_id: &str,
        pr_checker: &dyn PrStateChecker,
        observation: ReviewVerdictObservation,
    ) -> Result<ReviewVerdictApplication> {
        self.apply_observed_review_verdict_proposal_inner(
            proposal_id,
            pr_checker,
            observation,
            ReviewVerdictApplyPolicy::default(),
            boss_engine_storage_values::pool_policy::DEFAULT_MAX_REVIEW_CYCLES,
            || {},
        )
    }

    /// Like [`Self::apply_observed_review_verdict_proposal_reporting`], with
    /// the live kill-switch value for holding a human merge request across
    /// automatic pre-merge review-finding revisions.
    pub fn apply_observed_review_verdict_proposal_reporting_with_options(
        &self,
        proposal_id: &str,
        pr_checker: &dyn PrStateChecker,
        observation: ReviewVerdictObservation,
    ) -> Result<ReviewVerdictApplication> {
        self.apply_observed_review_verdict_proposal_reporting_with_max_cycles(
            proposal_id,
            pr_checker,
            observation,
            boss_engine_storage_values::pool_policy::DEFAULT_MAX_REVIEW_CYCLES,
        )
    }

    /// Like [`Self::apply_observed_review_verdict_proposal_reporting_with_options`],
    /// passing the configured `max_review_cycles` so post-cap findings churn
    /// under a held merge request is bounded to at most one findings round.
    pub fn apply_observed_review_verdict_proposal_reporting_with_max_cycles(
        &self,
        proposal_id: &str,
        pr_checker: &dyn PrStateChecker,
        observation: ReviewVerdictObservation,
        max_review_cycles: usize,
    ) -> Result<ReviewVerdictApplication> {
        self.apply_observed_review_verdict_proposal_inner(
            proposal_id,
            pr_checker,
            observation,
            ReviewVerdictApplyPolicy::default(),
            max_review_cycles,
            || {},
        )
    }

    /// Apply a staged review verdict under `policy` (including optional
    /// remediation-diff finding scoping when a standing merge request is active
    /// on an automatic remediation head).
    pub fn apply_observed_review_verdict_proposal_reporting_with_policy(
        &self,
        proposal_id: &str,
        pr_checker: &dyn PrStateChecker,
        observation: ReviewVerdictObservation,
        policy: ReviewVerdictApplyPolicy<'_>,
    ) -> Result<ReviewVerdictApplication> {
        self.apply_observed_review_verdict_proposal_reporting_with_policy_and_max_cycles(
            proposal_id,
            pr_checker,
            observation,
            policy,
            boss_engine_storage_values::pool_policy::DEFAULT_MAX_REVIEW_CYCLES,
        )
    }

    /// Return the active standing merge request's remediation review scope for
    /// a staged pre-merge `review_verdict` proposal when its batch targets an
    /// automatic merge-flow remediation head and carries at least one finding.
    pub fn review_verdict_active_remediation_scope(
        &self,
        proposal_id: &str,
    ) -> Result<Option<crate::ActiveMergeRemediationReviewScope>> {
        let Some(proposal) = self.worker_proposal(proposal_id)? else {
            return Ok(None);
        };
        if proposal.kind != ProposalKind::ReviewVerdict || proposal.state != ProposalState::Proposed {
            return Ok(None);
        }
        let payload: ReviewVerdictProposalPayload = serde_json::from_str(&proposal.payload_json)?;
        let verdict: boss_pr_review::SupervisorVerdict = serde_json::from_value(payload.verdict)?;
        if verdict.findings.is_empty() {
            return Ok(None);
        }
        let Some(batch) = self.review_batch(&payload.batch_id)? else {
            return Ok(None);
        };
        if batch.explicit || batch.phase != boss_protocol::ReviewBatchPhase::PreMerge {
            return Ok(None);
        }
        self.active_merge_remediation_review_scope(
            &batch.cycle_root_id,
            &batch.pr_url,
            &batch.target_sha,
            batch.producing_work_item_id.as_deref(),
        )
    }

    /// Apply a scoped verdict with the configured review-cycle cap.
    pub fn apply_observed_review_verdict_proposal_reporting_with_policy_and_max_cycles(
        &self,
        proposal_id: &str,
        pr_checker: &dyn PrStateChecker,
        observation: ReviewVerdictObservation,
        policy: ReviewVerdictApplyPolicy<'_>,
        max_review_cycles: usize,
    ) -> Result<ReviewVerdictApplication> {
        self.apply_observed_review_verdict_proposal_inner(
            proposal_id,
            pr_checker,
            observation,
            policy,
            max_review_cycles,
            || {},
        )
    }

    fn apply_observed_review_verdict_proposal_inner(
        &self,
        proposal_id: &str,
        pr_checker: &dyn PrStateChecker,
        observation: ReviewVerdictObservation,
        policy: ReviewVerdictApplyPolicy<'_>,
        max_review_cycles: usize,
        before_commit: impl FnOnce(),
    ) -> Result<ReviewVerdictApplication> {
        let nothing = ReviewVerdictApplication {
            changed_pr: None,
            attentions: Vec::new(),
            remediation_id: None,
            below_bar_comment: None,
        };
        let Some(proposal) = self.worker_proposal(proposal_id)? else {
            return Ok(nothing);
        };
        if proposal.kind != ProposalKind::ReviewVerdict || proposal.state != ProposalState::Proposed {
            return Ok(nothing);
        }
        let payload: ReviewVerdictProposalPayload = serde_json::from_str(&proposal.payload_json)?;
        let verdict: boss_pr_review::SupervisorVerdict = serde_json::from_value(payload.verdict.clone())?;
        let Some(batch) = self.review_batch(&payload.batch_id)? else {
            anyhow::bail!(
                "review-verdict {} names missing batch {}",
                proposal.id,
                payload.batch_id
            );
        };
        let Some(batch) = self.applying_batch_after_quorum_nudge(batch, &proposal)? else {
            return Ok(nothing);
        };

        let suppressed_keys = {
            let conn = self.connect()?;
            crate::review_scope_gate::suppressed_keys_for_cycle(&conn, &batch.cycle_root_id, Some(&proposal.id))?
        };
        let standing_rejections = {
            let conn = self.connect()?;
            crate::review_scope_gate::standing_rejections_for_cycle(&conn, &batch.cycle_root_id)?
        };
        let partitioned = crate::review_scope_gate::partition_findings(&verdict.findings, &suppressed_keys);
        let (ordinary, previously_rejected) =
            crate::review_scope_gate::hold_back_standing_rejections(&partitioned.ordinary, &standing_rejections);
        let mut ordinary_verdict = verdict.clone();
        ordinary_verdict.findings = ordinary.clone();
        let mut remaining_verdict = verdict.clone();
        remaining_verdict.findings = ordinary.into_iter().chain(partitioned.scoped.iter().cloned()).collect();
        let mut review_result = ordinary_verdict.to_review_result();
        let remaining_result = remaining_verdict.to_review_result();
        // The engine gate is authoritative: the supervisor's
        // `revision_warranted = false` cannot suppress a critical/high
        // finding or a category that already forces remediation. Scoped
        // findings still count for the badge / cycle outcome; they do not
        // mint the automatic revision.
        //
        // The medium bar is pre-merge only; the high bar is an experiment arm in either phase.
        // A manual review keeps the any-severity gate.
        let bar = match (batch.phase, observation.severity_gate_bar) {
            (
                boss_protocol::ReviewBatchPhase::PreMerge,
                requested @ (boss_pr_review::AlwaysOnCategoryBar::MediumOrAbove
                | boss_pr_review::AlwaysOnCategoryBar::HighOrAbove),
            ) if !batch.explicit => requested,
            (boss_protocol::ReviewBatchPhase::PostMerge, boss_pr_review::AlwaysOnCategoryBar::HighOrAbove) => {
                boss_pr_review::AlwaysOnCategoryBar::HighOrAbove
            }
            _ => boss_pr_review::AlwaysOnCategoryBar::Any,
        };
        let original_revision_warranted = boss_pr_review::passes_severity_gate_with_bar(&remaining_result, bar);
        let ordinary_revision_warranted = boss_pr_review::passes_severity_gate_with_bar(&review_result, bar);
        let mut scoped_findings = partitioned.scoped;
        // Pre-merge keeps every finding: a revision that a high finding starts carries the lower
        // ones too, and otherwise the PR comment does.
        if batch.phase == boss_protocol::ReviewBatchPhase::PostMerge
            && bar == boss_pr_review::AlwaysOnCategoryBar::HighOrAbove
        {
            // Keep the complete verdict for audit/yield, but do not smuggle lower findings into
            // a high-severity follow-up or mint a scope decision for them.
            review_result
                .findings
                .retain(|finding| boss_pr_review::is_critical_or_high(&finding.severity));
            scoped_findings.retain(|finding| boss_pr_review::is_critical_or_high(&finding.severity));
        }

        // Stale-head guard. A pre-merge verdict is a judgement about one
        // frozen `target_sha`; if a later push has already moved the PR head
        // past it (mono PR #3110: the previous head's supervisor reported
        // after a revision pushed the next head), acting on it is wrong in
        // both directions — a revision minted from it chases code that may
        // no longer exist and its own push then invalidates the batch
        // reviewing the current head, while a clean verdict would read as
        // settling a head nobody reviewed. Record it as `stale_head` and
        // let the current head's own batch own remediation (see
        // `REVIEW_GATE_OUTCOME_STALE_HEAD`). The guard covers explicit
        // (`bossctl review start`) batches too: their findings stay visible
        // as `stale_head` but never mint automatic remediation against moved
        // code. When freshness cannot be established (the live head is
        // unreachable), the proposal stays `proposed` and a later sweep
        // retries it. PostMerge targets are merge commits and cannot move.
        let superseding_head = if batch.phase == boss_protocol::ReviewBatchPhase::PreMerge {
            let freshness = observation
                .freshness
                .clone()
                .context("pre-merge verdict observation is missing target freshness")?;
            match freshness {
                PreMergeTargetFreshness::Current => None,
                PreMergeTargetFreshness::SupersededBy(head) => Some(head),
                PreMergeTargetFreshness::Unknown => {
                    tracing::warn!(
                        proposal_id = %proposal.id,
                        batch_id = %batch.id,
                        pr_url = %batch.pr_url,
                        "review-verdict apply: the live PR head is unknown, so the verdict's freshness \
                         cannot be established; leaving the proposal proposed for retry",
                    );
                    return Ok(nothing);
                }
            }
        } else {
            None
        };
        let stale_head = superseding_head.is_some();
        // A pre-merge verdict that passed the live head check above proves its target is the PR's
        // head right now. That is an observation of the PR, and the card's review state is keyed
        // on the stored head, so it is recorded with the verdict (see `record_live_pr_head_in_tx`).
        // When `superseding_head` is present, it may come from either a newer pre-merge batch's
        // `target_sha` or a live `pr_checker.inspect` observation (`pre_merge_target_freshness`
        // checks for a newer batch first); it is passed only to the `stale_head` branch, which
        // gates recording on `!has_newer_batch` and `authorizes_head_review_in_tx`.
        let live_head = (batch.phase == boss_protocol::ReviewBatchPhase::PreMerge && superseding_head.is_none())
            .then_some(batch.target_sha.as_str());
        // A `PostMerge` batch's created_via carries its own durable
        // `post_merge:` sub-prefix (still matching every
        // `starts_with(CREATED_VIA_PR_REVIEW_PREFIX)` check elsewhere) so
        // `followup_kind_label` can give the worker-facing PR-body backlink a
        // post-merge-specific label instead of the generic "review findings"
        // one, without relying on the worker to remember to say so.
        let created_via = if batch.phase == boss_protocol::ReviewBatchPhase::PostMerge {
            format!("{CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX}{}", proposal.id)
        } else {
            format!("{CREATED_VIA_PR_REVIEW_PREFIX}{}", proposal.id)
        };

        // The duplicate-head guard exists to suppress a re-review of an
        // unchanged pre-merge head (e.g. a recovery retry that resubmits a
        // verdict against the same SHA the prior pass already applied). It
        // has no meaning for a `PostMerge` batch: its `target_sha` is the
        // frozen merge commit, reviewed exactly once, so there is no earlier
        // pass to suppress. On a fast-forward or rebase merge that commit can
        // equal the SHA the pre-merge verdict stamped into `last_reviewed_sha`
        // via `commit_applied_review_verdict`, which would make the guard
        // silently discard the post-merge findings with no attention item —
        // worse than never triggering the pass at all. Exempt PostMerge so
        // its findings always materialise a follow-up when the severity gate
        // warrants one.
        //
        // It also has no meaning for an explicit batch (`batch.explicit`,
        // minted by `bossctl review start`): an explicit admission is a
        // deliberate request to re-review one exact head, potentially the
        // very same SHA a prior automatic or legacy pass already reviewed
        // (that is the whole point of minting a new `generation` at that
        // SHA). Applying the SHA-only comparison to it would silently drop
        // its findings as `dropped_duplicate_head`, burning the reviewers
        // and supervisor it consumed for nothing. Exempt explicit batches so
        // their verdicts always materialise when the severity gate warrants
        // it; the SHA-only comparison still guards the automatic/legacy
        // paths it was built for.
        let mut duplicate_head = false;
        if batch.phase != boss_protocol::ReviewBatchPhase::PostMerge
            && !batch.explicit
            && let Ok((_, prior_sha)) = self.get_task_review_cycle_state(&batch.cycle_root_id)
        {
            duplicate_head = prior_sha.as_deref() == Some(verdict.target_sha.as_str());
        }
        let revision_warranted = ordinary_revision_warranted && !duplicate_head;
        let raise_scope_decision = !scoped_findings.is_empty() && !duplicate_head;

        let origin_task = {
            let conn = self.connect()?;
            query_task(&conn, &batch.cycle_root_id)?.ok_or_else(|| {
                anyhow::anyhow!(
                    "review batch {} cycle root {} is missing",
                    batch.id,
                    batch.cycle_root_id
                )
            })?
        };

        let origin = boss_pr_review::ReviewOrigin {
            pr_number: Some(batch.pr_number),
        };
        // A `PostMerge` batch's origin PR is already merged by the time its
        // verdict is reviewed at all (the reviewer ran on the landed merge
        // commit), so `materialize_review_findings` below always takes the
        // `parent_no_longer_revisable` fallback into a standalone follow-up —
        // never a live revision on an open PR. That follow-up's title and
        // description must say so explicitly (title recognisable in the
        // kanban; description carrying the origin-PR link so the resulting
        // PR states its provenance), which the ordinary pre-merge rendering
        // does not. `PreMerge`/legacy title and instructions are unchanged.
        let previously_rejected_section =
            crate::review_scope_gate::render_previously_rejected_section(&previously_rejected);
        let (mut title, mut instructions) = if batch.phase == boss_protocol::ReviewBatchPhase::PostMerge {
            let title = boss_pr_review::render_post_merge_followup_title(origin, review_result.findings.len());
            let mut instructions = boss_pr_review::render_post_merge_followup_brief(
                &review_result,
                origin,
                &batch.pr_url,
                observation.post_merge_pr_metadata_followup_completion,
            );
            instructions.push_str(&previously_rejected_section);
            (title, instructions)
        } else {
            let mut instructions = boss_pr_review::render_revision_instructions(&review_result, origin);
            instructions.push_str(&previously_rejected_section);
            (
                boss_pr_review::render_revision_title(origin, review_result.findings.len()),
                instructions,
            )
        };

        // Prefer the existing materialisation keyed on this proposal. A reapply
        // after the cycle increment has landed would otherwise look like a
        // duplicate-head pass and drop the already-created revision/follow-up.
        // Look this up *before* the tripwire so a retry that now holds the
        // cycle root can tombstone a revision minted on a prior pass that
        // failed open (then failed before `commit_applied_review_verdict`).
        // PostMerge lookups also match a pre-upgrade `pr_review:<proposal_id>`
        // row (see `existing_review_findings_work_item`).
        let existing = {
            let conn = self.connect()?;
            existing_review_findings_work_item(&conn, &created_via)?
        };

        // A prior apply pass that materialised under this proposal and
        // failed before its bookkeeping commit already decided this verdict
        // was actionable; a head move since then must not orphan that work.
        // Only a verdict with no materialisation yet is held as stale.
        let stale_head = stale_head && existing.is_none();
        if stale_head && let Some(live_head) = superseding_head.as_deref() {
            tracing::info!(
                proposal_id = %proposal.id,
                batch_id = %batch.id,
                cycle_root_id = %batch.cycle_root_id,
                reviewed_head = %batch.target_sha,
                current_head = %live_head,
                findings = review_result.findings.len(),
                revision_warranted = original_revision_warranted,
                "review-verdict apply: PR head moved past the reviewed target before the verdict landed; \
                 recording it as stale_head and minting no remediation — the current head's batch owns it",
            );
        }

        // A stale-head verdict mints nothing, so a decision chore raised by an
        // earlier pass that failed before its bookkeeping commit would be left
        // parked for a head nobody owns (answering it would mint a revision
        // from that review). Tombstone it, which also drops its decision rows.
        if stale_head {
            let mut conn = self.connect()?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tombstone_scope_decision_in_tx(&tx, &batch.cycle_root_id, &proposal.id)?;
            tx.commit()?;
        }

        // incident-002 both-parents deletion tripwire, same halt as the
        // legacy `finalize_pr_review_pass` path: a conflict-resolution PR
        // that removed a merged parent's surface is held at
        // `blocked: deletion_signoff` with the shared attention kind, and
        // no revision is minted. If a prior apply already materialised one
        // under this proposal's created_via key, tombstone it so the hold
        // does not leave an autostart revision running. Skipped for a
        // stale-head verdict: the tripwire judges the PR at the reviewed
        // target, and the current head's batch re-evaluates it there.
        let deletion_signoff = if stale_head {
            Vec::new()
        } else {
            let current = self.review_verdict_comparison(proposal_id)?;
            anyhow::ensure!(
                observation.inputs == current,
                "merge-parent comparison changed during observation"
            );
            observation
                .deletions
                .context("merge-parent observation was skipped for a previously stale head")?
        };
        if !deletion_signoff.is_empty() {
            self.hold_cycle_root_for_deletion_signoff(&batch.cycle_root_id, &batch.pr_url, &deletion_signoff)?;
            let mut conn = self.connect()?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if let Some(ref existing_task) = existing {
                tombstone_orphaned_remediation_in_tx(&tx, &existing_task.id, &now_string())?;
            }
            tombstone_scope_decision_in_tx(&tx, &batch.cycle_root_id, &proposal.id)?;
            let via = format!("{CREATED_VIA_OUT_OF_DIFF_PREFIX}{}", proposal.id);
            if let Some(followup) = existing_review_findings_work_item(&tx, &via)? {
                tombstone_orphaned_remediation_in_tx(&tx, &followup.id, &now_string())?;
            }
            tx.commit()?;
        }

        // When a standing non-automatic merge request is active on an automatic
        // merge-flow remediation head (`approved_head_sha` -> `target_sha`),
        // only findings inside the remediation's own diff may block or end the
        // merge request. Findings elsewhere in the PR are preserved on the
        // verdict, surfaced as a PR comment, and—when above the revision bar—
        // materialised as a standalone follow-up gated on the origin PR.
        // Scope-expanding ones go to the owner's scope decision instead.
        let active_remediation_filter = (!batch.explicit
            && batch.phase == boss_protocol::ReviewBatchPhase::PreMerge
            && !stale_head
            && !duplicate_head
            && deletion_signoff.is_empty())
        .then_some(policy.remediation_finding_filter.as_ref())
        .flatten();

        let mut out_of_diff_comment_findings: Vec<boss_pr_review::ReviewFinding> = Vec::new();
        let mut out_of_diff_followup: Option<boss_pr_review::ReviewResult> = None;
        let mut in_diff_blocking = false;
        let mut scope_holds_merge_intent = true;
        let mut has_out_of_diff_scoped = false;
        let mut effective_revision_warranted = revision_warranted;
        let mut effective_verdict_revision_warranted = original_revision_warranted;

        if let Some(filter) = active_remediation_filter {
            let mut in_diff_ordinary = Vec::new();
            let mut out_of_diff_ordinary = Vec::new();
            for finding in &ordinary_verdict.findings {
                if (filter.contains_finding)(&finding.file, finding.location.as_deref()) {
                    in_diff_ordinary.push(finding.clone());
                } else {
                    out_of_diff_ordinary.push(finding.clone());
                }
            }
            let mut in_diff_scoped = Vec::new();
            let mut out_of_diff_scoped = Vec::new();
            for finding in &scoped_findings {
                if (filter.contains_finding)(&finding.file, finding.location.as_deref()) {
                    in_diff_scoped.push(finding.clone());
                } else {
                    out_of_diff_scoped.push(finding.clone());
                }
            }

            let mut in_diff_ord_verdict = verdict.clone();
            in_diff_ord_verdict.findings = in_diff_ordinary.clone();
            let in_diff_ord_result = in_diff_ord_verdict.to_review_result();
            let in_diff_ord_warranted = boss_pr_review::passes_severity_gate_with_bar(&in_diff_ord_result, bar);

            let mut in_diff_rem_verdict = verdict.clone();
            in_diff_rem_verdict.findings = in_diff_ordinary
                .into_iter()
                .chain(in_diff_scoped.iter().cloned())
                .collect();
            let in_diff_rem_result = in_diff_rem_verdict.to_review_result();
            in_diff_blocking =
                boss_pr_review::passes_severity_gate_with_bar(&in_diff_rem_result, bar) || !in_diff_scoped.is_empty();

            // Out-of-diff scope-expanding findings are never automatic work:
            // they stay in the owner's scope decision, which only holds the
            // merge request when it also covers an in-diff finding.
            let mut out_ordinary_verdict = verdict.clone();
            out_ordinary_verdict.findings = out_of_diff_ordinary.clone();
            let out_ordinary_result = out_ordinary_verdict.to_review_result();
            if boss_pr_review::passes_severity_gate_with_bar(&out_ordinary_result, bar) {
                let mut followup = remaining_result.clone();
                followup.findings = out_ordinary_result.findings;
                out_of_diff_followup = Some(followup);
            }
            scope_holds_merge_intent = !in_diff_scoped.is_empty();
            has_out_of_diff_scoped = !out_of_diff_scoped.is_empty();

            let mut out_verdict = verdict.clone();
            out_verdict.findings = out_of_diff_ordinary.into_iter().chain(out_of_diff_scoped).collect();
            out_of_diff_comment_findings = out_verdict.to_review_result().findings;

            title = boss_pr_review::render_revision_title(origin, in_diff_ord_result.findings.len());
            instructions = boss_pr_review::render_revision_instructions(&in_diff_ord_result, origin);
            instructions.push_str(&previously_rejected_section);
            if in_diff_blocking {
                effective_revision_warranted = in_diff_ord_warranted;
            } else {
                effective_revision_warranted = false;
                effective_verdict_revision_warranted = false;
            }
        }

        let mint_out_of_diff_followup = |result: &boss_pr_review::ReviewResult, via: &str| -> Result<Task> {
            let mut followup_instructions =
                boss_pr_review::render_out_of_remediation_followup_provenance(&batch.pr_url);
            followup_instructions.push_str(&boss_pr_review::render_revision_instructions(result, origin));
            followup_instructions.push_str(&previously_rejected_section);
            let depends_on = {
                let conn = self.connect()?;
                crate::dep_helpers::unfinished_origin_dependency(&conn, &batch.cycle_root_id)?
            };
            self.create_review_findings_followup(
                ReviewFindingsFollowupInsert::builder()
                    .depends_on(depends_on)
                    .product_id(origin_task.product_id.clone())
                    .name(boss_pr_review::render_out_of_remediation_followup_title(
                        origin,
                        result.findings.len(),
                    ))
                    .created_via(via)
                    .description(followup_instructions)
                    .chain_root_id(&batch.cycle_root_id)
                    .reasoning(ReasoningMode::Standard)
                    .build(),
            )
        };

        let remediating_task = if !deletion_signoff.is_empty() || stale_head {
            None
        } else if let Some(existing) = existing {
            Some(existing)
        } else if effective_revision_warranted {
            let is_pre_merge = batch.phase == boss_protocol::ReviewBatchPhase::PreMerge;
            Some(self.materialize_review_findings(
                ReviewFindingsMaterialization {
                    origin_task: &origin_task,
                    cycle_root_id: &batch.cycle_root_id,
                    created_via: &created_via,
                    title: &title,
                    instructions: &instructions,
                    post_cap_release_max_cycles: is_pre_merge.then_some(max_review_cycles),
                },
                pr_checker,
            )?)
        } else if let Some(result) = &out_of_diff_followup {
            Some(mint_out_of_diff_followup(result, &created_via)?)
        } else {
            None
        };

        // Alongside an in-PR revision, the out-of-diff findings need their own item.
        let separate_followup = match &out_of_diff_followup {
            Some(result) if effective_revision_warranted && deletion_signoff.is_empty() && !stale_head => {
                let via = format!("{CREATED_VIA_OUT_OF_DIFF_PREFIX}{}", proposal.id);
                Some(mint_out_of_diff_followup(result, &via)?)
            }
            _ => None,
        };

        let scope_decision = if !deletion_signoff.is_empty() || stale_head || !raise_scope_decision {
            None
        } else {
            Some(self.raise_review_scope_gate_decision(
                &origin_task,
                crate::review_scope_gate::ScopeDecisionRound {
                    cycle_root_id: &batch.cycle_root_id,
                    proposal_id: &proposal.id,
                    holds_merge_intent: scope_holds_merge_intent,
                },
                batch.pr_number,
                &batch.pr_url,
                &scoped_findings,
            )?)
        };

        // Remaining findings include scope-expanding ones the human has not
        // dropped: they still mark the cycle as having findings even when they
        // do not mint the automatic revision.
        let gate_outcome = if stale_head {
            REVIEW_GATE_OUTCOME_STALE_HEAD
        } else if duplicate_head && original_revision_warranted {
            REVIEW_GATE_OUTCOME_DROPPED_DUPLICATE_HEAD
        } else if effective_verdict_revision_warranted {
            REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS
        } else {
            REVIEW_GATE_OUTCOME_COMPLETED_CLEAN
        };

        before_commit();

        let extra_orphans: Vec<String> = scope_decision
            .as_ref()
            .map(|(task, _)| task.id.clone())
            .into_iter()
            .chain(separate_followup.as_ref().map(|task| task.id.clone()))
            .collect();
        let silenced: Vec<_> = previously_rejected.iter().filter(|row| row.silenced).cloned().collect();
        let held_back_ids: Vec<String> = silenced
            .iter()
            .map(crate::review_scope_gate::HeldBackRejection::recorded_id)
            .map(str::to_owned)
            .collect();
        let held_back_attention_body = (remediating_task.is_none()
            && !stale_head
            && deletion_signoff.is_empty()
            && !duplicate_head
            && !silenced.is_empty())
        .then(|| crate::review_scope_gate::render_held_back_attention_body(&silenced));
        let has_blocking_in_pr_revision = remediating_task
            .as_ref()
            .is_some_and(|task| task.kind == boss_protocol::TaskKind::Revision);
        let (applied_ref, applied_by_this_call) = self.commit_applied_review_verdict(
            &proposal,
            &batch,
            &verdict,
            ReviewVerdictInput {
                head_sha: Some(verdict.target_sha.clone()),
                findings_count: remaining_result.findings.len() as i64,
                revision_warranted: effective_verdict_revision_warranted,
                gate_outcome,
            },
            ReviewVerdictCommitExtras {
                remediating_task_id: remediating_task.as_ref().map(|task| task.id.as_str()),
                has_blocking_in_pr_revision,
                extra_orphan_ids: &extra_orphans,
                held_back_finding_ids: &held_back_ids,
                held_back_attention_body: held_back_attention_body.as_deref(),
                head_update: if let Some(head) = live_head {
                    Some(VerdictHeadUpdate::Current(
                        head,
                        observation.head_observation_generation,
                    ))
                } else if batch.phase == boss_protocol::ReviewBatchPhase::PreMerge && stale_head {
                    superseding_head
                        .as_deref()
                        .map(|head| VerdictHeadUpdate::StaleSuperseding(head, observation.head_observation_generation))
                } else {
                    None
                },
            },
        )?;

        if applied_ref.is_some()
            || matches!(
                self.worker_proposal(&proposal.id),
                Ok(Some(WorkerProposal {
                    state: ProposalState::Applied,
                    ..
                }))
            )
        {
            let _ = self.resolve_external_tracker_attention(
                &batch.cycle_root_id,
                REVIEW_VERDICT_BATCH_NOT_APPLYING_ATTENTION_KIND,
            );
        }

        // Findings the bar kept from starting a revision still reach the PR, in one comment. A verdict
        // held for staleness, a duplicate head or a deletion sign-off carries nothing. Under the high
        // bar a scope-expanding high finding marks the verdict `completed_with_findings` while
        // starting no revision, so the lower findings still need the comment.
        let gate_leaves_findings = gate_outcome == REVIEW_GATE_OUTCOME_COMPLETED_CLEAN
            || (bar == boss_pr_review::AlwaysOnCategoryBar::HighOrAbove
                && gate_outcome == REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS);
        let comment_due = batch.phase == boss_protocol::ReviewBatchPhase::PreMerge
            && !ordinary_revision_warranted
            && gate_leaves_findings
            && !duplicate_head
            && deletion_signoff.is_empty();
        // Only the call that made the `proposed` -> `applied` transition carries the comment: a
        // concurrent apply of the same proposal (accept path vs sweep) must not post it twice.
        let below_bar_comment = if applied_by_this_call
            && let Some(filter) = active_remediation_filter
            && !out_of_diff_comment_findings.is_empty()
        {
            let refs: Vec<&boss_pr_review::ReviewFinding> = out_of_diff_comment_findings.iter().collect();
            let mut body = boss_pr_review::render_out_of_remediation_diff_comment(
                &refs,
                &filter.approved_head_sha,
                &verdict.target_sha,
                boss_pr_review::OutOfRemediationDisposition {
                    followup_created: separate_followup.is_some()
                        || (out_of_diff_followup.is_some()
                            && !effective_revision_warranted
                            && remediating_task.is_some()),
                    held_for_scope_decision: has_out_of_diff_scoped && scope_decision.is_some(),
                    in_diff_blocking,
                },
            );
            if comment_due {
                let in_diff_below_bar: Vec<&boss_pr_review::ReviewFinding> =
                    boss_pr_review::findings_below_bar(&review_result, bar)
                        .into_iter()
                        .filter(|f| (filter.contains_finding)(&f.file, f.location.as_deref()))
                        .collect();
                if !in_diff_below_bar.is_empty() {
                    body.push('\n');
                    body.push_str(&boss_pr_review::render_below_bar_comment(
                        &in_diff_below_bar,
                        &verdict.target_sha,
                        bar,
                    ));
                }
            }
            Some(ReviewVerdictBelowBarComment {
                pr_url: batch.pr_url.clone(),
                body,
            })
        } else if comment_due && applied_by_this_call {
            let findings = boss_pr_review::findings_below_bar(&review_result, bar);
            (!findings.is_empty()).then(|| ReviewVerdictBelowBarComment {
                pr_url: batch.pr_url.clone(),
                body: boss_pr_review::render_below_bar_comment(&findings, &verdict.target_sha, bar),
            })
        } else {
            None
        };

        Ok(ReviewVerdictApplication {
            changed_pr: applied_by_this_call.then(|| crate::PendingMergeCheck {
                work_item_id: batch.cycle_root_id.clone(),
                product_id: origin_task.product_id.clone(),
                pr_url: batch.pr_url.clone(),
            }),
            attentions: scope_decision.map(|(_, attentions)| attentions).unwrap_or_default(),
            remediation_id: applied_ref,
            below_bar_comment,
        })
    }

    /// The batch's own state machine is the authority on whether this verdict is ready to
    /// apply. `advance_review_batch_quorum_best_effort` is explicitly best-effort and can leave
    /// the batch stranded in `supervising` while the proposal still reads `proposed`. The
    /// recoverable case is exactly that: the supervisor already reported, so re-running the
    /// quorum machine moves the batch to `applying`. Returns the batch only if it is `applying`
    /// after that nudge; otherwise files a once-per-batch attention rather than warning on every
    /// 10s sweep.
    fn applying_batch_after_quorum_nudge(
        &self,
        mut batch: boss_protocol::ReviewBatch,
        proposal: &WorkerProposal,
    ) -> Result<Option<boss_protocol::ReviewBatch>> {
        if batch.status == boss_protocol::ReviewBatchStatus::Applying {
            return Ok(Some(batch));
        }
        let nudgeable = batch.status == boss_protocol::ReviewBatchStatus::Supervising
            || (batch.status == boss_protocol::ReviewBatchStatus::Collecting
                && (batch.single_reviewer || batch.phase == boss_protocol::ReviewBatchPhase::PostMerge));
        if nudgeable && let Err(error) = self.try_advance_review_batch_quorum(&batch.id) {
            tracing::warn!(
                proposal_id = %proposal.id,
                batch_id = %batch.id,
                ?error,
                "review-verdict apply: quorum re-advance for a pending verdict batch failed",
            );
        }
        if let Some(refreshed) = self.review_batch(&batch.id)? {
            batch = refreshed;
        }
        if batch.status != boss_protocol::ReviewBatchStatus::Applying {
            self.file_stranded_batch_attention_once(&batch, proposal)?;
            return Ok(None);
        }
        Ok(Some(batch))
    }

    /// Whether the proposal's batch is ready to apply, after the quorum nudge. The service asks
    /// this before spending GitHub calls on an observation storage would discard.
    pub fn review_verdict_batch_applying(&self, proposal_id: &str) -> Result<bool> {
        let proposal = self
            .worker_proposal(proposal_id)?
            .context("review verdict proposal is missing")?;
        let payload: ReviewVerdictProposalPayload = serde_json::from_str(&proposal.payload_json)?;
        let batch = self
            .review_batch(&payload.batch_id)?
            .context("review batch is missing")?;
        Ok(self.applying_batch_after_quorum_nudge(batch, &proposal)?.is_some())
    }

    /// Decide once whether a pre-merge verdict's frozen target is still the live head (a newer
    /// local batch first, then the PR's head).
    pub fn review_verdict_target_freshness(
        &self,
        proposal_id: &str,
        pr_checker: &dyn PrStateChecker,
    ) -> Result<PreMergeTargetFreshness> {
        let proposal = self
            .worker_proposal(proposal_id)?
            .context("review verdict proposal is missing")?;
        let payload: ReviewVerdictProposalPayload = serde_json::from_str(&proposal.payload_json)?;
        let batch = self
            .review_batch(&payload.batch_id)?
            .context("review batch is missing")?;
        self.pre_merge_target_freshness(&batch, pr_checker)
    }

    /// Whether a pre-merge `batch`'s frozen `target_sha` is still the PR
    /// head. Two sources, cheapest first:
    ///
    /// 1. A newer pre-merge batch for the same cycle root at a different
    ///    target. Batches are only ever created from a live head fetch, so
    ///    a later batch at another SHA proves the head moved — no GitHub
    ///    round-trip needed, and this is the shape mono PR #3110 had.
    /// 2. The live head from `pr_checker.inspect` (one `gh pr view`, the
    ///    same call supervisor recovery already relies on). A failed call or
    ///    a checker that reports no head yields
    ///    [`PreMergeTargetFreshness::Unknown`], which is distinct from a
    ///    matching head: an unknown head never lets the verdict apply.
    ///
    /// The stored `tasks.pr_head_sha` observation is deliberately NOT
    /// consulted: the merge poller's snapshot can lag a push that batch
    /// creation already saw live, which would misreport the newest batch's
    /// own target as stale.
    fn pre_merge_target_freshness(
        &self,
        batch: &boss_protocol::ReviewBatch,
        pr_checker: &dyn PrStateChecker,
    ) -> Result<PreMergeTargetFreshness> {
        let newer_target: Option<String> = self.query_opt(
            "SELECT target_sha FROM pr_review_batches
             WHERE cycle_root_id = ?1
               AND phase = 'pre_merge'
               AND target_sha != ?2
               AND (created_at > ?3 OR (created_at = ?3 AND id > ?4))
             ORDER BY created_at DESC, id DESC
             LIMIT 1",
            params![batch.cycle_root_id, batch.target_sha, batch.created_at, batch.id],
            |row| row.get(0),
        )?;
        if let Some(newer) = newer_target {
            return Ok(PreMergeTargetFreshness::SupersededBy(newer));
        }
        match pr_checker.inspect(&batch.pr_url) {
            Ok(inspect) => Ok(match inspect.head_sha {
                Some(head) if head == batch.target_sha => PreMergeTargetFreshness::Current,
                Some(head) => PreMergeTargetFreshness::SupersededBy(head),
                None => PreMergeTargetFreshness::Unknown,
            }),
            Err(error) => {
                tracing::warn!(
                    batch_id = %batch.id,
                    pr_url = %batch.pr_url,
                    ?error,
                    "review-verdict apply: could not inspect the live PR head",
                );
                Ok(PreMergeTargetFreshness::Unknown)
            }
        }
    }

    fn materialize_review_findings(
        &self,
        input: ReviewFindingsMaterialization<'_>,
        pr_checker: &dyn PrStateChecker,
    ) -> Result<Task> {
        match self.create_review_finding_revision_with_max_cycles(
            CreateRevisionInput::builder()
                .parent_task_id(input.cycle_root_id)
                .description(input.instructions)
                .name(input.title)
                .created_via(input.created_via)
                .reasoning(ReasoningMode::Standard)
                .build(),
            pr_checker,
            input.post_cap_release_max_cycles,
        ) {
            Ok(task) => Ok(task),
            Err(error) if parent_no_longer_revisable(&error) => self.create_review_findings_followup(
                ReviewFindingsFollowupInsert::builder()
                    .product_id(input.origin_task.product_id.clone())
                    .name(input.title)
                    .created_via(input.created_via)
                    .description(input.instructions)
                    .chain_root_id(input.cycle_root_id)
                    .reasoning(ReasoningMode::Standard)
                    .build(),
            ),
            Err(error) => Err(error),
        }
    }

    fn commit_applied_review_verdict(
        &self,
        proposal: &WorkerProposal,
        batch: &boss_protocol::ReviewBatch,
        verdict: &boss_pr_review::SupervisorVerdict,
        input: ReviewVerdictInput,
        extras: ReviewVerdictCommitExtras<'_>,
    ) -> Result<(Option<String>, bool)> {
        let ReviewVerdictCommitExtras {
            remediating_task_id,
            has_blocking_in_pr_revision,
            extra_orphan_ids,
            held_back_finding_ids,
            held_back_attention_body,
            head_update,
        } = extras;
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current_state: Option<String> = tx
            .query_row(
                "SELECT state FROM worker_proposals WHERE id = ?1",
                params![proposal.id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(current_state) = current_state else {
            return Ok((None, false));
        };
        if current_state != ProposalState::Proposed.as_str() {
            let applied_ref: Option<String> = tx.query_row(
                "SELECT applied_ref FROM worker_proposals WHERE id = ?1",
                params![proposal.id],
                |row| row.get(0),
            )?;
            // A proposal that moved out of `proposed` to anything other than
            // `applied` between this call's materialisation (above, in its
            // own already-committed transaction) and this bookkeeping commit
            // was decided against — most commonly `superseded` by
            // `proposal_apply::supersede_other_undecided_review_verdicts`
            // when a corrected verdict landed in that window. The revision/
            // follow-up `materialize_review_findings` already created is
            // therefore an orphan of a decision that didn't stand: tombstone
            // it so it never autostarts as the (wrong) chain head, rather
            // than leaving it live alongside whatever the corrected verdict
            // mints under its own `created_via` key.
            if current_state != ProposalState::Applied.as_str() {
                if let Some(task_id) = remediating_task_id {
                    tombstone_orphaned_remediation_in_tx(&tx, task_id, &now_string())?;
                }
                for task_id in extra_orphan_ids {
                    tombstone_orphaned_remediation_in_tx(&tx, task_id, &now_string())?;
                }
            }
            tx.commit()?;
            return Ok((applied_ref, false));
        }

        let stale_head = input.gate_outcome == REVIEW_GATE_OUTCOME_STALE_HEAD;
        let existing_verdict_id: Option<String> = tx
            .query_row(
                "SELECT id FROM pr_review_verdicts WHERE batch_id = ?1",
                params![batch.id],
                |row| row.get(0),
            )
            .optional()?;
        let verdict_id = if let Some(existing_verdict_id) = existing_verdict_id {
            if let Some(remediating_task_id) = remediating_task_id {
                tx.execute(
                    "UPDATE pr_review_verdicts SET revision_task_id = ?2 WHERE id = ?1 AND revision_task_id IS NULL",
                    params![existing_verdict_id, remediating_task_id],
                )?;
            }
            existing_verdict_id
        } else {
            let inserted = Self::insert_batch_review_verdict_in_tx(
                &tx,
                &proposal.execution_id,
                &batch.cycle_root_id,
                &batch.id,
                &proposal.id,
                &input,
                remediating_task_id,
            )?;
            // A stale-head verdict reviewed a head the PR has moved past:
            // it is not a cycle on this PR and must not stamp
            // `last_reviewed_sha` with a superseded SHA (the card's
            // "Not reviewed: latest commit" stays truthful either way, but
            // the cycle budget belongs to verdicts that drove a decision).
            if !stale_head {
                increment_review_cycle_once_in_tx(&tx, &batch.cycle_root_id, Some(verdict.target_sha.as_str()))?;
            }
            inserted
        };

        tx.execute(
            "UPDATE pr_review_verdicts SET held_back_finding_ids_json = ?2 WHERE id = ?1",
            params![verdict_id, serde_json::to_string(held_back_finding_ids)?],
        )?;
        if let Some(body) = held_back_attention_body {
            crate::workitems::upsert_refreshing_work_item_attention_in_tx(
                &tx,
                &batch.cycle_root_id,
                REVIEW_HELD_BACK_REJECTIONS_ATTENTION_KIND,
                "Reviewer re-raised previously rejected findings with no new evidence",
                body,
            )?;
        }

        let now = now_string();
        let mut pending = PendingEvents::new();
        let batch_rows_changed = tx.execute(
            "UPDATE pr_review_batches
             SET status = 'completed', completed_at = ?2, updated_at = ?2
             WHERE id = ?1 AND status = 'applying'",
            params![batch.id, now],
        )?;
        boss_activity_ledger::record_review_completed(&tx, &batch.id)?;
        if batch_rows_changed == 0 {
            // The batch had already moved off `applying` by the time this
            // apply reached its bookkeeping commit (e.g. a concurrent apply
            // for the same batch, or the batch was otherwise nudged out from
            // under us). The verdict/task/proposal writes below still land —
            // this apply's own outcome is real — but the batch-completion
            // signal this UPDATE was meant to send did not, so surface it
            // rather than silently no-opping: nothing else observes that gap.
            tracing::warn!(
                proposal_id = %proposal.id,
                batch_id = %batch.id,
                "review-verdict apply: batch-completion UPDATE matched no row (batch was \
                 not `applying`); the batch's status may not reflect this applied verdict",
            );
        }

        let applied_ref = remediating_task_id.unwrap_or(verdict_id.as_str()).to_owned();
        tx.execute(
            "UPDATE worker_proposals
             SET state = 'applied', applied_ref = ?2, decided_by = 'policy', decided_at = ?3
             WHERE id = ?1 AND state = 'proposed'",
            params![proposal.id, applied_ref, now],
        )?;

        // Open origin: the parent sits in human Review (clean, or beside
        // the autostarted revision). Merged origin: parent is already
        // `done`/`archived` and this no-ops. A stale-head verdict advances
        // nothing: the root stays held for the batch that reviews the head
        // it actually has now (which the deferred-admission sweep's
        // readmission arm creates if the moving push did not).
        if !stale_head {
            if let Some(VerdictHeadUpdate::Current(live_head, generation)) = head_update {
                record_live_pr_head_in_tx(&tx, batch, live_head, generation)?;
            }
            advance_cycle_root_to_in_review_in_tx(&mut pending, &tx, &batch.cycle_root_id, &now)?;
        } else if let Some(VerdictHeadUpdate::StaleSuperseding(live_head, generation)) = head_update
            && crate::merge_request_review_policy::authorizes_head_review_in_tx(
                &tx,
                &batch.cycle_root_id,
                Some(live_head),
            )?
        {
            let has_newer_batch: bool = tx.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM pr_review_batches
                    WHERE cycle_root_id = ?1
                      AND phase = 'pre_merge'
                      AND target_sha != ?2
                      AND (created_at > ?3 OR (created_at = ?3 AND id > ?4))
                )",
                params![batch.cycle_root_id, batch.target_sha, batch.created_at, batch.id],
                |row| row.get(0),
            )?;
            if !has_newer_batch {
                record_live_pr_head_in_tx(&tx, batch, live_head, generation)?;
            }
        }

        // A revision under this chain root that is held `active` pending
        // exactly this reviewed push must ALSO reach `in_review` here: the
        // revision's own card needs to leave Doing once its push is
        // confirmed reviewed, not just the cycle root (which was already in
        // Review the whole time). Nothing else ever advances it: a
        // revision's worker never opens its own PR, so
        // `record_worker_pr_completion`'s normal `InReview` target never
        // applies to it.
        let require_gate_passing_verdict = crate::review_verdicts::is_informative_gate_outcome(input.gate_outcome);
        advance_held_revision_after_verdict_in_tx(
            &mut pending,
            &tx,
            &batch.cycle_root_id,
            &batch.target_sha,
            &now,
            require_gate_passing_verdict,
        )?;

        if batch.phase == boss_protocol::ReviewBatchPhase::PreMerge
            && !stale_head
            && input.gate_outcome == REVIEW_GATE_OUTCOME_COMPLETED_CLEAN
            && !has_blocking_in_pr_revision
        {
            let predates_exception = tx
                .query_row(
                    "SELECT id FROM merge_intents
                     WHERE work_item_id = ?1 AND pr_url = ?2 AND status = 'active' AND reason = ?3",
                    params![
                        &batch.cycle_root_id,
                        &batch.pr_url,
                        boss_protocol::MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW,
                    ],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
                .and_then(|intent_id| {
                    crate::broken_main_test_exception::awaiting_exception_in(&tx, &intent_id, &batch.target_sha)
                        .ok()
                        .flatten()
                })
                .is_some_and(|exc| {
                    crate::broken_main_test_exception::batch_predates_exception(&batch.created_at, exc.created_at)
                });
            if !predates_exception {
                let _ = crate::merge_intent_continuation::approve_merge_intent_after_delta_review_in_tx(
                    &tx,
                    &mut pending,
                    &batch.cycle_root_id,
                    &batch.pr_url,
                    &batch.target_sha,
                    verdict.broken_main_test_fix_approved,
                )?;
            }
        }
        if batch.phase == boss_protocol::ReviewBatchPhase::PreMerge
            && !stale_head
            && input.gate_outcome == REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS
            && let Some(intent_id) = tx
                .query_row(
                    "SELECT id FROM merge_intents
                     WHERE work_item_id = ?1 AND pr_url = ?2 AND status = 'active' AND reason = ?3",
                    params![
                        &batch.cycle_root_id,
                        &batch.pr_url,
                        boss_protocol::MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW,
                    ],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
            && let Some(exc) =
                crate::broken_main_test_exception::awaiting_exception_in(&tx, &intent_id, &batch.target_sha)?
            && !crate::broken_main_test_exception::batch_predates_exception(&batch.created_at, exc.created_at)
        {
            let reason = format!(
                "Condition 3 not met: delta review reported findings on the out-of-scope broken-main test fix for {} (files: {}): {}. Review these changes before requesting the merge again.",
                crate::broken_main_test_exception::format_names(&exc.tests),
                crate::broken_main_test_exception::format_names(&exc.out_of_scope_files),
                verdict.summary.trim(),
            );
            let _ = crate::broken_main_test_exception::reject_and_end_in_tx(&tx, &mut pending, &exc, &reason)?;
        }
        if batch.phase == boss_protocol::ReviewBatchPhase::PreMerge && !stale_head {
            let _ = crate::merge_intent::stage_wait_satisfied_if_active_in_tx(
                &tx,
                &mut pending,
                &batch.cycle_root_id,
                "review_verdict_applied",
                Some(verdict.target_sha.as_str()),
            )?;
        }

        // A clean pass can leave every row in the same status. Publish the
        // changed projection after commit rather than relying on a later
        // worker-stop or PR-poll event to happen to refresh the card.
        let product_id = tx.query_row(
            "SELECT product_id FROM tasks WHERE id = ?1",
            [&batch.cycle_root_id],
            |row| row.get(0),
        )?;
        pending.push(boss_event_bus::Event::ReviewVerdictApplied {
            product_id,
            task_id: batch.cycle_root_id.clone(),
        });
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok((remediating_task_id.is_some().then_some(applied_ref), true))
    }

    /// Undecided review verdicts, oldest first, so they apply in the order
    /// the batches were decided. `list_undecided_proposals` already returns
    /// that order (`ORDER BY created_at ASC, id ASC`).
    ///
    /// This runs every ten seconds, so it reads only undecided rows:
    /// `state = 'proposed'` is spelled as a literal so the statement is
    /// served by the partial index `worker_proposals_undecided_idx`, in the
    /// index's own oldest-first order, instead of walking every proposal the
    /// ledger has ever stored.
    pub fn list_proposed_review_verdicts(&self) -> Result<Vec<WorkerProposal>> {
        let conn = self.connect()?;
        crate::proposals::list_undecided_proposals(&conn, ProposalKind::ReviewVerdict)
    }

    pub fn worker_proposal(&self, proposal_id: &str) -> Result<Option<WorkerProposal>> {
        let conn = self.connect()?;
        crate::proposals::find_worker_proposal_by_id(&conn, proposal_id)
    }

    /// File at most one open attention for a batch that cannot leave
    /// `supervising`/`collecting`/etc. for `applying`. Subsequent sweep
    /// passes must not warn again — the 10s interval would otherwise
    /// flood the log forever.
    fn file_stranded_batch_attention_once(
        &self,
        batch: &boss_protocol::ReviewBatch,
        proposal: &WorkerProposal,
    ) -> Result<()> {
        let already_open = self
            .list_attention_items_for_work_item(&batch.cycle_root_id)?
            .iter()
            .any(|item| item.kind == REVIEW_VERDICT_BATCH_NOT_APPLYING_ATTENTION_KIND && item.status == "open");
        if already_open {
            return Ok(());
        }
        tracing::warn!(
            proposal_id = %proposal.id,
            batch_id = %batch.id,
            batch_status = %batch.status,
            "review-verdict apply: batch is not in `applying` after quorum re-advance; \
             leaving the proposal proposed and filing attention once",
        );
        self.upsert_work_item_attention(
            &batch.cycle_root_id,
            REVIEW_VERDICT_BATCH_NOT_APPLYING_ATTENTION_KIND,
            "Automated reviewer: verdict could not apply (batch not applying)",
            &format!(
                "A consolidated review-verdict for {} (batch `{}`) is staged but the batch \
                 is `{status}` rather than `applying`, and re-running the quorum machine did \
                 not advance it. The proposal is left `proposed` for retry once the batch \
                 reaches `applying`.",
                batch.pr_url,
                batch.id,
                status = batch.status,
            ),
        )?;
        Ok(())
    }

    /// Load an owned snapshot for the service's GitHub comparison.
    pub fn review_verdict_comparison(&self, proposal_id: &str) -> Result<ReviewVerdictComparisonInputs> {
        let proposal = self
            .worker_proposal(proposal_id)?
            .context("review verdict proposal is missing")?;
        let payload: ReviewVerdictProposalPayload = serde_json::from_str(&proposal.payload_json)?;
        let verdict: boss_pr_review::SupervisorVerdict = serde_json::from_value(payload.verdict)?;
        let batch = self
            .review_batch(&payload.batch_id)?
            .context("review batch is missing")?;
        let origin_task = {
            let conn = self.connect()?;
            query_task(&conn, &batch.cycle_root_id)?.context("review cycle root is missing")?
        };
        let created_via = if batch.phase == boss_protocol::ReviewBatchPhase::PostMerge {
            format!("{CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX}{}", proposal.id)
        } else {
            format!("{CREATED_VIA_PR_REVIEW_PREFIX}{}", proposal.id)
        };
        let has_materialization = {
            let conn = self.connect()?;
            existing_review_findings_work_item(&conn, &created_via)?.is_some()
        };
        let comparison = self.merge_parent_comparison(&origin_task, &verdict.target_sha)?;
        Ok(ReviewVerdictComparisonInputs {
            proposal_id: proposal_id.to_owned(),
            cycle_root_id: batch.cycle_root_id.clone(),
            target_sha: verdict.target_sha,
            pr_url: batch.pr_url,
            pre_merge: batch.phase == boss_protocol::ReviewBatchPhase::PreMerge,
            has_materialization,
            comparison,
        })
    }

    fn merge_parent_comparison(
        &self,
        origin_task: &Task,
        reviewed_head: &str,
    ) -> Result<Option<MergeParentComparison>> {
        let cr = match self.latest_conflict_resolution_for_work_item(&origin_task.id) {
            Ok(Some(cr)) => cr,
            Ok(None) => return Ok(None),
            Err(err) => {
                tracing::warn!(
                    cycle_root_id = %origin_task.id,
                    ?err,
                    "review-verdict apply: conflict_resolution lookup failed; \
                     skipping merge-parent deletion tripwire",
                );
                return Ok(None);
            }
        };
        if !matches!(cr.status.as_str(), "running" | "succeeded") {
            return Ok(None);
        }
        let head_after = if !reviewed_head.is_empty() {
            reviewed_head
        } else {
            match cr.head_sha_after.as_deref().filter(|s| !s.is_empty()) {
                Some(sha) => sha,
                None => return Ok(None),
            }
        };
        let (Some(head_before), Some(base_sha)) = (
            cr.head_sha_before.as_deref().filter(|s| !s.is_empty()),
            cr.base_sha_at_trigger.as_deref().filter(|s| !s.is_empty()),
        ) else {
            return Ok(None);
        };
        let Some(repo_url) = self.repo_remote_url_for_tripwire(origin_task) else {
            return Ok(None);
        };
        let Some(repo_slug) = git_utils::repo_slug::parse_github_slug(&repo_url) else {
            return Ok(None);
        };
        Ok(Some(MergeParentComparison {
            repo_slug,
            head_before: head_before.to_owned(),
            base_sha: base_sha.to_owned(),
            head_after: head_after.to_owned(),
        }))
    }

    /// Per-task `repo_remote_url` is NULL when the product owns the repo
    /// (`enforce_task_repo_invariant`); fall back to the product, then any
    /// member execution. Originally the completion-path tripwire's own
    /// helper for resolving a GitHub slug; `pub` so the merge
    /// poller's post-merge review trigger (`merge_poller::sweep`) can reuse
    /// the same fallback chain instead of a second copy.
    pub fn repo_remote_url_for_tripwire(&self, origin_task: &Task) -> Option<String> {
        if let Some(url) = origin_task.repo_remote_url.as_deref().filter(|s| !s.is_empty()) {
            return Some(url.to_owned());
        }
        if let Ok(Some(product)) = self.get_product(&origin_task.product_id)
            && let Some(url) = product.repo_remote_url.filter(|s| !s.is_empty())
        {
            return Some(url);
        }
        if let Ok(executions) = self.list_executions(Some(&origin_task.id)) {
            for execution in executions {
                if !execution.repo_remote_url.is_empty() {
                    return Some(execution.repo_remote_url);
                }
            }
        }
        None
    }

    fn hold_cycle_root_for_deletion_signoff(
        &self,
        cycle_root_id: &str,
        pr_url: &str,
        deletions: &[String],
    ) -> Result<()> {
        let now = now_string();
        {
            let conn = self.connect()?;
            crate::task_status_audit::execute(
                &conn,
                "hold_cycle_root_for_deletion_signoff",
                "engine",
                "UPDATE tasks
                 SET status             = 'blocked',
                     blocked_reason     = ?3,
                     blocked_attempt_id = NULL,
                     last_status_actor  = 'engine',
                     updated_at         = ?2
                 WHERE id = ?1
                   AND deleted_at IS NULL
                   AND status NOT IN ('done', 'archived')",
                params![cycle_root_id, now, crate::pr_flow::DELETION_SIGNOFF_BLOCKED_REASON],
            )?;
        }
        self.upsert_work_item_attention(
            cycle_root_id,
            boss_engine_storage_values::attention_kinds::MERGED_PARENT_DELETION_SIGNOFF_ATTENTION_KIND,
            boss_engine_storage_values::merge_parent_signoff::SIGNOFF_ATTENTION_TITLE,
            &boss_engine_storage_values::merge_parent_signoff::render_signoff_attention_body(deletions, pr_url),
        )?;
        tracing::warn!(
            cycle_root_id,
            pr_url,
            removed = deletions.len(),
            "review-verdict apply: merge-parent deletion tripwire fired; cycle root held \
             in blocked:deletion_signoff pending operator sign-off",
        );
        Ok(())
    }
}

fn parent_no_longer_revisable(error: &anyhow::Error) -> bool {
    error.downcast_ref::<RevisionGateError>().is_some_and(|gate| {
        matches!(
            gate,
            RevisionGateError::Merged { .. } | RevisionGateError::ClosedUnmerged { .. }
        )
    })
}

/// Soft-delete a revision/follow-up this call materialised whose owning
/// proposal turned out not to be the decision that stands (see the
/// `current_state != Applied` guard in `commit_applied_review_verdict`).
/// Soft-delete drops the task from every `tasks.deleted_at IS NULL` list
/// query (including the `autostart` scheduler query). That is not enough
/// for dispatch: `list_ready_executions` selects `work_executions` by
/// `we.status = 'ready'` with no `t.deleted_at IS NULL` predicate, so a
/// freshly minted autostart revision's `ready` row would otherwise stay
/// on every drain until the start-time deleted-item guard fails it.
/// Cancel the task's never-started executions in the same transaction so
/// the orphan sweep and reconciler will not re-dispatch it.
/// Tombstone the scope-decision chore a verdict apply may have raised for
/// `proposal_id` (keyed by its `created_via`), if one is still live.
fn tombstone_scope_decision_in_tx(
    tx: &rusqlite::Transaction<'_>,
    cycle_root_id: &str,
    proposal_id: &str,
) -> Result<()> {
    let decision_via = crate::review_scope_gate::created_via_for_decision(cycle_root_id, proposal_id);
    let decision = tx
        .query_row(
            "SELECT id FROM tasks WHERE created_via = ?1 AND deleted_at IS NULL LIMIT 1",
            params![decision_via],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    if let Some(decision) = decision {
        tombstone_orphaned_remediation_in_tx(tx, &decision, &now_string())?;
    }
    Ok(())
}

fn tombstone_orphaned_remediation_in_tx(tx: &rusqlite::Transaction<'_>, task_id: &str, now: &str) -> Result<()> {
    tx.execute(
        "DELETE FROM pr_review_scope_decisions WHERE decision_task_id = ?1",
        params![task_id],
    )?;
    tx.execute(
        "UPDATE tasks SET deleted_at = ?2, updated_at = ?2 WHERE id = ?1 AND deleted_at IS NULL",
        params![task_id, now],
    )?;
    let execution_ids = tx
        .prepare(
            "SELECT id FROM work_executions WHERE work_item_id = ?1
         AND status IN ('queued', 'ready', 'waiting_dependency', 'claimed')",
        )?
        .query_map([task_id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    tx.execute(
        "UPDATE work_executions
         SET status = 'cancelled',
             finished_at = ?2,
             cancel_reason = 'remediation tombstoned'
         WHERE work_item_id = ?1
           AND status IN ('queued', 'ready', 'waiting_dependency', 'claimed')",
        params![task_id, now],
    )?;
    if crate::terminal_run_closure::enabled(tx)? {
        for id in execution_ids {
            let execution = query_execution(tx, &id)?.context("cancelled remediation execution disappeared")?;
            crate::terminal_run_closure::close_open_runs(tx, &execution)?;
        }
    }
    Ok(())
}

fn increment_review_cycle_once_in_tx(
    tx: &rusqlite::Transaction<'_>,
    task_id: &str,
    last_reviewed_sha: Option<&str>,
) -> Result<()> {
    let sha = last_reviewed_sha.filter(|value| !value.is_empty());
    tx.execute(
        "UPDATE tasks
         SET review_cycle      = review_cycle + 1,
             last_reviewed_sha = ?2,
             updated_at        = ?3
         WHERE id = ?1
           AND deleted_at IS NULL
           AND (last_reviewed_sha IS NULL OR last_reviewed_sha != ?2)",
        params![task_id, sha, now_string()],
    )?;
    Ok(())
}

/// Record the head confirmed live by a verdict apply so the card follows the reviewed head,
/// including PRs outside the poller's full tier. The generation captured before the live fetch
/// fences this write against intervening status observations, even a force-push to a reviewed SHA.
/// Passing and pending CI belong to the previous head and are cleared; the poller probes reviewed
/// heads with unknown CI in full until current-head CI is known. Failure keeps its existing full
/// probe path so the next green observation also clears the CI failure badge.
fn record_live_pr_head_in_tx(
    tx: &rusqlite::Transaction<'_>,
    batch: &boss_protocol::ReviewBatch,
    live_head: &str,
    generation: i64,
) -> Result<()> {
    if live_head.is_empty() {
        return Ok(());
    }
    let changed = tx.execute(
        "UPDATE tasks
         SET ci_required_state = CASE WHEN ci_required_state = 'fail' THEN ci_required_state END,
             pr_head_sha       = ?2
         WHERE id = ?1
           AND deleted_at IS NULL
           AND COALESCE(pr_head_sha, '') != ?2
           AND pr_head_observation_generation = ?3",
        params![batch.cycle_root_id, live_head, generation],
    )?;
    if changed > 0 {
        tracing::info!(
            cycle_root_id = %batch.cycle_root_id,
            batch_id = %batch.id,
            pr_head_sha = %live_head,
            "review-verdict apply: recorded the live PR head the verdict was confirmed against",
        );
    }
    Ok(())
}

fn advance_cycle_root_to_in_review_in_tx(
    pending: &mut PendingEvents,
    tx: &rusqlite::Transaction<'_>,
    task_id: &str,
    now: &str,
) -> Result<()> {
    let status_and_block: Option<(String, Option<String>)> = tx
        .query_row(
            "SELECT status, blocked_reason FROM tasks WHERE id = ?1 AND deleted_at IS NULL",
            params![task_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((status_before, blocked_reason)) = status_and_block else {
        return Ok(());
    };
    if matches!(status_before.as_str(), "done" | "archived" | "in_review") {
        return Ok(());
    }
    // incident-002 postmortem gate: a cycle root held `blocked:
    // deletion_signoff` (see `pr_flow::DELETION_SIGNOFF_BLOCKED_REASON` and
    // `conflict_ladder.rs`) is pending explicit operator sign-off — this
    // async apply path must not silently release that hold by advancing the
    // task to `in_review` and clearing `blocked_reason`.
    if blocked_reason.as_deref() == Some(crate::pr_flow::DELETION_SIGNOFF_BLOCKED_REASON) {
        return Ok(());
    }
    let changed = crate::task_status_audit::execute(
        tx,
        "advance_cycle_root_to_in_review_in_tx",
        "engine",
        "UPDATE tasks
         SET status            = 'in_review',
             updated_at        = ?2,
             last_status_actor = 'engine',
             blocked_reason    = NULL,
             blocked_attempt_id = NULL
         WHERE id = ?1
           AND deleted_at IS NULL
           AND status NOT IN ('done', 'archived', 'in_review')
           AND (blocked_reason IS NULL OR blocked_reason != ?3)",
        params![task_id, now, crate::pr_flow::DELETION_SIGNOFF_BLOCKED_REASON],
    )?;
    if changed == 0 {
        return Ok(());
    }
    cascade_dependents_after_prereq_status_change(pending, tx, task_id, "in_review", now)?;
    Ok(())
}

/// Advance every `revision` task under `cycle_root_id` that is held `active`
/// pending exactly the push this batch reviewed, to `in_review`.
///
/// A revision never opens its own PR: `pr_flow.rs`'s `PendingReview`
/// completion target holds it in whatever status it was already in (with
/// the cycle root's `pr_url` stamped onto it so the reviewer/operator can
/// find it) while the automated reviewer runs. Once this batch's verdict
/// lands, that hold must release — otherwise the revision sits in Doing
/// forever with no live worker and no way to reach Review on its own.
///
/// Identified by SHA, never by heuristic (task name, PR number, or reviewer
/// *start* timing are all explicitly forbidden): the revision's own
/// terminal `revision_implementation` execution must have stamped
/// `revision_stop_contributed_head` equal to `target_sha`, the exact head
/// this batch reviewed. A revision already superseded by a later push
/// before this verdict landed has a different contributed head and is
/// correctly left alone — a verdict for its own (later) push will advance
/// it instead. Admission can also record a later head on a superseded
/// revision (see `review_batches::record_awaited_review_head_in_tx`), which
/// re-points it at that later push. Several revisions can be held for the
/// same head, and all of them advance. A no-op (not an error) when no such
/// revision exists: most
/// batches review a chain root's own push, with no revision involved at
/// all.
pub fn advance_held_revision_after_verdict_in_tx(
    pending: &mut PendingEvents,
    tx: &rusqlite::Transaction<'_>,
    cycle_root_id: &str,
    target_sha: &str,
    now: &str,
    require_gate_passing_verdict: bool,
) -> Result<()> {
    // Every revision held for this head: admission can point more than one
    // at it (see `review_batches::record_awaited_review_head_in_tx`).
    let held = crate::held_revision_release::held_revision_ids_for_head_in_tx(tx, cycle_root_id, target_sha)?;
    for revision_id in held {
        let advanced = if require_gate_passing_verdict {
            WorkDb::advance_pending_review_task_to_in_review_with_verdict_source_in_tx(
                tx,
                &revision_id,
                cycle_root_id,
                now,
            )?
        } else {
            WorkDb::advance_held_pending_review_task_to_in_review_in_tx(tx, &revision_id, now)?
        };
        if advanced {
            cascade_dependents_after_prereq_status_change(pending, tx, &revision_id, "in_review", now)?;
            // The review this revision was held for has reached its verdict,
            // so a marker saying its admission is still deferred is stale.
            // Cleared with the release, in the same transaction, rather than
            // on a later pass of the deferred-admission sweep.
            crate::resolve_attention_kind_in_tx(tx, &revision_id, crate::PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND)?;
        }
    }
    // Log every revision left held `active`, raise an attention item on any
    // with no recorded head, and reconcile any open item on revisions that are
    // no longer unplaceable.
    crate::held_revision_release::report_revisions_left_held_in_tx(
        tx,
        cycle_root_id,
        target_sha,
        crate::held_revision_release::HeldRevisionDecision::VerdictApplied,
    )
}

#[doc(hidden)]
mod test_support {
    use super::*;

    #[work_db_boundary::instrument]
    impl WorkDb {
        #[doc(hidden)]
        /// Test convenience returning only the remediation id. Production callers
        /// must consume the reporting result, including committed attentions.
        pub fn apply_observed_review_verdict_proposal(
            &self,
            proposal_id: &str,
            pr_checker: &dyn PrStateChecker,
            observation: ReviewVerdictObservation,
        ) -> Result<Option<String>> {
            Ok(self
                .apply_observed_review_verdict_proposal_reporting(proposal_id, pr_checker, observation)?
                .remediation_id)
        }

        #[doc(hidden)]
        pub fn test_apply_observed_review_verdict_proposal_before_commit(
            &self,
            proposal_id: &str,
            pr_checker: &dyn PrStateChecker,
            observation: ReviewVerdictObservation,
            before_commit: impl FnOnce(),
        ) -> Result<Option<String>> {
            Ok(self
                .apply_observed_review_verdict_proposal_inner(
                    proposal_id,
                    pr_checker,
                    observation,
                    ReviewVerdictApplyPolicy::default(),
                    boss_engine_storage_values::pool_policy::DEFAULT_MAX_REVIEW_CYCLES,
                    before_commit,
                )?
                .remediation_id)
        }

        #[doc(hidden)]
        pub fn test_tombstone_orphaned_remediation(&self, task_id: &str) -> Result<()> {
            let mut conn = self.connect()?;
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            tombstone_orphaned_remediation_in_tx(&tx, task_id, &now_string())?;
            tx.commit()?;
            Ok(())
        }
    }
}

#[cfg(test)]
mod scope_tombstone_tests {
    use super::*;
    use crate::test_support::{create_test_chore_manual, create_test_product, open_db};

    #[test]
    fn tombstoned_remediation_closes_prior_run_in_the_same_transaction() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let task = create_test_chore_manual(&db, product.id, "obsolete remediation");
        let execution = crate::test_support::create_ready_chore_execution(&db, task.id.clone());
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO work_runs(id, execution_id, agent_id, status, created_at, started_at)
            VALUES ('old-attempt', ?1, 'worker', 'active', '100', '100')",
                [&execution.id],
            )
            .unwrap();
        for commit in [false, true] {
            let mut conn = db.connect().unwrap();
            let tx = conn.transaction().unwrap();
            tombstone_orphaned_remediation_in_tx(&tx, &task.id, "200").unwrap();
            let run = crate::query_run(&tx, "old-attempt").unwrap().unwrap();
            assert_eq!(run.status, "cancelled");
            assert_eq!(run.finished_at.as_deref(), Some("200"));
            assert_eq!(
                crate::query_execution(&tx, &execution.id).unwrap().unwrap().finished_at,
                run.finished_at
            );
            if commit {
                tx.commit().unwrap();
                drop(conn);
                assert_eq!(
                    db.list_runs(&execution.id).unwrap()[0].finished_at.as_deref(),
                    Some("200")
                );
            } else {
                tx.rollback().unwrap();
                drop(conn);
                assert_eq!(db.get_execution(&execution.id).unwrap().status, ExecutionStatus::Ready);
                assert!(db.list_runs(&execution.id).unwrap()[0].finished_at.is_none());
            }
        }
    }

    #[test]
    fn terminal_run_closure_disabled_tombstones_remediation_without_closing_prior_run() {
        let (_dir, db) = open_db();
        db.set_metadata(boss_feature_flags::TERMINAL_RUN_CLOSURE_FLAG, "false")
            .unwrap();
        let product = create_test_product(&db);
        let task = create_test_chore_manual(&db, product.id, "obsolete remediation");
        let execution = crate::test_support::create_ready_chore_execution(&db, task.id.clone());
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO work_runs(id, execution_id, agent_id, status, created_at, started_at)
             VALUES ('old-attempt', ?1, 'worker', 'active', '100', '100')",
                [&execution.id],
            )
            .unwrap();
        let mut conn = db.connect().unwrap();
        let tx = conn.transaction().unwrap();
        tombstone_orphaned_remediation_in_tx(&tx, &task.id, "200").unwrap();
        tx.commit().unwrap();
        drop(conn);
        let terminal = db.get_execution(&execution.id).unwrap();
        assert_eq!(terminal.status, ExecutionStatus::Cancelled);
        assert_eq!(terminal.finished_at.as_deref(), Some("200"));
        let run = db.list_runs(&execution.id).unwrap().remove(0);
        assert_eq!(run.status, "active");
        assert!(run.finished_at.is_none());
    }

    #[test]
    fn orphaned_scope_decision_removes_metrics_and_suppression() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let root = create_test_chore_manual(&db, product.id, "review root");
        let finding: boss_pr_review::ConsolidatedFinding = serde_json::from_value(serde_json::json!({
            "id": "finding", "severity": "high", "category": "correctness", "confidence": "high",
            "file": "src/store.rs", "title": "Backfill stored rows", "detail": "Reconcile old data",
            "sources": ["claude-1"], "scope_expanding": true, "scope_reason": "A"
        }))
        .unwrap();
        let decision = db
            .raise_review_scope_gate_decision(
                &root,
                crate::review_scope_gate::ScopeDecisionRound {
                    cycle_root_id: &root.id,
                    proposal_id: "proposal-example",
                    holds_merge_intent: true,
                },
                42,
                "https://github.com/o/r/pull/42",
                &[finding],
            )
            .unwrap();
        assert_eq!(
            db.review_scope_stats(&Default::default())
                .unwrap()
                .totals
                .by_answer
                .unanswered,
            1
        );
        let mut conn = db.connect().unwrap();
        let tx = conn.transaction().unwrap();
        tombstone_orphaned_remediation_in_tx(&tx, &decision.0.id, &now_string()).unwrap();
        tx.commit().unwrap();
        drop(conn);
        assert_eq!(
            db.review_scope_stats(&Default::default())
                .unwrap()
                .totals
                .decisions_raised,
            0
        );
        assert!(
            crate::review_scope_gate::suppressed_keys_for_cycle(&db.connect().unwrap(), &root.id, None)
                .unwrap()
                .is_empty()
        );
        assert!(db.dropped_review_scope_findings(&root.id).unwrap().is_empty());
    }
}
