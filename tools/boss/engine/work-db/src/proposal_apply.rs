//! Apply pipeline for auto-apply worker-proposal kinds.
//!
//! Implementation task 5 of `worker-proposal-api-replace-fragile-worker-to-engine-seams.md`
//! ("Apply pipeline: auto-apply kinds") built a policy table plus
//! synchronous appliers for `attention`, `effort_escalation`, `blocked`, and
//! `deferred_scope` — each writing `work_attention_items` rows directly in
//! the submission transaction so a submitted proposal and its effect are
//! the same event.
//!
//! Implementation task 6 ("Apply pipeline: gated `followup_task` + verified
//! `automation_outcome` / `pr_created`") extends this same module:
//!
//! - `followup_task` stays [`ProposalApplyPolicy::Gated`] — task creation
//!   still requires the human batch-accept gesture
//!   ([`crate::attentions::action_attention_group`]) — but
//!   [`stage_followup_task_in_transaction`] runs unconditionally at
//!   submission (regardless of gating) to upsert the member into the
//!   originating task's `followup` attention group: "gated" means the
//!   *task* is gated, not the group membership the human needs to see it.
//! - `automation_outcome` and `pr_created` flip to
//!   [`ProposalApplyPolicy::AutoApply`], with real appliers below.
//!
//! [`apply_policy`] is a plain code table, not a DB row or feature flag: per
//! the design's risk note ("If auto-applied attention proposals get noisy,
//! the policy table can flip that kind to gated without schema change"),
//! flipping a kind's disposition is a one-line code change here, not a
//! migration.
//!
//! [`apply_in_transaction`] runs inside [`WorkDb::submit_worker_proposal`]'s
//! existing `Immediate` transaction, so the produced row commits or rolls
//! back together with the `worker_proposals` row it is `applied_ref`-linked
//! from — "proposal accepted" and "effect exists" are the same commit.
//! Unlike task 5's appliers (which always succeed once their payload
//! deserializes), `automation_outcome` and `pr_created` can legitimately
//! *refuse* a syntactically-valid payload — a provenance mismatch, a wrong
//! repo, a branch that doesn't match the execution — which is a normal
//! policy judgment, not an engine fault. [`ApplyDecision::Rejected`] carries
//! that refusal's reason back to [`WorkDb::submit_worker_proposal`], which
//! stores it as `state = 'rejected'` / `decision_reason`, distinct from an
//! `Err` (a genuine storage failure).
//!
//! `deferred_scope`'s second effect (the durable audit line appended to the
//! work item's description) is the one exception to "everything happens in
//! the transaction": appending it requires [`WorkDb::update_work_item`],
//! which dispatches through product/project/task-specific update paths
//! (event publication, audit capture, …) far too heavy to fold into this
//! transaction, and doing so would try to re-lock `WorkDb`'s single shared
//! connection from inside the transaction that already holds it — a
//! guaranteed deadlock (see [`WorkDb::connect`]'s own docs). So that line is
//! appended best-effort just after the transaction commits, treating an
//! audit-line write failure as non-fatal.

use rusqlite::{OptionalExtension, Transaction};

use super::automations::query_automation;
use super::*;
use crate::effort_escalation_release::{EFFORT_ESCALATION_REF, EFFORT_RELEASE_AT_STORED_REF};
use crate::event_publish::PendingEvents;
use boss_engine_storage_values::attention_kinds::{
    EFFORT_ESCALATION_MAX_NOTICE_ATTENTION_KIND, RUN_UNDECLARED_ATTENTION_KIND, WORKER_BLOCKED_ATTENTION_KIND,
    WORKER_ESCALATION_ATTENTION_KIND,
};
use boss_protocol::{
    Attention, AttentionGroup, AttentionProposalPayload, AutomationOutcomeProposalPayload, BlockedProposalPayload,
    CreateAttentionInput, CreateAttentionItemInput, DeferredScopeCategory, DeferredScopeProposalPayload,
    EffortEscalationProposalPayload, FollowupTaskProposalPayload, PrCreatedProposalPayload, ProposalKind,
    ReviewBatchMemberRole, ReviewBatchMemberStatus, ReviewBatchStatus, ReviewReportProposalPayload,
    ReviewVerdictProposalPayload, RunDoneProposalPayload, WaitProposalPayload,
};

/// `work_attention_items.kind` for an `attention` proposal that did not
/// specify its own `attention_kind`. Declared in storage-values so it is
/// registered with the other attention kinds.
pub use boss_engine_storage_values::attention_kinds::ATTENTION_PROPOSAL_DEFAULT_KIND;

/// Whether [`apply_in_transaction`] runs synchronously at submission
/// (`AutoApply`), the proposal stays `proposed` for a later/human
/// disposition path (`Gated`), or staging runs at submission but the
/// proposal remains `proposed` until a later reconciler applies the
/// effect (`Async`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProposalApplyPolicy {
    AutoApply,
    Gated,
    /// Staged at submission (validation + member bookkeeping) but the
    /// proposal stays `proposed` until a later reconciler applies the
    /// effect. Used by `review_verdict` because application probes GitHub
    /// and may create a remediation work item — that must not block the
    /// submission socket.
    Async,
    /// A progression verb: it is scope-checked against the calling run's
    /// neighbourhood and applied by `WorkDb::submit_progression_verb` in its own
    /// transaction, never by the generic pipeline.
    Scoped,
}

/// The policy table. Exhaustive match: adding a `ProposalKind` variant is a
/// compile error here until this function says what its default disposition
/// is, mirroring the exhaustive-match discipline `ProposalKind` itself
/// documents (design §"Data model": "adding a kind is an engine change").
pub fn apply_policy(kind: ProposalKind) -> ProposalApplyPolicy {
    match kind {
        ProposalKind::Attention
        | ProposalKind::EffortEscalation
        | ProposalKind::Blocked
        | ProposalKind::DeferredScope
        | ProposalKind::AutomationOutcome
        | ProposalKind::PrCreated
        | ProposalKind::ProjectPlan
        | ProposalKind::ReviewGuide
        | ProposalKind::ReviewReport
        | ProposalKind::FindingDisposition
        | ProposalKind::FindingDecision
        | ProposalKind::MergeIntentReview
        | ProposalKind::ReviewOutcomes
        | ProposalKind::RunDone
        | ProposalKind::Wait => ProposalApplyPolicy::AutoApply,
        // Staged at submission (member reported, batch → applying) but the
        // proposal stays `proposed` until the verdict reconciler records
        // the durable batch verdict and its clean/remediation result.
        ProposalKind::ReviewVerdict => ProposalApplyPolicy::Async,
        // Gated by design: task creation from a followup proposal always
        // requires the human batch-accept gesture
        // (`WorkDb::action_attention_group`). See
        // `stage_followup_task_in_transaction` for what *does* still happen
        // synchronously at submission for this kind despite being gated.
        ProposalKind::FollowupTask => ProposalApplyPolicy::Gated,
        ProposalKind::Revise
        | ProposalKind::SupersedeRevision
        | ProposalKind::Precursor
        | ProposalKind::Depend
        | ProposalKind::Undepend
        | ProposalKind::Redispatch
        | ProposalKind::ClearSignal
        | ProposalKind::ArchiveRevision
        | ProposalKind::Unblock => ProposalApplyPolicy::Scoped,
    }
}

/// `effort_matched_rule` value stamped when the engine auto-applies a
/// worker's `effort_escalation` proposal.
pub const WORKER_ESCALATION_MATCHED_RULE: &str = "worker escalation";

/// What a successful (accepted) [`apply_in_transaction`] call produced.
#[derive(Debug, Default, bon::Builder)]
#[builder(on(String, into))]
pub struct ApplyOutcome {
    /// Id of the row the apply produced — stamped onto the proposal's
    /// `applied_ref` column in the same transaction. `None` for an outcome
    /// that legitimately produces no row (`automation_outcome`'s `skip`
    /// arm: there is nothing to point `applied_ref` at).
    pub applied_ref: Option<String>,
    /// Optional human-readable message stamped onto `worker_proposals.decision_reason`
    /// for an `applied` proposal (e.g. telling the worker that an escalated
    /// effort level applies on next dispatch).
    pub decision_reason: Option<String>,
    /// `deferred_scope` only: the durable audit line to append to the work
    /// item's description once the transaction has committed (see the
    /// module doc for why this can't happen inside the transaction itself).
    pub post_commit_audit_line: Option<String>,
    /// `review_report`/`review_verdict` only: what
    /// [`advance_review_batch_quorum_best_effort`] decided while applying
    /// this proposal, when it decided anything (`None` on a best-effort
    /// failure, which is already logged loudly there, or for every other
    /// kind). Threaded out to [`super::SubmitWorkerProposalOutcome`] so its
    /// caller can `kick_scheduler()` on `SupervisorDispatched` — the report-
    /// acceptance dispatch path commits inside this same transaction and has
    /// no publisher of its own, unlike `finalize_passes.rs`'s member-failure
    /// dispatch, which does.
    pub review_batch_quorum_outcome: Option<super::ReviewBatchQuorumOutcome>,
    /// Board events staged while applying, typically a quorum-failure
    /// cascade. The submission transaction publishes them with its commit.
    #[builder(default)]
    pub pending_events: PendingEvents,
    /// Present only when `effort_escalation` auto-applied synchronously
    /// (`auto_apply_effort_escalation` enabled).
    pub effort_escalation_applied: Option<super::proposals::AppliedEffortEscalation>,
}

/// What [`apply_in_transaction`] decided for an `AutoApply` kind: either it
/// produced an effect ([`ApplyOutcome`]), or a policy check refused a
/// syntactically-valid payload — a provenance mismatch, a wrong repo, a
/// non-matching branch. Distinct from `Err`: a rejection is an expected,
/// typed disposition the worker is meant to see via `boss propose --list`,
/// not an engine fault.
#[derive(Debug)]
pub enum ApplyDecision {
    Applied(ApplyOutcome),
    /// Human-readable reason, stored verbatim as the proposal's
    /// `decision_reason`.
    Rejected(String),
    /// Staging succeeded; the proposal remains `proposed` until a later
    /// reconciler applies the effect. Only [`ProposalApplyPolicy::Async`]
    /// kinds return this.
    Staged(ApplyOutcome),
}

/// Call-site extras for [`apply_in_transaction`] that would otherwise
/// overflow clippy's argument cap. `flags` carries the caller's composed
/// feature flags because [`apply_in_transaction`] has no `FeatureFlagsStore`
/// of its own to query.
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct ApplyTransactionContext<'a> {
    pub verified_ci: Option<&'a super::queue_ci_success::VerifiedQueueCi>,
    pub prepared_guide: Option<&'a Result<super::review_guide_submission::PreparedGuide>>,
    pub question_worker: Option<&'a super::stuck_report::QuestionWorkerObservation>,
    pub flags: super::proposals::ProposalApplyFlags,
    pub preserved_attentions: &'a mut Vec<(boss_protocol::Attention, boss_protocol::AttentionGroup)>,
}

/// Auto-apply `kind` inside `tx` — the same transaction
/// [`WorkDb::submit_worker_proposal`] inserts the `worker_proposals` row in.
/// Only called for kinds whose [`apply_policy`] is
/// [`ProposalApplyPolicy::AutoApply`]; `payload_json` is the already-
/// validated, canonically-serialised payload stored on the row. A review
/// report mutates it in place with engine-owned leaf finding ids so the
/// inserted row matches the ids shown to the supervisor. `proposal_id`
/// is the id already allocated for the row this call's outcome will be
/// stamped onto (allocated by the caller before this runs, so appliers that
/// need to reference their own proposal — e.g. to supersede a predecessor —
/// have it available before the `INSERT`).
pub(super) fn apply_in_transaction(
    tx: &Transaction<'_>,
    execution_id: &str,
    payload_json: &mut String,
    kind: ProposalKind,
    proposal_id: &str,
    ctx: ApplyTransactionContext<'_>,
) -> Result<ApplyDecision> {
    match kind {
        ProposalKind::Attention => apply_attention(tx, execution_id, payload_json).map(ApplyDecision::Applied),
        ProposalKind::EffortEscalation => {
            apply_effort_escalation(tx, execution_id, payload_json, proposal_id, ctx.flags)
        }
        ProposalKind::Blocked => apply_blocked(
            tx,
            execution_id,
            payload_json,
            proposal_id,
            ctx.flags.background_coordinator,
        )
        .map(ApplyDecision::Applied),
        ProposalKind::DeferredScope => apply_deferred_scope(
            tx,
            execution_id,
            proposal_id,
            payload_json,
            ctx.flags,
            ctx.preserved_attentions,
        ),
        ProposalKind::AutomationOutcome => apply_automation_outcome(tx, execution_id, payload_json, proposal_id),
        ProposalKind::PrCreated => apply_pr_created(tx, execution_id, payload_json, ctx.flags),
        ProposalKind::ProjectPlan => super::project_plans::apply_project_plan(
            tx,
            execution_id,
            payload_json,
            proposal_id,
            &now_string(),
            ctx.flags,
        ),
        ProposalKind::ReviewGuide => super::review_guide_submission::accept(
            tx,
            execution_id,
            ctx.prepared_guide.context("missing prepared guide")?,
        ),
        ProposalKind::ReviewOutcomes => anyhow::bail!("review outcomes require verified submission"),
        ProposalKind::ReviewReport => apply_review_report(tx, execution_id, payload_json, proposal_id),
        ProposalKind::FindingDisposition => {
            let decision =
                super::finding_dispositions::apply_finding_disposition(tx, execution_id, payload_json, proposal_id)?;
            if !ctx.flags.deferred_scope_classified_routing && matches!(decision, ApplyDecision::Applied(_)) {
                let execution = crate::query_execution(tx, execution_id)?.context("missing disposition execution")?;
                super::finding_confirmation::ensure_scope_followups_in_tx(tx, None, &execution.work_item_id)?;
            }
            Ok(decision)
        }
        ProposalKind::FindingDecision => Ok(ApplyDecision::Rejected(
            "this run is not a finding-decision run".to_owned(),
        )),
        ProposalKind::MergeIntentReview => Ok(ApplyDecision::Rejected(
            "this run is not a merge-intent review run".to_owned(),
        )),
        ProposalKind::RunDone => apply_run_done(tx, execution_id, payload_json, proposal_id, ctx),
        ProposalKind::Wait => apply_wait(tx, execution_id, payload_json, proposal_id).map(ApplyDecision::Applied),
        ProposalKind::ReviewVerdict => apply_review_verdict(tx, execution_id, payload_json, proposal_id),
        ProposalKind::FollowupTask => anyhow::bail!(
            "no applier for `followup_task`; it stages via \
             stage_followup_task_in_transaction and remains Gated for human acceptance"
        ),
        ProposalKind::Revise
        | ProposalKind::SupersedeRevision
        | ProposalKind::Precursor
        | ProposalKind::Depend
        | ProposalKind::Undepend
        | ProposalKind::Redispatch
        | ProposalKind::ClearSignal
        | ProposalKind::ArchiveRevision
        | ProposalKind::Unblock => anyhow::bail!(
            "`{kind}` is a progression verb; it is applied by `submit_progression_verb`, not the generic pipeline"
        ),
    }
}

