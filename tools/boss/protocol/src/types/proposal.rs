//! Worker proposals: the mediated worker→engine submission mechanism that
//! replaces the marker/text-block seams (`[effort-escalation]`, `FOLLOWUPS:`,
//! hook-observed PR-creation inference, …) with durable, typed rows.
//!
//! `WorkerProposal` mirrors the `worker_proposals` table verbatim —
//! attribution, idempotency, and disposition state, all engine-owned.
//! `ProposalKind` is the closed v1 vocabulary; each kind has its own
//! payload struct (stored, JSON-encoded, in `WorkerProposal::payload_json`)
//! matching the design's "Data model" kinds table exactly.
//!
//! Design: `tools/boss/docs/designs/worker-proposal-api-replace-fragile-worker-to-engine-seams.md`
//! §"Data model". This module ships the wire types only; the engine
//! behavior lives elsewhere — submission/validation/attribution in
//! `boss_engine::app::proposals` / `boss_engine_proposal_validation`, and
//! the auto-apply pipeline in `boss_engine::work::proposal_apply`.

use super::answer_labels::AnswerOptionLabels;
use super::common::EffortLevel;
use serde::{Deserialize, Serialize};

/// Closed v1 vocabulary for `worker_proposals.kind`. Engine-owned: adding a
/// kind is an engine change, not a worker-side extension point (design
/// §"Non-goals": "A general-purpose workflow/plugin system"). Exhaustive
/// match enforces that every kind-keyed callsite handles a new variant
/// explicitly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalKind {
    Attention,
    EffortEscalation,
    Blocked,
    DeferredScope,
    FollowupTask,
    AutomationOutcome,
    PrCreated,
    ReviewGuide,
    ReviewReport,
    ReviewVerdict,
    FindingDisposition,
    ReviewOutcomes,
    RunDone,
    /// Worker-declared, time-bounded wait: the calling execution is
    /// deliberately idle on a long-running job and the produce-a-PR nudge
    /// ladder should hold until the wait expires. Re-running renews the
    /// wait, subject to the per-declaration and per-execution caps.
    Wait,
    /// Progression verbs (design 2.4). Each is accepted only from a
    /// `progression` execution, scope-checked against the neighbourhood that
    /// execution was spawned with, and applied through the existing engine path
    /// it names. See [`ProposalKind::is_progression_verb`].
    ///
    /// Create a revision on the stuck item's own open PR.
    Revise,
    /// Replace an unstarted automatic revision with a rebase revision.
    SupersedeRevision,
    /// Create a precursor chore and make the stuck item depend on it.
    Precursor,
    /// Add a dependency edge inside the neighbourhood.
    Depend,
    /// Remove a dependency edge inside the neighbourhood.
    Undepend,
    /// Explicitly restart the stuck item.
    Redispatch,
    /// Clear a `blocked_reason` whose probe is already clear.
    ClearSignal,
    /// Archive a dead revision of the item's chain.
    ArchiveRevision,
    /// Move the item `blocked -> todo` (or `in_review` when it already owns a
    /// bound PR) once its block reason is cleared.
    Unblock,
}

impl ProposalKind {
    pub const ALL: &'static [ProposalKind] = &[
        ProposalKind::Attention,
        ProposalKind::EffortEscalation,
        ProposalKind::Blocked,
        ProposalKind::DeferredScope,
        ProposalKind::FollowupTask,
        ProposalKind::AutomationOutcome,
        ProposalKind::PrCreated,
        ProposalKind::ReviewGuide,
        ProposalKind::ReviewReport,
        ProposalKind::ReviewVerdict,
        ProposalKind::FindingDisposition,
        ProposalKind::ReviewOutcomes,
        ProposalKind::RunDone,
        ProposalKind::Wait,
        ProposalKind::Revise,
        ProposalKind::SupersedeRevision,
        ProposalKind::Precursor,
        ProposalKind::Depend,
        ProposalKind::Undepend,
        ProposalKind::Redispatch,
        ProposalKind::ClearSignal,
        ProposalKind::ArchiveRevision,
        ProposalKind::Unblock,
    ];

    /// The verbs only a progression execution may submit (design 2.4). Every
    /// one of them mutates the work taxonomy, so none goes through the generic
    /// auto-apply pipeline: they are scope-checked and applied by
    /// `WorkDb::submit_progression_verb`.
    pub const PROGRESSION_VERBS: &'static [ProposalKind] = &[
        ProposalKind::Revise,
        ProposalKind::SupersedeRevision,
        ProposalKind::Precursor,
        ProposalKind::Depend,
        ProposalKind::Undepend,
        ProposalKind::Redispatch,
        ProposalKind::ClearSignal,
        ProposalKind::ArchiveRevision,
        ProposalKind::Unblock,
    ];

    /// `true` for the kinds in [`Self::PROGRESSION_VERBS`].
    pub fn is_progression_verb(self) -> bool {
        match self {
            ProposalKind::Revise
            | ProposalKind::SupersedeRevision
            | ProposalKind::Precursor
            | ProposalKind::Depend
            | ProposalKind::Undepend
            | ProposalKind::Redispatch
            | ProposalKind::ClearSignal
            | ProposalKind::ArchiveRevision
            | ProposalKind::Unblock => true,
            ProposalKind::Attention
            | ProposalKind::EffortEscalation
            | ProposalKind::Blocked
            | ProposalKind::DeferredScope
            | ProposalKind::FollowupTask
            | ProposalKind::AutomationOutcome
            | ProposalKind::PrCreated
            | ProposalKind::ReviewGuide
            | ProposalKind::ReviewReport
            | ProposalKind::ReviewVerdict
            | ProposalKind::FindingDisposition
            | ProposalKind::ReviewOutcomes
            | ProposalKind::RunDone
            | ProposalKind::Wait => false,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ProposalKind::Attention => "attention",
            ProposalKind::EffortEscalation => "effort_escalation",
            ProposalKind::Blocked => "blocked",
            ProposalKind::DeferredScope => "deferred_scope",
            ProposalKind::FollowupTask => "followup_task",
            ProposalKind::AutomationOutcome => "automation_outcome",
            ProposalKind::PrCreated => "pr_created",
            ProposalKind::ReviewGuide => "review_guide",
            ProposalKind::ReviewReport => "review_report",
            ProposalKind::ReviewOutcomes => "review_outcomes",
            ProposalKind::ReviewVerdict => "review_verdict",
            ProposalKind::FindingDisposition => "finding_disposition",
            ProposalKind::RunDone => "run_done",
            ProposalKind::Wait => "wait",
            ProposalKind::Revise => "revise",
            ProposalKind::SupersedeRevision => "supersede_revision",
            ProposalKind::Precursor => "precursor",
            ProposalKind::Depend => "depend",
            ProposalKind::Undepend => "undepend",
            ProposalKind::Redispatch => "redispatch",
            ProposalKind::ClearSignal => "clear_signal",
            ProposalKind::ArchiveRevision => "archive_revision",
            ProposalKind::Unblock => "unblock",
        }
    }
}

impl std::fmt::Display for ProposalKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ProposalKind {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "attention" => Ok(ProposalKind::Attention),
            "effort_escalation" => Ok(ProposalKind::EffortEscalation),
            "blocked" => Ok(ProposalKind::Blocked),
            "deferred_scope" => Ok(ProposalKind::DeferredScope),
            "followup_task" => Ok(ProposalKind::FollowupTask),
            "automation_outcome" => Ok(ProposalKind::AutomationOutcome),
            "pr_created" => Ok(ProposalKind::PrCreated),
            "review_guide" => Ok(ProposalKind::ReviewGuide),
            "review_report" => Ok(ProposalKind::ReviewReport),
            "review_outcomes" => Ok(ProposalKind::ReviewOutcomes),
            "review_verdict" => Ok(ProposalKind::ReviewVerdict),
            "finding_disposition" => Ok(ProposalKind::FindingDisposition),
            "run_done" => Ok(ProposalKind::RunDone),
            "wait" => Ok(ProposalKind::Wait),
            "revise" => Ok(ProposalKind::Revise),
            "supersede_revision" => Ok(ProposalKind::SupersedeRevision),
            "precursor" => Ok(ProposalKind::Precursor),
            "depend" => Ok(ProposalKind::Depend),
            "undepend" => Ok(ProposalKind::Undepend),
            "redispatch" => Ok(ProposalKind::Redispatch),
            "clear_signal" => Ok(ProposalKind::ClearSignal),
            "archive_revision" => Ok(ProposalKind::ArchiveRevision),
            "unblock" => Ok(ProposalKind::Unblock),
            other => Err(format!(
                "unknown proposal kind `{other}`; expected one of: attention, effort_escalation, \
                 blocked, deferred_scope, followup_task, automation_outcome, pr_created, review_guide, review_report, \
                 review_verdict, finding_disposition, review_outcomes, run_done, wait, revise, supersede_revision, precursor, depend, undepend, redispatch, clear_signal, \
                 archive_revision, unblock"
            )),
        }
    }
}

/// Lifecycle of a `worker_proposals` row. `proposed` is the durable ingress
/// state every submission starts in; everything else is a disposition.
///
/// - `applied`: the apply pipeline (auto-apply or the human batch-accept
///   gesture, per kind) produced an effect; `WorkerProposal::applied_ref`
///   points at the row it produced.
/// - `rejected`: a policy/human judgment declined the proposal (e.g. a
///   dedup verdict that an equivalent task already exists); `decision_reason`
///   carries why.
/// - `superseded`: a newer proposal in the same idempotency scope replaced
///   this one before it was decided (e.g. triage revises its outcome).
/// - `expired`: still undecided when the originating execution reached a
///   terminal state, for kinds that are only meaningful in-flight (v1:
///   `effort_escalation` and `blocked` only — never `followup_task`, whose
///   pending proposals outlive their execution in the `followup` attention
///   group).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalState {
    #[default]
    Proposed,
    Applied,
    Rejected,
    Superseded,
    Expired,
}

impl ProposalState {
    pub const ALL: &'static [ProposalState] = &[
        ProposalState::Proposed,
        ProposalState::Applied,
        ProposalState::Rejected,
        ProposalState::Superseded,
        ProposalState::Expired,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ProposalState::Proposed => "proposed",
            ProposalState::Applied => "applied",
            ProposalState::Rejected => "rejected",
            ProposalState::Superseded => "superseded",
            ProposalState::Expired => "expired",
        }
    }
}

impl std::fmt::Display for ProposalState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ProposalState {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "proposed" => Ok(ProposalState::Proposed),
            "applied" => Ok(ProposalState::Applied),
            "rejected" => Ok(ProposalState::Rejected),
            "superseded" => Ok(ProposalState::Superseded),
            "expired" => Ok(ProposalState::Expired),
            other => Err(format!(
                "unknown proposal state `{other}`; expected one of: \
                 proposed, applied, rejected, superseded, expired"
            )),
        }
    }
}

/// Closed vocabulary for `worker_proposals.decided_by`: who/what decided a
/// proposal's disposition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalDecider {
    /// An auto-apply policy applier acted without human/coordinator input.
    Policy,
    Coordinator,
    Human,
}

impl ProposalDecider {
    pub const ALL: &'static [ProposalDecider] = &[
        ProposalDecider::Policy,
        ProposalDecider::Coordinator,
        ProposalDecider::Human,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ProposalDecider::Policy => "policy",
            ProposalDecider::Coordinator => "coordinator",
            ProposalDecider::Human => "human",
        }
    }
}

impl std::fmt::Display for ProposalDecider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ProposalDecider {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "policy" => Ok(ProposalDecider::Policy),
            "coordinator" => Ok(ProposalDecider::Coordinator),
            "human" => Ok(ProposalDecider::Human),
            other => Err(format!(
                "unknown proposal decider `{other}`; expected one of: policy, coordinator, human"
            )),
        }
    }
}

/// One row in the `worker_proposals` ingress ledger — the durable record of
/// a `boss propose <kind>` submission. `payload_json` is the JSON encoding
/// of the kind-matched payload struct below (e.g. `kind = FollowupTask` ⇒
/// `payload_json` deserializes as [`FollowupTaskProposalPayload`]); this
/// type does not enforce that correspondence itself; the submission RPC
/// validates that correspondence at write time.
///
/// `(execution_id, idempotency_key)` is UNIQUE at the schema level, so a
/// retried or resumed `boss propose` call is safe to replay.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct WorkerProposal {
    pub id: String,
    pub execution_id: String,

    pub created_at: String,
    pub idempotency_key: String,
    pub kind: ProposalKind,
    pub payload_json: String,
    /// Durable ingress state. Fresh submissions default to `proposed`;
    /// pre-existing rows never predate this column since the table is new.
    #[serde(default)]
    #[builder(default)]
    pub state: ProposalState,

    /// Id of the row the apply pipeline produced (`atn_…`, `atg_…`,
    /// `task_…`, …). `None` until `state = applied`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_ref: Option<String>,

    /// When this proposal left `proposed`. `None` while still pending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_at: Option<String>,

    /// Who/what decided this proposal's disposition. `None` while still
    /// `proposed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_by: Option<ProposalDecider>,

    /// Human-readable reason for a `rejected` (or otherwise notable)
    /// disposition, e.g. `"duplicate of an existing task"`. `None` for
    /// proposals with no decision yet, and for most `applied` rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_reason: Option<String>,

    /// Work item this proposal was filed against, derived from the
    /// execution at insert time. Denormalised (rather than joined through
    /// `work_executions` on every read) so `ListProposals` can cheaply
    /// scope to "every proposal for this work item, across executions" —
    /// the read a resumed/successor run needs to see prior dispositions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item_id: Option<String>,
}

// ---------------------------------------------------------------------------
// Per-kind payloads (`WorkerProposal::payload_json`, typed)
// ---------------------------------------------------------------------------

/// Payload for `ProposalKind::Attention`. Auto-applies to an attention
/// item/group — the same rows detectors write today.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AttentionProposalPayload {
    pub body_markdown: String,
    pub title: String,
    /// Discriminator mirroring `work_attention_items.kind` (e.g.
    /// `"question"`, `"info"`). `None` → engine default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attention_kind: Option<String>,
}

