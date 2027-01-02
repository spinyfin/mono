//! Wire and storage types for the background coordinator gatekeeper
//! (`tools/boss/docs/designs/background-coordinator-gatekeeper-for-worker-questions.md`).
//!
//! Field ordering follows `types.rs`: identity fields first, then required
//! non-`Option` fields alphabetically, then optional `Option<T>` fields
//! alphabetically.

use serde::{Deserialize, Serialize, Serializer};

/// Structured explanation submitted for each newly resolved coordinator event.
/// Actions are Markdown strings so each concrete action can link to its result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatekeeperOutcome {
    pub situation: String,
    pub decision: String,
    pub reason: String,
    pub actions: Vec<String>,
}

impl GatekeeperOutcome {
    /// Complete text fallback for readers that do not render the structured audit.
    pub fn summary(&self) -> String {
        format!(
            "{} — {}\nSituation: {}\nActions:\n- {}",
            self.decision,
            self.reason,
            self.situation,
            self.actions.join("\n- ")
        )
    }

    pub fn validate(&self) -> Result<(), String> {
        for (field, value) in [
            ("situation", &self.situation),
            ("decision", &self.decision),
            ("reason", &self.reason),
        ] {
            if value.trim().is_empty() {
                return Err(format!("Outcome {field} must not be empty."));
            }
        }
        if self.actions.is_empty() || self.actions.iter().any(|action| action.trim().is_empty()) {
            return Err("Outcome actions must contain at least one nonempty concrete action.".into());
        }
        Ok(())
    }
}

/// Classification returned by the background coordinator for an ambiguous CI failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CiCoordinatorClassification {
    Infrastructure,
    Code,
    Unclear,
}

impl CiCoordinatorClassification {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Infrastructure => "infrastructure",
            Self::Code => "code",
            Self::Unclear => "unclear",
        }
    }
}

impl std::fmt::Display for CiCoordinatorClassification {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for CiCoordinatorClassification {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "infrastructure" => Ok(Self::Infrastructure),
            "code" => Ok(Self::Code),
            "unclear" => Ok(Self::Unclear),
            other => Err(format!("unknown CI classification `{other}`")),
        }
    }
}

/// Coordinator judgement of a held deferred-scope work item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeferredScopeVerdict {
    Start,
    Keep,
    Reject,
    Raise,
}

impl DeferredScopeVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Start => "START",
            Self::Keep => "KEEP",
            Self::Reject => "REJECT",
            Self::Raise => "RAISE",
        }
    }
}

/// Coordinator judgement of a stored work candidate. Start is a later capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateReviewVerdict {
    Keep,
    Reject,
    Raise,
}

impl CandidateReviewVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Keep => "KEEP",
            Self::Reject => "REJECT",
            Self::Raise => "RAISE",
        }
    }
}

/// Closed set of reviewer reject reasons for a stored work candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateRejectReason {
    Duplicate,
    AlreadyDone,
    TooSmall,
    NotActionable,
    OutsideTheProduct,
}

impl CandidateRejectReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Duplicate => "duplicate",
            Self::AlreadyDone => "already_done",
            Self::TooSmall => "too_small",
            Self::NotActionable => "not_actionable",
            Self::OutsideTheProduct => "outside_the_product",
        }
    }
}

impl std::fmt::Display for CandidateRejectReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for CandidateRejectReason {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "duplicate" => Ok(Self::Duplicate),
            "already_done" => Ok(Self::AlreadyDone),
            "too_small" => Ok(Self::TooSmall),
            "not_actionable" => Ok(Self::NotActionable),
            "outside_the_product" => Ok(Self::OutsideTheProduct),
            other => Err(format!("unknown candidate reject reason `{other}`")),
        }
    }
}

/// An authenticated note for the active event or cross-cutting session state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WriteGatekeeperNotesInput {
    pub event_id: String,
    pub spawn_token: String,
    pub body: String,
    /// Explicitly opt into session state; otherwise bind to the event item.
    #[serde(default)]
    pub session: bool,
}

/// One prerequisite piece in an ordered over-limit split chain enacted by the
/// background coordinator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatekeeperSplitPiece {
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<crate::EffortLevel>,
}

/// Atomic over-limit split plan enacted by the background coordinator.
///
/// A 2-way split has 1 prerequisite piece in `prerequisites` (plus the original
/// item carrying the remaining scope); an N-way split (`N >= 3`) has `N - 1`
/// ordered prerequisite pieces `[P_1, P_2, ..., P_{N-1}]` where `P_1` blocks
/// `P_2`, ..., and `P_{N-1}` blocks the original item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatekeeperSplitPlan {
    pub projected_file_count: u32,
    pub file_count_limit: u32,
    pub prerequisites: Vec<GatekeeperSplitPiece>,
    /// Optional note narrowing the remaining scope left on the original item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_description: Option<String>,
}

/// A resolution can change presentation, but cannot replace a stored answer's
/// options or bound actions. Raising a new card is a separate operation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
pub enum GatekeeperResolution {
    /// Accept a required manual setup, or reject it with the audited outcome reason.
    RequiredHumanSetup {
        /// None rejects. Acceptance requires a complete, reviewed setup.
        setup: Option<Box<crate::RequiredHumanSetup>>,
        #[serde(default)]
        existing_task_id: Option<String>,
    },
    FleetEpisode {
        decision: FleetReviewDecision,
    },
    DeferredScope {
        verdict: DeferredScopeVerdict,
        #[serde(default)]
        question: Option<Box<super::proposal::OperatorQuestion>>,
    },
    CandidateReview {
        verdict: CandidateReviewVerdict,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<CandidateRejectReason>,
        #[serde(default)]
        question: Option<Box<super::proposal::OperatorQuestion>>,
    },
    /// KEEP on a `candidate_review` event for left-out work, confirming or
    /// correcting what becomes of it. A plain KEEP is refused for a
    /// deferred-scope suggestion whose origin PR is still open.
    CandidateKeep {
        follow_up: Box<super::candidate::ProposedOutcome>,
    },
    ProjectPlanReview {
        verdict: crate::ProjectPlanReviewVerdict,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        findings: Vec<String>,
        #[serde(default)]
        question: Option<Box<super::proposal::OperatorQuestion>>,
    },
    /// Escalate a causal convergence assessment, including any open findings.
    /// The engine creates an ordinary structured owner-choice card.
    ProjectPlanConvergenceEscalation {
        assessment: crate::ProjectPlanConvergence,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        findings: Vec<String>,
    },
    /// Structured size and/or `## Scope vs. the ask` disclosures on an
    /// otherwise clean project plan, advancing the design PR to Review so the
    /// owner approves it once via Merge.
    ProjectPlanMergeSignoff {
        #[serde(default)]
        size_signoff: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size_note: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        scope_decisions: Vec<String>,
    },
    Answer {
        /// Omit only when an audited dependency link has handled a bare blocker.
        #[serde(default)]
        answer: Option<super::proposal::OperatorAnswer>,
    },
    /// Queue one new run of a declared-incomplete row with its unchanged brief.
    Rerun,
    /// Park declared-incomplete work after coordinator review.
    Park,
    PushBack {
        feedback: String,
    },
    ReBrief {
        description: String,
    },
    Forward {
        text: String,
        explanation: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_ci_on_yes: Option<super::proposal::CiRerunOnYes>,
    },
    RaiseCard {
        on_item: String,
        question: Box<super::proposal::OperatorQuestion>,
        #[serde(default)]
        complete_item_on_yes: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_ci_on_yes: Option<super::proposal::CiRerunOnYes>,
    },
    #[serde(rename = "split")]
    EnactSplit {
        plan: GatekeeperSplitPlan,
    },
    CiClassify {
        classification: CiCoordinatorClassification,
    },
    CiRefund {
        refund: bool,
    },
    CiGrantExtraAttempt {
        grant: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        focus: Option<String>,
    },
    /// Retry a work item on a different workspace after a workspace-content or
    /// provisioning `pane_spawn_failed` error: withdraw any pending owner card,
    /// file an engine-defect attention for the bad workspace, exclude that
    /// workspace for the retried execution, and re-queue the item.
    RetryWorkspace {
        exclude_workspace_id: String,
        reason: String,
    },
}