/// Accept a report only into the review-batch member that owns this reviewer
/// execution. The report body remains on the immutable proposal row; the
/// member stores that proposal id as its durable pointer. Execution retention
/// excludes owners of accepted reports, preserving the proposal row from its
/// otherwise-cascading execution delete.
fn apply_review_report(
    tx: &Transaction<'_>,
    execution_id: &str,
    payload_json: &mut String,
    proposal_id: &str,
) -> Result<ApplyDecision> {
    let mut payload: ReviewReportProposalPayload = serde_json::from_str(payload_json)?;
    let mut report: boss_pr_review::ReviewerReport = serde_json::from_value(payload.report.clone())?;
    let member = tx
        .query_row(
            "SELECT members.id, members.status, members.report_proposal_id,
                    batches.pr_url, batches.target_sha, batches.phase, members.role,
                    batches.single_reviewer
             FROM pr_review_batch_members AS members
             JOIN pr_review_batches AS batches ON batches.id = members.batch_id
             WHERE members.execution_id = ?1 AND members.batch_id = ?2",
            rusqlite::params![execution_id, payload.batch_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, bool>(7)?,
                ))
            },
        )
        .optional()?;
    // The WHERE clause already filters on `members.batch_id = ?2`
    // (`payload.batch_id`), so a returned row's batch membership is
    // guaranteed to match by construction — no separate mismatch check is
    // needed or possible here.
    let Some((member_id, status, existing_report, pr_url, target_sha, phase, role, single_reviewer)) = member else {
        return Ok(ApplyDecision::Rejected(format!(
            "this execution is not a member of review batch `{}`",
            payload.batch_id
        )));
    };
    if single_reviewer {
        return Ok(ApplyDecision::Rejected(format!(
            "review batch `{}` is a single-reviewer batch; submit its verdict directly via \
             `boss propose review-verdict` rather than `review-report`",
            payload.batch_id
        )));
    }
    if payload.target_sha != target_sha {
        return Ok(ApplyDecision::Rejected(
            "submitted target SHA does not match batch target".to_owned(),
        ));
    }
    if report.batch_id != payload.batch_id
        || report.target_sha != target_sha
        || report.pr_url != pr_url
        || report.phase.as_str() != phase
    {
        return Ok(ApplyDecision::Rejected(
            "review report identity does not match its persisted batch target".to_owned(),
        ));
    }
    if let Some(existing_report) = existing_report {
        return Ok(ApplyDecision::Rejected(format!(
            "review batch member `{member_id}` already accepted report proposal `{existing_report}`",
        )));
    }
    let status: ReviewBatchMemberStatus = status.parse().map_err(anyhow::Error::msg)?;
    if !matches!(
        status,
        ReviewBatchMemberStatus::Pending | ReviewBatchMemberStatus::Running
    ) {
        return Ok(ApplyDecision::Rejected(format!(
            "review batch member `{member_id}` cannot accept a report while status is `{status}`",
        )));
    }

    let role: ReviewBatchMemberRole = role.parse().map_err(anyhow::Error::msg)?;
    let source = boss_pr_review::SupervisorSourceRole::from_member_role(role)
        .context("only leaf reviewers can submit reports")?;
    report.assign_finding_ids(source);
    payload.report = serde_json::to_value(report)?;
    *payload_json = serde_json::to_string(&payload)?;

    let now = now_string();
    tx.execute(
        "UPDATE pr_review_batch_members
         SET status = ?1, report_proposal_id = ?2, terminal_at = ?3, updated_at = ?3
         WHERE id = ?4",
        rusqlite::params![ReviewBatchMemberStatus::Reported.as_str(), proposal_id, now, member_id],
    )?;
    let mut pending = PendingEvents::new();
    let quorum_outcome = advance_review_batch_quorum_best_effort(tx, &mut pending, execution_id, &payload.batch_id);
    Ok(ApplyDecision::Applied(ApplyOutcome {
        applied_ref: Some(member_id),
        review_batch_quorum_outcome: quorum_outcome,
        pending_events: pending,
        ..ApplyOutcome::default()
    }))
}

/// Check whether accepting a leaf report or a supervisor verdict just settled
/// this batch's quorum, inside the same transaction the acceptance itself
/// committed in. Best-effort: a failure here must never roll back (or even
/// fail) the report/verdict acceptance that already succeeded — it is logged
/// loudly instead, since nothing else is guaranteed to retry this exact
/// transition (unlike a leaf's exhausted retry, which the recovery sweep
/// revisits on its own schedule).
fn advance_review_batch_quorum_best_effort(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    execution_id: &str,
    batch_id: &str,
) -> Option<super::ReviewBatchQuorumOutcome> {
    let registry = boss_engine_driver::DriverRegistry::default();
    match super::review_batches::try_advance_review_batch_quorum_in_tx(tx, batch_id, &registry, pending) {
        Ok(outcome) => Some(outcome),
        Err(error) => {
            tracing::error!(
                execution_id,
                batch_id,
                ?error,
                "accepted a review-batch report/verdict, but the quorum advance that should follow it failed; \
                 the batch may now be stuck until a human intervenes",
            );
            None
        }
    }
}

/// Stage a batch's verdict — the pre-merge supervisor's consolidated
/// verdict, or a post-merge batch's sole reviewer's own verdict. Verifies
/// the submitting execution owns the role entitled to submit one for this
/// batch's phase, that the verdict's identity matches the persisted batch,
/// then marks that member reported and hands off to
/// [`try_advance_review_batch_quorum_in_tx`] to move the batch to
/// `applying`. The proposal itself stays `proposed` until
/// [`super::review_verdict_apply`] records the durable batch verdict and
/// its clean/remediation result — application probes GitHub and may create
/// a work item, so it must not run inside the submission transaction.
///
/// Each batch member submits at most one verdict. Its acknowledgement is
/// delivered before the member is torn down, so a corrected submission from
/// the same worker cannot be accepted after that durable handoff; subsequent
/// verdicts are rejected rather than leaving an unreachable correction path.
fn apply_review_verdict(
    tx: &Transaction<'_>,
    execution_id: &str,
    payload_json: &str,
    proposal_id: &str,
) -> Result<ApplyDecision> {
    let payload: ReviewVerdictProposalPayload = serde_json::from_str(payload_json)?;
    let verdict: boss_pr_review::SupervisorVerdict = serde_json::from_value(payload.verdict.clone())?;
    let member = tx
        .query_row(
            "SELECT members.id, members.role, members.status, members.report_proposal_id,
                    batches.status, batches.pr_url, batches.target_sha, batches.phase,
                    batches.final_verdict_proposal_id, batches.single_reviewer
             FROM pr_review_batch_members AS members
             JOIN pr_review_batches AS batches ON batches.id = members.batch_id
             WHERE members.execution_id = ?1 AND members.batch_id = ?2",
            rusqlite::params![execution_id, payload.batch_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, Option<String>>(8)?,
                    row.get::<_, bool>(9)?,
                ))
            },
        )
        .optional()?;
    let Some((
        member_id,
        role,
        status,
        existing_verdict,
        batch_status,
        pr_url,
        target_sha,
        phase,
        _final_verdict_proposal_id,
        single_reviewer,
    )) = member
    else {
        return Ok(ApplyDecision::Rejected(format!(
            "this execution is not a member of review batch `{}`",
            payload.batch_id
        )));
    };
    let role: ReviewBatchMemberRole = role.parse().map_err(anyhow::Error::msg)?;
    // A multi-leaf pre-merge batch's verdict comes from its consolidating
    // supervisor once leaves settle (`supervising`). A post-merge batch or a
    // single-reviewer pre-merge batch has no leaf/supervisor split — its sole
    // reviewer submits the verdict directly while the batch is `collecting`.
    let awaiting_status = match role {
        ReviewBatchMemberRole::Supervisor => ReviewBatchStatus::Supervising,
        ReviewBatchMemberRole::PostMergeReviewer => ReviewBatchStatus::Collecting,
        ReviewBatchMemberRole::ClaudeReviewer | ReviewBatchMemberRole::AgyReviewer if single_reviewer => {
            ReviewBatchStatus::Collecting
        }
        _ => {
            return Ok(ApplyDecision::Rejected(format!(
                "review batch member `{member_id}` is a `{role}`, which never submits a review-verdict \
                 directly; only the batch's supervisor, a solo post-merge reviewer, or a single-reviewer \
                 pre-merge member may",
            )));
        }
    };
    if batch_status != awaiting_status.as_str() {
        return Ok(ApplyDecision::Rejected(format!(
            "review batch `{}` is `{batch_status}`, not `{awaiting_status}`; a verdict can only be accepted \
             while the batch is awaiting one",
            payload.batch_id
        )));
    }
    if verdict.batch_id != payload.batch_id
        || verdict.target_sha != target_sha
        || verdict.pr_url != pr_url
        || verdict.phase.as_str() != phase
    {
        return Ok(ApplyDecision::Rejected(
            "verdict identity does not match its persisted batch target".to_owned(),
        ));
    }
    if let Some(existing_verdict) = &existing_verdict {
        return Ok(ApplyDecision::Rejected(format!(
            "review batch member `{member_id}` already accepted verdict proposal `{existing_verdict}`",
        )));
    }
    let status: ReviewBatchMemberStatus = status.parse().map_err(anyhow::Error::msg)?;
    if !matches!(
        status,
        ReviewBatchMemberStatus::Pending | ReviewBatchMemberStatus::Running
    ) {
        return Ok(ApplyDecision::Rejected(format!(
            "review batch member `{member_id}` cannot accept a verdict while status is `{status}`",
        )));
    }
    if let Some(reason) = review_verdict_unknown_source_reason(tx, &payload.batch_id, &verdict, single_reviewer)? {
        return Ok(ApplyDecision::Rejected(reason));
    }

    let now = now_string();
    tx.execute(
        "UPDATE pr_review_batch_members
         SET status = ?1, report_proposal_id = ?2, terminal_at = ?3, updated_at = ?3
         WHERE id = ?4",
        rusqlite::params![ReviewBatchMemberStatus::Reported.as_str(), proposal_id, now, member_id],
    )?;
    let mut pending = PendingEvents::new();
    let quorum_outcome = advance_review_batch_quorum_best_effort(tx, &mut pending, execution_id, &payload.batch_id);
    supersede_other_undecided_review_verdicts(tx, &payload.batch_id, proposal_id, &now)?;
    Ok(ApplyDecision::Staged(ApplyOutcome {
        review_batch_quorum_outcome: quorum_outcome,
        pending_events: pending,
        ..ApplyOutcome::default()
    }))
}

/// A newer verdict supersedes any earlier undecided verdict for the same
/// batch, not only the member's own prior proposal. The newest submission
/// remains `proposed` until the reconciler lands.
fn supersede_other_undecided_review_verdicts(
    tx: &Transaction<'_>,
    batch_id: &str,
    new_proposal_id: &str,
    now: &str,
) -> Result<()> {
    tx.execute(
        "UPDATE worker_proposals
         SET state = 'superseded', decided_by = 'policy', decided_at = ?1,
             decision_reason = 'superseded by a newer review_verdict (' || ?2 || ') for the same batch'
         WHERE kind = 'review_verdict'
           AND state = 'proposed'
           AND id <> ?2
           AND json_extract(payload_json, '$.batch_id') = ?3",
        rusqlite::params![now, new_proposal_id, batch_id],
    )?;
    Ok(())
}