/// Payload for `ProposalKind::EffortEscalation`. Auto-applies to a
/// worker-signal attention plus an auto-nudge pause, same as the legacy
/// `[effort-escalation]` marker.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EffortEscalationProposalPayload {
    pub reason: String,
    pub requested_level: EffortLevel,
}

/// Payload for `ProposalKind::Blocked`. Auto-applies to a worker-signal
/// attention plus a nudge pause, same as the legacy `[blocked]` marker
/// (which stays as the bootstrap fallback of last resort — see the
/// design's §"Failure semantics").
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BlockedProposalPayload {
    pub reason: String,
}

/// Payload for `ProposalKind::DeferredScope`. Auto-applies to a gated
/// follow-up work item plus a durable audit line on the originating item.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeferredScopeProposalPayload {
    /// The review finding this deferral answers. It is what links the
    /// follow-up to that finding's scope disposition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finding: Option<String>,
    pub reason: String,
    pub summary: String,
}

/// Payload for `ProposalKind::FollowupTask`. Gated: upserts a member into
/// the originating task's `followup` attention group; task creation still
/// requires the human batch-accept gesture (dedup/scoring verdicts run
/// there, not at submission).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FollowupTaskProposalPayload {
    pub proposed_description: String,
    pub proposed_name: String,
    pub rationale: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposed_effort: Option<EffortLevel>,
    /// One of `"task"` / `"chore"` / `"project"`. `None` → engine default
    /// (`"chore"`, matching `CreateChoreInput`'s historical default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposed_work_kind: Option<String>,
}

/// Payload for `ProposalKind::AutomationOutcome`. Internally tagged on
/// `outcome` so the two triage results (`produced_task` / `skip`) are
/// distinct, non-overlapping shapes rather than a struct with optional
/// fields for both. Auto-applies with a provenance check: `ProducedTask`
/// validates `task_id` exists and carries a matching `source_automation_id`
/// before finalization reads it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum AutomationOutcomeProposalPayload {
    ProducedTask { task_id: String },
    Skip { reason: String },
}

/// Payload for `ProposalKind::PrCreated`. Auto-applies with verification
/// (URL shape + product-repo slug, branch match against the execution)
/// before binding the PR to the work item — the worker's terminal action,
/// replacing the hook-observed `gh pr create` stdout inference.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PrCreatedProposalPayload {
    pub pr_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
}

/// Payload for `ProposalKind::ReviewReport`. The report is a structured JSON
/// object produced by one review-batch member. Submission verifies that the
/// member belongs to the caller's execution and batch, then marks that member
/// reported and links this proposal through `report_proposal_id`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ReviewReportProposalPayload {
    pub batch_id: String,
    /// Immutable review target the report was prepared against. The engine
    /// compares this with the persisted batch target before accepting it.
    pub target_sha: String,
    pub report: serde_json::Value,
}

/// Payload for `ProposalKind::ReviewVerdict`. A supervisor submits its
/// consolidated verdict against one batch. Verdict application is deliberately
/// asynchronous, so the newest submission remains `proposed` until that
/// applier lands; a newer verdict supersedes any earlier undecided verdict
/// for the same batch.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ReviewVerdictProposalPayload {
    pub batch_id: String,
    pub verdict: serde_json::Value,
}

/// Closed vocabulary for a revision worker's disposition of an automated-review
/// finding it resolves without the code change the finding's text implies.
///
/// The first three are *rejections*: the worker disputes the finding, so the
/// repo owner may be asked to confirm them. [`Self::ScopeDisposition`] is a
/// *resolution*: the finding itself asked for a recorded disposition (its
/// structured `required_resolution` is `scope_disposition`) and the worker
/// recorded it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingDisposition {
    /// The finding's factual premise is false.
    RejectedPremise,
    /// The reported defect could not be reproduced.
    NotReproducible,
    /// The finding is already addressed by existing code or behaviour.
    AlreadyHandled,
    /// The finding asked for a recorded scope disposition as its resolution
    /// and the worker recorded one. Accepted only for a finding whose
    /// structured `required_resolution` is `scope_disposition`, and only when
    /// the evidence cites the PR, commit, or `file:line` named in that
    /// finding's `resolution_rationale`. It does not count toward rejection
    /// thresholds, but always requires the owner's confirmation of the scope.
    ScopeDisposition,
}

impl FindingDisposition {
    pub const ALL: &'static [FindingDisposition] = &[
        FindingDisposition::RejectedPremise,
        FindingDisposition::NotReproducible,
        FindingDisposition::AlreadyHandled,
        FindingDisposition::ScopeDisposition,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            FindingDisposition::RejectedPremise => "rejected_premise",
            FindingDisposition::NotReproducible => "not_reproducible",
            FindingDisposition::AlreadyHandled => "already_handled",
            FindingDisposition::ScopeDisposition => SCOPE_DISPOSITION,
        }
    }

    /// Whether this disposition disputes the finding (and so is subject to the
    /// owner's confirm-or-overturn gate) rather than resolving it as asked.
    pub fn is_rejection(self) -> bool {
        !matches!(self, FindingDisposition::ScopeDisposition)
    }
}

/// Wire name of [`FindingDisposition::ScopeDisposition`], which is also the
/// name of the structured resolution a review finding can require.
pub const SCOPE_DISPOSITION: &str = "scope_disposition";

impl std::fmt::Display for FindingDisposition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for FindingDisposition {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "rejected_premise" => Ok(FindingDisposition::RejectedPremise),
            "not_reproducible" => Ok(FindingDisposition::NotReproducible),
            "already_handled" => Ok(FindingDisposition::AlreadyHandled),
            SCOPE_DISPOSITION => Ok(FindingDisposition::ScopeDisposition),
            other => Err(format!(
                "unknown finding disposition `{other}`; expected one of: \
                 rejected_premise, not_reproducible, already_handled, scope_disposition"
            )),
        }
    }
}

/// Payload for [`ProposalKind::FindingDisposition`]: a revision worker's
/// evidence-backed disposition (a rejection, or the scope disposition the
/// finding itself asked for) of an automated-review finding listed in its
/// revision description.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FindingDispositionProposalPayload {
    pub finding_id: String,
    pub disposition: FindingDisposition,
    pub evidence: String,
}

/// A complete disposition set for the review findings assigned to this run.
/// On acceptance the ledger wraps this submission with the engine-resolved
/// remediation PR URL, retaining the branch verification's scope.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReviewOutcomesProposalPayload {
    pub outcomes: Vec<ReviewFindingOutcome>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReviewFindingDisposition {
    Fixed,
    NotFixed,
    NotApplicable,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReviewFindingOutcome {
    pub finding_id: String,
    pub outcome: ReviewFindingDisposition,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_sha: Option<String>,
}

impl ReviewOutcomesProposalPayload {
    pub fn validate(&self) -> Result<(), String> {
        let mut ids = std::collections::BTreeSet::new();
        for finding in &self.outcomes {
            if finding.finding_id.trim().is_empty() || !ids.insert(&finding.finding_id) {
                return Err("finding ids must be nonempty and appear exactly once".into());
            }
            if finding.outcome == ReviewFindingDisposition::Fixed {
                if !finding
                    .commit_sha
                    .as_deref()
                    .is_some_and(|sha| sha.len() == 40 && sha.bytes().all(|byte| byte.is_ascii_hexdigit()))
                {
                    return Err(format!(
                        "fixed finding {} requires a full commit_sha",
                        finding.finding_id
                    ));
                }
            } else if !finding
                .reason
                .as_deref()
                .is_some_and(|reason| !reason.trim().is_empty())
            {
                return Err(format!("finding {} requires a reason unless fixed", finding.finding_id));
            }
        }
        Ok(())
    }
}

/// How a run ended, as the worker itself states it in a
/// [`RunDoneProposalPayload`]. Closed vocabulary: the engine branches on
/// this, so "some other thing happened" is not an option a worker gets to
/// invent — an outcome the list cannot express is a `blocked` declaration
/// plus prose, not a new variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunDoneOutcome {
    /// The run produced its deliverable: a PR was opened or pushed to, a
    /// review verdict was written, a comment reply was posted, a triage
    /// outcome was declared. What "the deliverable" is varies by execution
    /// kind; that the worker is finished does not.
    Delivered,
    /// The run verified there was nothing to produce — the change is
    /// already on the base branch, the reviewer finding needs no code
    /// change, the automation found a clean repo. The same claim the
    /// retired `NO_CHANGES_NEEDED` text marker used to make, on the typed
    /// declaration channel.
    NoChangesNeeded,
    /// The run is over without delivering: the worker cannot proceed. This
    /// is a *terminal* declaration, distinct from
    /// [`ProposalKind::Blocked`], which pauses a run that is still live —
    /// a worker that is stopping for good after being blocked declares
    /// both, and the pair is what tells the engine "the blocker is why
    /// this run is finished" rather than "wake me when it clears".
    Blocked,
    /// Stop this attempt and resume automatically after the recorded prerequisites settle.
    WaitingPrerequisites,
}

impl RunDoneOutcome {
    pub const ALL: &'static [RunDoneOutcome] = &[
        RunDoneOutcome::Delivered,
        RunDoneOutcome::NoChangesNeeded,
        RunDoneOutcome::Blocked,
        RunDoneOutcome::WaitingPrerequisites,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            RunDoneOutcome::Delivered => "delivered",
            RunDoneOutcome::NoChangesNeeded => "no_changes_needed",
            RunDoneOutcome::Blocked => "blocked",
            RunDoneOutcome::WaitingPrerequisites => "waiting_prerequisites",
        }
    }
}

impl std::fmt::Display for RunDoneOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for RunDoneOutcome {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "delivered" => Ok(RunDoneOutcome::Delivered),
            "no_changes_needed" => Ok(RunDoneOutcome::NoChangesNeeded),
            "blocked" => Ok(RunDoneOutcome::Blocked),
            "waiting_prerequisites" => Ok(RunDoneOutcome::WaitingPrerequisites),
            other => Err(format!(
                "unknown run-done outcome `{other}`; expected one of: delivered, \
                 no_changes_needed, blocked, waiting_prerequisites"
            )),
        }
    }
}

/// Payload for [`ProposalKind::RunDone`] — the worker's terminal
/// declaration that its run is finished.
///
/// This is the one proposal kind that is meaningful for **every** execution
/// kind, because it says nothing about a PR: a revision that pushed to its
/// chain root's branch, a reviewer that wrote a verdict artifact, an
/// answer-agent that posted a reply, and a triage pass that created a task
/// all declare with the same verb. That universality is the point — the
/// kinds that terminate without creating anything are exactly the ones the
/// engine could previously only guess about.
///
/// `summary` is required prose (single line, no markdown structure
/// expected): a human reading the stored row must be able to tell what the
/// worker claims it did without opening the transcript. It is deliberately
/// not optional — a bare "done" is the same information vacuum the
/// declaration exists to fill.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunDoneProposalPayload {
    pub outcome: RunDoneOutcome,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<super::OperatorQuestion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_ci_evidence: Option<super::QueueCiEvidence>,
    /// Superseding PR reference (URL, `owner/repo#N`, `#N`, or number) when
    /// asking to close the bound PR as superseded (`blocked` with `yes_no`)
    /// or when declaring `delivered` after closing it with approval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
}

/// Payload for [`ProposalKind::Wait`]. Auto-applies to a time-bounded
/// wait on the calling execution: while unexpired, the produce-a-PR
/// nudge ladder and its circuit breaker are held. The 2-hour stale-worker
/// reap and every other safety check keep firing.
///
/// `duration_secs` is the requested extension, already converted from the
/// CLI's `--duration` flag. The engine rejects a value above
/// [`WAIT_MAX_DURATION_SECS`] and a cumulative total above
/// [`WAIT_MAX_TOTAL_SECS_PER_EXECUTION`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WaitProposalPayload {
    pub duration_secs: u64,
    pub reason: String,
    /// Optional handle for what the worker is waiting on: a background
    /// task id, a pid, or a file path. Recorded in the proposal row and
    /// engine log; the engine does not watch it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_on: Option<String>,
}

/// Maximum duration of a single `wait` declaration, in seconds (2 hours).
pub const WAIT_MAX_DURATION_SECS: u64 = 2 * 60 * 60;

/// Maximum cumulative wait-extension granted to one execution, in seconds
/// (4 hours). Each declaration's requested duration counts in full against
/// this cap, including renewals, so overlapping waits cannot run forever.
pub const WAIT_MAX_TOTAL_SECS_PER_EXECUTION: u64 = 4 * 60 * 60;

// ---------------------------------------------------------------------------
// Progression verbs (design 2.4 / 2.5)
// ---------------------------------------------------------------------------

/// Payload for [`ProposalKind::SupersedeRevision`]: an unstarted automatic
/// revision and the recorded evidence for replacing it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SupersedeRevisionProposalPayload {
    pub revision: String,
    pub reason: String,
}

/// Payload for [`ProposalKind::Revise`]: the brief of a revision on the item's
/// own open PR. Counts against the create budget.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReviseProposalPayload {
    pub brief: String,
}

/// Payload for [`ProposalKind::Precursor`]: a chore the stuck item will depend
/// on (a red check that belongs on `main`, a missing prerequisite). Counts
/// against the create budget.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PrecursorProposalPayload {
    pub name: String,
    pub brief: String,
}

/// Payload for [`ProposalKind::Depend`]: `on` is a work-item id (`task_…` or a
/// short `T<n>`) inside the run's neighbourhood. The stuck item becomes its
/// dependent.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DependProposalPayload {
    pub on: String,
}

/// Payload for [`ProposalKind::Undepend`]: drop the edge from the stuck item to
/// `on`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UndependProposalPayload {
    pub on: String,
}

/// Payload for [`ProposalKind::Redispatch`]. The addendum quotes a declared
/// blocker and the evidence that it is stale (design 2.9); it is appended to the
/// item's description so the next worker does not re-declare it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RedispatchProposalPayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brief_addendum: Option<String>,
}