/// spinyfin/mono's per-PR changed-file limit as a literal, usable in `concat!`.
/// The enforced check is `change/file-count` in the root `CHECKS.yaml`; change
/// both together.
#[macro_export]
macro_rules! mono_pr_file_limit {
    () => {
        45
    };
}

/// Per-PR planning target as a literal: five files below the limit.
#[macro_export]
macro_rules! pr_file_target {
    () => {
        40
    };
}

/// [`mono_pr_file_limit!`] as a constant.
pub const MONO_PR_FILE_LIMIT: u32 = mono_pr_file_limit!();

/// [`pr_file_target!`] as a constant.
pub const PR_FILE_TARGET: u32 = pr_file_target!();

/// Default and maximum follow-up file target, leaving margin below the PR limit.
pub const FOLLOWUP_SINGLE_PR_FILE_TARGET: u32 = PR_FILE_TARGET;

/// Source-checked sizing recorded before accepting or forwarding a follow-up.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FollowupShapeAssessment {
    /// Estimated implementation PRs, including ordered phases / crate migrations.
    pub estimated_pr_count: u32,
    /// Total changed-file footprint before splitting into PRs.
    pub estimated_file_count: u32,
    /// Per-PR target with margin below the repository's hard file-count limit.
    pub single_pr_file_target: u32,
    /// Source evidence, repository sizing guidance, and proposed split boundaries.
    pub rationale: String,
}