/// Every leaf citation in the verdict must resolve against this batch's
/// accepted leaf reports, and the verdict must account for every leaf
/// finding. A supervisor may not invent a source the batch never accepted
/// (including a missing role in a degraded two-of-three quorum), cite a leaf
/// finding id no report contains, or leave a leaf finding unmentioned: each
/// leaf finding must be merged into a consolidated finding's `sources` or
/// listed in `rejected` with a reason. Omissions are rejected, never treated
/// as implicit rejections.
///
/// Does not apply to a post-merge verdict: that batch has no leaf members to
/// corroborate against — its sole reviewer's `sources` entry names the
/// model that produced the finding, not a claim of independent corroboration
/// from a separately-reported leaf.
fn review_verdict_unknown_source_reason(
    tx: &Transaction<'_>,
    batch_id: &str,
    verdict: &boss_pr_review::SupervisorVerdict,
    single_reviewer: bool,
) -> Result<Option<String>> {
    let solo = single_reviewer || verdict.phase == boss_protocol::ReviewBatchPhase::PostMerge;
    let errors = verdict.structural_errors_with_solo(solo);
    if !errors.is_empty() {
        return Ok(Some(
            errors
                .iter()
                .map(|error| format!("verdict.{}: {}", error.path, error.message))
                .collect::<Vec<_>>()
                .join("; "),
        ));
    }
    if solo {
        if single_reviewer && !verdict.contradictions.is_empty() {
            return Ok(Some(
                "verdict.contradictions: a single-reviewer verdict has no second reviewer to contradict; \
                 `contradictions` must be empty"
                    .to_owned(),
            ));
        }
        return Ok(None);
    }
    let mut statement = tx.prepare(
        "SELECT role, report_proposal_id FROM pr_review_batch_members
         WHERE batch_id = ?1 AND status = 'reported'
           AND role IN ('agy_reviewer', 'claude_reviewer', 'codex_reviewer', 'grok_reviewer')
         ORDER BY role",
    )?;
    let reported: Vec<(String, Option<String>)> = statement
        .query_map(rusqlite::params![batch_id], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let reported_roles: std::collections::HashSet<&str> = reported.iter().map(|(role, _)| role.as_str()).collect();

    let role_citations = verdict.contradictions.iter().flat_map(|contradiction| {
        contradiction
            .positions
            .iter()
            .map(|position| &position.role)
            .chain(contradiction.resolved_in_favor_of.as_ref())
    });
    for role in role_citations {
        if !reported_roles.contains(role.member_role().as_str()) {
            return Ok(Some(format!(
                "verdict cites source `{role}` which has no accepted report in batch `{batch_id}`"
            )));
        }
    }
    let leaf_citations = verdict
        .findings
        .iter()
        .flat_map(|finding| finding.sources.iter())
        .chain(verdict.rejected.iter().map(|rejected| &rejected.leaf_finding_id));
    for id in leaf_citations {
        if let Some(role) = boss_pr_review::leaf_finding_role(id)
            && !reported_roles.contains(role.member_role().as_str())
        {
            return Ok(Some(format!(
                "verdict cites leaf finding `{id}` whose reviewer `{role}` has no accepted report in batch `{batch_id}`"
            )));
        }
    }

    // Use ids persisted at acceptance, exactly as shown in the supervisor
    // prompt. Historical reports remain unchanged and never get backfilled.
    let mut leaf_ids = Vec::new();
    for (_, proposal_id) in &reported {
        let Some(proposal_id) = proposal_id else {
            continue;
        };
        let payload_json: String = tx.query_row(
            "SELECT payload_json FROM worker_proposals WHERE id = ?1",
            rusqlite::params![proposal_id],
            |row| row.get(0),
        )?;
        let payload: ReviewReportProposalPayload = serde_json::from_str(&payload_json)
            .with_context(|| format!("parsing accepted review-report proposal {proposal_id} payload"))?;
        let report: boss_pr_review::ReviewerReport = serde_json::from_value(payload.report)
            .with_context(|| format!("parsing accepted review-report proposal {proposal_id} report body"))?;
        for finding in report.findings {
            let Some(id) = finding.id else {
                return Ok(Some(format!(
                    "accepted report `{proposal_id}` is legacy and has no leaf finding ids; do not retry this verdict. Stop and report blocked: a new review batch is required"
                )));
            };
            leaf_ids.push(id);
        }
    }
    let errors = verdict.accounting_errors(&leaf_ids);
    if errors.is_empty() {
        return Ok(None);
    }
    Ok(Some(
        errors
            .iter()
            .map(|error| format!("verdict.{}: {}", error.path, error.message))
            .collect::<Vec<_>>()
            .join("; "),
    ))
}

fn create_attention_item_row(
    tx: &Transaction<'_>,
    execution_id: &str,
    kind: &str,
    title: &str,
    body_markdown: String,
) -> Result<ApplyOutcome> {
    let input = CreateAttentionItemInput::builder()
        .execution_id(execution_id.to_owned())
        .kind(kind.to_owned())
        .title(title.to_owned())
        .body_markdown(body_markdown)
        .build();
    let item = crate::workitems::insert_attention_item_row(tx, &input)?;
    Ok(ApplyOutcome {
        applied_ref: Some(item.id),
        ..ApplyOutcome::default()
    })
}

/// `attention` proposals auto-apply straight to a `work_attention_items`
/// row — the same table generic detector-filed attentions land in.
fn apply_attention(tx: &Transaction<'_>, execution_id: &str, payload_json: &str) -> Result<ApplyOutcome> {
    let payload: AttentionProposalPayload =
        serde_json::from_str(payload_json).context("attention proposal payload_json did not deserialize")?;
    let kind = payload
        .attention_kind
        .unwrap_or_else(|| ATTENTION_PROPOSAL_DEFAULT_KIND.to_owned());
    create_attention_item_row(tx, execution_id, &kind, &payload.title, payload.body_markdown)
}

/// `effort_escalation` proposal applier.
///
/// When `auto_apply_effort_escalation` is `true` (default ON), the engine
/// applies the escalation synchronously in this transaction:
/// 1. Updates the work item's `effort_level` with provenance
///    (`effort_matched_rule = "worker escalation"`, `effort_reasons` set to
///    the worker's reason verbatim).
/// 2. Appends an `effort_escalations` audit row (recording original level,
///    new level, matched heuristic markers, and prior matched rule) and
///    stages an `effort_escalation_applied` engine-audit record.
/// 3. Automatic application stops at `large` when
///    `worker_effort_escalation_caps_at_large` is on (default). A request
///    for `max` is recorded on the proposal, files a prominent
///    `effort_escalation_max_notice` (distinct from `worker_escalation`, so
///    it surfaces without pausing auto-nudge or holding a worker slot),
///    leaves stored effort and the running execution unchanged, and tells
///    the worker only a human can set `max`. Turning that flag off restores
///    honouring worker `max` (update effort, notice, coordinator ingress,
///    and run release).
///    If stored effort is already at or above the request (and so above
///    the run's level), the cap flag also keeps stored effort and its
///    provenance untouched and still releases the run, so the successor
///    dispatches at the stored level. Flag off overwrites stored effort with
///    the requested level.
/// 4. Populates `decision_reason` telling the worker that an applied new
///    effort level takes effect on next dispatch and that this run is being
///    released, or that a `max` request was recorded without changing effort.
///
/// When `auto_apply_effort_escalation` is `false` (runtime kill switch),
/// preserves the prior behaviour: files an open `worker_escalation`
/// attention item that pauses the auto-nudge loop until acknowledged.
fn file_effort_escalation_attention(
    tx: &Transaction<'_>,
    execution_id: &str,
    payload: &EffortEscalationProposalPayload,
    proposal_id: &str,
    payload_json: &str,
    background_coordinator_enabled: bool,
) -> Result<ApplyOutcome> {
    let body = format!(
        "Worker proposed an effort escalation to `{level}`.\n\n\
         - execution: `{execution_id}`\n\n\
         Reason:\n\n{reason}\n\n\
         The auto-nudge \"produce a PR\" loop is paused for this execution while this item is \
         unresolved. Acking the worker (e.g. `bossctl probe`) resolves it and resumes normal \
         nudging.",
        level = payload.requested_level,
        reason = payload.reason,
    );
    let outcome = create_attention_item_row(
        tx,
        execution_id,
        WORKER_ESCALATION_ATTENTION_KIND,
        "Worker requested an effort escalation",
        body,
    )?;
    if background_coordinator_enabled {
        let ingress = crate::gatekeeper::ingress_live_signal_in_tx(
            tx,
            execution_id,
            Some(proposal_id),
            boss_protocol::GatekeeperTriggerKind::EffortEscalation,
            payload_json,
        )?;
        tracing::debug!(?ingress, execution_id, "gatekeeper ingress decision");
    }
    Ok(outcome)
}

/// Record a worker `max` request without changing stored effort or releasing
/// the run. `max` is human-only while `worker_effort_escalation_caps_at_large`
/// is on. Non-task work items have no stored effort row, so their notice
/// reports the execution's own level for both lines.
fn record_human_only_max_request(
    tx: &Transaction<'_>,
    execution: &boss_protocol::WorkExecution,
    payload: &EffortEscalationProposalPayload,
    proposal_id: &str,
    task: Option<&boss_protocol::Task>,
    current_level: Option<boss_protocol::EffortLevel>,
) -> Result<ApplyDecision> {
    let execution_id = execution.id.as_str();
    let work_item_id = task
        .map(|task| task.id.clone())
        .unwrap_or_else(|| execution.work_item_id.clone());
    let original_level = task
        .and_then(|task| task.effort_level)
        .or(current_level)
        .unwrap_or(boss_protocol::EffortLevel::Small);
    let run_level = current_level.unwrap_or(original_level);
    let label = task
        .map(|task| boss_protocol::short_id_label(task.short_id).unwrap_or_else(|| task.id.clone()))
        .unwrap_or_else(|| work_item_id.clone());
    let name = task
        .map(|task| task.name.clone())
        .unwrap_or_else(|| work_item_id.clone());
    let body = format!(
        "Worker requested `max` for `{label}` ({name}); this was not applied.\n\n\
         - work item: `{work_item_id}`\n\
         - execution: `{execution_id}`\n\
         - stored effort remains: `{original_level}`\n\
         - proposal: `{proposal_id}`\n\n\
         Reason (verbatim):\n\n{reason}\n\n\
         `max` can only be set by a human (app or `--effort max`). The request is \
         recorded here; the current run continues at `{run_level}`.",
        reason = payload.reason,
    );
    let input = CreateAttentionItemInput::builder()
        .execution_id(execution_id.to_owned())
        .kind(EFFORT_ESCALATION_MAX_NOTICE_ATTENTION_KIND.to_owned())
        .title(format!("Worker requested max for {label} (human-only; not applied)"))
        .body_markdown(body)
        .build();
    let notice = crate::workitems::insert_attention_item_row(tx, &input)?;
    let decision_reason = format!(
        "`max` can only be set by a human. This request was recorded and is visible \
         in the audit trail; the stored effort level stays `{original_level}` and this \
         run continues. Continue the work at the current level."
    );
    let mut pending_events = PendingEvents::new();
    pending_events.push_audit(
        "effort_escalation_max_human_only",
        serde_json::json!({
            "proposal_id": proposal_id,
            "execution_id": execution_id,
            "work_item_id": work_item_id,
            "product_id": task.map(|task| task.product_id.clone()),
            "original_level": original_level.as_str(),
            "requested_level": payload.requested_level.as_str(),
            "reason": payload.reason,
            "max_notice_id": notice.id,
        }),
    );
    Ok(ApplyDecision::Applied(ApplyOutcome {
        applied_ref: Some(notice.id),
        decision_reason: Some(decision_reason),
        pending_events,
        ..ApplyOutcome::default()
    }))
}

/// Accept an escalation that stored effort already covers. The request passed
/// the run-level check, so this execution is below the stored level: release it
/// for the successor to dispatch there, leaving stored effort and its
/// provenance untouched. No `effort_escalations` row is written, because
/// stored effort did not change.
fn release_at_stored_effort(
    tx: &Transaction<'_>,
    execution_id: &str,
    payload: &EffortEscalationProposalPayload,
    proposal_id: &str,
    payload_json: &str,
    task: &boss_protocol::Task,
    background_coordinator_enabled: bool,
) -> Result<ApplyDecision> {
    let stored_level = task.effort_level.unwrap_or(boss_protocol::EffortLevel::Small);
    let mut pending_events = PendingEvents::new();
    pending_events.push_audit(
        "effort_escalation_released_at_stored_level",
        serde_json::json!({
            "proposal_id": proposal_id,
            "execution_id": execution_id,
            "work_item_id": task.id,
            "product_id": task.product_id,
            "stored_level": stored_level.as_str(),
            "requested_level": payload.requested_level.as_str(),
            "reason": payload.reason,
        }),
    );
    if background_coordinator_enabled {
        let ingress = crate::gatekeeper::ingress_live_signal_in_tx(
            tx,
            execution_id,
            Some(proposal_id),
            boss_protocol::GatekeeperTriggerKind::EffortEscalation,
            payload_json,
        )?;
        tracing::debug!(?ingress, execution_id, "gatekeeper ingress decision");
    }
    Ok(ApplyDecision::Applied(ApplyOutcome {
        applied_ref: Some(next_id(EFFORT_RELEASE_AT_STORED_REF)),
        decision_reason: Some(format!(
            "Stored effort for this work item is already `{stored_level}`, at or above the \
             requested `{requested}`. Stored effort was not changed; this run is being released \
             so the work item can re-dispatch at `{stored_level}`.",
            requested = payload.requested_level,
        )),
        pending_events,
        ..ApplyOutcome::default()
    }))
}

fn apply_effort_escalation(
    tx: &Transaction<'_>,
    execution_id: &str,
    payload_json: &str,
    proposal_id: &str,
    flags: super::proposals::ProposalApplyFlags,
) -> Result<ApplyDecision> {
    let payload: EffortEscalationProposalPayload =
        serde_json::from_str(payload_json).context("effort_escalation proposal payload_json did not deserialize")?;
    let background_coordinator_enabled = flags.background_coordinator;
    let auto_apply_effort_escalation_enabled = flags.auto_apply_effort_escalation;

    let execution = query_execution(tx, execution_id).require("execution", execution_id)?;
    let task = query_task(tx, &execution.work_item_id)?;
    let is_generic_successor_kind =
        crate::effort_escalation_release::mints_generic_effort_escalation_successor(&execution.kind);
    let current_level = if is_generic_successor_kind {
        execution.effort_level.or_else(|| {
            task.as_ref()
                .map(|t| t.effort_level.unwrap_or(boss_protocol::EffortLevel::Small))
        })
    } else {
        execution.effort_level
    };
    if let Some(current_level) = current_level
        && payload.requested_level <= current_level
    {
        return Ok(ApplyDecision::Rejected(format!(
            "cannot escalate effort to `{requested}`: this execution is already running at `{current_level}`; continue the work",
            requested = payload.requested_level,
        )));
    }

    if !auto_apply_effort_escalation_enabled {
        return Ok(ApplyDecision::Applied(file_effort_escalation_attention(
            tx,
            execution_id,
            &payload,
            proposal_id,
            payload_json,
            background_coordinator_enabled,
        )?));
    }

    // Only implementation-style kinds read `tasks.effort_level` on their next
    // dispatch. Reviewers, guides, conflict-resolution and CI-remediation runs
    // are retried at their own persisted level, so rewriting the parent task's
    // effort (and cancelling the run) would have no effect for them. Route
    // those to the coordinator-visible attention path instead. `max` is the
    // exception: it is human-only for every kind, so record the request
    // without pausing the run instead of filing a worker_escalation.
    let max_is_human_only = auto_apply_effort_escalation_enabled
        && flags.worker_effort_escalation_caps_at_large
        && payload.requested_level == boss_protocol::EffortLevel::Max;
    if !is_generic_successor_kind {
        if max_is_human_only {
            return record_human_only_max_request(tx, &execution, &payload, proposal_id, task.as_ref(), current_level);
        }
        return Ok(ApplyDecision::Applied(file_effort_escalation_attention(
            tx,
            execution_id,
            &payload,
            proposal_id,
            payload_json,
            background_coordinator_enabled,
        )?));
    }
    let Some(task) = task else {
        // Product/project design, automation triage, and similar non-task
        // work items have no `tasks.effort_level` to update. File the same
        // coordinator-visible attention the flag-off path files rather than
        // silently rejecting the worker's request. A `max` request still gets
        // the non-pausing human-only notice; it reports the execution's level.
        if max_is_human_only {
            return record_human_only_max_request(tx, &execution, &payload, proposal_id, None, current_level);
        }
        return Ok(ApplyDecision::Applied(file_effort_escalation_attention(
            tx,
            execution_id,
            &payload,
            proposal_id,
            payload_json,
            background_coordinator_enabled,
        )?));
    };
    if task.deleted_at.is_some() {
        return Ok(ApplyDecision::Rejected(format!(
            "cannot escalate effort on deleted work item `{}`",
            task.id
        )));
    }

    let original_level = task.effort_level.unwrap_or(boss_protocol::EffortLevel::Small);
    if max_is_human_only {
        return record_human_only_max_request(tx, &execution, &payload, proposal_id, Some(&task), current_level);
    }
    // A human may have raised stored effort while this run was in flight.
    // Never lower it back to a level the worker asked for.
    if flags.worker_effort_escalation_caps_at_large && original_level >= payload.requested_level {
        return release_at_stored_effort(
            tx,
            execution_id,
            &payload,
            proposal_id,
            payload_json,
            &task,
            background_coordinator_enabled,
        );
    }
    let original_rule = task.effort_matched_rule.clone();
    let new_level = payload.requested_level;
    let now = now_string();

    tx.execute(
        "UPDATE tasks
         SET effort_level = ?2,
             effort_matched_rule = ?3,
             effort_reasons = ?4,
             updated_at = ?5
         WHERE id = ?1",
        params![
            task.id,
            new_level.as_str(),
            WORKER_ESCALATION_MATCHED_RULE,
            payload.reason,
            now,
        ],
    )?;

    let haystack = format!("{} {}", task.name, task.description);
    let markers: Vec<String> = boss_engine_effort::all_markers()
        .filter(|marker| boss_engine_effort::marker_matches_text(marker, &haystack))
        .map(str::to_owned)
        .collect();
    let markers_json = serde_json::to_string(&markers).context("serialise effort escalation markers")?;
    let escalation_id = next_id(EFFORT_ESCALATION_REF);
    tx.execute(
        "INSERT INTO effort_escalations
             (id, product_id, work_item_id, original_level, new_level, markers, rule_id, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            escalation_id,
            task.product_id,
            task.id,
            original_level.as_str(),
            new_level.as_str(),
            markers_json,
            original_rule.as_deref(),
            now,
        ],
    )?;

    let max_notice = if new_level == boss_protocol::EffortLevel::Max {
        let label = boss_protocol::short_id_label(task.short_id).unwrap_or_else(|| task.id.clone());
        let body = format!(
            "Worker escalated `{label}` ({name}) from `{original_level}` to `max`.\n\n\
             - work item: `{work_item_id}`\n\
             - execution: `{execution_id}`\n\
             - escalation audit id: `{escalation_id}`\n\n\
             Reason (verbatim):\n\n{reason}\n\n\
             `max` is normally human-reserved for planning. The escalation was honoured and \
             applied synchronously so the next dispatch runs at `max`; this notice is surfaced \
             prominently for coordinator and human visibility.",
            name = task.name,
            work_item_id = task.id,
            reason = payload.reason,
        );
        let input = CreateAttentionItemInput::builder()
            .execution_id(execution_id.to_owned())
            .kind(EFFORT_ESCALATION_MAX_NOTICE_ATTENTION_KIND.to_owned())
            .title(format!("Worker escalated {label} to max (human-reserved for planning)"))
            .body_markdown(body)
            .build();
        Some(crate::workitems::insert_attention_item_row(tx, &input)?)
    } else {
        None
    };

    let mut decision_reason = format!(
        "Effort level updated to `{new_level}` (was `{original_level}`). The new level applies on \
         next dispatch; this run is being released so the work item can re-dispatch at `{new_level}`."
    );
    if new_level == boss_protocol::EffortLevel::Max {
        decision_reason
            .push_str(" Escalation to `max` was honoured and surfaced prominently for coordinator/human visibility.");
    }

    let mut pending_events = PendingEvents::new();
    pending_events.push_audit(
        "effort_escalation_applied",
        serde_json::json!({
            "escalation_id": escalation_id,
            "proposal_id": proposal_id,
            "execution_id": execution_id,
            "work_item_id": task.id,
            "product_id": task.product_id,
            "original_level": original_level.as_str(),
            "new_level": new_level.as_str(),
            "matched_rule": WORKER_ESCALATION_MATCHED_RULE,
            "reason": payload.reason,
            "max_notice_id": max_notice.as_ref().map(|item| item.id.as_str()),
        }),
    );

    // Notify-only: auto-apply already wrote the effort change. Ingress still
    // surfaces the event (including `max`) to the background coordinator.
    if background_coordinator_enabled {
        let ingress = crate::gatekeeper::ingress_live_signal_in_tx(
            tx,
            execution_id,
            Some(proposal_id),
            boss_protocol::GatekeeperTriggerKind::EffortEscalation,
            payload_json,
        )?;
        tracing::debug!(?ingress, execution_id, "gatekeeper ingress decision");
    }

    Ok(ApplyDecision::Applied(ApplyOutcome {
        applied_ref: Some(escalation_id.clone()),
        decision_reason: Some(decision_reason),
        pending_events,
        effort_escalation_applied: Some(super::proposals::AppliedEffortEscalation {
            escalation_id,
            product_id: task.product_id,
            work_item_id: task.id,
            original_level,
            new_level,
            reason: payload.reason,
            max_notice_id: max_notice.map(|item| item.id),
        }),
        ..ApplyOutcome::default()
    }))
}

/// `blocked` proposals auto-apply by filing a `worker_blocked`-kind
/// attention item, pausing the auto-nudge loop the same reactive way
/// `effort_escalation` does.
fn apply_blocked(
    tx: &Transaction<'_>,
    execution_id: &str,
    payload_json: &str,
    proposal_id: &str,
    background_coordinator_enabled: bool,
) -> Result<ApplyOutcome> {
    let payload: BlockedProposalPayload =
        serde_json::from_str(payload_json).context("blocked proposal payload_json did not deserialize")?;
    let bounded = if crate::blocked_handling::honored(tx)? {
        " If the worker's turn ends with it unresolved, the run is recorded as blocked and its slot is released."
    } else {
        ""
    };
    let body = format!(
        "Worker reported a blocker.\n\n\
         - execution: `{execution_id}`\n\n\
         Reason:\n\n{reason}\n\n\
         The auto-nudge \"produce a PR\" loop is paused for this execution while this item is \
         unresolved. Acking the worker (e.g. `bossctl probe`) resolves it and resumes normal \
         nudging.{bounded}",
        reason = payload.reason,
    );
    let outcome = create_attention_item_row(
        tx,
        execution_id,
        WORKER_BLOCKED_ATTENTION_KIND,
        "Worker reported a blocker",
        body,
    )?;
    if background_coordinator_enabled {
        let ingress = crate::gatekeeper::ingress_live_signal_in_tx(
            tx,
            execution_id,
            Some(proposal_id),
            boss_protocol::GatekeeperTriggerKind::LiveBlocked,
            payload_json,
        )?;
        tracing::debug!(?ingress, execution_id, "gatekeeper ingress decision");
    }
    Ok(outcome)
}

/// Persist the wait lifecycle atomically with proposal acceptance.
fn apply_wait(tx: &Transaction<'_>, execution_id: &str, payload_json: &str, proposal_id: &str) -> Result<ApplyOutcome> {
    let payload: WaitProposalPayload =
        serde_json::from_str(payload_json).context("wait proposal payload_json did not deserialize")?;
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    super::execution_guardrails::record_declared_wait_in_tx(
        tx,
        crate::DeclareDurableWaitInput::builder()
            .execution_id(execution_id)
            .proposal_id(proposal_id)
            .reason(payload.reason)
            .maybe_waiting_on(payload.waiting_on)
            .declared_at_epoch(now)
            .expires_at_epoch(now.saturating_add(payload.duration_secs as i64))
            .granted_secs(payload.duration_secs)
            .build(),
    )?;
    Ok(ApplyOutcome::default())
}

/// Route a classified `deferred_scope` proposal without creating a work item:
/// - `later`: stores a candidate in `candidate_tasks` (preserving origin and
///   review-finding provenance via `deferred-scope:` source keys) and enqueues
///   background-reviewer `CandidateReview` triage when enabled.
/// - `blocked`: records a durable `origin_gaps` row (and opens one compact
///   decision request on the origin when `blocker_kind == OwnerDecision`).
///
/// When classified routing is off, restore legacy gated follow-up creation.
/// The independent major-deferral owner gate still raises qualifying questions.
///
/// A durable `[deferred-scope] epoch …: summary="…" reason="…"` audit line is
/// appended to the work item's description (best-effort, after commit — see
/// the module doc). The payload's fields cannot contain `"` or a newline —
/// `boss_engine_proposal_validation::validate_payload` rejects those for
/// `deferred_scope` because they would corrupt the quoted, single-line marker.
fn apply_deferred_scope(
    tx: &Transaction<'_>,
    execution_id: &str,
    proposal_id: &str,
    payload_json: &str,
    flags: super::proposals::ProposalApplyFlags,
    preserved_attentions: &mut Vec<(boss_protocol::Attention, boss_protocol::AttentionGroup)>,
) -> Result<ApplyDecision> {
    let execution =
        crate::query_execution(tx, execution_id)?.with_context(|| format!("unknown execution: {execution_id}"))?;
    let mut pending_events = PendingEvents::new();

    let payload: DeferredScopeProposalPayload =
        serde_json::from_str(payload_json).context("deferred_scope proposal payload_json did not deserialize")?;
    let marker_line = payload.marker_line();
    let item = crate::deferred_scope::DeferredScopeItem {
        marker_line: marker_line.clone(),
        parse_warning: None,
    };
    let epoch = boss_engine_utils::epoch_time::now_epoch_secs();
    let audit_line = crate::deferred_scope::render_audit_line(epoch, &item);

    if flags.major_deferred_scope_owner_gate
        && payload.category != Some(DeferredScopeCategory::Blocked)
        && payload.finding.is_none()
        && let Some(detection) =
            crate::deferred_scope_owner_gate::detect_major_deferral(&payload.summary, &payload.reason)
    {
        match crate::deferred_scope_owner_gate::route_major_deferral_to_owner_in_tx(
            tx,
            &mut pending_events,
            preserved_attentions,
            &crate::deferred_scope_owner_gate::RouteMajorDeferral {
                execution_id,
                proposal_id,
                marker_line: &marker_line,
                summary: &payload.summary,
                reason: &payload.reason,
                detection: &detection,
            },
        )? {
            crate::deferred_scope_owner_gate::MajorDeferralRoute::Gated { question_id } => {
                return Ok(ApplyDecision::Applied(
                    ApplyOutcome::builder()
                        .applied_ref(question_id)
                        .decision_reason(
                            "Major deferred scope routed to the repo owner as a question on the originating item instead of filing an automatic follow-up.",
                        )
                        .post_commit_audit_line(audit_line)
                        .pending_events(pending_events)
                        .build(),
                ));
            }
            crate::deferred_scope_owner_gate::MajorDeferralRoute::Queued { origin_task_id } => {
                return Ok(ApplyDecision::Applied(
                    ApplyOutcome::builder()
                        .applied_ref(crate::deferred_scope_owner_gate::pending_major_deferral_ref(&origin_task_id))
                        .decision_reason(
                            "This item already has an open owner question. The major deferred-scope declaration was recorded and will be raised when that question closes. Finish this run; do not try to answer the open question.",
                        )
                        .post_commit_audit_line(audit_line)
                        .pending_events(pending_events)
                        .build(),
                ));
            }
            crate::deferred_scope_owner_gate::MajorDeferralRoute::OriginUnavailable => {}
        }
    }

    if !flags.deferred_scope_classified_routing {
        let followup_id = match crate::deferred_scope::finding_followup_id(tx, execution_id, &marker_line)? {
            Some(existing) => existing,
            None => {
                crate::deferred_scope::create_followup_in_tx(
                    tx,
                    Some(&mut pending_events),
                    execution_id,
                    proposal_id,
                    &marker_line,
                )?
                .id
            }
        };
        return Ok(ApplyDecision::Applied(
            ApplyOutcome::builder()
                .applied_ref(followup_id)
                .decision_reason("Classified routing is off; recorded as a legacy gated follow-up")
                .post_commit_audit_line(audit_line)
                .pending_events(pending_events)
                .build(),
        ));
    }

    let (applied_ref, decision_reason) = match payload.category {
        None => anyhow::bail!("classified deferred_scope routing requires category"),
        Some(DeferredScopeCategory::Later) => {
            let trimmed_summary = payload.summary.trim();
            let name = if trimmed_summary.starts_with("Deferred: ") {
                crate::workitems::truncate_chars(trimmed_summary, 110)
            } else {
                format!("Deferred: {}", crate::workitems::truncate_chars(trimmed_summary, 100))
            };
            let finding_line = payload
                .finding
                .as_deref()
                .map(|id| {
                    format!(
                        "**Review finding:** `{id}`

"
                    )
                })
                .unwrap_or_default();
            let description = format!(
                "{finding_line}**Deferred:** {}

**Reason:** {}

---
Recorded by execution `{execution_id}` (`{proposal_id}`).

Marker (verbatim):

```
{marker_line}
```",
                payload.summary.trim(),
                payload.reason.trim(),
            );
            let intake = crate::candidate_tasks::CandidateIntake::builder()
                .source_key(crate::deferred_scope::deferral_candidate_source_key(
                    proposal_id,
                    payload.finding.as_deref(),
                ))
                .work_item_id(&execution.work_item_id)
                .name(name)
                .description(description)
                .rationale(payload.reason.trim())
                .build();
            match crate::candidate_tasks::intake_candidate_in_transaction(tx, &intake)? {
                crate::candidate_tasks::CandidateIntakeOutcome::Created(id)
                | crate::candidate_tasks::CandidateIntakeOutcome::Merged(id) => {
                    crate::left_out_work::store_proposed_outcome(tx, &id, &payload)?;
                    if flags.background_coordinator {
                        crate::candidate_review::enqueue_candidate_review_in_transaction(tx, &id, Some(execution_id))?;
                    }
                    crate::deferred_scope_tracking::refresh_notice(tx, &execution.work_item_id)?;
                    crate::stage_task_board_change(&mut pending_events, tx, &execution.work_item_id)?;
                    (
                        id,
                        "Stored as a candidate with a notice on the origin; no task is scheduled".to_owned(),
                    )
                }
                crate::candidate_tasks::CandidateIntakeOutcome::DuplicateTask(id) => (
                    id.clone(),
                    format!("Already covered by open task {id}; no new task created"),
                ),
                crate::candidate_tasks::CandidateIntakeOutcome::PreviouslyRejected(id) => (
                    id.clone(),
                    format!("Matches previously declined candidate {id}; no new task or candidate created"),
                ),
            }
        }
        Some(DeferredScopeCategory::Blocked) => {
            let blocker_kind = payload
                .blocker_kind
                .context("blocked deferred_scope proposal requires blocker_kind")?;
            let unblock_condition = payload
                .unblock_condition
                .as_deref()
                .context("blocked deferred_scope proposal requires unblock_condition")?;
            let intake = crate::origin_gaps::OriginGapIntake::builder()
                .source_key(format!("deferred-scope:{proposal_id}"))
                .origin_task_id(&execution.work_item_id)
                .blocker_kind(blocker_kind)
                .summary(payload.summary.trim())
                .reason(payload.reason.trim())
                .unblock_condition(unblock_condition.trim())
                .execution_id(execution_id)
                .proposal_id(proposal_id)
                .maybe_review_finding_id(payload.finding.clone())
                .maybe_question(payload.question.clone())
                .build();
            let gap = match crate::origin_gaps::record_origin_gap_in_transaction(tx, &intake)? {
                crate::origin_gaps::OriginGapIntakeOutcome::Recorded(gap)
                | crate::origin_gaps::OriginGapIntakeOutcome::Existing(gap) => gap,
            };
            crate::stage_task_board_change(&mut pending_events, tx, &gap.origin_task_id)?;
            let reason = if blocker_kind == crate::origin_gaps::BlockerKind::OwnerDecision {
                "Recorded blocked gap with an owner decision request on the origin; no task created"
            } else {
                "Recorded blocked capability gap on the origin; no task created"
            };
            (gap.id, reason.to_owned())
        }
    };

    Ok(ApplyDecision::Applied(
        ApplyOutcome::builder()
            .applied_ref(applied_ref)
            .decision_reason(decision_reason)
            .post_commit_audit_line(audit_line)
            .pending_events(pending_events)
            .build(),
    ))
}

/// `followup_task` is [`ProposalApplyPolicy::Gated`] — task creation always
/// waits for the human batch-accept gesture — but the *group membership*
/// itself is not gated: the design requires the member to be visible in the
/// originating task's `followup` attention group "from the moment of
/// submission" (§"UI visibility and provenance": "No gated kind is invisible
/// while pending"). So this runs unconditionally at submission, regardless
/// of `apply_policy`, called directly by [`WorkDb::submit_worker_proposal`]
/// rather than through [`apply_in_transaction`]'s `AutoApply`-only dispatch.
///
/// Reuses [`crate::attentions::create_attention_in_tx`], which shares
/// only the `(grouping_key, generation)` group-resolution logic
/// [`crate::attentions::reconcile_attentions`] uses for the structured-output
/// follow-ups artifact — so a proposal-submitted followup and an
/// artifact-submitted one land in the same group, keyed on the originating
/// task. Unlike `reconcile_attentions`, `create_attention_in_tx` does not
/// dedup by content: a bare create is a one-shot, not content-idempotent
/// (see `WorkDb::create_attention`'s own docs). A second submission of
/// substantively the same followup (a different idempotency key, or an
/// explicit `--idempotency-key`) therefore appends a near-duplicate member;
/// the accept gesture's dedup/scoring verdicts are the quality gate for
/// that, not this staging step. `source_proposal_id` is stamped on the
/// member for provenance, mirroring the existing `confidence_source`
/// field's pattern.
///
/// Returns the member plus its group; the caller's `worker_proposals` row
/// stays `state = 'proposed'` with `applied_ref = None` regardless — nothing
/// is "applied" yet, since the member is not a task.
pub fn stage_followup_task_in_transaction(
    tx: &Transaction<'_>,
    work_item_id: &str,
    proposal_id: &str,
    payload_json: &str,
) -> Result<(Attention, AttentionGroup)> {
    let payload: FollowupTaskProposalPayload =
        serde_json::from_str(payload_json).context("followup_task proposal payload_json did not deserialize")?;
    let input = CreateAttentionInput::builder()
        .kind("followup")
        .association_task_id(work_item_id.to_owned())
        .source_task_id(work_item_id.to_owned())
        .proposed_name(payload.proposed_name)
        .proposed_description(payload.proposed_description)
        .maybe_proposed_effort(payload.proposed_effort.map(|e| e.as_str().to_owned()))
        .maybe_proposed_work_kind(payload.proposed_work_kind)
        .rationale(payload.rationale)
        .confidence_source("structured")
        .source_proposal_id(proposal_id.to_owned())
        .build();
    create_attention_in_tx(tx, input)
}

/// `automation_outcome` auto-applies with a provenance check mirroring the
/// legacy marker path's (`boss_engine::completion::WorkerCompletionHandler::finalize_automation_triage`,
/// `completion.rs:2414`): a `produced_task` outcome is only accepted when
/// the named task exists and carries a matching `source_automation_id` — the
/// same check that stops a triage worker from claiming credit for an
/// unrelated task. For an `automation_triage` execution the automation id
/// *is* `execution.work_item_id` (triage executions run against the
/// automation as their "work item", not a task).
///
/// A `skip` outcome carries no task to check and always applies.
///
/// Once the new payload is decided `Applied` (either arm — `Skip` or
/// `ProducedTask`), any of this execution's prior `automation_outcome`
/// proposals still in `proposed`/`applied` are marked `superseded`: a worker
/// only gets one operative triage outcome at a time, and a second accepted
/// submission (the worker revised its decision) means the first is no
/// longer the answer — design §"Data model": "`superseded` covers a newer
/// proposal with the same idempotency scope replacing an undecided one
/// (e.g. triage revises its outcome)". A *rejected* new payload replaces
/// nothing — the prior `Applied` outcome is still the operative one, so
/// superseding it would leave the execution with zero applied proposals.
///
/// This applier only decides and stamps the *proposal* row
/// (`applied`/`rejected` + `applied_ref` = the matched task id). Reading this
/// disposition to actually finalize triage
/// (`finalize_automation_triage_run` / `complete_pane_parked_execution`) is
/// implementation task 11's seam migration, not this one — task 6 only
/// builds the applier.
fn apply_automation_outcome(
    tx: &Transaction<'_>,
    execution_id: &str,
    payload_json: &str,
    proposal_id: &str,
) -> Result<ApplyDecision> {
    let payload: AutomationOutcomeProposalPayload =
        serde_json::from_str(payload_json).context("automation_outcome proposal payload_json did not deserialize")?;

    let decision = match payload {
        AutomationOutcomeProposalPayload::Skip { .. } => ApplyDecision::Applied(ApplyOutcome::default()),
        AutomationOutcomeProposalPayload::ProducedTask { task_id } => {
            let execution = query_execution(tx, execution_id).require("execution", execution_id)?;
            let automation_id = execution.work_item_id;

            if query_automation(tx, &automation_id)?.is_none() {
                return Ok(ApplyDecision::Rejected(format!(
                    "this execution's work item {automation_id} is not an automation; \
                     automation_outcome can only be submitted by an automation_triage execution"
                )));
            }

            // The worker only ever sees the friendly `T<n>` id printed by
            // `boss task create --automation`, so resolve that to the
            // primary id before the provenance query — mirrors how
            // `get_work_item_resolving_short_id` resolves short ids on the
            // legacy marker path (`completion.rs:2414`). Falls back to the
            // literal id when it isn't a friendly-id form, so a primary id
            // passed directly still works.
            let resolved_task_id = resolve_friendly_work_item_id(tx, &task_id)?.unwrap_or_else(|| task_id.clone());

            // `query_task`'s column list omits `source_automation_id` (it is
            // not part of the standard task-read shape most callers need),
            // so the provenance check reads it directly rather than through
            // the shared mapper — mirrors `WorkDb::source_automation_id_for_work_item`'s
            // query, tx-scoped.
            let task_source_automation_id: Option<Option<String>> = tx
                .query_row(
                    "SELECT source_automation_id FROM tasks WHERE id = ?1 AND deleted_at IS NULL",
                    [&resolved_task_id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?;

            match task_source_automation_id {
                Some(Some(actual)) if actual == automation_id => ApplyDecision::Applied(ApplyOutcome {
                    applied_ref: Some(resolved_task_id),
                    ..ApplyOutcome::default()
                }),
                Some(_) => ApplyDecision::Rejected(format!(
                    "task {task_id} exists but its source_automation_id does not match automation \
                     {automation_id}; only a task this automation itself produced can be claimed as its outcome"
                )),
                None => ApplyDecision::Rejected(format!(
                    "no task {task_id} exists (or it is soft-deleted); `produced_task` must name a task \
                     that already exists (e.g. created via `boss task create --automation`)"
                )),
            }
        }
    };

    if matches!(decision, ApplyDecision::Applied(_)) {
        supersede_prior_automation_outcomes(tx, execution_id, proposal_id)?;
    }

    Ok(decision)
}

/// Mark this execution's prior undecided `automation_outcome` proposals
/// `superseded`, per [`apply_automation_outcome`]'s doc comment. `proposal_id`
/// (the row about to be decided) is excluded, but at the point this runs it
/// has not been inserted yet, so the exclusion is defensive rather than
/// load-bearing.
fn supersede_prior_automation_outcomes(tx: &Transaction<'_>, execution_id: &str, proposal_id: &str) -> Result<()> {
    let now = now_string();
    tx.execute(
        "UPDATE worker_proposals
         SET state = 'superseded', decided_by = 'policy', decided_at = ?2,
             decision_reason = 'superseded by a newer automation_outcome proposal (' || ?3 || ') for the same execution'
         WHERE execution_id = ?1 AND kind = 'automation_outcome' AND state IN ('proposed', 'applied') AND id <> ?3",
        params![execution_id, now, proposal_id],
    )?;
    Ok(())
}

/// `pr_created` auto-applies with verification mirroring the legacy
/// hook-observed path: URL shape + product-repo slug
/// ([`boss_github::pr_url::validate_pr_url`]) and, when a non-revision
/// worker supplied a `branch`, a branch-name match against this execution
/// plus the work item's other primary-execution branches
/// ([`boss_engine_storage_values::branch_identity::expected_branch_name`] /
/// [`boss_engine_storage_values::branch_identity::head_identifies_any_branch`]
/// — the same prefix-agnostic suffix match Stop-time `verified_staged_pr_url`
/// uses). A revision's optional `branch` is not compared: revisions push to
/// the chain root's branch, which is never this execution's expected name,
/// and Stop identifies a revision by bound-PR URL equality.
///
/// Unlike `verified_staged_pr_url`, this cannot make the async GitHub API
/// call that verifies a PR's actual head ref — appliers run synchronously
/// inside a DB transaction. The branch check here is therefore a pure,
/// synchronous string comparison against the worker-supplied `branch` field;
/// when the worker omits it, or the execution is a revision, only the
/// URL/repo check runs. The full network-verified check stays at Stop-time
/// finalization, which reads this proposal row instead of the in-memory
/// `StagedPrUrlCache`.
///
/// With `pr_created_proposals_seam_enabled` true: a declaration that names a
/// different PR than the task's existing binding is rejected; non-revision
/// tasks are stamped with the declared URL; revision tasks are never stamped
/// because their chain root owns the binding. With it false, this applier
/// reproduces the pre-migration behaviour exactly, so the flag is a genuine
/// kill switch: a conflicting declaration only warns and still applies
/// (never rejects), and every task kind — including revisions — is stamped.
/// `worker_proposals` (the master flag gating whether `pr_created` can be
/// submitted at all) is independent of this per-seam flag.
///
/// This remains narrower than [`WorkDb::record_worker_pr_completion`]'s
/// full completion cascade (status transition, execution finalization, and
/// run-summary capture): that heavier lifting belongs to Stop-time
/// finalization, not to a proposal applier that only knows a worker declared
/// a PR.
///
/// An execution whose work item is not a task (e.g. an `automation_triage`
/// execution, whose `work_item_id` is the automation id) is a typed
/// [`ApplyDecision::Rejected`], not an `Err` — a worker misusing `pr_created`
/// from the wrong execution kind is a normal policy refusal the caller is
/// meant to see via `boss propose --list`, not an engine fault that aborts
/// the whole submission (leaving no durable proposal row at all).
fn apply_pr_created(
    tx: &Transaction<'_>,
    execution_id: &str,
    payload_json: &str,
    flags: ProposalApplyFlags,
) -> Result<ApplyDecision> {
    let pr_created_proposals_seam_enabled = flags.pr_created_proposals_seam;
    let payload: PrCreatedProposalPayload =
        serde_json::from_str(payload_json).context("pr_created proposal payload_json did not deserialize")?;

    let execution = query_execution(tx, execution_id).require("execution", execution_id)?;
    let Some(task) = query_task(tx, &execution.work_item_id)? else {
        return Ok(ApplyDecision::Rejected(format!(
            "this execution's work item {} is not a task; pr_created can only bind a PR to a task/chore",
            execution.work_item_id
        )));
    };
    let product = query_product(tx, &task.product_id).require("product", &task.product_id)?;

    let Some(repo_remote_url) = product.repo_remote_url.as_deref().filter(|s| !s.is_empty()) else {
        return Ok(ApplyDecision::Rejected(format!(
            "product {} has no repo_remote_url configured; cannot verify a PR URL against it",
            product.id
        )));
    };

    if let Err(reason) = boss_github::pr_url::validate_pr_url(&payload.pr_url, repo_remote_url) {
        // A design doc may live outside the product's code repo. The plan
        // submission gate needs that PR bound here, so accept it too.
        let in_design_repo = flags.project_plan_submission_gate
            && task.kind == TaskKind::Design
            && crate::exec_status_helpers::resolve_repo_for_work_item(tx, &task.id)?
                .is_some_and(|repo| boss_github::pr_url::validate_pr_url(&payload.pr_url, &repo).is_ok());
        if !in_design_repo {
            return Ok(ApplyDecision::Rejected(reason));
        }
    }

    // Revisions push to the chain root's branch. `query_primary_execution_branches`
    // excludes `revision_implementation`, so the accepted set would otherwise
    // be only this execution's own expected name — which never exists.
    // Stop identifies a revision by bound-PR URL equality, so skip the
    // optional `branch` comparison here rather than reject a legitimate
    // chain-root branch.
    if execution.kind != ExecutionKind::RevisionImplementation
        && let Some(branch) = payload.branch.as_deref()
    {
        let mut branches = vec![boss_engine_storage_values::branch_identity::expected_branch_name(
            execution_id,
            &execution.branch_naming,
            execution.worker_branch_prefix.as_deref(),
        )];
        match super::pr_binding::query_primary_execution_branches(tx, &execution.work_item_id) {
            Ok(others) => {
                for other in others {
                    if !branches.contains(&other) {
                        branches.push(other);
                    }
                }
            }
            Err(err) => {
                tracing::warn!(
                    execution_id,
                    ?err,
                    "pr_created: work-item branch lookup failed; verifying the declared branch \
                     against this execution's branch only",
                );
            }
        }
        if !boss_engine_storage_values::branch_identity::head_identifies_any_branch(branch, &branches) {
            return Ok(ApplyDecision::Rejected(format!(
                "branch `{branch}` does not identify this work item (not a primary execution \
                 branch of the task)"
            )));
        }
    }

    // Primary implementations cannot deliver another work item's PR. Revisions
    // deliver their chain root's PR, which the root legitimately holds.
    if execution.kind != ExecutionKind::RevisionImplementation
        && let Some(holder) = super::pr_binding::query_other_work_item_bound_to_pr(tx, &payload.pr_url, &task.id)?
    {
        return Ok(ApplyDecision::Rejected(format!(
            "{} is already bound to work item `{holder}`; a PR that belongs to another work item is never \
             this execution's deliverable",
            payload.pr_url
        )));
    }

    if let Some(existing) = task.pr_url.as_deref().filter(|s| !s.is_empty())
        && existing != payload.pr_url
    {
        if pr_created_proposals_seam_enabled {
            return Ok(ApplyDecision::Rejected(format!(
                "task {} is already bound to {existing}; refusing to replace it with declared PR {}",
                task.id, payload.pr_url
            )));
        }
        // Pre-migration behaviour: `pr_created_proposals_seam` is off, so
        // this is a legacy caller reaching a hardened applier ahead of the
        // seam's own rollout. Warn and keep the existing binding instead of
        // rejecting — see this function's doc.
        tracing::warn!(
            execution_id,
            task_id = %task.id,
            existing_pr_url = existing,
            declared_pr_url = %payload.pr_url,
            "pr_created proposal declared a different PR than the task already has bound; \
             keeping the existing binding",
        );
    }

    // Revision tasks do not own a PR: the chain root's `pr_url` is the source
    // of truth, so this task row must remain NULL (see `pr_flow.rs`) — but
    // only once the seam is actually on; see this function's doc for why the
    // pre-migration behaviour (stamp unconditionally) still runs when it's off.
    let skip_stamp_for_revision = pr_created_proposals_seam_enabled && task.kind == TaskKind::Revision;
    if !skip_stamp_for_revision {
        tx.execute(
            "UPDATE tasks SET pr_url = ?2, updated_at = ?3 \
             WHERE id = ?1 AND deleted_at IS NULL AND (pr_url IS NULL OR pr_url = '')",
            params![task.id, payload.pr_url, now_string()],
        )?;
        tx.execute(
            "UPDATE work_executions SET pr_url = ?2 \
             WHERE id = ?1 AND (pr_url IS NULL OR pr_url = '')",
            params![execution_id, payload.pr_url],
        )?;
    }

    Ok(ApplyDecision::Applied(ApplyOutcome {
        applied_ref: Some(task.id),
        ..ApplyOutcome::default()
    }))
}

/// Replace the engine-managed small-overage marker in the raw canonical
/// payload, preserving validation's side keys (`same_as`, `criterion`, and
/// answer actions). `None` removes the marker so flag-off payloads follow the
/// pre-allowance path byte-for-byte.
fn replace_file_count_allowance_marker(
    payload_json: &mut String,
    spec: Option<&boss_protocol::FileCountBypassSpec>,
) -> Result<()> {
    let mut value: serde_json::Value = serde_json::from_str(payload_json)?;
    let object = value
        .as_object_mut()
        .context("run_done canonical payload is not a JSON object")?;
    match spec {
        Some(spec) => {
            object.insert(
                boss_protocol::RUN_DONE_FILE_COUNT_ALLOWANCE_KEY.to_owned(),
                serde_json::to_value(spec).context("serialize file_count_allowance marker")?,
            );
        }
        None => {
            object.remove(boss_protocol::RUN_DONE_FILE_COUNT_ALLOWANCE_KEY);
        }
    }
    *payload_json = serde_json::to_string(&value)?;
    Ok(())
}

/// Whether the canonical payload carries the engine-managed small-overage
/// marker. Used to avoid reserialising a payload that has no marker to remove.
fn has_file_count_allowance_marker(payload_json: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(payload_json)
        .ok()
        .and_then(|value| value.get(boss_protocol::RUN_DONE_FILE_COUNT_ALLOWANCE_KEY).cloned())
        .is_some()
}

/// Record `files` as the latest cumulative observation for the work item and
/// its PR-owning chain root. A count outside the small-overage band is stored
/// too: the projection only surfaces an in-band latest row, so this clears a
/// previous allowance when a revision grows past the allowance.
fn record_file_count_observation(
    tx: &Transaction<'_>,
    work_item_id: &str,
    execution_id: &str,
    spec: &boss_protocol::FileCountBypassSpec,
) -> Result<PendingEvents> {
    let now = now_string();
    crate::file_count_allowance::record_in_tx(tx, work_item_id, spec.files, spec.limit, execution_id, &now)?;
    let mut pending = PendingEvents::new();
    crate::board_notifications::stage_task_board_change(&mut pending, tx, work_item_id)?;
    let root_id = crate::chain_helpers::chain_root(tx, work_item_id)?;
    if root_id != work_item_id {
        crate::board_notifications::stage_task_board_change(&mut pending, tx, &root_id)?;
    }
    Ok(pending)
}

/// The non-terminal result of an in-band small-overage report: record the
/// allowance, leave a durable marker so the app skips run-done teardown, and
/// tell the worker exactly how to push. The worker then declares `delivered`
/// normally after the push.
fn acknowledge_small_overage(
    tx: &Transaction<'_>,
    execution_id: &str,
    work_item_id: &str,
    payload_json: &mut String,
    spec: &boss_protocol::FileCountBypassSpec,
) -> Result<ApplyDecision> {
    let pending_events = record_file_count_observation(tx, work_item_id, execution_id, spec)?;
    replace_file_count_allowance_marker(payload_json, Some(spec))?;
    let max = boss_protocol::FileCountBypassSpec::small_overage_max_files(spec.limit);
    let directive = spec.small_overage_bypass_directive();
    let decision_reason = format!(
        "Small-overage allowance recorded: {summary}. No split or owner question is required for \
         this PR.\n\
         Add this exact line to the commit description before pushing:\n\
         {directive}\n\
         Then push and declare `delivered`. The allowance covers only this PR's cumulative \
         non-deleted file count against its base; if it rises above {max}, report the split path \
         instead. It does not relax any other check.",
        summary = spec.small_overage_summary(),
    );
    Ok(ApplyDecision::Applied(ApplyOutcome {
        applied_ref: Some(execution_id.to_owned()),
        decision_reason: Some(decision_reason),
        pending_events,
        ..ApplyOutcome::default()
    }))
}

/// `run_done` auto-applies by stamping the declaration onto the execution
/// row: `run_done_declared_at` (when) and `run_done_outcome` (what the
/// worker claims). That stamp — written in the submission transaction, like
/// every other auto-apply kind — is what the completion path reads
/// ([`WorkDb::execution_run_done_outcome`]), so a worker's declaration and
/// the fact the engine gates on are the same commit.
///
/// Unlike `pr_created`, this applier records the outcome atomically without
/// validating delivery evidence. With the proposals seam enabled,
/// `app::proposals::handle_submit_proposal` finalizes the accepted declaration
/// after this commit. Evidence checks run after teardown as a non-blocking
/// audit: they can flag a contradicted delivery but never reverse completion.
/// Synchronous validation is intentionally forbidden here because it may
/// require network I/O on the worker termination path.
///
/// This is the only kind that is applicable to **every** execution kind: it
/// records nothing about a PR, a task, or an automation, so a reviewer, an
/// answer agent, a conflict-resolution revision and a chore implementation
/// all declare identically. That is the requirement the kinds table could
/// not previously meet — `pr_created` covers only the runs that open a PR,
/// and the kinds that terminate without creating anything are exactly the
/// ones the engine could otherwise only guess about.
///
/// A worker may legitimately re-declare (it declared `blocked`, the blocker
/// cleared, it went on to deliver), so a newly-applied declaration marks
/// this execution's prior `run_done` proposals `superseded` — the same
/// "one operative answer at a time" discipline
/// [`apply_automation_outcome`] uses, for the same reason. The stamp is
/// overwritten to match, so the row and the ledger never disagree about
/// which declaration is current.
fn apply_run_done(
    tx: &Transaction<'_>,
    execution_id: &str,
    payload_json: &mut String,
    proposal_id: &str,
    ctx: ApplyTransactionContext<'_>,
) -> Result<ApplyDecision> {
    let ApplyTransactionContext {
        question_worker,
        flags,
        preserved_attentions,
        verified_ci,
        ..
    } = ctx;
    let background_coordinator_enabled = flags.background_coordinator;
    let payload: RunDoneProposalPayload =
        serde_json::from_str(payload_json).context("run_done proposal payload_json did not deserialize")?;
    let execution = query_execution(tx, execution_id).require("execution", execution_id)?;
    if flags.design_plan_completion_gate
        && let Some(reason) = super::project_plans::refuse_completion_without_plan(tx, execution_id, payload.outcome)?
    {
        return Ok(ApplyDecision::Rejected(reason));
    }
    let allowance_kind = matches!(
        execution.kind,
        boss_protocol::ExecutionKind::TaskImplementation
            | boss_protocol::ExecutionKind::ChoreImplementation
            | boss_protocol::ExecutionKind::RevisionImplementation
    );
    let file_count_observation = if allowance_kind && payload.outcome == boss_protocol::RunDoneOutcome::Blocked {
        payload
            .question
            .as_ref()
            .and_then(|question| question.answer_type.file_count_bypass())
            .map(|spec| boss_protocol::FileCountBypassSpec::new(spec.files, spec.limit))
    } else {
        None
    };
    let small_overage = if flags.file_count_small_overage_allowance {
        file_count_observation
            .as_ref()
            .filter(|spec| spec.is_within_small_overage())
    } else {
        None
    };
    // The marker is engine-managed. Clear it unless this exact submission is
    // taking the allowance path, so a flag-off declaration retains the old
    // terminal split/question behaviour (and a stale marker can never skip
    // run-done teardown).
    if small_overage.is_none() && has_file_count_allowance_marker(payload_json) {
        replace_file_count_allowance_marker(payload_json, None)?;
    }

    let skip_review_outcomes = flags.post_merge_pr_metadata_followup_completion
        && super::pr_metadata_followup_baseline::is_description_only_pr_metadata_followup(tx, execution_id)?;
    let gives_up = payload.outcome == boss_protocol::RunDoneOutcome::Blocked
        || (super::blocked_handling::claims_no_success(payload.outcome) && super::blocked_handling::honored(tx)?);
    if !gives_up
        && !skip_review_outcomes
        && let Err(err) = super::review_outcomes::require_complete(tx, execution_id)
    {
        return Ok(ApplyDecision::Rejected(err.to_string()));
    }
    if let Err(err) = super::queue_ci_evidence::validate_declaration(tx, execution_id, &payload, verified_ci) {
        return Ok(ApplyDecision::Rejected(err.to_string()));
    }
    // A progression run has its own rules for how it may end (design 2.5): no bare
    // `blocked`, a criterion on every question, no `no-changes-needed` for a
    // declared-blocker item. It is judged before anything is stamped.
    if payload.outcome == boss_protocol::RunDoneOutcome::WaitingPrerequisites
        && let Err(err) = super::prerequisite_wait::validate(tx, &execution)
    {
        return Ok(ApplyDecision::Rejected(err.to_string()));
    }
    if boss_protocol::run_done_main_red_claim(payload_json).is_some()
        && let Err(err) = super::ci_main_red_wait::validate_claim_for_execution(tx, &execution)
    {
        return Ok(ApplyDecision::Rejected(err.to_string()));
    }
    let progression_run = execution.kind == boss_protocol::ExecutionKind::Progression;
    if progression_run
        && let Some(reason) = super::progression_done::refuse_progression_done(tx, &execution, &payload, payload_json)?
    {
        return Ok(ApplyDecision::Rejected(reason));
    }
    // Every answer to a question has to do something: see `answer_actions`.
    if let Some(reason) = super::answer_actions::refuse_question_shape(tx, &execution, &payload, payload_json)? {
        return Ok(ApplyDecision::Rejected(reason));
    }

    // A revision that rejected findings the owner must rule on cannot finish
    // or block on an unrelated/mismatched question until the confirm/overturn
    // decision is raised; the refusal tells the worker how.
    if let Some(reason) = super::finding_confirmation::refuse_unconfirmed_finish(
        tx,
        execution_id,
        payload.outcome,
        payload.question.as_ref(),
    )? {
        return Ok(ApplyDecision::Rejected(reason));
    }

    // A design worker (or design-PR revision) with a submitted project plan
    // cannot declare delivery until editorial review approves it.
    if payload.outcome == boss_protocol::RunDoneOutcome::Delivered
        && let Some(reason) = super::project_plans::refuse_unapproved_design_delivery_in_tx(
            tx,
            execution_id,
            background_coordinator_enabled,
        )?
    {
        return Ok(ApplyDecision::Rejected(reason));
    }

    let stored_question = if let Some(question) = &payload.question {
        let question = super::finding_confirmation::resolve_stored_question(tx, execution_id, question)?;
        let asking = query_task(tx, &execution.work_item_id)?;
        if let Err(reason) = super::operator_disposition::validate_question_for_creation(asking.as_ref(), &question) {
            return Ok(ApplyDecision::Rejected(reason));
        }
        if let Err(reason) = super::operator_disposition::validate_question_targets(tx, asking.as_ref(), &question)? {
            return Ok(ApplyDecision::Rejected(reason));
        }
        match super::prerequisite_link::resolve_stored_question(tx, asking.as_ref(), &question)? {
            super::prerequisite_link::ResolvedQuestion::Ready(question) => {
                Some(super::finding_confirmation::resolve_scope_decision_question(
                    tx,
                    &execution.work_item_id,
                    execution_id,
                    &question,
                )?)
            }
            super::prerequisite_link::ResolvedQuestion::Rejected(reason) => {
                return Ok(ApplyDecision::Rejected(reason));
            }
        }
    } else {
        None
    };

    let dedup_payload: serde_json::Value = serde_json::from_str(payload_json)?;
    if dedup_payload.get("same_as").is_some() {
        let task = query_task(tx, &execution.work_item_id)?.context("asking item missing")?;
        let Some(question) = stored_question.as_ref() else {
            return Ok(ApplyDecision::Rejected("same_as requires a question".into()));
        };
        match super::question_dedup::find_matching_open_question(tx, &task, question, &dedup_payload) {
            Ok(Some(_)) => {}
            Ok(None) => return Ok(ApplyDecision::Rejected("this question cannot be shared".into())),
            Err(err) => return Ok(ApplyDecision::Rejected(err.to_string())),
        }
    }

    let mut file_count_pending = PendingEvents::new();
    if let Some(spec) = small_overage {
        return acknowledge_small_overage(tx, execution_id, &execution.work_item_id, payload_json, spec);
    }
    if flags.file_count_small_overage_allowance
        && let Some(spec) = file_count_observation.as_ref()
    {
        // Outside the allowance band this only supersedes an earlier
        // allowance so the UI cannot keep advertising it.
        file_count_pending = record_file_count_observation(tx, &execution.work_item_id, execution_id, spec)?;
    }

    if allowance_kind && payload.outcome == boss_protocol::RunDoneOutcome::Delivered {
        crate::file_count_allowance::clear_previous_on_delivery(tx, &execution.work_item_id, execution_id)?;
        crate::board_notifications::stage_task_board_change(&mut file_count_pending, tx, &execution.work_item_id)?;
        let root_id = crate::chain_helpers::chain_root(tx, &execution.work_item_id)?;
        if root_id != execution.work_item_id {
            crate::board_notifications::stage_task_board_change(&mut file_count_pending, tx, &root_id)?;
        }
    }

    let declared_at = now_string();
    let affected = tx.execute(
        "UPDATE work_executions
         SET run_done_declared_at = ?2, run_done_outcome = ?3, run_undeclared_at = NULL
         WHERE id = ?1",
        params![execution_id, declared_at, payload.outcome.as_str()],
    )?;
    if affected == 0 {
        return Ok(ApplyDecision::Rejected(format!(
            "execution {execution_id} no longer exists; a run cannot declare itself done after its \
             row has been pruned"
        )));
    }
    tx.execute(
        "UPDATE work_attention_items
         SET status = 'resolved', resolved_at = ?1
         WHERE execution_id = ?2 AND kind = ?3 AND status = 'open'",
        params![declared_at, execution_id, RUN_UNDECLARED_ATTENTION_KIND],
    )?;
    if progression_run {
        super::progression_done::record_disposition(tx, execution_id, payload.outcome)?;
    }

    let preserve_mismatch_question = payload.outcome == boss_protocol::RunDoneOutcome::Blocked
        && payload.question.is_none()
        && super::conflict_mismatch::execution_has_open_mismatch_question(tx, execution_id)?;
    if !preserve_mismatch_question {
        super::attentions::worker_questions::dismiss_superseded_in_tx(tx, execution_id)?;
        tx.execute(
            "UPDATE operator_questions SET status = 'withdrawn', withdrawn_reason = 'declaration_superseded'
             WHERE execution_id = ?1 AND status IN ('open', 'pending_gatekeeper')",
            [execution_id],
        )?;
        crate::gatekeeper::supersede_active_events_for_execution_in_tx(tx, execution_id, &now_string())?;
        tx.execute(
            "UPDATE operator_question_links SET status = 'withdrawn', withdrawn_reason = 'declaration_superseded'
             WHERE execution_id = ?1 AND status = 'open'",
            [execution_id],
        )?;
    }
    supersede_prior_run_done_declarations(tx, execution_id, proposal_id)?;
    super::queue_ci_evidence::record_delivery(tx, execution_id, &payload)?;
    let mut pending_events = file_count_pending;
    if let Some(question) = &stored_question {
        // Over-limit splits are applied after the execution becomes terminal; storing an
        // open question here would offer a file-count bypass, which is not a real choice.
        if question.answer_type.over_limit_split().is_none()
            && !crate::prerequisite_edge_resolution::answer_existing_link(tx, execution_id, proposal_id, question)?
        {
            let is_confirmation = super::finding_confirmation::is_confirmation_decision(question);
            let bypass_gatekeeper =
                is_confirmation && !super::finding_confirmation::is_pure_scope_confirmation_decision(question);
            // A repeat of an already-rerun brief skips dedup and the coordinator.
            // So does the engine's own ending of a run at its submission limit.
            let owner_only = payload.outcome == boss_protocol::RunDoneOutcome::Blocked
                && (flags.engine_report_at_limit
                    || crate::declared_incomplete::repeat_needs_owner(tx, &execution.work_item_id)?);
            // Non-worker engine gates (rejected-finding confirmation, over-limit split,
            // conflict mismatch) bypass the background coordinator; pure scope-disposition
            // questions route through the background coordinator first.
            let canonical = if background_coordinator_enabled
                && !is_confirmation
                && !owner_only
                && let Some(task) = query_task(tx, &execution.work_item_id)?
            {
                let parkable = super::pr_flow::question_parkable(&task, execution.kind);
                if let Some(linked) = super::question_dedup::try_link_to_canonical_question(
                    tx,
                    Some(&mut pending_events),
                    &task,
                    parkable,
                    (execution_id, proposal_id),
                    question,
                    &dedup_payload,
                )? {
                    preserved_attentions.extend(linked.preserved_attentions);
                    Some(linked.canonical_id)
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(canonical_id) = canonical {
                tracing::debug!(
                    execution_id,
                    canonical_question_id = %canonical_id,
                    "deduplicated operator question onto existing canonical question",
                );
            } else if background_coordinator_enabled && !bypass_gatekeeper && !owner_only {
                let ingress = crate::gatekeeper::ingress_operator_question_in_tx(
                    tx,
                    execution_id,
                    proposal_id,
                    question,
                    payload_json,
                    question_worker,
                    &mut crate::gatekeeper::GatekeeperTxSinks {
                        pending: &mut pending_events,
                        preserved_attentions,
                    },
                )?;
                if let crate::gatekeeper::GatekeeperIngressOutcome::Queued {
                    operator_question_id: Some(ref question_id),
                    ..
                }
                | crate::gatekeeper::GatekeeperIngressOutcome::Passthrough {
                    operator_question_id: Some(ref question_id),
                    ..
                } = ingress
                {
                    super::finding_confirmation::link_question(tx, execution_id, question_id, question)?;
                }
                tracing::debug!(?ingress, execution_id, "gatekeeper ingress decision");
            } else {
                let allow_dedup = !is_confirmation && !owner_only;
                match super::pr_flow::insert_question_with_liveness(
                    tx,
                    execution_id,
                    proposal_id,
                    question,
                    question_worker,
                    allow_dedup.then_some(&dedup_payload),
                    preserved_attentions,
                )? {
                    super::pr_flow::QuestionInsertOutcome::Opened(question_id) => {
                        super::finding_confirmation::link_question(tx, execution_id, &question_id, question)?;
                    }
                    super::pr_flow::QuestionInsertOutcome::Linked(canonical_id) => {
                        tracing::debug!(
                            execution_id,
                            canonical_question_id = %canonical_id,
                            "deduplicated operator question onto existing canonical question",
                        );
                    }
                    super::pr_flow::QuestionInsertOutcome::NotParkable => {}
                }
            }
        }
    } else if payload.outcome == boss_protocol::RunDoneOutcome::Blocked
        && !preserve_mismatch_question
        && let Some((attempt_id, question)) = super::conflict_mismatch::take_pending_question(tx, execution_id)?
    {
        // A conflict worker that stopped on `architectural_mismatch` declares
        // itself blocked without a question of its own: the engine asks the
        // repo owner on its behalf, with the evidence the worker recorded.
        // Shared parkability: a task already blocked awaiting this answer
        // can still park; any other status, a deleted task, or a changed
        // blocked reason withdraws the row as `task_not_parkable`.
        let _ = super::pr_flow::insert_question_with_liveness(
            tx,
            execution_id,
            proposal_id,
            &question,
            None,
            None,
            preserved_attentions,
        )?;
        super::conflict_mismatch::link_question(tx, execution_id, proposal_id, &attempt_id)?;
    }

    Ok(ApplyDecision::Applied(ApplyOutcome {
        // The execution row is what the apply produced, and it is the row
        // the completion gate reads — so it is the honest `applied_ref`.
        applied_ref: Some(execution_id.to_owned()),
        pending_events,
        ..ApplyOutcome::default()
    }))
}

/// Mark this execution's prior `run_done` proposals `superseded`, per
/// [`apply_run_done`]'s doc comment. `proposal_id` (the row about to be
/// decided) is excluded; at the point this runs it has not been inserted
/// yet, so the exclusion is defensive rather than load-bearing — the same
/// shape as [`supersede_prior_automation_outcomes`].
fn supersede_prior_run_done_declarations(tx: &Transaction<'_>, execution_id: &str, proposal_id: &str) -> Result<()> {
    let now = now_string();
    tx.execute(
        "UPDATE worker_proposals
         SET state = 'superseded', decided_by = 'policy', decided_at = ?2,
             decision_reason = 'superseded by a newer run_done declaration (' || ?3 || ') for the same execution'
         WHERE execution_id = ?1 AND kind = 'run_done' AND state IN ('proposed', 'applied') AND id <> ?3",
        params![execution_id, now, proposal_id],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::{ProposalState, RunDoneOutcome};

    #[test]
    fn a_rejected_automation_outcome_does_not_supersede_a_valid_predecessor() {
        let (_dir, db) = crate::test_support::open_db();
        let product = crate::test_support::create_test_product(&db);
        let chore = crate::test_support::create_test_chore(&db, product.id, "Triage");
        let execution = crate::test_support::create_ready_chore_execution(&db, chore.id.clone());

        let skip = db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &chore.id,
                kind: ProposalKind::AutomationOutcome,
                payload_json: r#"{"outcome":"skip","reason":"repo is clean"}"#,
                idempotency_key: "skip-1",
            })
            .unwrap()
            .unwrap();
        assert_eq!(skip.proposal.state, ProposalState::Applied);

        let rejected = db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &chore.id,
                kind: ProposalKind::AutomationOutcome,
                payload_json: r#"{"outcome":"produced_task","task_id":"task_nonexistent"}"#,
                idempotency_key: "produced-1",
            })
            .unwrap()
            .unwrap();
        assert_eq!(rejected.proposal.state, ProposalState::Rejected);

        let refetched_skip = db
            .list_worker_proposals_for_work_item(&chore.id, None, None)
            .unwrap()
            .into_iter()
            .find(|p| p.id == skip.proposal.id)
            .expect("the original skip proposal must still exist");
        assert_eq!(
            refetched_skip.state,
            ProposalState::Applied,
            "a rejected replacement must not supersede the still-valid predecessor"
        );
    }

    /// `pr_created` submitted from an execution whose work item is not a
    /// task (e.g. an `automation_triage` execution) must be a typed
    /// `Rejected` disposition — a durable proposal row the worker can see
    /// via `boss propose --list` — not an engine `Err` that aborts the
    /// whole submission with no row written at all.
    #[test]
    fn pr_created_from_a_non_task_execution_is_rejected_not_erred() {
        let (_dir, db) = crate::test_support::open_db();
        let product = crate::test_support::create_test_product(&db);
        let automation = crate::test_support::seed_daily_automation(&db, &product.id);
        let execution = db
            .create_automation_triage_execution(&automation.id, "git@github.com:spinyfin/mono.git")
            .unwrap();

        let outcome = db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &automation.id,
                kind: ProposalKind::PrCreated,
                payload_json: r#"{"pr_url":"https://github.com/spinyfin/mono/pull/1"}"#,
                idempotency_key: "pr-1",
            })
            .unwrap()
            .unwrap();

        assert_eq!(outcome.proposal.state, ProposalState::Rejected);
        assert!(
            outcome
                .proposal
                .decision_reason
                .as_deref()
                .unwrap_or_default()
                .contains("is not a task"),
            "decision_reason should explain the work item is not a task: {:?}",
            outcome.proposal.decision_reason
        );
    }

    /// `automation_outcome` submitted from an execution whose work item is
    /// not actually an automation (a normal task/chore execution) must
    /// reject with a message naming the real problem, not the confusing
    /// "source_automation_id does not match" provenance-mismatch text.
    #[test]
    fn automation_outcome_from_a_non_automation_execution_names_the_real_problem() {
        let (_dir, db) = crate::test_support::open_db();
        let product = crate::test_support::create_test_product(&db);
        let chore = crate::test_support::create_test_chore(&db, product.id, "Not triage");
        let execution = crate::test_support::create_ready_chore_execution(&db, chore.id.clone());

        let outcome = db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &chore.id,
                kind: ProposalKind::AutomationOutcome,
                payload_json: r#"{"outcome":"produced_task","task_id":"task_whatever"}"#,
                idempotency_key: "auto-outcome-1",
            })
            .unwrap()
            .unwrap();

        assert_eq!(outcome.proposal.state, ProposalState::Rejected);
        assert!(
            outcome
                .proposal
                .decision_reason
                .as_deref()
                .unwrap_or_default()
                .contains("is not an automation"),
            "decision_reason should name the real problem, not a provenance mismatch: {:?}",
            outcome.proposal.decision_reason
        );
    }

    #[test]
    fn a_late_declaration_clears_the_undeclared_stamp_and_resolves_attention() {
        use boss_engine_storage_values::attention_kinds::RUN_UNDECLARED_ATTENTION_KIND;
        let (_dir, db) = crate::test_support::open_db();
        let product = crate::test_support::create_test_product(&db);
        let chore = crate::test_support::create_test_chore(&db, product.id, "Late declaration");
        let execution = crate::test_support::create_ready_chore_execution(&db, chore.id.clone());
        db.mark_execution_run_undeclared(&execution.id).unwrap();
        db.create_attention_item(CreateAttentionItemInput {
            execution_id: Some(execution.id.clone()),
            work_item_id: None,
            kind: RUN_UNDECLARED_ATTENTION_KIND.to_owned(),
            status: None,
            title: "Run parked without declaring itself done".to_owned(),
            body_markdown: "parked".to_owned(),
            resolved_at: None,
        })
        .unwrap();
        assert!(db.execution_run_undeclared(&execution.id).unwrap());

        let outcome = db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &chore.id,
                kind: ProposalKind::RunDone,
                payload_json: r#"{"outcome":"delivered","summary":"the work is in the PR"}"#,
                idempotency_key: "late-done-1",
            })
            .unwrap()
            .unwrap();
        assert_eq!(outcome.proposal.state, ProposalState::Applied);
        assert!(!db.execution_run_undeclared(&execution.id).unwrap());
        let open = db
            .list_attention_items(&execution.id)
            .unwrap()
            .into_iter()
            .filter(|item| item.kind == RUN_UNDECLARED_ATTENTION_KIND && item.status != "resolved")
            .count();
        assert_eq!(open, 0);
        assert_eq!(
            db.execution_run_done_outcome(&execution.id).unwrap(),
            Some(RunDoneOutcome::Delivered)
        );
    }

    /// A PR another work item already holds (e.g. a follow-up's merged
    /// origin PR) is rejected and never bound; the work item's own bound PR
    /// is still accepted.
    #[test]
    fn pr_created_rejects_a_pr_held_by_another_work_item() {
        let (_dir, db) = crate::test_support::open_db();
        let product = crate::test_support::create_test_product(&db);
        let holder = crate::test_support::create_test_chore(&db, product.id.clone(), "Holder");
        let follower = crate::test_support::create_test_chore(&db, product.id, "Follow-up");
        let execution = crate::test_support::create_ready_chore_execution(&db, follower.id.clone());
        let url = "https://github.com/spinyfin/mono/pull/77";
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET pr_url = ?2 WHERE id = ?1", params![holder.id, url])
            .unwrap();

        let outcome = db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &follower.id,
                kind: ProposalKind::PrCreated,
                payload_json: r#"{"pr_url":"https://github.com/spinyfin/mono/pull/77"}"#,
                idempotency_key: "pr-77",
            })
            .unwrap()
            .unwrap();
        assert_eq!(outcome.proposal.state, ProposalState::Rejected);
        assert!(
            outcome
                .proposal
                .decision_reason
                .as_deref()
                .unwrap_or_default()
                .contains(&holder.id),
            "decision_reason should name the holder: {:?}",
            outcome.proposal.decision_reason
        );
        let after = query_task(&db.connect().unwrap(), &follower.id).unwrap().unwrap();
        assert_eq!(after.pr_url, None);

        // Control: the same URL already bound to the submitting task itself.
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET pr_url = NULL WHERE id = ?1", params![holder.id])
            .unwrap();
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET pr_url = ?2 WHERE id = ?1", params![follower.id, url])
            .unwrap();
        let own = db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &follower.id,
                kind: ProposalKind::PrCreated,
                payload_json: r#"{"pr_url":"https://github.com/spinyfin/mono/pull/77"}"#,
                idempotency_key: "pr-77-own",
            })
            .unwrap()
            .unwrap();
        assert_eq!(own.proposal.state, ProposalState::Applied);
    }

    #[test]
    fn revision_pr_created_accepts_its_chain_roots_pr() {
        let (_dir, db) = crate::test_support::open_db();
        let product = crate::test_support::create_test_product(&db);
        let root = crate::test_support::create_test_chore(&db, product.id, "Root");
        let url = "https://github.com/spinyfin/mono/pull/77";
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_url = ?2, status = 'in_review' WHERE id = ?1",
                params![root.id, url],
            )
            .unwrap();
        let revision = db
            .create_revision(
                boss_protocol::CreateRevisionInput::builder()
                    .parent_task_id(root.id)
                    .description("Address review findings")
                    .build(),
                &crate::FakePrStateChecker::always(crate::PrOpenState::Open),
            )
            .unwrap();
        let execution = db.list_executions(Some(&revision.id)).unwrap().pop().unwrap();
        let outcome = db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &revision.id,
                kind: ProposalKind::PrCreated,
                payload_json: r#"{"pr_url":"https://github.com/spinyfin/mono/pull/77"}"#,
                idempotency_key: "revision-pr",
            })
            .unwrap()
            .unwrap();
        assert_eq!(outcome.proposal.state, ProposalState::Applied);
        let after = query_task(&db.connect().unwrap(), &revision.id).unwrap().unwrap();
        assert_eq!(after.pr_url.as_deref(), Some(url));
    }

    /// With the seam on, a revision declaration still applies, but the
    /// revision row is never stamped: the chain root owns the PR binding.
    #[test]
    fn revision_pr_created_does_not_stamp_when_seam_enabled() {
        let (_dir, db) = crate::test_support::open_db();
        let product = crate::test_support::create_test_product(&db);
        let root = crate::test_support::create_test_chore(&db, product.id, "Root");
        let root_id = root.id.clone();
        let url = "https://github.com/spinyfin/mono/pull/77";
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_url = ?2, status = 'in_review' WHERE id = ?1",
                params![&root_id, url],
            )
            .unwrap();
        let revision = db
            .create_revision(
                boss_protocol::CreateRevisionInput::builder()
                    .parent_task_id(root_id.clone())
                    .description("Address review findings")
                    .build(),
                &crate::FakePrStateChecker::always(crate::PrOpenState::Open),
            )
            .unwrap();
        let execution = db.list_executions(Some(&revision.id)).unwrap().pop().unwrap();
        let outcome = db
            .submit_worker_proposal_with_flags(
                SubmitWorkerProposalInput {
                    execution_id: &execution.id,
                    work_item_id: &revision.id,
                    kind: ProposalKind::PrCreated,
                    payload_json: r#"{"pr_url":"https://github.com/spinyfin/mono/pull/77"}"#,
                    idempotency_key: "revision-pr-seam-on",
                },
                true,
            )
            .unwrap()
            .unwrap();
        assert_eq!(outcome.proposal.state, ProposalState::Applied);
        let after = query_task(&db.connect().unwrap(), &revision.id).unwrap().unwrap();
        assert!(
            after.pr_url.is_none(),
            "revision tasks never own a PR URL when the seam is on"
        );
        let root_after = query_task(&db.connect().unwrap(), &root_id).unwrap().unwrap();
        assert_eq!(root_after.pr_url.as_deref(), Some(url));
    }

    /// A revision declaring the chain root's branch (the branch it actually
    /// pushes to) must apply. The optional `branch` check is skipped for
    /// `revision_implementation` because the accepted set would otherwise be
    /// only the revision execution's own expected name.
    #[test]
    fn revision_pr_created_accepts_the_chain_root_branch() {
        let (_dir, db) = crate::test_support::open_db();
        let product = crate::test_support::create_test_product(&db);
        let root = crate::test_support::create_test_chore(&db, product.id, "Root");
        let root_id = root.id.clone();
        let root_execution = crate::test_support::create_ready_chore_execution(&db, root_id.clone());
        let chain_root_branch = boss_engine_storage_values::branch_identity::expected_branch_name(
            &root_execution.id,
            &root_execution.branch_naming,
            root_execution.worker_branch_prefix.as_deref(),
        );
        let url = "https://github.com/spinyfin/mono/pull/77";
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_url = ?2, status = 'in_review' WHERE id = ?1",
                params![&root_id, url],
            )
            .unwrap();
        let revision = db
            .create_revision(
                boss_protocol::CreateRevisionInput::builder()
                    .parent_task_id(root_id.clone())
                    .description("Address review findings")
                    .build(),
                &crate::FakePrStateChecker::always(crate::PrOpenState::Open),
            )
            .unwrap();
        let execution = db.list_executions(Some(&revision.id)).unwrap().pop().unwrap();
        let payload = serde_json::json!({
            "pr_url": url,
            "branch": chain_root_branch,
        })
        .to_string();
        let outcome = db
            .submit_worker_proposal_with_flags(
                SubmitWorkerProposalInput {
                    execution_id: &execution.id,
                    work_item_id: &revision.id,
                    kind: ProposalKind::PrCreated,
                    payload_json: &payload,
                    idempotency_key: "revision-pr-chain-root-branch",
                },
                true,
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            outcome.proposal.state,
            ProposalState::Applied,
            "a revision declaring the chain-root branch must apply; got {:?}",
            outcome.proposal.decision_reason
        );
        let after = query_task(&db.connect().unwrap(), &revision.id).unwrap().unwrap();
        assert!(
            after.pr_url.is_none(),
            "revision tasks never own a PR URL when the seam is on"
        );
        let root_after = query_task(&db.connect().unwrap(), &root_id).unwrap().unwrap();
        assert_eq!(root_after.pr_url.as_deref(), Some(url));
    }

    /// With the seam off — `submit_worker_proposal`'s default, matching how
    /// every other kind's tests submit — a `pr_created` declaration that
    /// conflicts with the task's existing binding must reproduce the exact
    /// pre-migration behaviour: warn and keep the existing binding,
    /// `Applied`, never `Rejected`. See `apply_pr_created`'s doc for why
    /// this specific inertness matters: `worker_proposals` (the flag
    /// gating whether `pr_created` can be submitted) is independent of
    /// this per-seam flag.
    #[test]
    fn pr_created_conflicting_binding_warns_and_applies_when_seam_disabled() {
        let (_dir, db) = crate::test_support::open_db();
        let product = crate::test_support::create_test_product(&db);
        let chore = crate::test_support::create_test_chore(&db, product.id, "Ship it");
        let execution = crate::test_support::create_ready_chore_execution(&db, chore.id.clone());

        let first = db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &chore.id,
                kind: ProposalKind::PrCreated,
                payload_json: r#"{"pr_url":"https://github.com/spinyfin/mono/pull/1"}"#,
                idempotency_key: "pr-1",
            })
            .unwrap()
            .unwrap();
        assert_eq!(first.proposal.state, ProposalState::Applied);

        let second = db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &chore.id,
                kind: ProposalKind::PrCreated,
                payload_json: r#"{"pr_url":"https://github.com/spinyfin/mono/pull/2"}"#,
                idempotency_key: "pr-2",
            })
            .unwrap()
            .unwrap();
        assert_eq!(
            second.proposal.state,
            ProposalState::Applied,
            "seam off must reproduce the pre-migration behaviour: warn, not reject"
        );

        let after = query_task(&db.connect().unwrap(), &chore.id).unwrap().unwrap();
        assert_eq!(
            after.pr_url.as_deref(),
            Some("https://github.com/spinyfin/mono/pull/1"),
            "the original binding must survive; the conflicting URL is never written"
        );
    }

    /// With the seam on, the same conflicting declaration must be a typed
    /// `Rejected` disposition. Uses `submit_worker_proposal_with_flags`
    /// directly (see its doc) rather than injecting a `FeatureFlagsStore`:
    /// `WorkDb` has no store of its own to query, so the flag's live value
    /// is always passed in by the caller that resolved it.
    #[test]
    fn pr_created_conflicting_binding_rejected_when_seam_enabled() {
        let (_dir, db) = crate::test_support::open_db();
        let product = crate::test_support::create_test_product(&db);
        let chore = crate::test_support::create_test_chore(&db, product.id, "Ship it");
        let execution = crate::test_support::create_ready_chore_execution(&db, chore.id.clone());

        let first = db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &chore.id,
                kind: ProposalKind::PrCreated,
                payload_json: r#"{"pr_url":"https://github.com/spinyfin/mono/pull/1"}"#,
                idempotency_key: "pr-1",
            })
            .unwrap()
            .unwrap();
        assert_eq!(first.proposal.state, ProposalState::Applied);

        let second = db
            .submit_worker_proposal_with_flags(
                SubmitWorkerProposalInput {
                    execution_id: &execution.id,
                    work_item_id: &chore.id,
                    kind: ProposalKind::PrCreated,
                    payload_json: r#"{"pr_url":"https://github.com/spinyfin/mono/pull/2"}"#,
                    idempotency_key: "pr-2",
                },
                true,
            )
            .unwrap()
            .unwrap();
        assert_eq!(second.proposal.state, ProposalState::Rejected);
        assert!(
            second
                .proposal
                .decision_reason
                .as_deref()
                .unwrap_or_default()
                .contains("already bound to"),
            "decision_reason should name the conflict: {:?}",
            second.proposal.decision_reason
        );

        let after = query_task(&db.connect().unwrap(), &chore.id).unwrap().unwrap();
        assert_eq!(
            after.pr_url.as_deref(),
            Some("https://github.com/spinyfin/mono/pull/1"),
            "the original binding must survive a rejected conflicting declaration"
        );
    }

    /// Binding a PR via `pr_created` must stamp `updated_at`, mirroring
    /// `WorkDb::reconciler_attach_pr_url`'s "set if not already set"
    /// semantics — downstream sorting and drift reconcilers key off it.
    #[test]
    fn pr_created_binding_updates_updated_at() {
        let (_dir, db) = crate::test_support::open_db();
        let product = crate::test_support::create_test_product(&db);
        let chore = crate::test_support::create_test_chore(&db, product.id, "Ship it");
        let execution = crate::test_support::create_ready_chore_execution(&db, chore.id.clone());
        // Back-date so `now_string()`'s second-resolution stamp is guaranteed
        // to differ from `before`, without burning wall-clock on a sleep.
        let before = "2020-01-01T00:00:00Z".to_owned();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET updated_at = ?2 WHERE id = ?1",
                params![chore.id, before],
            )
            .unwrap();

        let outcome = db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &chore.id,
                kind: ProposalKind::PrCreated,
                payload_json: r#"{"pr_url":"https://github.com/spinyfin/mono/pull/42"}"#,
                idempotency_key: "pr-42",
            })
            .unwrap()
            .unwrap();
        assert_eq!(outcome.proposal.state, ProposalState::Applied);

        let after = query_task(&db.connect().unwrap(), &chore.id).unwrap().unwrap();
        assert_eq!(
            after.pr_url.as_deref(),
            Some("https://github.com/spinyfin/mono/pull/42")
        );
        assert_ne!(after.updated_at, before, "binding a PR must stamp updated_at");
    }

    #[test]
    fn auto_apply_kinds_match_the_design_table() {
        assert_eq!(apply_policy(ProposalKind::Attention), ProposalApplyPolicy::AutoApply);
        assert_eq!(
            apply_policy(ProposalKind::EffortEscalation),
            ProposalApplyPolicy::AutoApply
        );
        assert_eq!(apply_policy(ProposalKind::Blocked), ProposalApplyPolicy::AutoApply);
        assert_eq!(
            apply_policy(ProposalKind::DeferredScope),
            ProposalApplyPolicy::AutoApply
        );
        assert_eq!(
            apply_policy(ProposalKind::AutomationOutcome),
            ProposalApplyPolicy::AutoApply
        );
        assert_eq!(apply_policy(ProposalKind::PrCreated), ProposalApplyPolicy::AutoApply);
        assert_eq!(apply_policy(ProposalKind::RunDone), ProposalApplyPolicy::AutoApply);
        assert_eq!(apply_policy(ProposalKind::Wait), ProposalApplyPolicy::AutoApply);
        assert_eq!(apply_policy(ProposalKind::ReviewVerdict), ProposalApplyPolicy::Async);
        for &kind in ProposalKind::PROGRESSION_VERBS {
            assert_eq!(apply_policy(kind), ProposalApplyPolicy::Scoped, "{kind}");
        }
    }

    /// The whole point of the kind: a declaration stamps the execution row,
    /// which is what the completion gate reads. Without this the gate can
    /// never see a declaration and every run backstops.
    #[test]
    fn run_done_stamps_the_declaration_on_the_execution_row() {
        let (_dir, db) = crate::test_support::open_db();
        let product = crate::test_support::create_test_product(&db);
        let chore = crate::test_support::create_test_chore(&db, product.id, "Ship it");
        let execution = crate::test_support::create_ready_chore_execution(&db, chore.id.clone());

        assert_eq!(db.execution_run_done_outcome(&execution.id).unwrap(), None);

        let outcome = db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &chore.id,
                kind: ProposalKind::RunDone,
                payload_json: r#"{"outcome":"delivered","summary":"opened the PR"}"#,
                idempotency_key: "done-1",
            })
            .unwrap()
            .unwrap();

        assert_eq!(outcome.proposal.state, ProposalState::Applied);
        assert_eq!(outcome.proposal.applied_ref.as_deref(), Some(execution.id.as_str()));
        assert_eq!(
            db.execution_run_done_outcome(&execution.id).unwrap(),
            Some(RunDoneOutcome::Delivered)
        );
    }

    /// A worker that declared `blocked` and then went on to deliver must
    /// end up with `delivered` as its operative declaration, and the
    /// earlier one marked `superseded` rather than left as a second
    /// simultaneously-applied answer.
    #[test]
    fn a_later_run_done_declaration_supersedes_the_earlier_one() {
        let (_dir, db) = crate::test_support::open_db();
        let product = crate::test_support::create_test_product(&db);
        let chore = crate::test_support::create_test_chore(&db, product.id, "Ship it");
        let execution = crate::test_support::create_ready_chore_execution(&db, chore.id.clone());

        let first = db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &chore.id,
                kind: ProposalKind::RunDone,
                payload_json: r#"{"outcome":"blocked","summary":"waiting on a decision"}"#,
                idempotency_key: "done-blocked",
            })
            .unwrap()
            .unwrap();
        assert_eq!(first.proposal.state, ProposalState::Applied);

        db.submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: &execution.id,
            work_item_id: &chore.id,
            kind: ProposalKind::RunDone,
            payload_json: r#"{"outcome":"delivered","summary":"blocker cleared; opened the PR"}"#,
            idempotency_key: "done-delivered",
        })
        .unwrap()
        .unwrap();

        assert_eq!(
            db.execution_run_done_outcome(&execution.id).unwrap(),
            Some(RunDoneOutcome::Delivered),
            "the newest declaration must be the operative one"
        );
        let refetched_first = db
            .list_worker_proposals_for_work_item(&chore.id, None, None)
            .unwrap()
            .into_iter()
            .find(|p| p.id == first.proposal.id)
            .expect("the first declaration row must still exist");
        assert_eq!(refetched_first.state, ProposalState::Superseded);
    }

    /// `run_done` is the one kind every execution kind can submit, including
    /// the ones that never bind a PR or a task. `automation_triage` is the
    /// sharpest case: its `work_item_id` is an automation, which is exactly
    /// what makes `pr_created` reject — this must not.
    #[test]
    fn run_done_applies_from_an_execution_whose_work_item_is_not_a_task() {
        let (_dir, db) = crate::test_support::open_db();
        let product = crate::test_support::create_test_product(&db);
        let automation = crate::test_support::seed_daily_automation(&db, &product.id);
        let execution = db
            .create_automation_triage_execution(&automation.id, "git@github.com:spinyfin/mono.git")
            .unwrap();

        let outcome = db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &automation.id,
                kind: ProposalKind::RunDone,
                payload_json: r#"{"outcome":"no_changes_needed","summary":"repo is clean"}"#,
                idempotency_key: "done-triage",
            })
            .unwrap()
            .unwrap();

        assert_eq!(outcome.proposal.state, ProposalState::Applied);
        assert_eq!(
            db.execution_run_done_outcome(&execution.id).unwrap(),
            Some(RunDoneOutcome::NoChangesNeeded)
        );
    }

    /// If a `Gated` kind is ever flipped to `AutoApply` in [`apply_policy`]
    /// before its arm is added to [`apply_in_transaction`]'s match, the
    /// submission must fail with a typed error the caller sees — not panic
    /// and take the socket connection down with it.
    #[test]
    fn flipping_a_gated_kind_to_autoapply_without_an_applier_errors_instead_of_panicking() {
        let (_dir, db) = crate::test_support::open_db();
        let mut conn = db.connect().unwrap();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();

        let mut preserved_attentions = Vec::new();
        let err = apply_in_transaction(
            &tx,
            "exec_missing",
            &mut "{}".to_owned(),
            ProposalKind::FollowupTask,
            "prp_missing",
            ApplyTransactionContext {
                verified_ci: None,
                prepared_guide: None,
                question_worker: None,
                flags: super::proposals::ProposalApplyFlags::default(),
                preserved_attentions: &mut preserved_attentions,
            },
        )
        .expect_err("no applier exists for FollowupTask; this must be an error, not a panic");
        assert!(
            err.to_string().contains("followup_task"),
            "error should name the unhandled kind: {err}"
        );
    }

    /// `followup_task` is the only kind kept gated — `review_verdict` is
    /// `Async` (staged at submit, applied by the reconciler) rather than
    /// human-gated. Task creation from a followup proposal always needs the
    /// human batch-accept gesture.
    #[test]
    fn followup_task_stays_gated() {
        assert_eq!(apply_policy(ProposalKind::FollowupTask), ProposalApplyPolicy::Gated);
        assert_eq!(apply_policy(ProposalKind::ReviewVerdict), ProposalApplyPolicy::Async);
    }
}