/// The block reasons [`ProposalKind::ClearSignal`] may name: the ones the merge
/// poller's polymorphic clear path owns.
pub const CLEARABLE_BLOCK_REASONS: &[&str] = &["merge_conflict", "ci_failure", "ci_failure_exhausted"];

/// Payload for [`ProposalKind::ClearSignal`]. `reason` is the `blocked_reason`
/// to clear (one of [`CLEARABLE_BLOCK_REASONS`]), not an explanation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClearSignalProposalPayload {
    pub reason: String,
}

/// Payload for [`ProposalKind::ArchiveRevision`]: a revision of the item's own
/// chain that is dead and whose parent PR is green.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArchiveRevisionProposalPayload {
    pub revision: String,
    pub reason: String,
}

/// Payload for [`ProposalKind::Unblock`]. It carries nothing: the verb names
/// the stuck item and moves it `blocked -> todo`, or `in_review` when the item
/// already owns a bound PR.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct UnblockProposalPayload {}

/// How a progression run ended, recorded on its execution
/// (`work_executions.progression_disposition`) when it declares `done`
/// (design 2.5). There is deliberately no "needs a human" value: a run that
/// needs the owner must say what it needs, as a question (`Asked`).
/// `Withdrawn` is written at finalization when that question never reached
/// the owner because work resumed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgressionDisposition {
    /// `done --outcome delivered`: the run acted, or diagnosed and left the
    /// item for the work it created.
    Progressed,
    /// `done --outcome no-changes-needed`: the run judged the item not stuck in
    /// a way any verb addresses. Files nothing.
    NoAction,
    /// `done --outcome blocked` with a question: the owner was asked.
    Asked,
    /// A question was filed at submission, then withdrawn at finalization
    /// because work had resumed. Distinct from [`Self::Asked`] (the question
    /// never reached the owner) and from [`Self::NoAction`] (three consecutive
    /// `no_action` runs fire the escalation ladder).
    Withdrawn,
}

impl ProgressionDisposition {
    pub const ALL: &'static [ProgressionDisposition] = &[
        ProgressionDisposition::Progressed,
        ProgressionDisposition::NoAction,
        ProgressionDisposition::Asked,
        ProgressionDisposition::Withdrawn,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ProgressionDisposition::Progressed => "progressed",
            ProgressionDisposition::NoAction => "no_action",
            ProgressionDisposition::Asked => "asked",
            ProgressionDisposition::Withdrawn => "withdrawn",
        }
    }

    /// The disposition a `done` outcome records.
    pub fn for_outcome(outcome: RunDoneOutcome) -> Self {
        match outcome {
            RunDoneOutcome::Delivered => ProgressionDisposition::Progressed,
            RunDoneOutcome::NoChangesNeeded => ProgressionDisposition::NoAction,
            RunDoneOutcome::Blocked => ProgressionDisposition::Asked,
            RunDoneOutcome::WaitingPrerequisites => ProgressionDisposition::NoAction,
        }
    }
}

impl std::fmt::Display for ProgressionDisposition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ProgressionDisposition {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "progressed" => Ok(ProgressionDisposition::Progressed),
            "no_action" => Ok(ProgressionDisposition::NoAction),
            "asked" => Ok(ProgressionDisposition::Asked),
            "withdrawn" => Ok(ProgressionDisposition::Withdrawn),
            other => Err(format!(
                "unknown progression disposition `{other}`; expected one of: progressed, no_action, asked, withdrawn"
            )),
        }
    }
}

/// Which of the four numbered reasons in design 2.5 ("When a question is
/// permitted") a progression question cites. Required on a progression `ask`,
/// carried on the `done` payload under `criterion` and stored with it, so the
/// stuck report can list the criterion each progression question cited.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgressionQuestionCriterion {
    /// Criterion 1: the action the item needs is human-only (park, archive the
    /// item itself, change priority, merge, reap a worker, answer an open question).
    HumanOnlyAction,
    /// Criterion 2: every direct verb that applies to the stuck kind has been tried or is
    /// refused (fingerprint, redispatch bound, budget).
    VerbsExhausted,
    /// Criterion 3: a declared blocker, or the item's own brief and design doc, names a
    /// decision only the owner can make.
    HumanDecision,
    /// Criterion 4: the evidence contradicts itself in a way that changes product
    /// behaviour, so any direct action would be a guess.
    ContradictoryEvidence,
}

impl ProgressionQuestionCriterion {
    pub const ALL: &'static [ProgressionQuestionCriterion] = &[
        ProgressionQuestionCriterion::HumanOnlyAction,
        ProgressionQuestionCriterion::VerbsExhausted,
        ProgressionQuestionCriterion::HumanDecision,
        ProgressionQuestionCriterion::ContradictoryEvidence,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ProgressionQuestionCriterion::HumanOnlyAction => "human_only_action",
            ProgressionQuestionCriterion::VerbsExhausted => "verbs_exhausted",
            ProgressionQuestionCriterion::HumanDecision => "human_decision",
            ProgressionQuestionCriterion::ContradictoryEvidence => "contradictory_evidence",
        }
    }

    /// The number the brief gives this criterion (1 to 4).
    pub fn number(self) -> u8 {
        match self {
            ProgressionQuestionCriterion::HumanOnlyAction => 1,
            ProgressionQuestionCriterion::VerbsExhausted => 2,
            ProgressionQuestionCriterion::HumanDecision => 3,
            ProgressionQuestionCriterion::ContradictoryEvidence => 4,
        }
    }
}

impl std::fmt::Display for ProgressionQuestionCriterion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ProgressionQuestionCriterion {
    type Err = String;
    /// Accepts the numbered form the brief teaches (`3`) and the stored name
    /// (`human_decision`).
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .copied()
            .find(|criterion| s == criterion.as_str() || s == criterion.number().to_string())
            .ok_or_else(|| {
                format!(
                    "unknown question criterion `{s}`; expected 1-4 or one of: human_only_action, \
                     verbs_exhausted, human_decision, contradictory_evidence"
                )
            })
    }
}

/// The question criterion a stored `run_done` payload cites, if any. The
/// criterion rides beside the typed [`RunDoneProposalPayload`] (as a `criterion`
/// key of the stored JSON) rather than inside it, so the many existing payload
/// literals are unaffected; readers that predate it ignore the key.
pub fn run_done_question_criterion(payload_json: &str) -> Option<ProgressionQuestionCriterion> {
    serde_json::from_str::<serde_json::Value>(payload_json)
        .ok()?
        .get("criterion")?
        .as_str()?
        .parse()
        .ok()
}

// ---------------------------------------------------------------------------
// Submission errors and rate caps (the `SubmitProposal` / `ListProposals` RPCs)
// ---------------------------------------------------------------------------

/// Why a `SubmitProposal` / `ListProposals` call was refused.
///
/// The whole point of the proposal API is that a bad submission produces an
/// *immediate, typed* failure the worker can act on mid-run, rather than a
/// silent parse failure discovered at Stop (design §"Failure semantics":
/// "Malformed submission → immediate typed error, worker fixes in-run. This
/// is the primary win over parse-at-a-distance"). So the code is a closed
/// vocabulary keyed on what the caller must *do differently*, not a single
/// bucket with prose inside.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalErrorCode {
    /// The payload did not satisfy its kind's schema. Remediation: read
    /// [`ProposalSubmissionError::field_errors`], fix those fields, retry.
    ValidationFailed,
    /// A per-execution rate cap is exhausted
    /// ([`PROPOSAL_CAP_TOTAL_PER_EXECUTION`] /
    /// [`PROPOSAL_CAP_PER_KIND_PER_EXECUTION`]). Remediation: none in-run —
    /// this is runaway-loop protection, and the caps are generous enough
    /// that hitting one means something is looping.
    RateLimited,
    /// The connection has no local socket peer pid, so the engine cannot
    /// derive who is proposing. v1 scopes the proposal API to local workers
    /// (design §"Non-goals": remote SSH workers have no peer pid and are
    /// rejected until per-run token auth exists). Remediation: none — use
    /// the `[blocked]` bootstrap marker.
    NoLocalPeer,
    /// A local peer pid was present but its process ancestry contains no
    /// registered worker run, so the call cannot be attributed to an
    /// execution. Fails closed rather than trusting the caller-supplied run
    /// id — attribution is verified identity, never a worker-supplied flag.
    AttributionUnresolved,
    /// The caller-supplied `BOSS_RUN_ID` disagrees with the run the socket
    /// peer resolves to. `BOSS_RUN_ID` is a cross-check, not a credential
    /// (design §"Transport and authn"); a mismatch means a misconfigured
    /// env or a command copy-pasted across worker panes.
    AttributionMismatch,
    /// Attribution succeeded but the execution row it names is gone (or its
    /// work item is unreadable) — a stale registry entry for a pruned
    /// execution.
    UnknownExecution,
    /// The engine declined the submission on state or content grounds and
    /// stored **nothing**: the message says why (for a review guide: the
    /// execution has no running attempt, the comparison changed, or the
    /// guide body failed validation). Distinct from a stored `rejected`
    /// proposal row — there is no row, so a later retry is a fresh
    /// submission that is judged on the engine's state at that moment,
    /// never a replay of this refusal. Remediation: fix the content, or
    /// wait for the state the message names, then submit again.
    NotAccepted,
    /// The engine failed to persist or read the proposal. Distinguished
    /// from every code above so a worker does not "fix" a payload that was
    /// never the problem.
    Internal,
}

impl ProposalErrorCode {
    pub const ALL: &'static [ProposalErrorCode] = &[
        ProposalErrorCode::ValidationFailed,
        ProposalErrorCode::RateLimited,
        ProposalErrorCode::NoLocalPeer,
        ProposalErrorCode::AttributionUnresolved,
        ProposalErrorCode::AttributionMismatch,
        ProposalErrorCode::UnknownExecution,
        ProposalErrorCode::NotAccepted,
        ProposalErrorCode::Internal,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ProposalErrorCode::ValidationFailed => "validation_failed",
            ProposalErrorCode::RateLimited => "rate_limited",
            ProposalErrorCode::NoLocalPeer => "no_local_peer",
            ProposalErrorCode::AttributionUnresolved => "attribution_unresolved",
            ProposalErrorCode::AttributionMismatch => "attribution_mismatch",
            ProposalErrorCode::UnknownExecution => "unknown_execution",
            ProposalErrorCode::NotAccepted => "not_accepted",
            ProposalErrorCode::Internal => "internal",
        }
    }
}

impl std::fmt::Display for ProposalErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One field-scoped validation complaint. `field` is the payload key as the
/// worker wrote it (`"reason"`, `"outcome"`, `"pr_url"`), so a CLI can point
/// at the offending flag by name instead of echoing a whole-payload error.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProposalFieldError {
    pub field: String,
    pub message: String,
}

impl ProposalFieldError {
    pub fn new(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            field: field.into(),
            message: message.into(),
        }
    }
}

/// A refused submission or listing, as returned by the `SubmitProposal` /
/// `ListProposals` RPCs.
///
/// `message` is always populated and human-readable on its own;
/// `field_errors` is non-empty only for [`ProposalErrorCode::ValidationFailed`]
/// and carries the per-field detail that makes fix-and-retry mechanical.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProposalSubmissionError {
    pub code: ProposalErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub field_errors: Vec<ProposalFieldError>,
}

impl ProposalSubmissionError {
    /// Reject a replay key that belongs to a different proposal kind.
    pub fn idempotency_key_kind_mismatch(key: &str, existing: &WorkerProposal) -> Self {
        Self::validation(vec![ProposalFieldError::new(
            "idempotency_key",
            format!(
                "idempotency_key `{key}` was already used for a `{}` proposal (id {}); reuse it \
                 only for a genuine retry of the same submission, or choose a different key",
                existing.kind, existing.id
            ),
        )])
    }

    /// A non-validation refusal: a code plus a human-readable explanation,
    /// with no per-field detail.
    pub fn new(code: ProposalErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            field_errors: Vec::new(),
        }
    }

    /// A [`ProposalErrorCode::ValidationFailed`] refusal carrying one
    /// complaint per offending field. The summary `message` names the count
    /// so a caller that only logs the message still says something useful.
    pub fn validation(field_errors: Vec<ProposalFieldError>) -> Self {
        let message = match field_errors.len() {
            1 => format!(
                "proposal payload is invalid: {} — {}",
                field_errors[0].field, field_errors[0].message
            ),
            n => format!("proposal payload is invalid: {n} field errors"),
        };
        Self {
            code: ProposalErrorCode::ValidationFailed,
            message,
            field_errors,
        }
    }
}

impl std::fmt::Display for ProposalSubmissionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for ProposalSubmissionError {}

/// Maximum proposals one execution may submit across all kinds.
///
/// Deliberately generous: per design §"Transport and authn", "the goal is
/// runaway-loop protection and attribution, not scarcity". A run that files
/// 32 proposals is looping, not working.
pub const PROPOSAL_CAP_TOTAL_PER_EXECUTION: usize = 32;

/// Maximum proposals of any single kind one execution may submit. Bounds a
/// loop that is stuck re-proposing one thing without consuming the whole
/// total budget, which would mask the pattern.
pub const PROPOSAL_CAP_PER_KIND_PER_EXECUTION: usize = 8;

/// The finished Markdown guide, submitted by its execution through SubmitProposal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewGuideProposalPayload {
    pub body_markdown: String,
}

/// Body of a labelled `No:` section, stopping at `Recommendation:`.
pub fn explanation_no_section(explanation: &str) -> Option<String> {
    explanation_section(explanation, "No:")
}