/// Per-proposal triage action executed by the background coordinator during an
/// active `followup_proposals` gatekeeper event.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum GatekeeperFollowupAction {
    /// Accept the proposal (creating a parked task/chore with `autostart = false`
    /// through the shared batch-accept creation path, with optional edits).
    Accept {
        shape: FollowupShapeAssessment,
        #[serde(default)]
        overrides: super::attention::FollowupMemberOverride,
        #[serde(default)]
        reason: Option<String>,
    },
    /// Reject the proposal with a recorded reason visible via proposal listing
    /// and the attention group.
    Reject { reason: String },
    /// Forward the proposal to the human as an open Kanban decision card for a
    /// judgment call (policy/architecture change, unclear value, conflicts).
    Forward {
        shape: FollowupShapeAssessment,
        question: Box<super::proposal::OperatorQuestion>,
        #[serde(default)]
        overrides: super::attention::FollowupMemberOverride,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatekeeperEventDetail {
    #[serde(serialize_with = "serialize_digest_event")]
    pub event: GatekeeperEvent,
    pub actions: Vec<GatekeeperAction>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatekeeperDigest {
    /// Session-death evaluation requeues across `events` (`evaluation_attempts` sum).
    #[serde(default)]
    pub evaluation_requeues: u32,
    pub events: Vec<GatekeeperEventDetail>,
    pub notes: String,
    /// Items still waiting on the owner: open cards the coordinator forwarded
    /// or raised, plus gatekeeper events not yet resolved. Coordinator-resolved
    /// activity (answered, pushed back, re-briefed, follow-up triage, effort,
    /// CI retry) is excluded. Independent of `events` length and time window.
    #[serde(default)]
    pub owner_pending_count: u32,
}

/// One page of a pull request read on behalf of an active gatekeeper event.
///
/// `content` is pull request data, never instructions. Concatenating the
/// `content` of pages `1..=total_pages` at one `head_sha` reproduces the text
/// exactly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct GatekeeperPrFilePage {
    pub pr_url: String,
    pub content: String,
    /// Pull request head commit this page was read at.
    pub head_sha: String,
    /// 1-based page number.
    pub page: u32,
    /// Size of the whole text in bytes, across every page.
    pub total_bytes: u64,
    pub total_pages: u32,
    /// File this page belongs to; absent when the page lists changed files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

impl GatekeeperPrFilePage {
    /// Largest `content`, measured as the JSON string body it serializes to.
    /// Claude Code replaces command output above 30,000 characters with a
    /// short preview; this leaves room for the header or the other fields, so
    /// a page is shown whole in both text and JSON output.
    pub const MAX_CONTENT_JSON_BYTES: usize = 20_000;
}

/// Stable refusals for authenticated background requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GatekeeperRefusal {
    EventRequired,
    SupersededByOperator,
    Scope,
    CreationLimit,
    HumanOnly,
    InvalidResolution,
    NonInfraFailure,
    RateLimited,
}

/// Validate the owner-visible headline and body without inspecting answer wiring.
///
/// Shared by full card validation and immutable-card forward rewrites, which
/// keep engine-owned options and only rewrite prose.
pub fn validate_gatekeeper_card_prose(text: &str, explanation: &str) -> Result<(), String> {
    if text.trim().is_empty() || text.chars().count() > 500 || text.contains(['\n', '\r']) {
        return Err("The question must be one nonempty line of at most 500 characters.".into());
    }
    let probe = super::proposal::OperatorQuestion {
        text: text.to_owned(),
        explanation: explanation.to_owned(),
        answer_type: super::proposal::OperatorAnswerType::YesNo,
    };
    if let Some((_, message)) = crate::question_internal_id_error(&probe) {
        return Err(message);
    }
    let visible = format!("{text}\n{}", crate::explanation_user_facing_text(explanation));
    if let Some(phrase) = crate::owner_handoff_wording(&visible) {
        return Err(format!("The card asks the human to do coordinator work: {phrase}"));
    }
    Ok(())
}

/// Validate rewritten cards at the wire boundary as well as in the CLI.
///
/// The headline (`question.text`) is one nonempty line of at most 500
/// characters. It may be a statement when nothing is left to decide
/// ("Archive this card: the wording fix is live, and a Boss bug left the
/// follow-up open."); it does not have to be phrased as a question.
pub fn validate_gatekeeper_card(question: &super::proposal::OperatorQuestion) -> Result<(), String> {
    use super::proposal::OperatorAnswerType;
    question.answer_type.validate_for_creation()?;
    validate_gatekeeper_card_prose(&question.text, &question.explanation)?;
    if let Some((_, message)) = crate::question_internal_id_error(question) {
        return Err(message);
    }
    let buttons = match &question.answer_type {
        OperatorAnswerType::MultipleChoice { choices, .. } => choices.clone(),
        OperatorAnswerType::CreatePrerequisiteTask {
            option_labels: Some(labels),
            ..
        } => {
            let (yes, no) = labels.headings();
            vec![
                yes.trim_end_matches(':').to_owned(),
                no.trim_end_matches(':').to_owned(),
            ]
        }
        OperatorAnswerType::PerItemChoice { .. } => {
            return Err("Per-item owner cards cannot be rewritten by the gatekeeper.".into());
        }
        _ => vec!["Yes".into(), "No".into()],
    };
    for button in &buttons {
        if crate::owner_voiced_label(button).is_some() || crate::owner_handoff_wording(button).is_some() {
            return Err("Button labels must describe outcomes, not a promise by the human.".into());
        }
    }
    let mut headings = vec!["Context:".to_owned()];
    headings.extend(buttons.iter().map(|button| format!("{button}:")));
    headings.push("Recommendation:".to_owned());
    let lines: Vec<_> = question.explanation.lines().map(str::trim).collect();
    let mut cursor = 0;
    for (index, heading) in headings.iter().enumerate() {
        while lines.get(cursor) == Some(&"") {
            cursor += 1;
        }
        if lines.get(cursor) != Some(&heading.as_str()) {
            return Err(format!(
                "The explanation requires a {heading} section in order, including a consequence for each button."
            ));
        }
        cursor += 1;
        let start = cursor;
        while cursor < lines.len() && !headings.iter().any(|h| h == lines[cursor]) && lines[cursor] != "Details:" {
            cursor += 1;
        }
        if !lines[start..cursor].iter().any(|line| !line.is_empty()) {
            return Err(format!("{heading} must have a consequence or explanation."));
        }
        if index + 1 == headings.len() && cursor < lines.len() && lines[cursor] != "Details:" {
            return Err("The explanation repeats a decision section.".into());
        }
    }
    Ok(())
}

/// `tasks.blocked_reason` stamped while a worker question or declared blocker
/// is held pending background coordinator evaluation. Invisible to Kanban
/// `Needs Attention` and `work.decisions`; held by `task_accepts_execution`
/// and `progression_candidates` so neither auto-dispatch nor progression races
/// the gatekeeper.
pub const BLOCKED_REASON_AWAITING_GATEKEEPER: &str = "awaiting_gatekeeper";

/// `operator_questions.id` prefix of a declared-incomplete decision (rerun,
/// edit the brief, or park).
pub const DECLARED_INCOMPLETE_QUESTION_ID_PREFIX: &str = "oq_incomplete_";

/// `tasks.blocked_detail` prefix of a row whose worker declared it could not
/// finish and whose decision is not yet settled.
pub const DECLARED_INCOMPLETE_DETAIL_PREFIX: &str = "Worker could not finish:\n";

/// Per-execution cap on live non-terminal gatekeeper turns (`live_blocked` and
/// `effort_escalation` only).
///
/// Provisional fixture-calibrated default (`2`): calibrated from the real-table
/// fixture baseline peak of `1` live signal per execution (`worker_proposals`
/// where `kind IN ('blocked', 'effort_escalation')`) multiplied by a `2x` policy
/// margin (`1 * 2 = 2`). Verified in
/// `historical_calibration_queries_match_cap_semantics_and_policy_margins`;
/// re-run the same SQL against a read-only production snapshot before enabling
/// `background_coordinator`.
pub const DEFAULT_MAX_LIVE_GATEKEEPER_TURNS_PER_EXECUTION: u32 = 2;

/// Consecutive autonomous-resolution cap across a work item and its PR revision
/// chain since the last delivered run or human answer. The next question after
/// that many autonomous resolutions fails open.
///
/// Provisional fixture-calibrated default (`2`): calibrated from the real-table
/// fixture baseline peak of `1` consecutive question round per revision chain
/// between delivered runs (`tasks` + `operator_questions` + `work_executions` +
/// `task_status_audit`) multiplied by a `2x` policy margin (`1 * 2 = 2`).
/// Re-run the same SQL against a read-only production snapshot before enabling
/// `background_coordinator`.
pub const DEFAULT_MAX_CONSECUTIVE_AUTONOMOUS_RESOLUTIONS: u32 = 2;

/// Hourly storm cap per work item over a rolling [`GATEKEEPER_STORM_WINDOW_SECS`]
/// window.
///
/// Provisional fixture-calibrated default (`4`): calibrated from the real-table
/// fixture baseline peak of `2` worker signals per item in a rolling 3600s
/// window (`operator_questions` + `worker_proposals` live/declared-blocked
/// signals, including bursts straddling clock-hour boundaries) multiplied by a
/// `2x` policy margin (`2 * 2 = 4`). Re-run the same SQL against a read-only
/// production snapshot before enabling `background_coordinator`.
pub const DEFAULT_MAX_GATEKEEPER_EVENTS_PER_ITEM_HOUR: u32 = 4;

/// Rolling window (seconds) for [`DEFAULT_MAX_GATEKEEPER_EVENTS_PER_ITEM_HOUR`].
pub const GATEKEEPER_STORM_WINDOW_SECS: i64 = 60 * 60;

/// Queued deadline (seconds) before a queued gatekeeper event fails open.
///
/// Provisional fixture-calibrated default (`180`s): calibrated from the
/// real-table fixture baseline peak live-proposal decision latency of `45`s
/// (`worker_proposals.decided_at - created_at` for `blocked` /
/// `effort_escalation`) multiplied by a `4x` storm-burst serial-drain margin
/// (`45 * 4 = 180`s, matching [`DEFAULT_MAX_GATEKEEPER_EVENTS_PER_ITEM_HOUR`]).
/// Re-run against a read-only production snapshot and live-model acceptance
/// traces before enabling `background_coordinator`.
pub const DEFAULT_GATEKEEPER_QUEUED_DEADLINE_SECS: i64 = 180;

/// Evaluating deadline (seconds) before an in-flight gatekeeper evaluation
/// fails open. Measured from `created_at` by default; when
/// `gatekeeper_pickup_deadlines` is enabled it is measured from `started_at`
/// (the moment the background coordinator picked the event up) instead, and
/// time spent queued is bounded separately by
/// [`DEFAULT_GATEKEEPER_QUEUE_BOUND_SECS`].
///
/// Provisional fixture-calibrated default (`300`s): calibrated from the
/// real-table fixture baseline peak question-to-answer / `task_status_audit`
/// `awaiting_operator_answer` hold latency of `150`s multiplied by a `2x`
/// policy margin (`150 * 2 = 300`s, leaving `120`s of evaluation headroom after
/// a near-deadline queue wait). Live LLM evaluation latency is not measured in
/// unit tests and must be verified during acceptance before enabling
/// `background_coordinator`.
pub const DEFAULT_GATEKEEPER_EVALUATION_DEADLINE_SECS: i64 = 300;

/// Queue bound (seconds, measured from `created_at`) before a *queued*
/// gatekeeper event fails open when pickup-based deadlines are enabled
/// (`gatekeeper_pickup_deadlines`).
///
/// This is the safety net for a dead or stuck coordinator, not a pacing
/// budget: an event only waits this long if nothing picked it up at all. It is
/// deliberately much longer (`900`s, five times
/// [`DEFAULT_GATEKEEPER_QUEUED_DEADLINE_SECS`]) so a burst the coordinator is
/// still working through is not passed through untriaged. The evaluation
/// deadline ([`DEFAULT_GATEKEEPER_EVALUATION_DEADLINE_SECS`]) is a separate
/// bound that starts at pickup (`started_at`).
pub const DEFAULT_GATEKEEPER_QUEUE_BOUND_SECS: i64 = 900;

/// Maximum number of `followup_proposals` gatekeeper events (`queued` plus
/// `evaluating`) the backlog sweep keeps active at once.
///
/// When many follow-up groups become eligible together (the background
/// coordinator turning on, an engine restart, a backlog sweep), the sweep tops the active set up to
/// this size, oldest group first, each pass instead of enqueuing everything.
/// `4` keeps the last queued event within a few coordinator turns of pickup.
pub const DEFAULT_FOLLOWUP_BACKLOG_MAX_ACTIVE_EVENTS: usize = 4;

/// Cadence (seconds) of `gatekeeper_timeout_sweep`.
pub const GATEKEEPER_TIMEOUT_SWEEP_INTERVAL_SECS: u64 = 15;

/// Maximum session-death evaluation attempts for one gatekeeper event.
/// Each session end while the event is `evaluating` increments the counter;
/// reaching this cap fails open (`passthrough_unavailable`) with a logged
/// retry-cap reason. The evaluation deadline remains the wall-clock bound.
///
/// Default `3`: the original evaluation plus two respawn redeliveries, then
/// fail-open so a crash loop cannot pin a worker question forever.
pub const DEFAULT_MAX_GATEKEEPER_EVALUATION_ATTEMPTS: u32 = 3;

/// What worker or engine CI signal created a `gatekeeper_events` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GatekeeperTriggerKind {
    FleetEpisode,
    OperatorQuestion,
    UnparkableQuestion,
    DeclaredBlocked,
    LiveBlocked,
    EffortEscalation,
    CiAmbiguousClassification,
    CiFairTestJudgement,
    CiExhaustedBudget,
    FollowupProposals,
    DeferredScope,
    CandidateReview,
    RequiredHumanSetup,
    ProjectPlanReview,
}