/// Body of the section introduced by `heading` (for example `Bypass limit:`),
/// stopping at `Recommendation:`.
pub fn explanation_section(explanation: &str, heading: &str) -> Option<String> {
    let mut in_section = false;
    let mut body = Vec::new();
    for line in explanation.lines() {
        let trimmed = line.trim();
        if !in_section {
            if trimmed == heading {
                in_section = true;
            }
            continue;
        }
        if trimmed == "Recommendation:" {
            break;
        }
        if !trimmed.is_empty() {
            body.push(trimmed);
        }
    }
    if body.is_empty() { None } else { Some(body.join(" ")) }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct OperatorQuestion {
    /// Absent on the wire for a prerequisite proposal: the engine writes the
    /// canonical wording during validation.
    #[serde(default)]
    pub text: String,
    pub answer_type: OperatorAnswerType,
    pub explanation: String,
}

impl OperatorQuestion {
    /// Reject questions whose human-facing text, choice labels, or decision
    /// explanation (everything outside `Details:`) instruct the owner to run a
    /// `boss` or `bossctl` CLI command, or leak internal execution ids, engine
    /// state names, or occupancy jargon. Name work by its title and pull
    /// request in plain language. Questions must carry a structured
    /// executable disposition so selecting the option performs the action
    /// directly instead of sending the owner to a terminal.
    pub fn validate_no_cli_instructions(&self) -> Result<(), String> {
        Self::reject_owner_facing_leak(&self.text)?;
        let decision_explanation = explanation_before_details(&self.explanation);
        Self::reject_owner_facing_leak(decision_explanation)?;
        match &self.answer_type {
            OperatorAnswerType::MultipleChoice { choices, options, .. } => {
                for choice in choices {
                    Self::reject_owner_facing_leak(choice)?;
                }
                for option in options {
                    Self::reject_owner_facing_leak(&option.label)?;
                }
            }
            OperatorAnswerType::PerItemChoice { items, choices, .. } => {
                for choice in choices {
                    Self::reject_owner_facing_leak(choice)?;
                }
                for item in items {
                    Self::reject_owner_facing_leak(&item.label)?;
                }
            }
            OperatorAnswerType::YesNo
            | OperatorAnswerType::CreatePrerequisiteTask { .. }
            | OperatorAnswerType::LinkPrerequisiteTask { .. } => {}
        }
        Ok(())
    }

    fn reject_owner_facing_leak(text: &str) -> Result<(), String> {
        if let Some(cmd) = contains_boss_cli_instruction(text) {
            return Err(cli_instruction_error(cmd));
        }
        if let Some(leak) = contains_engine_jargon(text) {
            return Err(engine_jargon_error(leak));
        }
        Ok(())
    }
}

fn cli_instruction_error(cmd: &str) -> String {
    format!(
        "operator question must not instruct the owner to run a CLI command (`{cmd}`); \
         use a structured executable disposition (such as `remove_dependency`, `restart`, \
         `archive_revision`, `retry_ci`, `archive`, or `park`) so selecting the option \
         performs the action directly"
    )
}

fn engine_jargon_error(leak: &str) -> String {
    format!(
        "operator question must not include internal execution ids, engine state names, \
         or occupancy jargon (`{leak}`); name the work by its title and pull request in \
         plain language"
    )
}

/// Return the decision-facing portion of a labelled explanation (everything
/// before a `Details:` section header). Technical evidence in `Details:` may
/// quote raw worker logs; decision sections (`Context:`, `Yes:`, `No:`,
/// `Recommendation:`) must not tell the owner to run CLI commands.
fn explanation_before_details(explanation: &str) -> &str {
    let mut offset = 0usize;
    for line in explanation.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed == "Details:" || trimmed.starts_with("Details:") || trimmed == "## Details" {
            return &explanation[..offset];
        }
        offset += line.len();
    }
    explanation
}

/// Detect a `boss <subcommand>` or `bossctl <subcommand>` CLI command in prose.
///
/// Only exact lowercase `boss` (after stripping surrounding quotes/backticks/brackets)
/// followed by a known Boss CLI subcommand or `<kind>` placeholder matches, so
/// ordinary English prose ("Boss's progression agent", "Boss has stopped",
/// "the Boss engine") is never falsely flagged. `bossctl` followed by any
/// argument always matches because `bossctl` is exclusively a CLI binary name.
pub fn contains_boss_cli_instruction(text: &str) -> Option<&'static str> {
    const WRAP: &[char] = &[
        '`', '\'', '"', '(', ')', '[', ']', '{', '}', ',', '.', ';', ':', '?', '!',
    ];
    let tokens: Vec<&str> = text.split_whitespace().collect();
    for pair in tokens.windows(2) {
        let first = pair[0].trim_matches(WRAP);
        let second = pair[1].trim_matches(WRAP);
        if second.is_empty() {
            continue;
        }
        if first.eq_ignore_ascii_case("bossctl") {
            return Some("bossctl");
        }
        if first == "boss" {
            let sub = second.to_ascii_lowercase();
            let matched = match sub.as_str() {
                "task" => Some("boss task"),
                "chore" => Some("boss chore"),
                "project" => Some("boss project"),
                "product" => Some("boss product"),
                "engine" => Some("boss engine"),
                "pr" => Some("boss pr"),
                "propose" => Some("boss propose"),
                "attention" => Some("boss attention"),
                "comment" => Some("boss comment"),
                "handoff" => Some("boss handoff"),
                "guidance" => Some("boss guidance"),
                "attach" => Some("boss attach"),
                "cost" => Some("boss cost"),
                "plan" => Some("boss plan"),
                "review" => Some("boss review"),
                "work" => Some("boss work"),
                "dispatch" => Some("boss dispatch"),
                "agents" => Some("boss agents"),
                "hosts" => Some("boss hosts"),
                "executions" => Some("boss executions"),
                "<kind>" => Some("boss <kind>"),
                _ => None,
            };
            if matched.is_some() {
                return matched;
            }
        }
    }
    None
}

/// Detect internal execution ids, engine state names, and occupancy jargon
/// in owner-facing question prose. `Details:` may still quote logs; this
/// scan is applied to the question text, choice labels, and the decision
/// explanation before `Details:`.
pub fn contains_engine_jargon(text: &str) -> Option<&'static str> {
    if contains_execution_id(text) {
        return Some("execution id");
    }
    let lower = text.to_ascii_lowercase();
    if lower.contains("waiting_dependency") {
        return Some("waiting_dependency");
    }
    if lower.contains("human_driven") {
        return Some("human_driven");
    }
    if lower.contains("occupancy execution") {
        return Some("occupancy execution");
    }
    None
}

fn contains_execution_id(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + 6 < bytes.len() {
        if bytes[i..].starts_with(b"exec_") {
            let mut j = i + 5;
            let hex_start = j;
            while j < bytes.len() && bytes[j].is_ascii_hexdigit() {
                j += 1;
            }
            if j > hex_start && j < bytes.len() && bytes[j] == b'_' {
                j += 1;
                let suffix_start = j;
                while j < bytes.len() && bytes[j].is_ascii_alphanumeric() {
                    j += 1;
                }
                if j > suffix_start {
                    let before_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
                    let after_ok = j == bytes.len() || !bytes[j].is_ascii_alphanumeric();
                    if before_ok && after_ok {
                        return true;
                    }
                }
            }
        }
        i += 1;
    }
    false
}

/// What a per-item decision card is about: the PR under review and the work
/// item that owns it. Carried in the stored question rather than on the
/// decision row so a reader can link to both without parsing title text. Every
/// field is optional because the engine fills only what it can resolve; a
/// reader renders whichever links are present.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct OperatorQuestionSubject {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item_name: Option<String>,
}

/// Counts that mark a `create_prerequisite_task` proposal as an over-limit
/// change: the change is larger than the repository `change/file-count`
/// `max_files` limit.
///
/// When `name` / `brief` name the first PR of a split along a capability
/// boundary, the engine auto-applies that split unless the change is still
/// near the limit *and* the worker supplies a clunky-split reason. Near plus
/// clunky is the only case that asks Split / Bypass limit. A spec with no
/// prerequisite name or brief is the no-coherent-split channel: the owner is
/// asked whether to keep one PR, and the explanation must say why no split
/// exists. Absent on ordinary prerequisite questions, which still ask Yes/No.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FileCountBypassSpec {
    /// Projected upper-bound non-deleted file count of the single-PR change.
    /// Recorded approval bound; checkleft does not enforce it. Before pushing,
    /// the worker must compare the non-deleted count from `jj diff --stat`
    /// against the PR base with this bound and ask again if it is over.
    pub files: u32,
    /// The repository `change/file-count` `max_files` limit.
    pub limit: u32,
    /// Why splitting this near-limit change would be clunky. Ignored unless
    /// [`Self::is_near_limit`]; a far-over change with this set is rejected
    /// so it can never produce a bypass question.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub split_clunky_reason: Option<String>,
}

impl FileCountBypassSpec {
    /// A change is near the limit when `files <= ceil(limit * 1.2)`.
    /// 20% over is still close enough that keeping one PR is a real
    /// alternative to a split; past that, the engine always splits and never
    /// offers a bypass for a proposed split. A bypass is a close call only
    /// when the change is near the limit *and* the split would be clunky.
    pub const NEAR_LIMIT_NUMERATOR: u32 = 6;
    /// Denominator pairing [`Self::NEAR_LIMIT_NUMERATOR`] (`6/5` = 1.2).
    pub const NEAR_LIMIT_DENOMINATOR: u32 = 5;
    /// Small-overage allowance band: `limit < files <= ceil(limit * 1.1)`
    /// (`11/10` = 1.1, e.g. 33 files for a 30-file limit).
    pub const SMALL_OVERAGE_NUMERATOR: u32 = 11;
    /// Denominator pairing [`Self::SMALL_OVERAGE_NUMERATOR`] (`11/10` = 1.1).
    pub const SMALL_OVERAGE_DENOMINATOR: u32 = 10;

    pub fn new(files: u32, limit: u32) -> Self {
        Self {
            files,
            limit,
            split_clunky_reason: None,
        }
    }

    pub fn with_clunky_reason(mut self, reason: impl Into<String>) -> Self {
        let reason = reason.into();
        self.split_clunky_reason = (!reason.trim().is_empty()).then_some(reason);
        self
    }

    /// Largest `files` that is still near `limit`: `ceil(limit * 6 / 5)`.
    pub fn near_limit_max_files(limit: u32) -> u32 {
        limit
            .saturating_mul(Self::NEAR_LIMIT_NUMERATOR)
            .div_ceil(Self::NEAR_LIMIT_DENOMINATOR)
    }

    pub fn is_near_limit(&self) -> bool {
        self.files <= Self::near_limit_max_files(self.limit)
    }

    /// Largest `files` within the small-overage allowance: `ceil(limit * 11 / 10)`.
    pub fn small_overage_max_files(limit: u32) -> u32 {
        limit
            .saturating_mul(Self::SMALL_OVERAGE_NUMERATOR)
            .div_ceil(Self::SMALL_OVERAGE_DENOMINATOR)
    }

    /// True when `limit > 0` and `limit < files <= ceil(limit * 1.1)`.
    pub fn is_within_small_overage(&self) -> bool {
        self.limit > 0 && self.files > self.limit && self.files <= Self::small_overage_max_files(self.limit)
    }

    /// Plain-language summary for UI and review-guide display.
    pub fn small_overage_summary(&self) -> String {
        format!("{} / {} files: within small-overage allowance", self.files, self.limit)
    }

    /// Checkleft bypass directive line for a small-overage allowance.
    pub fn small_overage_bypass_directive(&self) -> String {
        format!(
            "BYPASS_CHANGE_FILE_COUNT=Small-overage allowance: {} / {} files (within {}-file allowance)",
            self.files,
            self.limit,
            Self::small_overage_max_files(self.limit)
        )
    }

    pub fn clunky_reason(&self) -> Option<&str> {
        self.split_clunky_reason
            .as_deref()
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
    }

    /// Near the limit *and* the worker said the split would be clunky: ask
    /// Split / Bypass limit. Any other over-limit spec with a named first PR
    /// auto-splits.
    pub fn asks_bypass(&self) -> bool {
        self.is_near_limit() && self.clunky_reason().is_some()
    }

    /// Extra files and the rounded percent overage, for engine-owned question
    /// text (`3 files (10%) over the limit of 30`).
    pub fn overage(&self) -> (u32, u32) {
        let extra = self.files.saturating_sub(self.limit);
        let percent = if self.limit == 0 {
            0
        } else {
            let rounded = (u64::from(extra) * 100 + u64::from(self.limit) / 2) / u64::from(self.limit);
            u32::try_from(rounded).unwrap_or(u32::MAX)
        };
        (extra, percent)
    }

    /// `files` and `limit` must both be at least 1, and `files` must exceed
    /// `limit` — otherwise there is no over-limit change to split.
    pub fn validate(&self) -> Result<(), String> {
        if self.files == 0 {
            return Err("file count must be at least 1".into());
        }
        if self.limit == 0 {
            return Err("file-count limit must be at least 1".into());
        }
        if self.files <= self.limit {
            return Err(format!(
                "file count ({}) must exceed the limit ({}) to split an over-limit change",
                self.files, self.limit
            ));
        }
        if let Some(reason) = &self.split_clunky_reason
            && reason.trim().is_empty()
        {
            return Err("split-clunky reason must be nonempty when set".into());
        }
        if self.clunky_reason().is_some() && !self.is_near_limit() {
            return Err(format!(
                "a clunky-split reason is only accepted when the change is within 20% of the \
                 file-count limit (at most {} files for limit {}); this {}-file change always splits",
                Self::near_limit_max_files(self.limit),
                self.limit,
                self.files
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum OperatorAnswerType {
    YesNo,
    /// The blocked task cannot proceed until some other, unrelated piece of
    /// work lands. The answer is still Yes/No ([`OperatorAnswer::YesNo`]);
    /// Yes makes the engine create `name` as a chore with `brief` as its
    /// description (or reuse an equivalent open task) and gate the blocked task
    /// behind it. The "why this task cannot unblock without it" line is the
    /// question's `explanation`.
    ///
    /// When `file_count_bypass` is set with a nonempty `name` / `brief`, this
    /// is an over-limit split. The engine auto-applies it unless the change is
    /// still near the limit *and* `split_clunky_reason` is set, in which case
    /// the stored question is Split / Bypass limit. When `file_count_bypass` is
    /// set with empty `name` / `brief`, this is the no-coherent-split channel:
    /// Yes keeps one PR, No redispatches to find a split. Stored questions
    /// with Split / Bypass limit labels treat No as a scoped file-count exception.
    ///
    /// `existing_id` / `existing_pr` are optional explicit references. When the engine
    /// resolves either to an open task that already owns the work, it
    /// rewrites the stored question to [`Self::LinkPrerequisiteTask`]
    /// instead of offering to create a duplicate. An unresolved explicit reference
    /// is rejected; only questions without references may create new work.
    CreatePrerequisiteTask {
        name: String,
        brief: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_count_bypass: Option<FileCountBypassSpec>,
        /// Names for the two answers when they are distinct actions rather than
        /// a genuine Yes/No (see [`AnswerOptionLabels`]). The stored answer is
        /// still [`OperatorAnswer::YesNo`]. Absent on ordinary prerequisite
        /// questions and on every question stored before labels existed, which
        /// keep Yes / No.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        option_labels: Option<AnswerOptionLabels>,
        /// Worker-supplied task id (canonical or friendly). The engine
        /// resolves it; it is never matched by name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        existing_id: Option<String>,
        /// Worker-supplied GitHub PR URL, `owner/repo#n`, or PR number.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        existing_pr: Option<String>,
    },
    /// Gate this task behind an existing open task the worker named by id
    /// or PR. Yes adds a `blocks` edge to that task and parks the asker;
    /// it never creates a new task. `existing_id` / `existing_pr` are what
    /// the worker sent; `work_item_id` / `name` / `pr_url` are filled by
    /// the engine before the question is stored.
    LinkPrerequisiteTask {
        /// Worker-supplied task id (canonical or friendly).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        existing_id: Option<String>,
        /// Worker-supplied GitHub PR URL, `owner/repo#n`, or PR number.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        existing_pr: Option<String>,
        /// Canonical id the engine resolved. Empty on the worker payload;
        /// required on a stored question.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        work_item_id: String,
        /// Display name of the resolved task. Empty on the worker payload.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        name: String,
        /// Bound PR URL when the resolved task owns one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pr_url: Option<String>,
    },
    /// One of `choices` is selected; the answer is
    /// [`OperatorAnswer::MultipleChoice`] carrying the chosen string verbatim.
    /// The card renders one button per choice, and the engine executes the
    /// chosen option's structured [`ChoiceDisposition`] rather than matching
    /// button wording. `choices` mirrors `options` labels on the wire and lets
    /// historical rows stored before `options` existed still decode.
    MultipleChoice {
        choices: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        options: Vec<OperatorChoiceOption>,
        /// Engine-resolved deferral tracking for scope-disposition confirmation cards.
        /// Boxed so `OperatorAnswerType` and `OperatorQuestion` keep a small stack footprint.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope_deferral: Option<Box<ScopeDeferralStatus>>,
    },
    /// One decision card listing multiple items that each independently select
    /// one of `choices`. The answer is [`OperatorAnswer::PerItemChoice`]
    /// mapping every item `id` to its chosen string verbatim from `choices`.
    PerItemChoice {
        items: Vec<OperatorChoiceItem>,
        choices: Vec<String>,
        /// Optional one-click bulk labels aligned 1:1 with `choices` (for
        /// example `"Accept all"` / `"Fix all"`). When present, clients render
        /// one-click bulk convenience actions for multi-item cards and CLI
        /// single-choice answers matching either a bulk label or an offered
        /// choice fold onto every item.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        bulk_labels: Vec<String>,
        /// The PR and work item the items belong to, when the engine raised
        /// the decision on their behalf.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subject: Option<OperatorQuestionSubject>,
    },
}

/// One engine-created follow-up work item linked on a scope-disposition decision card.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
#[serde(deny_unknown_fields)]
pub struct ScopeDeferralRecord {
    /// Canonical work item id (`task_…`).
    pub id: String,
    /// Work item id to open in the UI (`task_…`).
    pub work_item_id: String,
    /// Title of the follow-up work item.
    pub summary: String,
    /// Friendly short identifier (`T<n>`) when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_id: Option<String>,
    /// Human-readable status summary (for example `"gated on PR merge"` or `"todo"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Bound pull request URL when the follow-up already owns one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
    /// Recorded deferral reason when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Engine-verified deferral tracking attached to a scope-disposition question.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
#[serde(deny_unknown_fields)]
pub struct ScopeDeferralStatus {
    /// Disposed findings without a matching engine-owned follow-up.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub untracked_findings: Vec<String>,
    /// True when the worker's explanation, disposition evidence, or PR/task prose
    /// claimed that deferred work was filed or tracked in a record.
    #[serde(default)]
    #[builder(default)]
    pub claimed_tracking: bool,
    /// True when the finding asks for something the originating task's brief
    /// explicitly required ("The original brief required this.").
    #[serde(default)]
    #[builder(default)]
    pub required_by_original_brief: bool,
    /// Plain-language statement of what Confirm leaves out of this PR.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    #[builder(default)]
    pub gives_up: String,
    /// Plain-language statement of what clicking Confirm does to the deferred work.
    pub confirm_effect: String,
    /// Plain-language statement of what clicking Reject does to any linked follow-up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reject_effect: Option<String>,
    /// Follow-up work item ids (`task_…`) archived when Reject overturned the deferral.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub archived_task_ids: Vec<String>,
    /// Engine-created follow-up work items resolved by the engine; empty when no follow-up is filed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub records: Vec<ScopeDeferralRecord>,
}

/// One selectable item on a [`OperatorAnswerType::PerItemChoice`] card.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
#[serde(deny_unknown_fields)]
pub struct OperatorChoiceItem {
    /// Engine-resolved tracking for this individual scope decision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_deferral: Option<Box<ScopeDeferralStatus>>,
    pub id: String,
    pub label: String,
    /// Severity badge for a review finding (e.g. `critical`, `high`, `medium`,
    /// `low`). When set, clients render the finding's `id`, severity, and title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity: Option<String>,
    /// Concise one-line summary of the finding, shown inline under the title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// File the item concerns, when it concerns one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// Longer explanation of the item (what is missing, why it matters, the
    /// suggested fix), shown expandable under the label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Worker's checkable evidence for its proposed disposition, collapsed by
    /// default and expandable on the card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
    /// Per-item recommendation text grounded in engine evidence, or an explicit
    /// statement that there is no recommendation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommendation: Option<String>,
    /// Exact choice string from `choices` when the engine has a directional
    /// recommendation for this item; `None` when there is no recommendation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommended_choice: Option<String>,
    /// Link to the PR's review comment or review report for this finding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    /// Display text for `source_url` (for example `"Review comment"` or
    /// `"PR #4315"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_label: Option<String>,
}

impl OperatorChoiceItem {
    /// An item with only an id and a label.
    pub fn plain(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self::builder().id(id).label(label).build()
    }
}

/// Closed set of engine-executable item dispositions for a multiple-choice option.
///
/// The answer handler dispatches exclusively on this field — never on option
/// label text — so rephrasing a button label cannot change behaviour.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ChoiceDisposition {
    /// Record the chosen option (and optional `addendum`) in the item's brief
    /// and resume (re-dispatch the worker, or return to progression when a
    /// progression run asked).
    Resume,
    /// Archive the item as the repo owner in the answer transaction. Non-owner
    /// answerers fall back to [`Self::Resume`].
    Archive,
    /// Park the item (or its chain root for a revision) as the repo owner in
    /// the answer transaction. Non-owner answerers fall back to [`Self::Resume`].
    Park,
    /// Remove the `blocks` dependency edge from the asking item to
    /// [`OperatorChoiceOption::target`] as the repo owner (bypassing agent
    /// repeat-refusal and agent undepend preconditions), then proceed
    /// (dispatch the worker when ungated, or restore `in_review` when the item
    /// already owns a bound PR). Non-owner answerers fall back to [`Self::Resume`].
    RemoveDependency,
    /// Clear the item's blocked state and dispatch-failure stamps and start
    /// or dispatch the item as the repo owner directly, even when a
    /// progression run asked (an item that owns a delivered PR returns to
    /// review instead).
    /// Non-owner answerers fall back to [`Self::Resume`].
    Restart,
    /// Archive the chain revision named in [`OperatorChoiceOption::target`]
    /// (never the asking item itself) as the repo owner, cascade dependents,
    /// and resume/dispatch the asking item. Non-owner answerers fall back to
    /// [`Self::Resume`].
    ArchiveRevision,
    /// Reset CI remediation attempts and clear `ci_failure` /
    /// `ci_failure_exhausted` on the item's PR owner as the repo owner so the
    /// merge poller re-triggers CI remediation. Non-owner answerers fall back
    /// to [`Self::Resume`].
    RetryCi,
    /// Engine-reserved: re-dispatch the parked merge-conflict revision with an
    /// instruction to resolve the conflicts in place against the refactored
    /// code. Only the engine's architectural-mismatch card carries it; workers
    /// cannot request it.
    ForceMerge,
    /// Engine-reserved: archive the parked merge-conflict revision and mint a
    /// port-sized revision on the same PR. Only the engine's
    /// architectural-mismatch card carries it; workers cannot request it.
    RewriteOntoBase,
}

impl ChoiceDisposition {
    /// Every disposition a worker may request on a card it files.
    pub const ALL: [Self; 7] = [
        Self::Resume,
        Self::Archive,
        Self::Park,
        Self::RemoveDependency,
        Self::Restart,
        Self::ArchiveRevision,
        Self::RetryCi,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Resume => "resume",
            Self::Archive => "archive",
            Self::Park => "park",
            Self::RemoveDependency => "remove_dependency",
            Self::Restart => "restart",
            Self::ArchiveRevision => "archive_revision",
            Self::RetryCi => "retry_ci",
            Self::ForceMerge => "force_merge",
            Self::RewriteOntoBase => "rewrite_onto_base",
        }
    }

    /// Whether a worker may request this disposition on a card it files.
    /// Engine-reserved dispositions belong to cards the engine builds itself.
    pub const fn is_worker_assignable(self) -> bool {
        matches!(
            self,
            Self::Resume
                | Self::Archive
                | Self::Park
                | Self::RemoveDependency
                | Self::Restart
                | Self::ArchiveRevision
                | Self::RetryCi
        )
    }

    /// Whether this disposition acts on another work item named in
    /// [`OperatorChoiceOption::target`].
    pub const fn requires_target(self) -> bool {
        matches!(self, Self::RemoveDependency | Self::ArchiveRevision)
    }
}

impl std::fmt::Display for ChoiceDisposition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ChoiceDisposition {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "resume" => Ok(Self::Resume),
            "archive" => Ok(Self::Archive),
            "park" => Ok(Self::Park),
            "remove_dependency" | "remove-dependency" => Ok(Self::RemoveDependency),
            "restart" => Ok(Self::Restart),
            "archive_revision" | "archive-revision" => Ok(Self::ArchiveRevision),
            "retry_ci" | "retry-ci" => Ok(Self::RetryCi),
            other => Err(format!(
                "unknown choice disposition `{other}`; expected one of: resume, archive, park, remove_dependency, restart, archive_revision, retry_ci"
            )),
        }
    }
}

/// One option on a [`OperatorAnswerType::MultipleChoice`] card.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct OperatorChoiceOption {
    pub disposition: ChoiceDisposition,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub addendum: Option<String>,
    /// Target work-item id for dispositions that act on another item
    /// (`remove_dependency`: the prerequisite id; `archive_revision`: the
    /// revision id in the same chain).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

impl OperatorChoiceOption {
    pub fn new(label: impl Into<String>, disposition: ChoiceDisposition) -> Self {
        Self {
            disposition,
            label: label.into(),
            addendum: None,
            target: None,
        }
    }

    pub fn resume(label: impl Into<String>) -> Self {
        Self::new(label, ChoiceDisposition::Resume)
    }

    pub fn resume_with_addendum(label: impl Into<String>, addendum: impl Into<String>) -> Self {
        Self {
            disposition: ChoiceDisposition::Resume,
            label: label.into(),
            addendum: Some(addendum.into()),
            target: None,
        }
    }

    pub fn archive(label: impl Into<String>) -> Self {
        Self::new(label, ChoiceDisposition::Archive)
    }

    pub fn park(label: impl Into<String>) -> Self {
        Self::new(label, ChoiceDisposition::Park)
    }

    pub fn remove_dependency(label: impl Into<String>, prerequisite_id: impl Into<String>) -> Self {
        Self {
            disposition: ChoiceDisposition::RemoveDependency,
            label: label.into(),
            addendum: None,
            target: Some(prerequisite_id.into()),
        }
    }

    pub fn restart(label: impl Into<String>) -> Self {
        Self::new(label, ChoiceDisposition::Restart)
    }

    pub fn archive_revision(label: impl Into<String>, revision_id: impl Into<String>) -> Self {
        Self {
            disposition: ChoiceDisposition::ArchiveRevision,
            label: label.into(),
            addendum: None,
            target: Some(revision_id.into()),
        }
    }

    pub fn retry_ci(label: impl Into<String>) -> Self {
        Self::new(label, ChoiceDisposition::RetryCi)
    }
}

impl OperatorAnswerType {
    /// A multiple-choice question offers at least this many options (one
    /// option is not a choice; use Yes/No for approval).
    pub const MIN_CHOICES: usize = 2;
    /// A multiple-choice question offers at most this many options: each is a
    /// button on the kanban card.
    pub const MAX_CHOICES: usize = 6;
    /// Longest single choice, in characters; it is a button label.
    pub const MAX_CHOICE_CHARS: usize = 80;
    /// Longest per-option brief addendum, in characters.
    pub const MAX_CHOICE_ADDENDUM_CHARS: usize = 4_000;

    /// Construct a validated-shape multiple-choice answer type from structured options.
    pub fn multiple_choice(options: Vec<OperatorChoiceOption>) -> Self {
        let choices = options.iter().map(|option| option.label.clone()).collect();
        Self::MultipleChoice {
            choices,
            options,
            scope_deferral: None,
        }
    }

    /// Attach engine-resolved scope-deferral tracking to a multiple-choice card.
    pub fn with_scope_deferral(mut self, status: ScopeDeferralStatus) -> Self {
        if let Self::MultipleChoice { scope_deferral, .. } = &mut self {
            *scope_deferral = Some(Box::new(status));
        }
        self
    }

    /// Engine-resolved scope-deferral tracking, when present on this card.
    pub fn scope_deferral(&self) -> Option<&ScopeDeferralStatus> {
        match self {
            Self::MultipleChoice { scope_deferral, .. } => scope_deferral.as_deref(),
            _ => None,
        }
    }

    /// Look up the structured option matching `choice`, when present.
    pub fn choice_option(&self, choice: &str) -> Option<&OperatorChoiceOption> {
        match self {
            Self::MultipleChoice { options, .. } => options.iter().find(|option| option.label == choice),
            _ => None,
        }
    }

    /// Look up the structured disposition for `choice`, when present.
    pub fn choice_disposition(&self, choice: &str) -> Option<ChoiceDisposition> {
        self.choice_option(choice).map(|option| option.disposition)
    }

    /// Validate structured multiple-choice options: count, labels, and that
    /// every option's disposition + addendum combination is executable.
    pub fn validate_options(options: &[OperatorChoiceOption]) -> Result<(), String> {
        let labels: Vec<String> = options.iter().map(|option| option.label.clone()).collect();
        Self::validate_choices(&labels)?;
        for (index, option) in options.iter().enumerate() {
            if let Some(addendum) = option.addendum.as_deref() {
                if addendum.trim().is_empty() {
                    return Err(format!("choice {} addendum must not be empty", index + 1));
                }
                if addendum.trim() != addendum {
                    return Err(format!(
                        "choice {} addendum has leading or trailing whitespace",
                        index + 1
                    ));
                }
                if addendum.chars().count() > Self::MAX_CHOICE_ADDENDUM_CHARS {
                    return Err(format!(
                        "choice {} addendum is longer than {} characters",
                        index + 1,
                        Self::MAX_CHOICE_ADDENDUM_CHARS
                    ));
                }
                if option.disposition == ChoiceDisposition::Archive {
                    return Err(format!(
                        "choice `{}` has disposition `archive` and cannot carry a resume addendum",
                        option.label
                    ));
                }
            }
            if option.disposition.requires_target() {
                let Some(target) = option.target.as_deref() else {
                    return Err(format!(
                        "choice `{}` has disposition `{}` and requires a target work-item id",
                        option.label, option.disposition
                    ));
                };
                if target.trim().is_empty() || target.trim() != target || target.contains(['\n', '\r']) {
                    return Err(format!(
                        "choice `{}` target must be a trimmed non-empty single-line work-item id",
                        option.label
                    ));
                }
            } else if option.target.is_some() {
                return Err(format!(
                    "choice `{}` has disposition `{}` and cannot carry a target",
                    option.label, option.disposition
                ));
            }
        }
        Ok(())
    }

    /// [`Self::validate_options`] for a card a worker files: additionally
    /// refuses the engine-reserved dispositions.
    pub fn validate_worker_options(options: &[OperatorChoiceOption]) -> Result<(), String> {
        Self::validate_options(options)?;
        if let Some(option) = options.iter().find(|option| !option.disposition.is_worker_assignable()) {
            return Err(format!(
                "choice `{}` has disposition `{}`, which is reserved for engine-built cards; expected one of: resume, archive, park, remove_dependency, restart, archive_revision, retry_ci",
                option.label, option.disposition
            ));
        }
        Ok(())
    }

    /// Validate a question at card-creation time: every multiple-choice option
    /// must carry an explicit executable disposition and match `choices`; every
    /// per-item choice question must list at least one unique item and valid choices.
    pub fn validate_for_creation(&self) -> Result<(), String> {
        match self {
            Self::MultipleChoice { choices, options, .. } => {
                if options.is_empty() {
                    return Err("every multiple-choice option must declare an explicit executable disposition".into());
                }
                Self::validate_options(options)?;
                if choices.len() != options.len()
                    || choices
                        .iter()
                        .zip(options)
                        .any(|(choice, option)| choice != &option.label)
                {
                    return Err("multiple-choice `choices` must match `options` labels in order".into());
                }
            }
            Self::PerItemChoice {
                items,
                choices,
                bulk_labels,
                ..
            } => {
                if items.is_empty() {
                    return Err("a per-item choice question needs at least one item".into());
                }
                Self::validate_choices(choices)?;
                if !bulk_labels.is_empty() {
                    if bulk_labels.len() != choices.len() {
                        return Err(format!(
                            "per-item bulk labels ({}) must match the number of choices ({})",
                            bulk_labels.len(),
                            choices.len()
                        ));
                    }
                    Self::validate_choices(bulk_labels)?;
                }
                for (index, item) in items.iter().enumerate() {
                    if item.id.trim().is_empty() {
                        return Err(format!("item {} has an empty id", index + 1));
                    }
                    if item.id.trim() != item.id || item.id.contains(['\n', '\r']) {
                        return Err(format!("item {} id must be a trimmed single line", index + 1));
                    }
                    if item.label.trim().is_empty() {
                        return Err(format!("item `{}` has an empty label", item.id));
                    }
                    if items[..index].iter().any(|prev| prev.id == item.id) {
                        return Err(format!("item id `{}` is listed more than once", item.id));
                    }
                    if let Some(recommended) = &item.recommended_choice
                        && !choices.contains(recommended)
                    {
                        return Err(format!(
                            "item `{}` recommended_choice `{recommended}` is not one of the offered choices",
                            item.id
                        ));
                    }
                }
            }
            Self::YesNo | Self::CreatePrerequisiteTask { .. } | Self::LinkPrerequisiteTask { .. } => {}
        }
        Ok(())
    }

    /// Check a multiple-choice option list: [`Self::MIN_CHOICES`] to
    /// [`Self::MAX_CHOICES`] entries, each a non-empty single line of at most
    /// [`Self::MAX_CHOICE_CHARS`] characters with no surrounding whitespace,
    /// and no two equal. The same rule runs in the CLI, proposal validation
    /// and the answer path so a stored question is always answerable.
    pub fn validate_choices(choices: &[String]) -> Result<(), String> {
        if !(Self::MIN_CHOICES..=Self::MAX_CHOICES).contains(&choices.len()) {
            return Err(format!(
                "a multiple-choice question needs between {} and {} choices, got {}",
                Self::MIN_CHOICES,
                Self::MAX_CHOICES,
                choices.len()
            ));
        }
        for (index, choice) in choices.iter().enumerate() {
            if choice.trim().is_empty() {
                return Err(format!("choice {} is empty", index + 1));
            }
            if choice.trim() != choice {
                return Err(format!("choice {} has leading or trailing whitespace", index + 1));
            }
            if choice.contains(['\n', '\r']) {
                return Err(format!("choice {} must be a single line", index + 1));
            }
            if choice.chars().count() > Self::MAX_CHOICE_CHARS {
                return Err(format!(
                    "choice {} is longer than {} characters",
                    index + 1,
                    Self::MAX_CHOICE_CHARS
                ));
            }
            if choices[..index].contains(choice) {
                return Err(format!("choice `{choice}` is listed more than once"));
            }
        }
        Ok(())
    }

    /// Whether `answer` is the right shape for a question of this type. A
    /// multiple-choice answer must be exactly one of the offered choices; the
    /// other types are answered with Yes/No.
    pub fn check_answer(&self, answer: &OperatorAnswer) -> Result<(), String> {
        match (self, answer) {
            (
                Self::YesNo | Self::CreatePrerequisiteTask { .. } | Self::LinkPrerequisiteTask { .. },
                OperatorAnswer::YesNo { .. },
            ) => Ok(()),
            (Self::MultipleChoice { choices, .. }, OperatorAnswer::MultipleChoice { value }) => {
                if choices.contains(value) {
                    Ok(())
                } else {
                    Err(format!("`{value}` is not one of the offered choices"))
                }
            }
            (Self::PerItemChoice { items, choices, .. }, OperatorAnswer::PerItemChoice { choices: selected }) => {
                for item in items {
                    let Some(value) = selected.get(&item.id) else {
                        return Err(format!("missing choice for item `{}`", item.id));
                    };
                    if !choices.contains(value) {
                        return Err(format!(
                            "`{value}` for item `{}` is not one of the offered choices",
                            item.id
                        ));
                    }
                }
                for key in selected.keys() {
                    if !items.iter().any(|item| &item.id == key) {
                        return Err(format!("unknown item id `{key}`"));
                    }
                }
                Ok(())
            }
            (Self::PerItemChoice { .. }, _) => {
                Err("this question is answered by choosing an option for each listed item".into())
            }
            (_, OperatorAnswer::PerItemChoice { .. }) => Err("this question does not accept per-item choices".into()),
            (Self::MultipleChoice { .. }, OperatorAnswer::YesNo { .. }) => {
                Err("this question is answered by choosing one of its options, not Yes/No".into())
            }
            (Self::CreatePrerequisiteTask { .. }, OperatorAnswer::MultipleChoice { .. })
                if self.option_labels().is_some() =>
            {
                let labels = self.option_labels().expect("guarded by is_some");
                Err(format!(
                    "this question is answered by choosing `{}` or `{}`",
                    labels.yes, labels.no
                ))
            }
            (
                Self::YesNo | Self::CreatePrerequisiteTask { .. } | Self::LinkPrerequisiteTask { .. },
                OperatorAnswer::MultipleChoice { .. },
            ) => Err("this question is answered Yes or No, not by choosing an option".into()),
        }
    }

    /// The question wording the kanban shows for a prerequisite proposal. The
    /// engine owns the phrasing so every producer (CLI, validation) agrees.
    pub fn prerequisite_question_text(name: &str) -> String {
        format!("Create prerequisite task '{name}'? This task will wait for it.")
    }

    /// Placeholder wording for a link request before the engine resolves the
    /// named task. Apply overwrites this with [`Self::link_prerequisite_question_text`].
    pub fn link_prerequisite_unresolved_question_text() -> String {
        "Wait for the existing work this request names? This task will wait for it.".into()
    }

    /// Wording for a stored link question. `pr_label` is a compact public
    /// citation such as `acme/widget#9` when the task owns a PR.
    pub fn link_prerequisite_question_text(name: &str, pr_label: Option<&str>) -> String {
        match pr_label.filter(|label| !label.is_empty()) {
            Some(label) => format!("Wait for '{name}' ({label})? This task will wait for it."),
            None => format!("Wait for '{name}'? This task will wait for it."),
        }
    }

    /// Worker-supplied id and PR hints, when this question names existing work.
    pub fn existing_prerequisite_refs(&self) -> (Option<&str>, Option<&str>) {
        match self {
            Self::CreatePrerequisiteTask {
                existing_id,
                existing_pr,
                ..
            }
            | Self::LinkPrerequisiteTask {
                existing_id,
                existing_pr,
                ..
            } => (existing_id.as_deref(), existing_pr.as_deref()),
            _ => (None, None),
        }
    }

    /// Wording for an over-limit split. Near-limit + clunky is a real
    /// question (files vs limit, overage, clunky reason, first PR). Any other
    /// named split is engine-applied and is not shown as a choice.
    pub fn file_count_split_question_text(name: &str, spec: &FileCountBypassSpec) -> String {
        if spec.asks_bypass() {
            Self::file_count_bypass_question_text(name, spec)
        } else {
            format!(
                "Split this {}-file change (limit {}) by landing '{name}' first.",
                spec.files, spec.limit
            )
        }
    }

    /// Engine-owned Split / Bypass limit wording: files vs limit (+N/%), the
    /// clunky reason, and the proposed first PR. Kept to 500 characters.
    pub fn file_count_bypass_question_text(name: &str, spec: &FileCountBypassSpec) -> String {
        let (extra, percent) = spec.overage();
        let reason = spec.clunky_reason().unwrap_or("the split would be awkward");
        let prefix = format!(
            "This {}-file change is {extra} files ({percent}%) over the limit of {}. Split by landing '{name}' first, or keep it in one PR? The split is clunky: ",
            spec.files, spec.limit
        );
        const CAP: usize = 500;
        let prefix_chars = prefix.chars().count();
        if prefix_chars >= CAP {
            return prefix.chars().take(CAP).collect();
        }
        let budget = CAP - prefix_chars;
        let mut reason: String = reason.chars().take(budget).collect();
        if reason.chars().count() == budget && spec.clunky_reason().is_some_and(|full| full.chars().count() > budget) {
            while reason.chars().count() > budget.saturating_sub(1) {
                reason.pop();
            }
            reason.push('…');
        }
        format!("{prefix}{reason}")
    }

    /// Engine-owned wording when the worker cannot name a first PR.
    pub fn no_coherent_split_question_text(spec: &FileCountBypassSpec) -> String {
        format!(
            "This {}-file change (limit {}) has no coherent split. Keep it in one PR?",
            spec.files, spec.limit
        )
    }

    /// The recorded over-limit spec on a `create_prerequisite_task` proposal.
    pub fn file_count_bypass(&self) -> Option<&FileCountBypassSpec> {
        match self {
            Self::CreatePrerequisiteTask { file_count_bypass, .. } => file_count_bypass.as_ref(),
            Self::YesNo
            | Self::LinkPrerequisiteTask { .. }
            | Self::MultipleChoice { .. }
            | Self::PerItemChoice { .. } => None,
        }
    }

    /// A concrete over-limit split the engine auto-applies: named first PR,
    /// and not the near-limit + clunky bypass question.
    pub fn over_limit_split(&self) -> Option<(&str, &str, &FileCountBypassSpec)> {
        match self {
            Self::CreatePrerequisiteTask {
                name,
                brief,
                file_count_bypass: Some(spec),
                ..
            } if !name.trim().is_empty() && !brief.trim().is_empty() && !spec.asks_bypass() => {
                Some((name, brief, spec))
            }
            _ => None,
        }
    }

    /// Near-limit change whose split the worker flagged as clunky: ask
    /// Split / Bypass limit instead of auto-applying.
    pub fn near_limit_clunky_bypass(&self) -> Option<(&str, &str, &FileCountBypassSpec)> {
        match self {
            Self::CreatePrerequisiteTask {
                name,
                brief,
                file_count_bypass: Some(spec),
                ..
            } if !name.trim().is_empty() && !brief.trim().is_empty() && spec.asks_bypass() => Some((name, brief, spec)),
            _ => None,
        }
    }

    /// A No answer grants a bypass only for a near-limit question or an
    /// explicitly labelled legacy Split / Bypass limit question.
    pub fn no_authorizes_file_count_bypass(&self) -> bool {
        self.no_coherent_split().is_none()
            && self.file_count_bypass().is_some()
            && (self.near_limit_clunky_bypass().is_some()
                || self.option_labels() == Some(&AnswerOptionLabels::split_or_bypass()))
    }

    /// Over-limit change with no named first PR: ask whether to keep one PR.
    pub fn no_coherent_split(&self) -> Option<&FileCountBypassSpec> {
        match self {
            Self::CreatePrerequisiteTask {
                name,
                brief,
                file_count_bypass: Some(spec),
                ..
            } if name.trim().is_empty() && brief.trim().is_empty() => Some(spec),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum OperatorAnswer {
    YesNo {
        value: bool,
    },
    /// The chosen option, verbatim from the question's
    /// [`OperatorAnswerType::MultipleChoice`] `choices`. The engine records
    /// the string; whatever consumes the answer interprets it.
    MultipleChoice {
        value: String,
    },
    /// One chosen option per item id, verbatim from the question's
    /// [`OperatorAnswerType::PerItemChoice`] `choices`.
    PerItemChoice {
        choices: std::collections::BTreeMap<String, String>,
    },
}

/// The open question projected onto a task for board and detail readers.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct OperatorQuestionView {
    pub id: String,
    pub text: String,
    pub answer_type: OperatorAnswerType,
    pub explanation: String,
    pub asked_at: String,
    #[serde(default)]
    pub execution_id: String,
    /// Summary recorded by the run that declared this question.
    #[serde(default)]
    pub run_summary: Option<String>,
    /// Optional gatekeeper provenance when this card passed through or was
    /// raised by the background coordinator. Boxed so `Option<OperatorQuestionView>`
    /// inside `Task` / `WorkItem` keeps a small stack footprint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<Box<super::OperatorQuestionProvenance>>,
    /// True while a finding-decision explanation is still being generated.
    /// The original wording stays on the card and remains answerable.
    #[serde(default)]
    #[builder(default)]
    pub preparing: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OperatorQuestionStatus {
    PendingGatekeeper,
    Open,
    Answered,
    Dismissed,
    Withdrawn,
}

/// Who closed a question without choosing an answer.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OperatorQuestionDismissal {
    pub by: String,
    pub at: String,
    pub note: Option<String>,
}

/// Structured close-as-superseded authorization carried by an operator
/// question when a worker asks to close `closed_pr` as superseded by
/// `superseding_pr`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SupersedeCloseAuthorization {
    pub closed_pr: String,
    pub superseding_pr: String,
}

/// Immutable question and durable answer/withdrawal history.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct OperatorQuestionRecord {
    #[serde(flatten)]
    pub question: OperatorQuestionView,
    pub work_item_id: String,
    pub status: OperatorQuestionStatus,
    pub answer: Option<OperatorAnswer>,
    pub answered_by: Option<String>,
    pub answered_at: Option<String>,
    pub withdrawn_reason: Option<String>,
    #[serde(default)]
    pub dismissal: Option<OperatorQuestionDismissal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersede_close: Option<SupersedeCloseAuthorization>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gatekeeper_event_id: Option<String>,
    #[serde(default)]
    #[builder(default)]
    pub complete_item_on_yes: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum OperatorQuestionError {
    NotFound,
    Conflict {
        state: String,
        answer: Option<OperatorAnswer>,
    },
    ValidationFailed {
        message: String,
    },
}

impl std::fmt::Display for OperatorQuestionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "no operator question found for that id"),
            Self::Conflict { state, answer } => {
                write!(f, "the question can no longer be answered (state: {state}")?;
                match answer {
                    Some(OperatorAnswer::YesNo { value }) => {
                        write!(f, ", recorded answer: {}", if *value { "yes" } else { "no" })?;
                    }
                    Some(OperatorAnswer::MultipleChoice { value }) => write!(f, ", recorded answer: {value}")?,
                    Some(OperatorAnswer::PerItemChoice { choices }) => {
                        let summary = choices
                            .iter()
                            .map(|(id, value)| format!("{id}={value}"))
                            .collect::<Vec<_>>()
                            .join("; ");
                        write!(f, ", recorded answer: {summary}")?;
                    }
                    None => {}
                }
                write!(f, ")")
            }
            Self::ValidationFailed { message } => write!(f, "invalid answer: {message}"),
        }
    }
}
impl std::error::Error for OperatorQuestionError {}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod inline_tests {
     use super::*;
 