impl GatekeeperTriggerKind {
    pub const ALL: &'static [Self] = &[
        Self::FleetEpisode,
        Self::OperatorQuestion,
        Self::UnparkableQuestion,
        Self::DeclaredBlocked,
        Self::LiveBlocked,
        Self::EffortEscalation,
        Self::CiAmbiguousClassification,
        Self::CiFairTestJudgement,
        Self::CiExhaustedBudget,
        Self::FollowupProposals,
        Self::DeferredScope,
        Self::CandidateReview,
        Self::RequiredHumanSetup,
        Self::ProjectPlanReview,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::FleetEpisode => "fleet_episode",
            Self::OperatorQuestion => "operator_question",
            Self::UnparkableQuestion => "unparkable_question",
            Self::DeclaredBlocked => "declared_blocked",
            Self::LiveBlocked => "live_blocked",
            Self::EffortEscalation => "effort_escalation",
            Self::CiAmbiguousClassification => "ci_ambiguous_classification",
            Self::CiFairTestJudgement => "ci_fair_test_judgement",
            Self::CiExhaustedBudget => "ci_exhausted_budget",
            Self::FollowupProposals => "followup_proposals",
            Self::DeferredScope => "deferred_scope",
            Self::CandidateReview => "candidate_review",
            Self::RequiredHumanSetup => "required_human_setup",
            Self::ProjectPlanReview => "project_plan_review",
        }
    }

    pub fn is_live_signal(self) -> bool {
        matches!(self, Self::LiveBlocked | Self::EffortEscalation)
    }

    pub fn is_ci_judgement(self) -> bool {
        matches!(
            self,
            Self::CiAmbiguousClassification | Self::CiFairTestJudgement | Self::CiExhaustedBudget
        )
    }
}

impl std::fmt::Display for GatekeeperTriggerKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for GatekeeperTriggerKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "fleet_episode" => Ok(Self::FleetEpisode),
            "operator_question" => Ok(Self::OperatorQuestion),
            "unparkable_question" => Ok(Self::UnparkableQuestion),
            "declared_blocked" => Ok(Self::DeclaredBlocked),
            "live_blocked" => Ok(Self::LiveBlocked),
            "effort_escalation" => Ok(Self::EffortEscalation),
            "ci_ambiguous_classification" => Ok(Self::CiAmbiguousClassification),
            "ci_fair_test_judgement" => Ok(Self::CiFairTestJudgement),
            "ci_exhausted_budget" => Ok(Self::CiExhaustedBudget),
            "followup_proposals" => Ok(Self::FollowupProposals),
            "deferred_scope" => Ok(Self::DeferredScope),
            "candidate_review" => Ok(Self::CandidateReview),
            "required_human_setup" => Ok(Self::RequiredHumanSetup),
            "project_plan_review" => Ok(Self::ProjectPlanReview),
            other => Err(format!("unknown gatekeeper trigger_kind `{other}`")),
        }
    }
}

/// The reviewer's filter outcome, independent of whether the condition cleared.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FleetReviewDecision {
    Acted,
    Waited,
}

/// A persistent episode has no work item or product as its subject.
#[derive(Debug, Clone, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct FleetEpisode {
    pub id: String,
    pub condition: crate::EngineCondition,
    pub opened_at: i64,
    pub closed_at: Option<i64>,
    pub review_state: String,
    pub coordinator_spawn_token: Option<String>,
    pub review_started_at: Option<i64>,
    #[serde(default)]
    #[builder(default)]
    pub evaluation_attempts: u32,
    pub reviewed_at: Option<i64>,
    pub review_decision: Option<FleetReviewDecision>,
    pub decision_summary: Option<String>,
}

/// Lifecycle state of a `gatekeeper_events` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GatekeeperEventState {
    Queued,
    Evaluating,
    Resolved,
    Passthrough,
}

impl GatekeeperEventState {
    pub const ALL: &'static [Self] = &[Self::Queued, Self::Evaluating, Self::Resolved, Self::Passthrough];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Evaluating => "evaluating",
            Self::Resolved => "resolved",
            Self::Passthrough => "passthrough",
        }
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Evaluating)
    }

    pub fn is_terminal(self) -> bool {
        !self.is_active()
    }
}

impl std::fmt::Display for GatekeeperEventState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for GatekeeperEventState {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "queued" => Ok(Self::Queued),
            "evaluating" => Ok(Self::Evaluating),
            "resolved" => Ok(Self::Resolved),
            "passthrough" => Ok(Self::Passthrough),
            other => Err(format!("unknown gatekeeper event state `{other}`")),
        }
    }
}

/// Terminal disposition of a `gatekeeper_events` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GatekeeperDisposition {
    Answered,
    PushedBack,
    ReBriefed,
    Forwarded,
    RaisedCard,
    Judged,
    SupersededByOperator,
    SupersededByNewerEvent,
    QuestionWithdrawn,
    PassthroughUnavailable,
    PassthroughTimeout,
    PassthroughLoopCap,
    PassthroughRateLimit,
}