     #[test]
     fn per_item_question_stored_before_subjects_and_item_details_still_parses() {
         let stored = serde_json::json!({
             "text": "Pick",
             "answer_type": {
                 "kind": "per_item_choice",
                 "items": [{"id": "C1", "label": "C1 [A] (a.rs) Title"}],
                 "choices": ["In", "Out"]
             },
             "explanation": "Old text."
         });
         let question: OperatorQuestion = serde_json::from_value(stored.clone()).unwrap();
         let OperatorAnswerType::PerItemChoice { items, subject, .. } = &question.answer_type else {
             panic!("expected per-item choice");
         };
         assert_eq!(subject, &None);
         assert_eq!((items[0].file.as_deref(), items[0].detail.as_deref()), (None, None));
         // Absent optional fields stay absent on the wire.
         assert_eq!(serde_json::to_value(&question).unwrap(), stored);
     }
 
     #[test]
     fn subject_and_item_detail_round_trip() {
         let question = OperatorQuestion {
             text: "Pick".into(),
             answer_type: OperatorAnswerType::PerItemChoice {
                 items: vec![
                     OperatorChoiceItem::builder()
                         .id("C1")
                         .label("Title")
                         .severity("high")
                         .summary("One-line finding summary.")
                         .file("a.rs")
                         .detail("Why it matters.")
                         .evidence("Checked a.rs:42.")
                         .recommendation("No recommendation.")
                         .source_url("https://github.com/o/r/pull/7#discussion_r1")
                         .source_label("Review comment")
                         .build(),
                 ],
                 choices: vec!["In".into(), "Out".into()],
                 bulk_labels: vec!["In all".into(), "Out all".into()],
                 subject: Some(OperatorQuestionSubject {
                     pr_number: Some(7),
                     pr_url: Some("https://github.com/o/r/pull/7".into()),
                     work_item_id: Some("task_1".into()),
                     work_item_name: Some("Work".into()),
                 }),
             },
             explanation: "Text.".into(),
         };
         let json = serde_json::to_value(&question).unwrap();
         assert_eq!(json["answer_type"]["subject"]["pr_number"], 7);
         assert_eq!(json["answer_type"]["items"][0]["detail"], "Why it matters.");
         assert_eq!(json["answer_type"]["items"][0]["severity"], "high");
         assert_eq!(json["answer_type"]["items"][0]["evidence"], "Checked a.rs:42.");
         assert_eq!(json["answer_type"]["bulk_labels"][0], "In all");
         assert_eq!(serde_json::from_value::<OperatorQuestion>(json).unwrap(), question);
     }
 
     #[test]
     fn question_and_answer_round_trip_and_reserved_tags_are_rejected() {
         let question = OperatorQuestion {
             text: "Approve the larger limit?".into(),
             answer_type: OperatorAnswerType::YesNo,
             explanation: "The requested change exceeds the current limit.".into(),
         };
         let payload = super::RunDoneProposalPayload {
             queue_ci_evidence: None,
             outcome: super::RunDoneOutcome::Blocked,
             summary: "A decision is required.".into(),
             question: Some(question),
             superseded_by: None,
         };
         let json = serde_json::to_value(&payload).unwrap();
         assert_eq!(json["question"]["answer_type"]["kind"], "yes_no");
         assert_eq!(
             serde_json::from_value::<super::RunDoneProposalPayload>(json).unwrap(),
             payload
         );
         for value in [true, false] {
             let answer = OperatorAnswer::YesNo { value };
             assert_eq!(
                 serde_json::from_str::<OperatorAnswer>(&serde_json::to_string(&answer).unwrap()).unwrap(),
                 answer
             );
         }
         for kind in ["prompt", "unknown"] {
             let json = serde_json::json!({"kind": kind});
             assert!(serde_json::from_value::<OperatorAnswerType>(json.clone()).is_err());
             assert!(serde_json::from_value::<OperatorAnswer>(json).is_err());
         }
         // The prerequisite type carries the proposed task and round-trips.
         let prerequisite = OperatorAnswerType::CreatePrerequisiteTask {
             name: "Fix fixture race".into(),
             brief: "Stand-alone brief".into(),
             file_count_bypass: None,
             option_labels: None,
             existing_id: None,
             existing_pr: None,
         };
         let json = serde_json::to_value(&prerequisite).unwrap();
         assert_eq!(
             json,
             serde_json::json!({"kind": "create_prerequisite_task", "name": "Fix fixture race", "brief": "Stand-alone brief"})
         );
         assert_eq!(
             serde_json::from_value::<OperatorAnswerType>(json).unwrap(),
             prerequisite
         );
         let split = OperatorAnswerType::CreatePrerequisiteTask {
             name: "Extract the first PR".into(),
             brief: "Stand-alone brief".into(),
             file_count_bypass: Some(super::FileCountBypassSpec::new(48, 30)),
             option_labels: None,
             existing_id: None,
             existing_pr: None,
         };
         let json = serde_json::to_value(&split).unwrap();
         assert_eq!(
             json,
             serde_json::json!({
                 "kind": "create_prerequisite_task",
                 "name": "Extract the first PR",
                 "brief": "Stand-alone brief",
                 "file_count_bypass": {"files": 48, "limit": 30}
             })
         );
         assert_eq!(serde_json::from_value::<OperatorAnswerType>(json).unwrap(), split);
         assert_eq!(
             split.file_count_bypass(),
             Some(&super::FileCountBypassSpec::new(48, 30))
         );
         assert_eq!(prerequisite.file_count_bypass(), None);
         assert!(split.over_limit_split().is_some());
         assert!(prerequisite.over_limit_split().is_none());
         assert!(
             serde_json::from_value::<OperatorAnswerType>(
                 serde_json::json!({"kind": "create_prerequisite_task", "name": "x"})
             )
             .is_err(),
             "a prerequisite proposal without a brief is not decodable"
         );
         let link = OperatorAnswerType::LinkPrerequisiteTask {
             existing_id: Some("task_abc".into()),
             existing_pr: Some("https://github.com/acme/widget/pull/9".into()),
             work_item_id: String::new(),
             name: String::new(),
             pr_url: None,
         };
         let json = serde_json::to_value(&link).unwrap();
         assert_eq!(
             json,
             serde_json::json!({
                 "kind": "link_prerequisite_task",
                 "existing_id": "task_abc",
                 "existing_pr": "https://github.com/acme/widget/pull/9"
             })
         );
         assert_eq!(serde_json::from_value::<OperatorAnswerType>(json).unwrap(), link);
         let resolved = OperatorAnswerType::LinkPrerequisiteTask {
             existing_id: None,
             existing_pr: None,
             work_item_id: "task_abc".into(),
             name: "Land the wiring".into(),
             pr_url: Some("https://github.com/acme/widget/pull/9".into()),
         };
         assert_eq!(
             OperatorAnswerType::link_prerequisite_question_text("Land the wiring", Some("acme/widget#9")),
             "Wait for 'Land the wiring' (acme/widget#9)? This task will wait for it."
         );
         assert_eq!(
             serde_json::to_value(&resolved).unwrap()["kind"],
             "link_prerequisite_task"
         );
         assert_eq!(
             OperatorAnswerType::prerequisite_question_text("Fix fixture race"),
             "Create prerequisite task 'Fix fixture race'? This task will wait for it."
         );
         assert_eq!(
             OperatorAnswerType::file_count_split_question_text(
                 "Extract the first PR",
                 &super::FileCountBypassSpec::new(48, 30)
             ),
             "Split this 48-file change (limit 30) by landing 'Extract the first PR' first."
         );
         let old: super::RunDoneProposalPayload =
             serde_json::from_str(r#"{"outcome":"blocked","summary":"Waiting"}"#).unwrap();
         assert!(old.question.is_none());
         assert!(serde_json::to_value(old).unwrap().get("question").is_none());
     }
 
     fn choices(items: &[&str]) -> Vec<String> {
         items.iter().map(|item| (*item).to_owned()).collect()
     }
 
     #[test]
     fn multiple_choice_question_and_answer_round_trip() {
         let question = OperatorAnswerType::multiple_choice(vec![
             OperatorChoiceOption::resume("Ship now"),
             OperatorChoiceOption::park("Wait a week"),
         ]);
         let json = serde_json::to_value(&question).unwrap();
         assert_eq!(
             json,
             serde_json::json!({
                 "kind": "multiple_choice",
                 "choices": ["Ship now", "Wait a week"],
                 "options": [
                     {"disposition": "resume", "label": "Ship now"},
                     {"disposition": "park", "label": "Wait a week"}
                 ]
             })
         );
         assert_eq!(serde_json::from_value::<OperatorAnswerType>(json).unwrap(), question);
         assert!(question.validate_for_creation().is_ok());
         assert_eq!(
             question.choice_disposition("Wait a week"),
             Some(ChoiceDisposition::Park)
         );
 
         // Legacy rows stored before `options` existed still decode, while creation rejects them.
         let legacy: OperatorAnswerType = serde_json::from_value(
             serde_json::json!({"kind": "multiple_choice", "choices": ["Ship now", "Wait a week"]}),
         )
         .unwrap();
         assert!(legacy.validate_for_creation().is_err());
 
         // Non-executable disposition combinations (archive + addendum) or unknown dispositions are rejected.
         let bad = OperatorAnswerType::multiple_choice(vec![
             OperatorChoiceOption {
                 disposition: ChoiceDisposition::Archive,
                 label: "Archive it".into(),
                 addendum: Some("Keep running".into()),
                 target: None,
             },
             OperatorChoiceOption::resume("Retry"),
         ]);
         assert!(bad.validate_for_creation().is_err());
         assert!("merge".parse::<ChoiceDisposition>().is_err());
 
         let answer = OperatorAnswer::MultipleChoice {
             value: "Ship now".into(),
         };
         let json = serde_json::to_value(&answer).unwrap();
         assert_eq!(
             json,
             serde_json::json!({"kind": "multiple_choice", "value": "Ship now"})
         );
         assert_eq!(serde_json::from_value::<OperatorAnswer>(json).unwrap(), answer);
         // A multiple-choice type without options, or answer without a value, is not decodable.
         assert!(serde_json::from_value::<OperatorAnswerType>(serde_json::json!({"kind": "multiple_choice"})).is_err());
         assert!(serde_json::from_value::<OperatorAnswer>(serde_json::json!({"kind": "multiple_choice"})).is_err());
     }
 
     #[test]
     fn choice_lists_must_be_two_to_six_distinct_non_empty_single_lines() {
         let ok = |items: &[&str]| OperatorAnswerType::validate_choices(&choices(items));
         assert!(ok(&["a", "b"]).is_ok());
         assert!(ok(&["a", "b", "c", "d", "e", "f"]).is_ok());
         assert!(ok(&[]).is_err());
         assert!(ok(&["only"]).is_err());
         assert!(ok(&["a", "b", "c", "d", "e", "f", "g"]).is_err());
         assert!(ok(&["a", ""]).is_err());
         assert!(ok(&["a", "  "]).is_err());
         assert!(ok(&["a", " b"]).is_err());
         assert!(ok(&["a", "b "]).is_err());
         assert!(ok(&["a", "b\nc"]).is_err());
         assert!(ok(&["a", "a"]).is_err());
         assert!(ok(&["a", "A"]).is_ok(), "distinctness is exact, not case-folded");
         let long = "x".repeat(OperatorAnswerType::MAX_CHOICE_CHARS + 1);
         assert!(ok(&["a", &long]).is_err());
         let limit = "é".repeat(OperatorAnswerType::MAX_CHOICE_CHARS);
         assert!(ok(&["a", &limit]).is_ok(), "the limit counts characters, not bytes");
     }
 
     #[test]
     fn answers_must_fit_the_question_type() {
         let pick = OperatorAnswerType::multiple_choice(vec![
             OperatorChoiceOption::resume("Ship now"),
             OperatorChoiceOption::resume("Wait a week"),
         ]);
         let choose = |value: &str| OperatorAnswer::MultipleChoice { value: value.into() };
         let yes = OperatorAnswer::YesNo { value: true };
         assert!(pick.check_answer(&choose("Wait a week")).is_ok());
         assert!(pick.check_answer(&choose("wait a week")).is_err());
         assert!(pick.check_answer(&choose("Something else")).is_err());
         assert!(pick.check_answer(&yes).is_err());
         assert!(OperatorAnswerType::YesNo.check_answer(&yes).is_ok());
         assert!(OperatorAnswerType::YesNo.check_answer(&choose("Ship now")).is_err());
         let prerequisite = OperatorAnswerType::CreatePrerequisiteTask {
             name: "n".into(),
             brief: "b".into(),
             file_count_bypass: None,
             option_labels: None,
             existing_id: None,
             existing_pr: None,
         };
         assert!(prerequisite.check_answer(&yes).is_ok());
         assert!(prerequisite.check_answer(&choose("n")).is_err());
         let spec = super::FileCountBypassSpec::new(48, 30);
         assert!(spec.validate().is_ok());
         assert!(super::FileCountBypassSpec::new(0, 30).validate().is_err());
         assert!(super::FileCountBypassSpec::new(48, 0).validate().is_err());
         assert!(super::FileCountBypassSpec::new(30, 30).validate().is_err());
         assert!(super::FileCountBypassSpec::new(29, 30).validate().is_err());
         assert_eq!(super::FileCountBypassSpec::near_limit_max_files(30), 36);
         assert!(super::FileCountBypassSpec::new(36, 30).is_near_limit());
         assert!(!super::FileCountBypassSpec::new(37, 30).is_near_limit());
         assert!(
             super::FileCountBypassSpec::new(37, 30)
                 .with_clunky_reason("generated types")
                 .validate()
                 .is_err(),
             "far-over clunky reasons are rejected so they never produce a bypass"
         );
         let near = super::FileCountBypassSpec::new(33, 30).with_clunky_reason("shared generated types");
         assert!(near.validate().is_ok());
         assert!(near.asks_bypass());
         assert_eq!(near.overage(), (3, 10));
         let text = OperatorAnswerType::file_count_bypass_question_text("Extract the first PR", &near);
         assert!(text.contains("33-file"));
         assert!(text.contains("3 files (10%)"));
         assert!(text.contains("limit of 30"));
         assert!(text.contains("Extract the first PR"));
         assert!(text.contains("shared generated types"));
         assert!(text.chars().count() <= 500);
         assert_eq!(
             OperatorAnswerType::no_coherent_split_question_text(&super::FileCountBypassSpec::new(48, 30)),
             "This 48-file change (limit 30) has no coherent split. Keep it in one PR?"
         );
         let split_type = OperatorAnswerType::CreatePrerequisiteTask {
             name: "Extract the first PR".into(),
             brief: "Land the first capability.".into(),
             file_count_bypass: Some(super::FileCountBypassSpec::new(48, 30)),
             option_labels: None,
             existing_id: None,
             existing_pr: None,
         };
         assert!(split_type.over_limit_split().is_some());
         assert!(split_type.near_limit_clunky_bypass().is_none());
         assert!(!split_type.no_authorizes_file_count_bypass());
         let clunky_type = OperatorAnswerType::CreatePrerequisiteTask {
             name: "Extract the first PR".into(),
             brief: "Land the first capability.".into(),
             file_count_bypass: Some(near),
             option_labels: None,
             existing_id: None,
             existing_pr: None,
         };
         assert!(clunky_type.over_limit_split().is_none());
         assert!(clunky_type.near_limit_clunky_bypass().is_some());
         assert!(clunky_type.no_authorizes_file_count_bypass());
         let no_split = OperatorAnswerType::CreatePrerequisiteTask {
             name: String::new(),
             brief: String::new(),
             file_count_bypass: Some(super::FileCountBypassSpec::new(48, 30)),
             option_labels: None,
             existing_id: None,
             existing_pr: None,
         };
         assert!(no_split.no_coherent_split().is_some());
         assert!(no_split.over_limit_split().is_none());
         assert!(!no_split.no_authorizes_file_count_bypass());
     }
 
     #[test]
     fn remove_dependency_and_archive_revision_require_a_target() {
         let missing = OperatorAnswerType::multiple_choice(vec![
             OperatorChoiceOption::new("Remove the wait", ChoiceDisposition::RemoveDependency),
             OperatorChoiceOption::resume("Keep waiting"),
         ]);
         assert!(missing.validate_for_creation().is_err());
         let ok = OperatorAnswerType::multiple_choice(vec![
             OperatorChoiceOption::remove_dependency("Remove the wait", "task_abc"),
             OperatorChoiceOption::archive("Archive this follow-up"),
         ]);
         assert!(ok.validate_for_creation().is_ok());
         assert_eq!(
             ok.choice_option("Remove the wait")
                 .and_then(|option| option.target.as_deref()),
             Some("task_abc")
         );
     }
 
     #[test]
     fn operator_questions_must_not_instruct_the_owner_to_run_cli_commands() {
         assert_eq!(
             super::contains_boss_cli_instruction("Run 'boss task depend rm' on it now, or archive?"),
             Some("boss task")
         );
         assert_eq!(
             super::contains_boss_cli_instruction("then run `bossctl work start` to resume"),
             Some("bossctl")
         );
         assert_eq!(
             super::contains_boss_cli_instruction("Boss's progression agent has stopped trying on its own."),
             None
         );
         assert_eq!(
             super::contains_boss_cli_instruction("the Boss engine parked the card"),
             None
         );
         let question = OperatorQuestion {
             text: "The wait is still on this card. Run 'boss task depend rm' on it now, or archive?".into(),
             answer_type: OperatorAnswerType::multiple_choice(vec![
                 OperatorChoiceOption::resume("Edge now removed, start the worker"),
                 OperatorChoiceOption::archive("Archive this follow-up"),
             ]),
             explanation:
                 "Context:\nThe wait is still on this card.\nRecommendation:\nRemove the edge by hand and resume.".into(),
         };
         assert!(question.validate_no_cli_instructions().is_err());
         let allowed = OperatorQuestion {
             text: "Remove the wait on Land the wiring and start the worker, or archive?".into(),
             answer_type: OperatorAnswerType::multiple_choice(vec![
                 OperatorChoiceOption::remove_dependency("Remove the wait and start the worker", "task_abc"),
                 OperatorChoiceOption::archive("Archive this follow-up"),
             ]),
             explanation: "Context:\nThe prerequisite is done.\nRecommendation:\nRemove the wait and resume.\nDetails:\nA prior refusal quoted `boss task depend rm`.".into(),
         };
         assert!(allowed.validate_no_cli_instructions().is_ok());
     }
 
     #[test]
     fn operator_questions_must_not_leak_engine_jargon_or_execution_ids() {
         assert_eq!(
             super::contains_engine_jargon("the engine still reports exec_18e72f29bd2a5a10_26f as waiting_dependency"),
             Some("execution id")
         );
         assert_eq!(
             super::contains_engine_jargon("You said you stopped the occupancy execution"),
             Some("occupancy execution")
         );
         assert_eq!(
             super::contains_engine_jargon("the item is human_driven so a worker will not start"),
             Some("human_driven")
         );
         assert_eq!(
             super::contains_engine_jargon("Roll out the feature-gated change, or park it?"),
             None
         );
         assert_eq!(
             super::contains_engine_jargon("waiting_dependency is why start is refused"),
             Some("waiting_dependency")
         );
         assert_eq!(
             super::contains_engine_jargon("Remove the wait on Land the wiring for PR 3568, or park it?"),
             None
         );
         assert_eq!(
             super::contains_engine_jargon("Boss's progression agent has stopped trying on its own."),
             None
         );
         let leaked = OperatorQuestion {
             text: "You said you stopped the occupancy execution, but exec_18e72f29bd2a5a10_26f is still waiting_dependency. Cancel it and unlock PR 3568, or park it?".into(),
             answer_type: OperatorAnswerType::multiple_choice(vec![
                 OperatorChoiceOption::resume("Execution cancelled and card unlocked, retry"),
                 OperatorChoiceOption::park("Park PR 3568"),
             ]),
             explanation: "Context:\nThe leftover run is still waiting_dependency.\nRecommendation:\nCancel it.".into(),
         };
         assert!(leaked.validate_no_cli_instructions().is_err());
         let allowed = OperatorQuestion {
             text: "Land the wiring for PR 3568 is still waiting on a review of the same pull request. Park it, or keep waiting?".into(),
             answer_type: OperatorAnswerType::multiple_choice(vec![
                 OperatorChoiceOption::resume("Keep waiting"),
                 OperatorChoiceOption::park("Park this follow-up"),
             ]),
             explanation: "Context:\nThe follow-up is waiting on a review of the same pull request.\nRecommendation:\nKeep waiting.\nDetails:\nA prior log quoted exec_18e72f29bd2a5a10_26f waiting_dependency.".into(),
         };
         assert!(allowed.validate_no_cli_instructions().is_ok());
     }
+
+    #[test]
+    fn small_overage_allowance_math_and_formatting() {
+        assert_eq!(super::FileCountBypassSpec::SMALL_OVERAGE_NUMERATOR, 11);
+        assert_eq!(super::FileCountBypassSpec::SMALL_OVERAGE_DENOMINATOR, 10);
+
+        assert_eq!(super::FileCountBypassSpec::small_overage_max_files(30), 33);
+        assert!(!super::FileCountBypassSpec::new(30, 30).is_within_small_overage());
+        assert!(super::FileCountBypassSpec::new(31, 30).is_within_small_overage());
+        assert!(super::FileCountBypassSpec::new(33, 30).is_within_small_overage());
+        assert!(!super::FileCountBypassSpec::new(34, 30).is_within_small_overage());
+
+        assert_eq!(super::FileCountBypassSpec::small_overage_max_files(25), 28);
+        assert!(super::FileCountBypassSpec::new(28, 25).is_within_small_overage());
+        assert!(!super::FileCountBypassSpec::new(29, 25).is_within_small_overage());
+
+        assert_eq!(super::FileCountBypassSpec::small_overage_max_files(0), 0);
+        assert!(!super::FileCountBypassSpec::new(0, 0).is_within_small_overage());
+        assert!(!super::FileCountBypassSpec::new(1, 0).is_within_small_overage());
+
+        let spec = super::FileCountBypassSpec::new(33, 30);
+        assert_eq!(
+            spec.small_overage_summary(),
+            "33 / 30 files: within small-overage allowance"
+        );
+        assert_eq!(
+            spec.small_overage_bypass_directive(),
+            "BYPASS_CHANGE_FILE_COUNT=Small-overage allowance: 33 / 30 files (within 33-file allowance)"
+        );
+    }
 }
}

#[cfg(test)]
mod explanation_tests {
    #[test]
    fn no_section_stops_before_details() {
        assert_eq!(
            super::explanation_no_section(
                "Context:\nContext\nYes:\nYes\nNo:\n  Ship the smaller change.\n\n Keep the rest.\nRecommendation:\nYes\nDetails:\nNo:\nStay blocked."
            ),
            Some("Ship the smaller change. Keep the rest.".into())
        );
        assert_eq!(super::explanation_no_section("Context:\nNo answer section"), None);
        assert_eq!(
            super::explanation_section(
                "Context:\nC\nSplit:\nLand the first PR.\nBypass limit:\n Keep one PR.\nRecommendation:\nBypass limit",
                "Bypass limit:"
            ),
            Some("Keep one PR.".into())
        );
    }
}