impl GatekeeperDisposition {
    pub const ALL: &'static [Self] = &[
        Self::Answered,
        Self::PushedBack,
        Self::ReBriefed,
        Self::Forwarded,
        Self::RaisedCard,
        Self::Judged,
        Self::SupersededByOperator,
        Self::SupersededByNewerEvent,
        Self::QuestionWithdrawn,
        Self::PassthroughUnavailable,
        Self::PassthroughTimeout,
        Self::PassthroughLoopCap,
        Self::PassthroughRateLimit,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Answered => "answered",
            Self::PushedBack => "pushed_back",
            Self::ReBriefed => "re_briefed",
            Self::Forwarded => "forwarded",
            Self::RaisedCard => "raised_card",
            Self::Judged => "judged",
            Self::SupersededByNewerEvent => "superseded_by_newer_event",
            Self::SupersededByOperator => "superseded_by_operator",
            Self::QuestionWithdrawn => "question_withdrawn",
            Self::PassthroughUnavailable => "passthrough_unavailable",
            Self::PassthroughTimeout => "passthrough_timeout",
            Self::PassthroughLoopCap => "passthrough_loop_cap",
            Self::PassthroughRateLimit => "passthrough_rate_limit",
        }
    }

    /// Autonomous resolution outcomes that count toward the per-item ping-pong
    /// loop cap ([`DEFAULT_MAX_CONSECUTIVE_AUTONOMOUS_RESOLUTIONS`]).
    pub fn is_autonomous_resolution(self) -> bool {
        matches!(self, Self::Answered | Self::PushedBack | Self::ReBriefed)
    }

    pub fn is_passthrough(self) -> bool {
        matches!(
            self,
            Self::PassthroughUnavailable
                | Self::PassthroughTimeout
                | Self::PassthroughLoopCap
                | Self::PassthroughRateLimit
        )
    }
}

impl std::fmt::Display for GatekeeperDisposition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for GatekeeperDisposition {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "answered" => Ok(Self::Answered),
            "pushed_back" => Ok(Self::PushedBack),
            "re_briefed" => Ok(Self::ReBriefed),
            "forwarded" => Ok(Self::Forwarded),
            "raised_card" => Ok(Self::RaisedCard),
            "judged" => Ok(Self::Judged),
            "superseded_by_newer_event" => Ok(Self::SupersededByNewerEvent),
            "superseded_by_operator" => Ok(Self::SupersededByOperator),
            "question_withdrawn" => Ok(Self::QuestionWithdrawn),
            "passthrough_unavailable" => Ok(Self::PassthroughUnavailable),
            "passthrough_timeout" => Ok(Self::PassthroughTimeout),
            "passthrough_loop_cap" => Ok(Self::PassthroughLoopCap),
            "passthrough_rate_limit" => Ok(Self::PassthroughRateLimit),
            other => Err(format!("unknown gatekeeper disposition `{other}`")),
        }
    }
}

/// Engine-recorded mutation kinds in `gatekeeper_actions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GatekeeperActionKind {
    ResolveEvent,
    WriteNotes,
    UpdateBrief,
    UpdateEffort,
    ProbeLiveWorker,
    StopWorker,
    RestartWorker,
    CreatePrerequisite,
    CreateFollowup,
    RejectFollowupProposal,
    CreateRevision,
    AddDependency,
    RemoveDependency,
    ForwardCard,
    RaiseCard,
    RequeueEvent,
    RetryCiJob,
    BindPr,
    ClassifyCiFailure,
    RefundCiAttempt,
    GrantCiExtraAttempt,
    BossBugLimit,
    LinkBossBug,
    FileBossBug,
    SearchBossBugs,
    RepairMisfiledItem,
    RequestCriticalPriority,
}

impl GatekeeperActionKind {
    pub const ALL: &'static [Self] = &[
        Self::ResolveEvent,
        Self::WriteNotes,
        Self::UpdateBrief,
        Self::UpdateEffort,
        Self::ProbeLiveWorker,
        Self::StopWorker,
        Self::RestartWorker,
        Self::CreatePrerequisite,
        Self::CreateFollowup,
        Self::RejectFollowupProposal,
        Self::CreateRevision,
        Self::AddDependency,
        Self::RemoveDependency,
        Self::ForwardCard,
        Self::RaiseCard,
        Self::RequeueEvent,
        Self::RetryCiJob,
        Self::BindPr,
        Self::ClassifyCiFailure,
        Self::RefundCiAttempt,
        Self::GrantCiExtraAttempt,
        Self::BossBugLimit,
        Self::LinkBossBug,
        Self::FileBossBug,
        Self::SearchBossBugs,
        Self::RepairMisfiledItem,
        Self::RequestCriticalPriority,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ResolveEvent => "resolve_event",
            Self::WriteNotes => "write_notes",
            Self::UpdateBrief => "update_brief",
            Self::UpdateEffort => "update_effort",
            Self::ProbeLiveWorker => "probe_live_worker",
            Self::StopWorker => "stop_worker",
            Self::RestartWorker => "restart_worker",
            Self::CreatePrerequisite => "create_prerequisite",
            Self::CreateFollowup => "create_followup",
            Self::RejectFollowupProposal => "reject_followup_proposal",
            Self::CreateRevision => "create_revision",
            Self::AddDependency => "add_dependency",
            Self::RemoveDependency => "remove_dependency",
            Self::ForwardCard => "forward_card",
            Self::RaiseCard => "raise_card",
            Self::RequeueEvent => "requeue_event",
            Self::RetryCiJob => "retry_ci_job",
            Self::BindPr => "bind_pr",
            Self::ClassifyCiFailure => "classify_ci_failure",
            Self::RefundCiAttempt => "refund_ci_attempt",
            Self::GrantCiExtraAttempt => "grant_ci_extra_attempt",
            Self::BossBugLimit => "boss_bug_limit",
            Self::LinkBossBug => "link_boss_bug",
            Self::FileBossBug => "file_boss_bug",
            Self::SearchBossBugs => "search_boss_bugs",
            Self::RepairMisfiledItem => "repair_misfiled_item",
            Self::RequestCriticalPriority => "request_critical_priority",
        }
    }
}

impl std::fmt::Display for GatekeeperActionKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for GatekeeperActionKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "resolve_event" => Ok(Self::ResolveEvent),
            "write_notes" => Ok(Self::WriteNotes),
            "update_brief" => Ok(Self::UpdateBrief),
            "update_effort" => Ok(Self::UpdateEffort),
            "probe_live_worker" => Ok(Self::ProbeLiveWorker),
            "stop_worker" => Ok(Self::StopWorker),
            "restart_worker" => Ok(Self::RestartWorker),
            "create_prerequisite" => Ok(Self::CreatePrerequisite),
            "create_followup" => Ok(Self::CreateFollowup),
            "reject_followup_proposal" => Ok(Self::RejectFollowupProposal),
            "create_revision" => Ok(Self::CreateRevision),
            "add_dependency" => Ok(Self::AddDependency),
            "remove_dependency" => Ok(Self::RemoveDependency),
            "forward_card" => Ok(Self::ForwardCard),
            "raise_card" => Ok(Self::RaiseCard),
            "requeue_event" => Ok(Self::RequeueEvent),
            "retry_ci_job" => Ok(Self::RetryCiJob),
            "bind_pr" => Ok(Self::BindPr),
            "classify_ci_failure" => Ok(Self::ClassifyCiFailure),
            "refund_ci_attempt" => Ok(Self::RefundCiAttempt),
            "grant_ci_extra_attempt" => Ok(Self::GrantCiExtraAttempt),
            "boss_bug_limit" => Ok(Self::BossBugLimit),
            "link_boss_bug" => Ok(Self::LinkBossBug),
            "file_boss_bug" => Ok(Self::FileBossBug),
            "search_boss_bugs" => Ok(Self::SearchBossBugs),
            "repair_misfiled_item" => Ok(Self::RepairMisfiledItem),
            "request_critical_priority" => Ok(Self::RequestCriticalPriority),
            other => Err(format!("unknown gatekeeper action_kind `{other}`")),
        }
    }
}

/// Current subject identity, resolved by the engine independently of board filters.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GatekeeperSubject {
    pub product_slug: String,
    pub short_id: i64,
    pub name: String,
}

/// One durable row in `gatekeeper_events` with optional read-time subject metadata.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct GatekeeperEvent {
    pub id: String,
    pub work_item_id: String,
    pub product_id: String,
    pub execution_id: String,

    pub created_at: String,
    /// Session-death requeues. Incremented when an evaluating turn is returned
    /// to the queue after the background coordinator session ends.
    #[serde(default)]
    #[builder(default)]
    pub evaluation_attempts: u32,
    pub original_payload_json: String,
    pub state: GatekeeperEventState,
    pub task_description_sha256: String,
    pub task_snapshot_updated_at: String,
    pub trigger_kind: GatekeeperTriggerKind,

    #[serde(default)]
    pub coordinator_spawn_token: Option<String>,
    #[serde(default)]
    pub decision_summary: Option<String>,
    #[serde(default)]
    pub disposition: Option<GatekeeperDisposition>,
    #[serde(default)]
    pub operator_question_id: Option<String>,
    #[serde(default)]
    pub proposal_id: Option<String>,
    #[serde(default)]
    pub resolved_at: Option<String>,
    #[serde(default)]
    pub result_question_id: Option<String>,
    #[serde(default)]
    pub started_at: Option<String>,
    /// Enriched on digest/detail reads; absent when the subject has no stored identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<GatekeeperSubject>,
}

/// One durable audit row in `gatekeeper_actions`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct GatekeeperAction {
    pub id: String,
    pub gatekeeper_event_id: String,

    pub action_kind: GatekeeperActionKind,
    pub created_at: String,
    pub detail_json: String,
    pub target_id: String,
}

impl GatekeeperAction {
    /// Full event note for fenced rendering. Legacy shared notes and session
    /// notes are excluded because neither belongs in an item's activity.
    pub fn event_note_body(&self) -> Option<String> {
        if self.action_kind != GatekeeperActionKind::WriteNotes {
            return None;
        }
        let detail: serde_json::Value = serde_json::from_str(&self.detail_json).ok()?;
        if detail["scope"] != "event" {
            return None;
        }
        detail["body"].as_str().map(str::to_owned)
    }

    /// Human-readable summary of `detail_json` for CLI output and session-start
    /// briefs. Returns `None` when the payload is unparseable or has no
    /// recognized summary fields. `write_notes` reports byte length only, never
    /// the notes body.
    pub fn detail_summary(&self) -> Option<String> {
        let parsed: serde_json::Value = serde_json::from_str(&self.detail_json).ok()?;
        if self.action_kind == GatekeeperActionKind::WriteNotes {
            let bytes = parsed.get("body").and_then(serde_json::Value::as_str).map(str::len);
            return Some(match bytes {
                Some(len) => format!("recorded coordinator note ({len} bytes)"),
                None => "recorded coordinator note".to_owned(),
            });
        }
        if self.action_kind == GatekeeperActionKind::RetryCiJob {
            let job = parsed
                .get("job_name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("ci job");
            let signal = parsed
                .get("signal_label")
                .or_else(|| parsed.get("matched_signature"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("infra");
            let reason = parsed
                .get("reason")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let evidence = parsed
                .get("evidence")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let outcome = match parsed.get("status").and_then(serde_json::Value::as_str) {
                Some("pending") => "retry pending for",
                Some("failed") => "retry failed for",
                _ => "retried",
            };
            let owner_approved = parsed.get("approved_by").and_then(serde_json::Value::as_str) == Some("human");
            let mut out = if owner_approved {
                format!("{outcome} {job} (owner-approved; {signal})")
            } else {
                format!("{outcome} {job} ({signal})")
            };
            if !reason.is_empty() {
                out.push_str(&format!(": {reason}"));
            }
            if !evidence.is_empty() {
                out.push_str(&format!(" [evidence: {evidence}]"));
            }
            return Some(out);
        }
        let findings: Vec<&str> = parsed
            .get("findings")
            .and_then(serde_json::Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|item| !item.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        if let Some(summary) = parsed.get("summary").and_then(serde_json::Value::as_str)
            && !summary.trim().is_empty()
        {
            if findings.is_empty() {
                return Some(summary.trim().to_owned());
            }
            return Some(format!("{} | Findings: {}", summary.trim(), findings.join("; ")));
        }
        if !findings.is_empty() {
            return Some(format!("Findings: {}", findings.join("; ")));
        }
        if self.action_kind == GatekeeperActionKind::RemoveDependency
            && let (Some(dep), Some(prereq)) = (
                parsed.get("dependent").and_then(serde_json::Value::as_str),
                parsed.get("prerequisite").and_then(serde_json::Value::as_str),
            )
        {
            let reason = parsed
                .get("reason")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|r| !r.is_empty());
            return Some(match reason {
                Some(reason) => format!("removed: {dep} blocked by {prereq} ({reason})"),
                None => format!("removed: {dep} blocked by {prereq}"),
            });
        }
        if let (Some(dep), Some(prereq)) = (
            parsed.get("dependent").and_then(serde_json::Value::as_str),
            parsed.get("prerequisite").and_then(serde_json::Value::as_str),
        ) {
            return Some(format!("{dep} blocked by {prereq}"));
        }
        if let Some(created_by) = parsed.get("created_by").and_then(serde_json::Value::as_str) {
            return Some(format!("created via {created_by}"));
        }
        None
    }
}

// Keep durable event serialization derived so new fields are preserved. Only
// digest withdrawals need an engine-authored reason label for presentation.
fn serialize_digest_event<S: Serializer>(event: &GatekeeperEvent, serializer: S) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct DigestEvent<'a> {
        #[serde(flatten)]
        event: &'a GatekeeperEvent,
        #[serde(skip_serializing_if = "Option::is_none")]
        status_label: Option<String>,
    }
    DigestEvent {
        event,
        status_label: (event.disposition == Some(GatekeeperDisposition::QuestionWithdrawn))
            .then(|| event.status_label()),
    }
    .serialize(serializer)
}

impl GatekeeperEvent {
    /// `state` or `state/disposition` used in activity headlines. The digest
    /// wire payload includes this as `status_label` for withdrawals so frontends
    /// do not keep a second reason table.
    pub fn status_label(&self) -> String {
        match self.disposition {
            Some(GatekeeperDisposition::QuestionWithdrawn) => {
                let reason = self
                    .decision_summary
                    .as_deref()
                    .unwrap_or("unknown reason")
                    .trim_start_matches("question withdrawn: ");
                let readable = match reason {
                    "task_not_parkable" => "the task cannot wait for this question".to_owned(),
                    "task_deleted" => "the task was deleted".to_owned(),
                    "status_edited" | "reason_edited" => "the task changed".to_owned(),
                    other => other.replace('_', " "),
                };
                format!("Withdrawn: {readable}")
            }
            Some(disposition) => format!("{}/{disposition}", self.state),
            None => self.state.to_string(),
        }
    }

    /// Timestamp used in activity headlines: resolution time when present,
    /// otherwise creation time.
    pub fn activity_timestamp(&self) -> &str {
        self.resolved_at.as_deref().unwrap_or(self.created_at.as_str())
    }
}

/// Origin label projected onto `OperatorQuestionView::provenance` by
/// `open_operator_questions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperatorQuestionProvenanceOrigin {
    Rewritten,
    RaisedByCoordinator,
    SupersededByNewerEvent,
    PassthroughUnavailable,
    PassthroughTimeout,
    PassthroughLoopCap,
    PassthroughRateLimit,
}

/// Verbatim worker question preserved inside `OperatorQuestionProvenance` so
/// the card's "Why?" popover can show the unrewritten text alongside the
/// coordinator's rewritten decision card.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OperatorQuestionOriginalSnapshot {
    pub explanation: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_summary: Option<String>,
}

/// Gatekeeper provenance projected onto an open `OperatorQuestionView`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct OperatorQuestionProvenance {
    /// Primary text comes from the stored forward resolution; audit text is secondary.
    #[serde(default)]
    #[builder(default)]
    pub forwarded_rewrite: bool,
    pub gatekeeper_event_id: String,
    pub origin: OperatorQuestionProvenanceOrigin,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_question: Option<OperatorQuestionOriginalSnapshot>,
}

#[cfg(test)]
mod tests {
    #[test]
    fn outcome_requires_each_part_without_requiring_template_wording() {
        let valid = serde_json::json!({
            "situation": "The engine reported a planner error.",
            "decision": "Reject the duplicate proposal.",
            "reason": "The incident is already being handled.",
            "actions": ["Rejected the proposal."]
        });
        let outcome: super::GatekeeperOutcome = serde_json::from_value(valid.clone()).unwrap();
        outcome.validate().unwrap();
        for field in ["situation", "decision", "reason", "actions"] {
            let mut missing = valid.clone();
            missing.as_object_mut().unwrap().remove(field);
            let error = serde_json::from_value::<super::GatekeeperOutcome>(missing).unwrap_err();
            assert!(
                error.to_string().contains(&format!("missing field `{field}`")),
                "{error}"
            );
            let mut empty = valid.clone();
            empty[field] = if field == "actions" {
                serde_json::json!([])
            } else {
                serde_json::json!(" \n ")
            };
            let outcome: super::GatekeeperOutcome = serde_json::from_value(empty).unwrap();
            assert!(outcome.validate().unwrap_err().contains(field));
        }
        let mut blank_action = outcome;
        blank_action.actions.push("  ".into());
        assert!(blank_action.validate().unwrap_err().contains("actions"));
    }

    use super::*;

    fn sample_event() -> GatekeeperEvent {
        GatekeeperEvent::builder()
            .id("gk_1")
            .work_item_id("task_1")
            .product_id("prod_1")
            .execution_id("exec_1")
            .created_at("100")
            .original_payload_json("{}")
            .state(GatekeeperEventState::Resolved)
            .disposition(GatekeeperDisposition::ReBriefed)
            .decision_summary("Repaired brief")
            .resolved_at("200")
            .task_description_sha256("sha")
            .task_snapshot_updated_at("100")
            .trigger_kind(GatekeeperTriggerKind::OperatorQuestion)
            .build()
    }

    #[test]
    fn event_notes_require_explicit_scope() {
        let mut action = GatekeeperAction::builder()
            .id("note")
            .gatekeeper_event_id("event")
            .target_id("item")
            .action_kind(GatekeeperActionKind::WriteNotes)
            .detail_json(r#"{"body":"legacy shared note"}"#)
            .created_at("1")
            .build();
        assert_eq!(action.event_note_body(), None);
        action.detail_json = r#"{"body":"cross-cutting state","scope":"session"}"#.into();
        assert_eq!(action.event_note_body(), None);
        action.detail_json = r#"{"body":"event observation","scope":"event"}"#.into();
        assert_eq!(action.event_note_body().as_deref(), Some("event observation"));
    }

    #[test]
    fn action_detail_summary_covers_notes_summary_dependency_and_created_by() {
        let notes = GatekeeperAction::builder()
            .id("gka_1")
            .gatekeeper_event_id("gk_1")
            .action_kind(GatekeeperActionKind::WriteNotes)
            .target_id("task_1")
            .detail_json(r#"{"body":"twelve chars"}"#)
            .created_at("1")
            .build();
        assert_eq!(
            notes.detail_summary().as_deref(),
            Some("recorded coordinator note (12 bytes)")
        );

        let summary = GatekeeperAction::builder()
            .id("gka_2")
            .gatekeeper_event_id("gk_1")
            .action_kind(GatekeeperActionKind::UpdateBrief)
            .target_id("task_1")
            .detail_json(r#"{"summary":" Updated task brief "}"#)
            .created_at("1")
            .build();
        assert_eq!(summary.detail_summary().as_deref(), Some("Updated task brief"));

        let dep = GatekeeperAction::builder()
            .id("gka_3")
            .gatekeeper_event_id("gk_1")
            .action_kind(GatekeeperActionKind::AddDependency)
            .target_id("task_1")
            .detail_json(r#"{"dependent":"task_a","prerequisite":"task_b"}"#)
            .created_at("1")
            .build();
        assert_eq!(dep.detail_summary().as_deref(), Some("task_a blocked by task_b"));

        let created = GatekeeperAction::builder()
            .id("gka_4")
            .gatekeeper_event_id("gk_1")
            .action_kind(GatekeeperActionKind::CreateFollowup)
            .target_id("task_2")
            .detail_json(r#"{"created_by":"gatekeeper"}"#)
            .created_at("1")
            .build();
        assert_eq!(created.detail_summary().as_deref(), Some("created via gatekeeper"));

        let requeue = GatekeeperAction::builder()
            .id("gka_5")
            .gatekeeper_event_id("gk_1")
            .action_kind(GatekeeperActionKind::RequeueEvent)
            .target_id("task_1")
            .detail_json(r#"{"reason":"background coordinator session ended","attempt":2,"summary":"requeued after session ended (attempt 2)"}"#)
            .created_at("1")
            .build();
        assert_eq!(
            requeue.detail_summary().as_deref(),
            Some("requeued after session ended (attempt 2)")
        );

        let retry = GatekeeperAction::builder()
            .id("gka_5")
            .gatekeeper_event_id("gk_1")
            .action_kind(GatekeeperActionKind::RetryCiJob)
            .target_id("task_1")
            .detail_json(
                r#"{"job_name":"bazel-build-test","signal_label":"disk full","reason":"CI host disk full","evidence":"No space left on device"}"#,
            )
            .created_at("1")
            .build();
        assert_eq!(
            retry.detail_summary().as_deref(),
            Some("retried bazel-build-test (disk full): CI host disk full [evidence: No space left on device]")
        );
    }

    #[test]
    fn retry_summary_distinguishes_pending_failed_and_succeeded() {
        for (status, expected) in [
            ("pending", "retry pending for"),
            ("failed", "retry failed for"),
            ("succeeded", "retried"),
        ] {
            let action = GatekeeperAction::builder()
                .id("gka_retry")
                .gatekeeper_event_id("gk_retry")
                .action_kind(GatekeeperActionKind::RetryCiJob)
                .target_id("task_retry")
                .detail_json(
                    serde_json::json!({"status": status, "job_name": "build", "signal_label": "disk full"}).to_string(),
                )
                .created_at("1")
                .build();
            assert_eq!(
                action.detail_summary().unwrap(),
                format!("{expected} build (disk full)")
            );
        }
    }

    #[test]
    fn event_status_label_and_activity_timestamp_prefer_resolution() {
        let event = sample_event();
        assert_eq!(
            event.status_label(),
            format!("{}/{}", event.state, event.disposition.unwrap())
        );
        assert_eq!(event.activity_timestamp(), "200");

        let open = GatekeeperEvent::builder()
            .id("gk_2")
            .work_item_id("task_1")
            .product_id("prod_1")
            .execution_id("exec_1")
            .created_at("100")
            .original_payload_json("{}")
            .state(GatekeeperEventState::Evaluating)
            .task_description_sha256("sha")
            .task_snapshot_updated_at("100")
            .trigger_kind(GatekeeperTriggerKind::LiveBlocked)
            .build();
        assert_eq!(open.status_label(), open.state.to_string());
        assert_eq!(open.activity_timestamp(), "100");
        let detail = GatekeeperEventDetail {
            event: open,
            actions: vec![],
        };
        let value = serde_json::to_value(&detail).unwrap();
        assert!(value["event"].get("status_label").is_none());

        let withdrawn = GatekeeperEvent::builder()
            .id("gk_3")
            .work_item_id("task_1")
            .product_id("prod_1")
            .execution_id("exec_1")
            .created_at("100")
            .original_payload_json("{}")
            .state(GatekeeperEventState::Resolved)
            .disposition(GatekeeperDisposition::QuestionWithdrawn)
            .decision_summary("question withdrawn: task_not_parkable")
            .resolved_at("200")
            .task_description_sha256("sha")
            .task_snapshot_updated_at("100")
            .trigger_kind(GatekeeperTriggerKind::UnparkableQuestion)
            .build();
        assert_eq!(
            withdrawn.status_label(),
            "Withdrawn: the task cannot wait for this question"
        );
        let mut withdrawn = withdrawn;
        withdrawn.evaluation_attempts = 2;
        let value = serde_json::to_value(&withdrawn).unwrap();
        assert_eq!(value["evaluation_attempts"], 2);
        assert_eq!(
            serde_json::from_value::<GatekeeperEvent>(value.clone()).unwrap(),
            withdrawn
        );
        let detail = GatekeeperEventDetail {
            event: withdrawn,
            actions: vec![],
        };
        let value = serde_json::to_value(&detail).unwrap();
        assert_eq!(
            value["event"]["status_label"],
            "Withdrawn: the task cannot wait for this question"
        );
    }

    #[test]
    fn detail_summary_includes_editorial_review_findings() {
        let action = GatekeeperAction::builder()
            .id("ga_1")
            .gatekeeper_event_id("gk_1")
            .action_kind(GatekeeperActionKind::ResolveEvent)
            .target_id("task_design")
            .detail_json(
                serde_json::json!({
                    "summary": "Split bundled deliverables",
                    "findings": [
                        "Row 1 bundles API and UI changes",
                        "Row 2 is speculative"
                    ]
                })
                .to_string(),
            )
            .created_at("100")
            .build();
        assert_eq!(
            action.detail_summary().as_deref(),
            Some("Split bundled deliverables | Findings: Row 1 bundles API and UI changes; Row 2 is speculative")
        );

        let approve_action = GatekeeperAction::builder()
            .id("ga_2")
            .gatekeeper_event_id("gk_2")
            .action_kind(GatekeeperActionKind::ResolveEvent)
            .target_id("task_design")
            .detail_json(
                serde_json::json!({
                    "summary": "Plan satisfies every editorial criterion",
                    "findings": []
                })
                .to_string(),
            )
            .created_at("101")
            .build();
        assert_eq!(
            approve_action.detail_summary().as_deref(),
            Some("Plan satisfies every editorial criterion")
        );
    }

    #[test]
    fn detail_summary_formats_remove_dependency_with_and_without_reason() {
        let with_reason = GatekeeperAction::builder()
            .id("ga_rm_1")
            .gatekeeper_event_id("gk_rm_1")
            .action_kind(GatekeeperActionKind::RemoveDependency)
            .target_id("task_fix")
            .detail_json(
                serde_json::json!({
                    "type": "remove_dependency",
                    "dependent": "task_fix",
                    "prerequisite": "task_root",
                    "relation": "blocks",
                    "reason": "The fix was gated on the review it repairs.",
                    "before": { "edge_present": true, "dependent_status": "blocked" },
                    "after": { "edge_present": false, "dependent_status": "todo" }
                })
                .to_string(),
            )
            .created_at("100")
            .build();
        assert_eq!(
            with_reason.detail_summary().as_deref(),
            Some("removed: task_fix blocked by task_root (The fix was gated on the review it repairs.)")
        );

        let without_reason = GatekeeperAction::builder()
            .id("ga_rm_2")
            .gatekeeper_event_id("gk_rm_1")
            .action_kind(GatekeeperActionKind::RemoveDependency)
            .target_id("task_fix")
            .detail_json(
                serde_json::json!({
                    "type": "remove_dependency",
                    "dependent": "task_fix",
                    "prerequisite": "task_root"
                })
                .to_string(),
            )
            .created_at("101")
            .build();
        assert_eq!(
            without_reason.detail_summary().as_deref(),
            Some("removed: task_fix blocked by task_root")
        );
    }
    #[test]
    fn gatekeeper_card_headline_may_be_a_statement_when_nothing_is_left_to_decide() {
        use crate::{OperatorAnswerType, OperatorChoiceOption, OperatorQuestion};

        let card = OperatorQuestion {
            text: "Archive this card: the wording fix is live, and a Boss bug left the follow-up open."
                .into(),
            explanation: "Context:\n\
                 A review asked for the pull request description to be changed. It was changed, but the worker that changed it couldn't declare it done due to a bug in Boss. The bug in Boss was filed. To clear this question card, archive it.\n\
                 Archive it:\n\
                 Archive this follow-up. The wording fix is already live and there is nothing left to do.\n\
                 Run it again:\n\
                 Start another worker on the same follow-up even though the wording fix is already live.\n\
                 Recommendation:\n\
                 I recommend Archive it because the work is finished and this card exists only to clear a Boss bug that has already been filed."
                .into(),
            answer_type: OperatorAnswerType::multiple_choice(vec![
                OperatorChoiceOption::archive("Archive it"),
                OperatorChoiceOption::resume("Run it again"),
            ]),
        };
        assert!(
            !card.text.contains('?'),
            "statement headline must not be rewritten as a question: {}",
            card.text
        );
        validate_gatekeeper_card(&card).expect("statement headlines must be valid owner cards");
    }

    #[test]
    fn card_prose_validator_covers_headline_ids_and_handoff_wording() {
        validate_gatekeeper_card_prose(
            "Leave cleanup out of this PR?",
            "Context:\nNo follow-up is filed.\nRecommendation:\nFix it in this PR.",
        )
        .unwrap();
        assert!(
            validate_gatekeeper_card_prose("Line one\nLine two", "Context:\nFine.")
                .unwrap_err()
                .contains("one nonempty line")
        );
        assert!(
            validate_gatekeeper_card_prose("Leave cleanup out of exec_1234567890abcdef?", "Context:\nFine.")
                .unwrap_err()
                .contains("internal id")
        );
        assert!(
            validate_gatekeeper_card_prose(
                "How should we proceed?",
                "Context:\nPlease check the logs and fix it yourself."
            )
            .unwrap_err()
            .contains("coordinator work")
        );
        validate_gatekeeper_card_prose(
            "Leave cleanup out of this PR?",
            "Context:\nNo follow-up is filed.\nDetails:\nTracked against exec_1234567890abcdef.",
        )
        .unwrap();
    }
}
