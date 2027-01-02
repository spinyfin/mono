//! `boss propose <kind>` / `boss propose --list` — the mediated worker→engine
//! proposal submission verb set.
//!
//! Pure CLI + wire-protocol glue: every verb here translates flags into a
//! [`FrontendRequest::SubmitProposal`] / [`FrontendRequest::ListProposals`]
//! call and renders the typed reply. Payload validation (schema, rate
//! caps, attribution) happens engine-side — see
//! `boss_engine_proposal_validation` and `engine/app/src/app/proposals.rs`
//! — so a malformed submission comes back as a
//! [`FrontendEvent::ProposalRejected`] the worker can act on immediately,
//! rather than a client-side guess at what the engine would have accepted.
//! The CLI additionally enforces the labelled explanation writing contract
//! for newly filed questions before sending the payload.
//!
//! Design: `tools/boss/docs/designs/worker-proposal-api-replace-fragile-worker-to-engine-seams.md`
//! §"CLI surface".

mod explanation;

use std::path::{Path, PathBuf};

use boss_protocol::{
    FrontendEvent, FrontendRequest, ProjectPlan, ProjectPlanProposalPayload, ProposalErrorCode, ProposalKind,
    ProposalState, ProposalSubmissionError, RunDoneOutcome, WorkerProposal, rpc,
};
use clap::{Args, Subcommand, ValueEnum};

use crate::{
    CliError, EffortLevelArg, RunContext, connect_for_work, new_dynamic_table, print_entity, print_table,
    unexpected_event,
};

/// `boss propose <kind> [flags]` or `boss propose --list [--kind K] [--state S]`.
///
/// Every submission is synchronous: the engine validates and persists
/// before the command exits. On success the proposal id (`prp_…`) and its
/// current state are printed; on a malformed submission the offending
/// fields are printed and the command exits non-zero so a worker session
/// can fix and retry in the same run — see [`render_proposal_rejection`].
///
/// Idempotency is automatic: omit `--idempotency-key` (every verb below
/// except `wait`) and the engine derives one from your execution id, the
/// kind, and a hash of the payload, so a retried or resumed command replays
/// the existing row (`already_submitted: true`) instead of duplicating it.
/// A keyless `wait` is the exception: each call is a new declaration that
/// renews the wait and charges the per-execution wait budget again.
#[derive(Debug, Clone, Args)]
pub(crate) struct ProposeArgs {
    #[command(subcommand)]
    command: Option<ProposeCommand>,

    /// List every proposal filed against your own work item — across all
    /// its executions, including prior/resumed runs — instead of
    /// submitting a new one. Mutually exclusive with a `<kind>`
    /// subcommand.
    #[arg(long)]
    list: bool,

    /// With `--list`, restrict the listing to one proposal kind.
    #[arg(long, requires = "list", value_enum)]
    kind: Option<ProposalKindArg>,

    /// With `--list`, restrict the listing to one disposition (state).
    /// Omit to see every state, including `rejected` / `expired` history
    /// — that history is the point of `--list`.
    #[arg(long, requires = "list", value_enum)]
    state: Option<ProposalStateArg>,
}

/// One proposal submission per variant, matching `ProposalKind` exactly.
#[derive(Debug, Clone, Subcommand)]
pub(crate) enum ProposeCommand {
    /// Escalate this work item's effort level. Applied synchronously at
    /// submission: updates the work item's effort level with provenance for
    /// the next dispatch, records an audit entry, and releases this run.
    /// Automatic application stops at `large`. A request for `max` is
    /// recorded and this run continues; only a human can set `max`.
    ///
    /// Example: `boss propose effort-escalation --level large --reason
    /// "multi-subsystem race; brief didn't mention the engine/app boundary"`
    EffortEscalation(EffortEscalationArgs),
    /// Declare that you cannot proceed without a human/coordinator
    /// decision. Applied synchronously at submission: files a
    /// worker-signal attention and pauses the auto-nudge loop. It is not a
    /// done declaration: if the turn ends with the blocker unresolved, the
    /// engine records the run as blocked and releases its slot.
    ///
    /// Example: `boss propose blocked --reason "bazel E0583 survives
    /// clean --expunge; need direction"`
    Blocked(BlockedArgs),
    /// Propose a follow-on task or chore that is out of scope for this
    /// run. Gated: this upserts into the originating task's `followup`
    /// attention group; the task itself is created only by the human
    /// batch-accept gesture (which also runs dedup checks — a duplicate
    /// proposal is not an error, it comes back `rejected` with a reason
    /// visible via `--list`).
    ///
    /// Example: `boss propose followup-task --name "Add retry to the X
    /// client" --description-file d.md --effort small --work-kind task
    /// --rationale "observed transient 5xx during this task"`
    FollowupTask(FollowupTaskArgs),
    /// Ask a design-doc question for the repo owner. Applied synchronously:
    /// the question lands on the design's card (yes/no, multiple-choice, or
    /// free text) and the design stays in review. Answers collect into one
    /// revision. Keep the question in the document itself, with a
    /// recommendation.
    ///
    /// Examples:
    /// `boss propose design-question --type yes-no --question "Gate behind a flag?" --heading rollout --recommendation "Yes, so it can be turned off."`
    /// `boss propose design-question --type multiple-choice --question "One table or two?" --choices one --choices two --heading data-model --recommendation "One table."`
    /// `boss propose design-question --type prompt --question "What timeout?" --heading timeouts --recommendation "30s."`
    DesignQuestion(DesignQuestionArgs),
    /// Record scope you consciously decided not to deliver from this run's
    /// task, classified explicitly as `later` work (routed to candidates and
    /// reviewer triage) or `blocked` here (recorded as an origin gap or one
    /// compact decision request, never creating a task).
    ///
    /// Examples:
    /// `boss propose deferred-scope --category later --summary "wiring for the
    /// third data source" --reason "needs a separate ingestion pipeline PR"`
    /// `boss propose deferred-scope --category blocked --blocker-kind access
    /// --unblock "Grant Buildkite read access" --summary "live pipeline check"
    /// --reason "worker sandbox has no Buildkite credentials"`
    /// Boxed: owner-decision question flags make this variant larger than its siblings.
    DeferredScope(Box<DeferredScopeArgs>),
    /// File an ad-hoc attention (question or info notice) for the human.
    /// Applied synchronously at submission: writes to the same attention
    /// rows the engine's own detectors write.
    ///
    /// Example: `boss propose attention --title "Ambiguous requirement"
    /// --body-file b.md`
    Attention(AttentionProposalArgs),
    /// Declare this automation triage pass's outcome: either the task id
    /// you created, or that there was nothing to do. Applied synchronously
    /// at submission with a provenance check (a `--produced-task` id must
    /// actually exist and carry this run's `source_automation_id`).
    ///
    /// Examples: `boss propose automation-outcome --produced-task
    /// task_abc123` / `boss propose automation-outcome --skip --reason
    /// "repo is clean"`
    AutomationOutcome(AutomationOutcomeArgs),
    /// Declare that you opened a PR — the worker's terminal action after
    /// `cube pr create`. Applied synchronously at submission, with
    /// verification (URL shape, product-repo slug, branch match against
    /// your execution) and binds the PR to the work item.
    ///
    /// Example: `boss propose pr-created --url
    /// https://github.com/o/r/pull/123`
    PrCreated(PrCreatedArgs),
    /// Submit this review-batch member's structured report. The engine
    /// verifies that the member belongs to this execution, then accepts it
    /// into that member for the supervisor to consume.
    ///
    /// Example: `boss propose review-report --batch-id rvb_abc --target-sha
    /// abc123 --body-file review.json`
    ReviewReport(ReviewReportArgs),
    /// Submit a design worker's implementation plan for its project. The
    /// engine validates every rule synchronously and stores the latest valid
    /// plan against the design task and its current PR head.
    ///
    /// Example: `boss propose project-plan --file plan.json` / render the
    /// human-readable breakdown without submitting: `boss propose
    /// project-plan --file plan.json --render-markdown breakdown.md`
    ProjectPlan(ProjectPlanArgs),
    /// Submit the finished guide for this review-guide execution.
    ReviewGuide(ReviewGuideArgs),
    /// Submit the supervisor's consolidated structured verdict for a batch.
    /// The verdict is validated and recorded immediately, completing the
    /// batch; it does not itself change the reviewed work item's state.
    ///
    /// Example: `boss propose review-verdict --batch-id rvb_abc --verdict-file
    /// verdict.json`
    ReviewVerdict(ReviewVerdictArgs),
    /// Revision workers only: reject an automated-review finding listed in your
    /// revision description with checkable evidence showing its premise is
    /// false, not reproducible, or already handled.
    ///
    /// Example: `boss propose finding-disposition --finding f_1 --disposition
    /// rejected_premise --evidence "src/lib.rs:42 already guards null"`
    FindingDisposition(FindingDispositionArgs),
    /// Submit plain-language finding-decision explanations and recommendations
    /// for the pending operator question this short finding-decision run was
    /// started for.
    ///
    /// Example: `boss propose finding-decision --question-id oq_abc --file
    /// scratch/decisions.json`
    FindingDecision(FindingDecisionArgs),
    /// Submit the call a short merge-intent review run made about the repaired
    /// comparison it was started for.
    ///
    /// Example: `boss propose merge-intent-review --file scratch/review.json`
    MergeIntentReview(MergeIntentReviewArgs),
    /// Submit one structured outcome for every assigned review finding.
    ReviewOutcomes(ReviewOutcomesArgs),
    /// Declare that this run is finished — your terminal statement to the
    /// engine, and the only one that applies to every execution kind
    /// (a revision, a reviewer pass, a CI fix and a chore all end the same
    /// way even though only some of them open a PR).
    ///
    /// Submit it as the last thing you do, after the deliverable exists.
    /// Until you do, the engine does not treat your run as finished: it
    /// waits, quietly, rather than guessing from the PR's state — which is
    /// what used to end runs that were still mid-investigation.
    ///
    /// Examples: `boss propose done --outcome delivered --summary "opened
    /// the PR with the md5 crate swap"` / `boss propose done --outcome
    /// no-changes-needed --summary "already on main; empty diff"`
    /// Boxed: the labelled-explanation flags make this variant larger than
    /// its siblings.
    Done(Box<RunDoneArgs>),
    /// Declare that this run is deliberately waiting on a long-running job
    /// and should be given more time. Applied synchronously: holds the
    /// produce-a-PR nudge ladder and the nudge circuit breaker until the
    /// wait expires. Re-running renews the wait, subject to the engine's
    /// per-declaration (2h) and per-execution (4h) caps. Does not pause
    /// the stale-worker reap or other safety checks.
    ///
    /// Example: `boss propose wait --reason "bazel test //tools/boss/engine/...
    /// still compiling" --duration 30m --waiting-on task_abc`
    Wait(WaitArgs),
    /// Progression agents only: create a revision on this item's own open PR,
    /// with a diagnosis-bearing brief. Counts against the item's create budget;
    /// at most one unfinished progression revision per PR. Delivered revisions
    /// in review do not count. Refused if the PR is closed.
    ///
    /// Example: `boss propose revise --brief "Fix the diagnosed failure"`
    Revise(ReviseArgs),
    /// Progression agents only: create a chore and make this item depend on it
    /// (a red check that belongs on `main`, a missing prerequisite). Counts
    /// against the create budget; at most one open precursor per item.
    ///
    /// Example: `boss propose precursor --name "Fix the flaky fixture on main"
    /// --brief "Repair the fixture that also fails on main"`
    Precursor(PrecursorArgs),
    /// Progression agents only: add a dependency edge from this item to another
    /// item in its neighbourhood.
    ///
    /// Example: `boss propose depend --on task_0123abcd`
    Depend(DependencyEdgeArgs),
    /// Progression agents only: drop the edge from this item to a prerequisite
    /// that is finished, archived, missing, or a dead revision of a green PR.
    ///
    /// Example: `boss propose undepend --on task_0123abcd`
    Undepend(DependencyEdgeArgs),
    /// Progression agents only: explicitly restart this item. Clears the churn
    /// guard, a worker's deliberate park and its attention, and a non-refusal
    /// `worker_failed` block. At most once per stuck kind until a work run
    /// completes. The addendum is appended to the item's brief.
    ///
    /// Example: `boss propose redispatch --brief-addendum-file note.md`
    Redispatch(RedispatchArgs),
    /// Progression agents only: clear a `blocked_reason` whose probe is already
    /// clear (`merge_conflict` while the PR is MERGEABLE, `ci_failure` while
    /// required checks pass). Refused when the stored probe disagrees.
    ///
    /// Example: `boss propose clear-signal --reason merge_conflict`
    ClearSignal(ClearSignalArgs),
    /// Progression agents only: archive a dead revision of this item's PR chain
    /// that has no live or pending execution, when it has delivered (in review
    /// or its latest implementation completed) or the parent PR is green.
    /// Never the item itself.
    ///
    /// Example: `boss propose archive-revision task_0123abcd --reason "dead; parent is green"`
    ArchiveRevision(ArchiveRevisionArgs),
    /// Progression agents only: replace an unstarted automatic revision with a
    /// rebase on the same PR. The original is archived in the same transaction.
    /// Refused for owner-started work, live writers, and unknown provenance.
    ///
    /// Example: `boss propose supersede-revision task_0123abcd --reason "queued rebase has made no progress"`
    SupersedeRevision(SupersedeRevisionArgs),
    /// Progression agents only: move this item `blocked -> todo` (or
    /// `in_review` when it already owns a bound PR) once its block reason is
    /// cleared.
    ///
    /// Example: `boss propose unblock`
    Unblock(UnblockArgs),
}

#[derive(Debug, Clone, Args)]
pub(crate) struct ReviseArgs {
    /// The brief of the revision, inline. Exactly one of `--brief` /
    /// `--brief-file` is required; progression agents use `--brief` because they cannot write files.
    #[arg(long, conflicts_with = "brief_file")]
    brief: Option<String>,

    /// Path to a file containing the revision's brief.
    #[arg(long = "brief-file", value_name = "PATH", conflicts_with = "brief")]
    brief_file: Option<PathBuf>,

    #[command(flatten)]
    common: IdempotencyArgs,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct PrecursorArgs {
    /// One-line name of the precursor chore.
    #[arg(long)]
    name: String,

    /// The precursor's brief, inline. Exactly one of `--brief` / `--brief-file`
    /// is required; the precursor's worker sees nothing else, so make it stand
    /// alone. Progression agents use `--brief` because they cannot write files.
    #[arg(long, conflicts_with = "brief_file")]
    brief: Option<String>,

    /// Path to a file containing the precursor's brief.
    #[arg(long = "brief-file", value_name = "PATH", conflicts_with = "brief")]
    brief_file: Option<PathBuf>,

    #[command(flatten)]
    common: IdempotencyArgs,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct DependencyEdgeArgs {
    /// The other end of the edge: a `task_…` id or a short `T<n>` id inside this
    /// run's neighbourhood.
    #[arg(long)]
    on: String,

    #[command(flatten)]
    common: IdempotencyArgs,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct RedispatchArgs {
    /// A note for the next worker, inline: quote a declared blocker and the
    /// evidence it is stale so it is not re-declared.
    #[arg(long = "brief-addendum", conflicts_with = "brief_addendum_file")]
    brief_addendum: Option<String>,

    /// Path to a file containing the note.
    #[arg(long = "brief-addendum-file", value_name = "PATH", conflicts_with = "brief_addendum")]
    brief_addendum_file: Option<PathBuf>,

    #[command(flatten)]
    common: IdempotencyArgs,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct ClearSignalArgs {
    /// The `blocked_reason` to clear: `merge_conflict`, `ci_failure` or
    /// `ci_failure_exhausted`.
    #[arg(long, value_parser = boss_protocol::CLEARABLE_BLOCK_REASONS.to_vec())]
    reason: String,

    #[command(flatten)]
    common: IdempotencyArgs,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct ArchiveRevisionArgs {
    /// The revision to archive: a `task_…` id or a short `T<n>` id.
    #[arg(value_name = "REVISION")]
    revision: String,

    /// Why it is dead.
    #[arg(long)]
    reason: String,

    #[command(flatten)]
    common: IdempotencyArgs,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct SupersedeRevisionArgs {
    /// The automatic revision to replace: a `task_…` id or a short `T<n>` id.
    #[arg(value_name = "REVISION")]
    revision: String,

    /// Why the current automatic repair should be replaced.
    #[arg(long)]
    reason: String,

    #[command(flatten)]
    common: IdempotencyArgs,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct UnblockArgs {
    #[command(flatten)]
    common: IdempotencyArgs,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct ProjectPlanArgs {
    /// JSON file containing the implementation entries and dependency edges.
    /// Replacements supersede the current plan; superseded plans do not spend
    /// the per-execution proposal budget (8 active proposals per kind).
    #[arg(long, value_name = "PATH")]
    file: PathBuf,

    /// Render the human-readable breakdown to PATH (or stdout when PATH is
    /// omitted or `-`) without submitting. Use the same JSON file for the
    /// subsequent submission so the doc and the stored plan cannot drift.
    #[arg(
        long,
        value_name = "PATH",
        num_args = 0..=1,
        default_missing_value = "-",
        conflicts_with = "idempotency_key"
    )]
    render_markdown: Option<PathBuf>,

    #[command(flatten)]
    common: IdempotencyArgs,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct ReviewGuideArgs {
    /// Finished Markdown guide. Use a single-quoted shell argument.
    #[arg(long)]
    body: String,
}

#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq)]
#[value(rename_all = "snake_case")]
pub(crate) enum FindingDispositionArg {
    RejectedPremise,
    NotReproducible,
    AlreadyHandled,
    /// Resolve a finding that lists `Required resolution: scope_disposition`.
    /// Not a rejection: it does not go to the repo owner.
    ScopeDisposition,
}

impl From<FindingDispositionArg> for boss_protocol::FindingDisposition {
    fn from(value: FindingDispositionArg) -> Self {
        match value {
            FindingDispositionArg::RejectedPremise => boss_protocol::FindingDisposition::RejectedPremise,
            FindingDispositionArg::NotReproducible => boss_protocol::FindingDisposition::NotReproducible,
            FindingDispositionArg::AlreadyHandled => boss_protocol::FindingDisposition::AlreadyHandled,
            FindingDispositionArg::ScopeDisposition => boss_protocol::FindingDisposition::ScopeDisposition,
        }
    }
}

#[derive(Debug, Clone, Args)]
pub(crate) struct FindingDispositionArgs {
    /// Finding id from this revision's description (e.g. `f_1`).
    #[arg(long = "finding", value_name = "ID")]
    finding: String,

    /// Why the finding is being rejected rather than fixed in code, or
    /// `scope_disposition` to resolve a finding that asks for a recorded one.
    #[arg(long, value_enum)]
    disposition: FindingDispositionArg,

    /// Checkable evidence supporting the disposition (file:line, backticked
    /// test/command/symbol, or a quoted passage from the task description).
    #[arg(long)]
    evidence: String,

    #[command(flatten)]
    common: IdempotencyArgs,
}

/// Shared `--idempotency-key` override, flattened into every kind's args.
///
/// Almost never needed: omit it and the engine derives the same key your
/// retried/resumed command would derive, so replays are automatically
/// safe. Exception: a keyless `wait` is never replayed — each call is a new
/// declaration that renews the wait and charges the wait budget again; pass
/// an explicit key to make a `wait` retry replay instead. Set it explicitly
/// only if you need a caller-chosen replay scope narrower or wider than
/// "this exact payload".
#[derive(Debug, Clone, Args)]
struct IdempotencyArgs {
    #[arg(long = "idempotency-key", value_name = "KEY")]
    idempotency_key: Option<String>,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct EffortEscalationArgs {
    /// Requested effort level. Automatic application stops at `large`.
    /// `max` can only be set by a human; proposing it records the request
    /// and continues this run at the current level.
    #[arg(long, value_enum)]
    level: EffortLevelArg,

    /// Why the assigned effort level is insufficient.
    #[arg(long)]
    reason: String,

    #[command(flatten)]
    common: IdempotencyArgs,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct BlockedArgs {
    /// Why you cannot proceed without a human/coordinator decision.
    #[arg(long)]
    reason: String,

    #[command(flatten)]
    common: IdempotencyArgs,
}

#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq)]
pub(crate) enum DeferredScopeCategoryArg {
    Later,
    Blocked,
}

impl From<DeferredScopeCategoryArg> for boss_protocol::DeferredScopeCategory {
    fn from(value: DeferredScopeCategoryArg) -> Self {
        match value {
            DeferredScopeCategoryArg::Later => Self::Later,
            DeferredScopeCategoryArg::Blocked => Self::Blocked,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq)]
pub(crate) enum DeferredScopeBlockerKindArg {
    Access,
    Credentials,
    #[value(alias = "hardware_environment", alias = "hardware/environment")]
    HardwareEnvironment,
    #[value(alias = "owner_decision")]
    OwnerDecision,
    Other,
}

impl From<DeferredScopeBlockerKindArg> for boss_protocol::DeferredScopeBlockerKind {
    fn from(value: DeferredScopeBlockerKindArg) -> Self {
        match value {
            DeferredScopeBlockerKindArg::Access => Self::Access,
            DeferredScopeBlockerKindArg::Credentials => Self::Credentials,
            DeferredScopeBlockerKindArg::HardwareEnvironment => Self::HardwareEnvironment,
            DeferredScopeBlockerKindArg::OwnerDecision => Self::OwnerDecision,
            DeferredScopeBlockerKindArg::Other => Self::Other,
        }
    }
}

#[derive(Debug, Clone, Args)]
#[group(id = "deferred_scope_explanation_source", multiple = false)]
struct DeferredScopeExplanationSource {
    /// Labelled explanation for an `owner-decision` blocker (`Context:`, one
    /// consequence section per choice button — `Yes:` / `No:` or each
    /// `--choices` label — `Recommendation:`, and optional `Details:`).
    #[arg(long, num_args = 1.., value_name = "LINE")]
    explanation: Vec<String>,

    /// Path to a file containing the labelled explanation, or `-` to read stdin.
    #[arg(long = "explanation-file", value_name = "PATH")]
    explanation_file: Option<PathBuf>,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct DeferredScopeArgs {
    /// JSON required human setup: action, nonfunctional_without, human_only_reason,
    /// steps, before_merge, completion, and optional waiting_work_items.
    #[arg(long)]
    human_setup_file: Option<PathBuf>,

    /// Required classification: `later` (coherent, worker-executable later work,
    /// stored as a candidate for reviewer triage) or `blocked` (prevented here
    /// by missing access, credentials, hardware/environment, an owner decision,
    /// or another external constraint; recorded as a gap, with required human
    /// setup reviewed before a human task can be created).
    #[arg(long, value_enum)]
    category: DeferredScopeCategoryArg,

    /// Structured blocker kind, required when `--category blocked`:
    /// `access`, `credentials`, `hardware-environment`, `owner-decision`, or `other`.
    #[arg(long = "blocker-kind", value_enum)]
    blocker_kind: Option<DeferredScopeBlockerKindArg>,

    /// What external change or action would unblock this work, required when
    /// `--category blocked`.
    #[arg(long, alias = "unblock-condition")]
    unblock: Option<String>,

    /// Id of the review finding this deferral answers (for example `C1`), so
    /// the candidate or origin gap is linked to that finding's scope disposition.
    #[arg(long)]
    finding: Option<String>,

    /// One-line description of the scope you did not deliver.
    #[arg(long)]
    summary: String,

    /// Why you deferred it.
    #[arg(long)]
    reason: String,

    /// Compact one-line decision question for the repo owner, required when
    /// `--blocker-kind owner-decision` and forbidden otherwise.
    #[arg(long)]
    question: Option<String>,

    /// Decision shape for `--blocker-kind owner-decision`: `yes-no` (default
    /// when `--choices` is omitted) or `multiple-choice`.
    #[arg(long = "answer-type", value_parser = ["yes-no", "multiple-choice"])]
    answer_type: Option<String>,

    /// Two to six distinct option labels for a `multiple-choice` owner decision.
    #[arg(long, num_args = 1.., value_name = "CHOICE")]
    choices: Vec<String>,

    /// Optional executable dispositions matching `--choices` in order (defaults
    /// to `resume` per option for origin-gap decisions).
    #[arg(long, num_args = 1.., value_name = "DISPOSITION")]
    dispositions: Vec<String>,

    #[command(flatten)]
    explanation_source: DeferredScopeExplanationSource,

    /// What you propose for `--category later` work: `file` it as follow-up or
    /// `drop` it. The repo owner decides; nothing is filed or dropped by this.
    /// Without it, a follow-up built from `--summary` and `--reason` is proposed.
    #[arg(long, value_parser = ["file", "drop"])]
    outcome: Option<String>,

    /// Title of the proposed follow-up (`--outcome file`).
    #[arg(long = "follow-up-title", value_name = "TITLE")]
    follow_up_title: Option<String>,

    /// Description of the proposed follow-up, executable without other context.
    #[arg(
        long = "follow-up-description",
        value_name = "TEXT",
        conflicts_with = "follow_up_description_file"
    )]
    follow_up_description: Option<String>,

    /// Path to a file containing the follow-up description.
    #[arg(long = "follow-up-description-file", value_name = "PATH")]
    follow_up_description_file: Option<PathBuf>,

    /// Whether the proposed follow-up fits one PR (`yes` unless stated).
    #[arg(long = "fits-one-pr", value_parser = ["yes", "no"])]
    fits_one_pr: Option<String>,

    /// Why the work should be dropped (`--outcome drop`).
    #[arg(long = "drop-reason", value_name = "WHY")]
    drop_reason: Option<String>,

    #[command(flatten)]
    common: IdempotencyArgs,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct AttentionProposalArgs {
    /// Attention title shown to the human.
    #[arg(long)]
    title: String,

    /// Attention body markdown, inline. Exactly one of `--body` /
    /// `--body-file` is required; prefer `--body-file` for anything with
    /// backticks, quotes, or multiple lines so the shell never has to
    /// quote markdown.
    #[arg(long, conflicts_with = "body_file")]
    body: Option<String>,

    /// Path to a file containing the attention body markdown.
    #[arg(long = "body-file", value_name = "PATH", conflicts_with = "body")]
    body_file: Option<PathBuf>,

    /// Discriminator mirroring `work_attention_items.kind` (e.g.
    /// `"question"`, `"info"`). Omit for the engine default.
    #[arg(long = "attention-kind")]
    attention_kind: Option<String>,

    #[command(flatten)]
    common: IdempotencyArgs,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct FollowupTaskArgs {
    /// List follow-up proposals filed against your own work item (alias for
    /// `boss propose --list --kind followup-task`).
    #[arg(long)]
    list: bool,

    /// With `--list`, restrict the listing to one disposition (state).
    #[arg(long, requires = "list", value_enum)]
    state: Option<ProposalStateArg>,

    /// Proposed task/chore name.
    #[arg(long, required_unless_present = "list")]
    name: Option<String>,

    /// Proposed task/chore description, inline. Exactly one of
    /// `--description` / `--description-file` is required; prefer
    /// `--description-file` since this is usually the longest field in
    /// the payload.
    #[arg(long, conflicts_with = "description_file")]
    description: Option<String>,

    /// Path to a file containing the proposed description.
    #[arg(long = "description-file", value_name = "PATH", conflicts_with = "description")]
    description_file: Option<PathBuf>,

    /// Effort hint for the proposed work. Omit to let the human size it.
    #[arg(long, value_enum)]
    effort: Option<EffortLevelArg>,

    /// Size of the proposed work: `task`, `chore`, or `project`. It describes
    /// size, not placement. When omitted, a follow-up from a project task
    /// becomes a task in that project, and one from an item with no project
    /// (or an archived project) becomes a chore; use `project` only for
    /// multi-PR work.
    #[arg(long = "work-kind", value_enum)]
    work_kind: Option<ProposedWorkKindArg>,

    /// Why you're suggesting this follow-up.
    #[arg(long, required_unless_present = "list")]
    rationale: Option<String>,

    #[command(flatten)]
    common: IdempotencyArgs,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum DesignQuestionTypeArg {
    YesNo,
    MultipleChoice,
    Prompt,
}

impl DesignQuestionTypeArg {
    fn as_str(self) -> &'static str {
        match self {
            Self::YesNo => "yes_no",
            Self::MultipleChoice => "multiple_choice",
            Self::Prompt => "prompt",
        }
    }
}

#[derive(Debug, Clone, Args)]
pub(crate) struct DesignQuestionArgs {
    /// `yes-no`, `multiple-choice`, or `prompt` (free text).
    #[arg(long = "type", value_enum)]
    question_type: DesignQuestionTypeArg,

    /// The question shown on the design's card.
    #[arg(long)]
    question: String,

    /// Design-doc heading this question is about.
    #[arg(long)]
    heading: String,

    /// Recommended answer, shown with the question.
    #[arg(long)]
    recommendation: String,

    /// Options for `--type multiple-choice`. Repeat the flag. Invalid on
    /// yes/no and prompt questions.
    #[arg(long = "choices")]
    choices: Vec<String>,

    #[command(flatten)]
    common: IdempotencyArgs,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct AutomationOutcomeArgs {
    /// The task id you created for this triage pass. Mutually exclusive
    /// with `--skip`; one of the two is required.
    #[arg(long = "produced-task", value_name = "TASK_ID", conflicts_with = "skip")]
    produced_task: Option<String>,

    /// Declare that this triage pass found nothing to do. Requires
    /// `--reason`. Mutually exclusive with `--produced-task`.
    #[arg(long, conflicts_with = "produced_task", requires = "reason")]
    skip: bool,

    /// Reason for `--skip` (e.g. `"repo is clean"`). Required with
    /// `--skip`; rejected with `--produced-task`.
    #[arg(long, requires = "skip")]
    reason: Option<String>,

    #[command(flatten)]
    common: IdempotencyArgs,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct PrCreatedArgs {
    /// The PR's canonical GitHub URL, e.g.
    /// `https://github.com/o/r/pull/123`.
    #[arg(long)]
    url: String,

    /// Branch the PR was opened from, if you want it recorded. Optional —
    /// the engine also verifies branch match against your execution when
    /// present.
    #[arg(long)]
    branch: Option<String>,

    #[command(flatten)]
    common: IdempotencyArgs,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct ReviewReportArgs {
    /// Durable review batch containing this reviewer member.
    #[arg(long = "batch-id")]
    batch: String,

    /// Immutable commit SHA the review report covers.
    #[arg(long = "target-sha")]
    target_sha: String,

    /// Path to the structured JSON body produced by this member.
    #[arg(long = "body-file", value_name = "PATH")]
    body_file: PathBuf,

    #[command(flatten)]
    common: IdempotencyArgs,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct ReviewOutcomesArgs {
    /// JSON object containing an outcomes array.
    #[arg(long, value_name = "PATH")]
    body_file: PathBuf,
    #[command(flatten)]
    common: IdempotencyArgs,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct ReviewVerdictArgs {
    /// Durable review batch the supervisor is consolidating.
    #[arg(long = "batch-id")]
    batch: String,

    /// Path to the supervisor's structured JSON verdict.
    #[arg(long = "verdict-file", value_name = "PATH")]
    verdict_file: PathBuf,

    #[command(flatten)]
    common: IdempotencyArgs,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct FindingDecisionArgs {
    /// Pending finding-decision operator question id this run was started for.
    #[arg(long = "question-id")]
    question_id: String,

    /// Path to a JSON object carrying the `decisions` array.
    #[arg(long = "file", value_name = "PATH")]
    file: PathBuf,

    #[command(flatten)]
    common: IdempotencyArgs,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct MergeIntentReviewArgs {
    /// Path to a JSON object carrying the review's call and the heads and
    /// comparison digest it was made about.
    #[arg(long = "file", value_name = "PATH")]
    file: PathBuf,

    #[command(flatten)]
    common: IdempotencyArgs,
}

/// Exactly one of `--explanation` / `--explanation-file` supplies the labelled
/// explanation. Grouped so `--answer-type` can require the pair without
/// naming one flag.
#[derive(Debug, Clone, Args)]
#[group(id = "explanation_source", multiple = false)]
struct ExplanationSource {
    /// Self-contained decision explanation with these labels on their own lines,
    /// in order: Context:, Yes:, No:, Recommendation:, and optional Details:.
    /// For `multiple-choice` use only Context:, Recommendation:, and optional
    /// Details: (there are no Yes/No buttons); say in Context what each option
    /// leads to.
    /// Context opens with 1–2 plain-language sentences about the work and blocker.
    /// Yes and No each name an actionable path the engine or the next worker
    /// will take, with the user-visible result and rough work size. "No = remain
    /// blocked" is rejected. Recommend an answer with a one-line reason. Keep
    /// symbols, types, file/API names and links in Details only; preserve all
    /// technical evidence there.
    /// One argument may be the whole text, including newlines. Several
    /// arguments are joined with newlines so a command can stay on one line
    /// (some PreToolUse guards reject a command string that contains a
    /// newline, even inside quotes). Pass `-` as the only argument to read
    /// stdin.
    #[arg(long, requires = "answer_type", num_args = 1.., value_name = "LINE")]
    explanation: Vec<String>,

    /// Path to a file containing the labelled explanation, or `-` to read
    /// stdin. Prefer this over a single multi-line `--explanation` argument
    /// when the command cannot contain a newline.
    #[arg(long = "explanation-file", value_name = "PATH", requires = "answer_type")]
    explanation_file: Option<PathBuf>,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct RunDoneArgs {
    /// JSON with exact command, nonzero exit_code and output when required verification cannot run.
    #[arg(long)]
    blocked_command_evidence_file: Option<PathBuf>,

    /// JSON evidence required to finish a merge-queue CI-fix revision.
    #[arg(long)]
    queue_ci_evidence_file: Option<PathBuf>,

    /// Superseding PR reference (URL, `owner/repo#N`, `#N`, or number) when
    /// asking to close the bound PR as superseded (`--outcome blocked
    /// --answer-type yes-no`) or when declaring `--outcome delivered` after
    /// closing it with approval.
    #[arg(long)]
    superseded_by: Option<String>,
    /// How the run ended. `delivered` = the deliverable exists;
    /// `no-changes-needed` = you verified there was nothing to produce;
    /// `blocked` = you are stopping without delivering. Explain the
    /// blocker in --summary and attach --question when a human decision is needed.
    /// `waiting-prerequisites` = stop and resume once existing prerequisite edges settle.
    #[arg(long, value_enum)]
    outcome: RunDoneOutcomeArg,

    /// One line saying what you actually did, for the human reading the
    /// row later. Required — a bare "done" is the information vacuum this
    /// declaration exists to fill.
    #[arg(long)]
    summary: String,

    /// One specific decision in everyday words, without internal symbols,
    /// types, unrelated code file paths, API names, or review jargon; name
    /// the file, hosts and command only when the owner must do a human-only
    /// external action. Required with
    /// `--answer-type yes-no`, `yes-no-wait`, and `multiple-choice`; not accepted with
    /// `create-prerequisite-task` or `link-prerequisite-task`, whose question
    /// the engine words from the named or resolved task.
    #[arg(
        long,
        requires_all = ["answer_type", "explanation_source"],
        required_if_eq_any([("answer_type", "yes-no"), ("answer_type", "yes-no-wait"), ("answer_type", "multiple-choice")])
    )]
    question: Option<String>,

    /// `yes-no` for a plain approval.
    /// `yes-no-wait` when Yes proceeds and No waits for a person: supply
    /// `--prerequisite-name` and `--prerequisite-brief` describing the condition.
    /// `multiple-choice` when the decision is
    /// a pick among alternatives: also pass `--choices`. `create-prerequisite-task`
    /// when this task cannot proceed until some other, unrelated piece of work
    /// lands first: also pass `--prerequisite-name` and `--prerequisite-brief`,
    /// and explain the dependency and both answers in `--explanation`. For an
    /// over-limit file-count change, also pass `--file-count` and
    /// `--file-count-limit`: the engine creates the first PR and waits, and
    /// does not ask whether to bypass the limit.
    /// `link-prerequisite-task` when that work already belongs to an existing
    /// open task: pass `--prerequisite-id` and/or `--prerequisite-pr` (a GitHub
    /// URL, `owner/repo#n`, or PR number). The engine resolves the task from
    /// that id or PR, never by name.
    #[arg(
        long,
        value_parser = ["yes-no", "yes-no-wait", "multiple-choice", "create-prerequisite-task", "link-prerequisite-task"],
        requires = "explanation_source"
    )]
    answer_type: Option<String>,

    /// The options of a `multiple-choice` question, each a short single-line
    /// button label: two to six distinct, non-empty values, e.g.
    /// `--choices "Chore is obsolete, archive it" "Rebase and retry"`. Pair
    /// every option with `--dispositions` in the same order. An option names
    /// what happens when it is picked, never something the repo owner would
    /// then have to do.
    #[arg(
        long,
        num_args = 1..,
        value_name = "CHOICE",
        requires = "answer_type",
        required_if_eq("answer_type", "multiple-choice")
    )]
    choices: Vec<String>,

    /// Engine-executable disposition for each `--choices` entry, in the same
    /// order: `resume`, `archive`, `park`, `remove_dependency`, `restart`,
    /// `archive_revision`, or `retry_ci`. Required with `--answer-type
    /// multiple-choice` so option behaviour is structured data rather than
    /// inferred from label wording. Pair `remove_dependency` and
    /// `archive_revision` with `--choice-targets`.
    #[arg(
        long,
        num_args = 1..,
        value_name = "DISPOSITION",
        requires = "answer_type",
        required_if_eq("answer_type", "multiple-choice")
    )]
    dispositions: Vec<String>,

    /// Optional per-choice brief addendum for `resume` or `park` options,
    /// matching `--choices` in order (pass `""` for options without one).
    #[arg(long, num_args = 1.., value_name = "ADDENDUM", requires = "answer_type")]
    choice_addendums: Vec<String>,

    /// Target work-item id for each `--choices` entry, in the same order
    /// (pass `""` for options that do not need one). Required for
    /// `remove_dependency` (the prerequisite to drop) and `archive_revision`
    /// (the revision to retire).
    #[arg(long, num_args = 1.., value_name = "ID", requires = "answer_type")]
    choice_targets: Vec<String>,

    /// Progression agents only, and required there: which of the four numbered
    /// reasons for asking the owner this question meets (1 the action is
    /// human-only, 2 every direct verb is spent or refused, 3 a decision only the
    /// owner can make, 4 the evidence contradicts itself). Recorded with the
    /// question so asking can be audited.
    #[arg(long, value_parser = ["1", "2", "3", "4"], requires = "question")]
    criterion: Option<String>,

    /// Progression agents only: a board change the engine makes itself when
    /// the owner picks an answer, as `<answer>=<change>`. `<answer>` is `yes`
    /// or `no`, or the option label of a `multiple-choice` question, verbatim.
    /// `<change>` is `archive-revision <id>`, `start <id>`,
    /// `undepend <dependent-id> <prerequisite-id>`,
    /// `set-priority <id> <low|medium|high|critical>`, `stop-worker <id>` or
    /// `merge <id>` (records the owner's merge request). Repeat the flag to bind a
    /// change to more than one answer. An answer never leaves the owner a
    /// board change to make: bind the change here and the engine makes it.
    #[arg(long = "on-answer", value_name = "ANSWER=CHANGE", requires = "question")]
    on_answer: Vec<String>,

    /// Reuse an open question from the same PR or parent chain as this blocking cause.
    /// Answer options must match and neither question may bind board actions.
    #[arg(long, value_name = "QUESTION_ID", requires = "question")]
    same_as: Option<String>,

    /// Labelled explanation source. Exactly one of `--explanation` /
    /// `--explanation-file` is required with `--answer-type`. Prefer
    /// `--explanation-file`, or `--explanation` with one argument per line,
    /// when the text has more than one line: some PreToolUse guards reject
    /// a command string that contains a newline, even inside quotes.
    #[command(flatten)]
    explanation_source: ExplanationSource,

    /// Name of the proposed prerequisite (`create-prerequisite-task` or `yes-no-wait`).
    /// Omit together with `--prerequisite-brief` when `--file-count` is set
    /// and no coherent split exists.
    #[arg(long, requires = "answer_type")]
    prerequisite_name: Option<String>,

    /// Canonical or friendly id of an existing task to wait for
    /// (`link-prerequisite-task`, optional on `create-prerequisite-task`).
    #[arg(long, requires = "answer_type", value_name = boss_protocol::WORK_ITEM_ID_VALUE_NAME)]
    prerequisite_id: Option<String>,

    /// GitHub pull request that already belongs to the work to wait for:
    /// a URL, `owner/repo#n`, or a PR number (`link-prerequisite-task`,
    /// optional on `create-prerequisite-task`).
    #[arg(long, requires = "answer_type")]
    prerequisite_pr: Option<String>,

    /// Self-contained brief for the proposed prerequisite task: the card
    /// shows it and the task's worker sees nothing else. For `yes-no-wait`,
    /// describe the condition a person must confirm before completing the gate.
    #[arg(long, requires = "answer_type")]
    prerequisite_brief: Option<String>,

    /// Projected upper-bound non-deleted file count of the single-PR change.
    /// With `--file-count-limit` and a named first PR, this is an over-limit
    /// split: the engine auto-applies it unless the change is still near the
    /// limit and `--split-clunky-reason` is set. With neither name nor brief,
    /// this asks whether to keep one PR because no coherent split exists.
    /// Checkleft does not enforce the approved count: before pushing, compare
    /// the non-deleted count from `jj diff --stat` against the PR base with
    /// this bound, and report a new split if it is over.
    #[arg(long, requires_all = ["answer_type", "file_count_limit"])]
    file_count: Option<u32>,

    /// The repository `change/file-count` `max_files` limit. Must travel with
    /// `--file-count`; both apply only to `create-prerequisite-task`.
    #[arg(long, requires_all = ["answer_type", "file_count"])]
    file_count_limit: Option<u32>,

    /// Why splitting this near-limit change would be clunky. Only accepted
    /// when `--file-count` is within 20% of `--file-count-limit`. Together
    /// they produce a Split / Bypass limit question; omit this flag to split
    /// silently. Far-over changes with this flag are rejected.
    #[arg(long, requires_all = ["file_count", "file_count_limit"])]
    split_clunky_reason: Option<String>,

    /// Unmodified `main` commit SHA on which a CI-fix failure reproduced.
    /// Must travel with `--main-red-check` on `--outcome blocked` for a CI-fix
    /// revision. The engine verifies `main`'s CI status for that check before
    /// placing the revision into a waiting state.
    #[arg(long, requires = "main_red_check", conflicts_with = "question")]
    main_red_commit: Option<String>,

    /// Failing check name that reproduced on unmodified `main`. Must travel
    /// with `--main-red-commit` on `--outcome blocked` for a CI-fix revision.
    #[arg(long, requires = "main_red_commit", conflicts_with = "question")]
    main_red_check: Option<String>,

    #[command(flatten)]
    common: IdempotencyArgs,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct WaitArgs {
    /// What you are waiting on (a background build, test gate, etc.).
    #[arg(long)]
    reason: String,

    /// How long to hold auto-nudge asks, including the produce-a-PR nudge
    /// and run-done declaration questions and their strikes. A compact
    /// duration such as `30s`, `5m`, `2h`, or `1h30m`, or a bare integer
    /// number of seconds. The engine rejects a value above 2 hours.
    #[arg(long)]
    duration: String,

    /// Optional handle for what is being waited on: a background task id,
    /// a pid, or a file path. Recorded in the proposal row and the engine log;
    /// the engine does not watch it.
    #[arg(long = "waiting-on")]
    waiting_on: Option<String>,

    #[command(flatten)]
    common: IdempotencyArgs,
}

/// CLI-local mirror of [`RunDoneOutcome`], for the same reason as
/// [`ProposalKindArg`]. Note the kebab-case `--outcome no-changes-needed`
/// spelling clap derives; the wire value stays `no_changes_needed`.
#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq)]
pub(crate) enum RunDoneOutcomeArg {
    Delivered,
    NoChangesNeeded,
    Blocked,
    WaitingPrerequisites,
}

impl From<RunDoneOutcomeArg> for RunDoneOutcome {
    fn from(value: RunDoneOutcomeArg) -> Self {
        match value {
            RunDoneOutcomeArg::Delivered => RunDoneOutcome::Delivered,
            RunDoneOutcomeArg::NoChangesNeeded => RunDoneOutcome::NoChangesNeeded,
            RunDoneOutcomeArg::Blocked => RunDoneOutcome::Blocked,
            RunDoneOutcomeArg::WaitingPrerequisites => RunDoneOutcome::WaitingPrerequisites,
        }
    }
}

/// CLI-local mirror of [`ProposalKind`] so `--kind` gets enumerated
/// `--help` output and shell completion (clap's `ValueEnum` can't be
/// implemented directly on the protocol type — neither it nor `ValueEnum`
/// is local to this crate).
#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq)]
pub(crate) enum ProposalKindArg {
    Attention,
    EffortEscalation,
    Blocked,
    DeferredScope,
    FollowupTask,
    DesignQuestion,
    AutomationOutcome,
    PrCreated,
    ProjectPlan,
    ReviewGuide,
    ReviewReport,
    ReviewVerdict,
    FindingDisposition,
    FindingDecision,
    MergeIntentReview,
    ReviewOutcomes,
    RunDone,
    Wait,
    Revise,
    SupersedeRevision,
    Precursor,
    Depend,
    Undepend,
    Redispatch,
    ClearSignal,
    ArchiveRevision,
    Unblock,
}

impl From<ProposalKindArg> for ProposalKind {
    fn from(value: ProposalKindArg) -> Self {
        match value {
            ProposalKindArg::Attention => ProposalKind::Attention,
            ProposalKindArg::EffortEscalation => ProposalKind::EffortEscalation,
            ProposalKindArg::Blocked => ProposalKind::Blocked,
            ProposalKindArg::DeferredScope => ProposalKind::DeferredScope,
            ProposalKindArg::FollowupTask => ProposalKind::FollowupTask,
            ProposalKindArg::DesignQuestion => ProposalKind::DesignQuestion,
            ProposalKindArg::AutomationOutcome => ProposalKind::AutomationOutcome,
            ProposalKindArg::PrCreated => ProposalKind::PrCreated,
            ProposalKindArg::ProjectPlan => ProposalKind::ProjectPlan,
            ProposalKindArg::ReviewGuide => ProposalKind::ReviewGuide,
            ProposalKindArg::ReviewReport => ProposalKind::ReviewReport,
            ProposalKindArg::ReviewOutcomes => ProposalKind::ReviewOutcomes,
            ProposalKindArg::ReviewVerdict => ProposalKind::ReviewVerdict,
            ProposalKindArg::FindingDisposition => ProposalKind::FindingDisposition,
            ProposalKindArg::FindingDecision => ProposalKind::FindingDecision,
            ProposalKindArg::MergeIntentReview => ProposalKind::MergeIntentReview,
            ProposalKindArg::RunDone => ProposalKind::RunDone,
            ProposalKindArg::Wait => ProposalKind::Wait,
            ProposalKindArg::Revise => ProposalKind::Revise,
            ProposalKindArg::SupersedeRevision => ProposalKind::SupersedeRevision,
            ProposalKindArg::Precursor => ProposalKind::Precursor,
            ProposalKindArg::Depend => ProposalKind::Depend,
            ProposalKindArg::Undepend => ProposalKind::Undepend,
            ProposalKindArg::Redispatch => ProposalKind::Redispatch,
            ProposalKindArg::ClearSignal => ProposalKind::ClearSignal,
            ProposalKindArg::ArchiveRevision => ProposalKind::ArchiveRevision,
            ProposalKindArg::Unblock => ProposalKind::Unblock,
        }
    }
}

/// CLI-local mirror of [`ProposalState`], for the same reason as
/// [`ProposalKindArg`].
#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq)]
pub(crate) enum ProposalStateArg {
    Proposed,
    Applied,
    Rejected,
    Superseded,
    Expired,
}

impl From<ProposalStateArg> for ProposalState {
    fn from(value: ProposalStateArg) -> Self {
        match value {
            ProposalStateArg::Proposed => ProposalState::Proposed,
            ProposalStateArg::Applied => ProposalState::Applied,
            ProposalStateArg::Rejected => ProposalState::Rejected,
            ProposalStateArg::Superseded => ProposalState::Superseded,
            ProposalStateArg::Expired => ProposalState::Expired,
        }
    }
}

/// CLI-local mirror of `followup_task.proposed_work_kind`'s closed
/// vocabulary (`"task"` / `"chore"` / `"project"`), for the same reason as
/// [`ProposalKindArg`].
#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq)]
pub(crate) enum ProposedWorkKindArg {
    Task,
    Chore,
    Project,
}

impl ProposedWorkKindArg {
    fn as_str(self) -> &'static str {
        match self {
            Self::Task => "task",
            Self::Chore => "chore",
            Self::Project => "project",
        }
    }
}

pub(crate) async fn run_propose_command(args: ProposeArgs, ctx: &RunContext) -> Result<(), CliError> {
    match (args.list, args.command) {
        (true, Some(_)) => Err(CliError::usage(
            "--list cannot be combined with a `boss propose <kind>` subcommand",
        )),
        (true, None) => {
            run_propose_list(
                ctx,
                args.kind.map(ProposalKind::from),
                args.state.map(ProposalState::from),
            )
            .await
        }
        (false, Some(ProposeCommand::FollowupTask(args))) if args.list => {
            run_propose_list(
                ctx,
                Some(ProposalKind::FollowupTask),
                args.state.map(ProposalState::from),
            )
            .await
        }
        (false, Some(ProposeCommand::ProjectPlan(args))) if args.render_markdown.is_some() => {
            render_project_plan(&args)
        }
        (false, Some(command)) => run_propose_submit(ctx, command).await,
        (false, None) => Err(CliError::usage(
            "specify a proposal kind (e.g. `boss propose blocked --reason ...`) or pass --list",
        )),
    }
}

/// Read this worker session's execution id. `boss propose` never accepts
/// it as a flag — see `run_comment_reply`'s doc comment for the same
/// argument: an execution-id flag can be copy-pasted between worker panes
/// and silently misattribute, where the env var is fixed by the session
/// the engine itself spawned.
fn require_run_id() -> Result<String, CliError> {
    std::env::var("BOSS_RUN_ID")
        .ok()
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| {
            CliError::usage("BOSS_RUN_ID is not set — `boss propose` only works inside a Boss worker session.")
        })
}

/// Resolve a `--field` / `--field-file` pair. clap's `conflicts_with`
/// already rules out both being set; this only has to handle "exactly one"
/// vs "neither". `--field-file -` reads stdin.
fn resolve_text_or_file(flag: &str, text: Option<String>, file: Option<PathBuf>) -> Result<String, CliError> {
    match (text, file) {
        (Some(text), None) => Ok(text),
        (None, Some(path)) => read_text_path(flag, &path),
        (None, None) => Err(CliError::usage(format!("--{flag} or --{flag}-file is required"))),
        (Some(_), Some(_)) => unreachable!("clap conflicts_with rules out --{flag} and --{flag}-file together"),
    }
}

/// Read `--flag-file PATH`, or stdin when PATH is `-`.
fn read_text_path(flag: &str, path: &Path) -> Result<String, CliError> {
    if path.as_os_str() == "-" {
        let mut body = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut body)
            .map_err(|err| CliError::usage(format!("failed to read --{flag} from stdin: {err}")))?;
        return Ok(body);
    }
    std::fs::read_to_string(path)
        .map_err(|err| CliError::usage(format!("failed to read --{flag}-file {}: {err}", path.display())))
}

/// Resolve `--explanation` / `--explanation-file` / stdin into the labelled text.
/// clap already forbids passing both flags; `-` on either flag reads stdin
/// and is then validated with the same contract as an inline value. Several
/// `--explanation` arguments are joined with newlines so a one-line command
/// can still carry the labelled sections.
fn resolve_explanation_source(source: &ExplanationSource) -> Result<Option<String>, CliError> {
    let raw = match (source.explanation.as_slice(), source.explanation_file.as_ref()) {
        ([], None) => return Ok(None),
        (lines, None) if lines.len() == 1 && lines[0] == "-" => read_text_path("explanation", Path::new("-"))?,
        (lines, None) => lines.join("\n"),
        ([], Some(path)) => read_text_path("explanation", path)?,
        (_, Some(_)) => unreachable!("clap group multiple = false rules out both explanation flags"),
    };
    explanation::validate(&raw).map(Some).map_err(CliError::usage)
}

/// Read a structured JSON artifact for the review ingress commands. Keeping
/// the artifact in a file matches reviewer output and avoids shell quoting a
/// potentially large nested report or verdict.
fn read_json_object_file(flag: &str, path: PathBuf) -> Result<serde_json::Value, CliError> {
    let contents = std::fs::read_to_string(&path)
        .map_err(|err| CliError::usage(format!("failed to read --{flag}-file {}: {err}", path.display())))?;
    let value: serde_json::Value = serde_json::from_str(&contents)
        .map_err(|err| CliError::usage(format!("--{flag}-file {} is not valid JSON: {err}", path.display())))?;
    if !value.is_object() {
        return Err(CliError::usage(format!(
            "--{flag}-file {} must contain one JSON object",
            path.display()
        )));
    }
    Ok(value)
}

/// Render a project-plan JSON file to Markdown without contacting the engine.
fn render_project_plan(args: &ProjectPlanArgs) -> Result<(), CliError> {
    let value = read_json_object_file("--file", args.file.clone())?;
    let plan: ProjectPlan = serde_json::from_value(value).map_err(|err| {
        CliError::usage(format!(
            "--file {} is not a valid project plan: {err}",
            args.file.display()
        ))
    })?;
    let markdown = plan.render_markdown();
    match args.render_markdown.as_deref() {
        Some(path) if path.as_os_str() != "-" => std::fs::write(path, format!("{markdown}\n"))
            .map_err(|err| CliError::usage(format!("failed to write {}: {err}", path.display()))),
        _ => {
            println!("{markdown}");
            Ok(())
        }
    }
}

/// Build the `(kind, payload, idempotency_key)` triple for a submission,
/// with no side effects besides `--*-file` reads. Payloads are built from
/// the typed `boss_protocol` structs (not hand-assembled `json!` literals)
/// so a field rename in the protocol crate is a compile error here instead
/// of a runtime "unknown field" rejection from the engine's validator.
fn payload_for(command: ProposeCommand) -> Result<(ProposalKind, serde_json::Value, Option<String>), CliError> {
    use boss_protocol::{
        AttentionProposalPayload, AutomationOutcomeProposalPayload, BlockedProposalPayload,
        DesignQuestionProposalPayload, EffortEscalationProposalPayload, EffortLevel, FollowupTaskProposalPayload,
        PrCreatedProposalPayload, ReviewReportProposalPayload, ReviewVerdictProposalPayload, RunDoneProposalPayload,
    };

    Ok(match command {
        ProposeCommand::EffortEscalation(args) => (
            ProposalKind::EffortEscalation,
            serde_json::to_value(EffortEscalationProposalPayload {
                reason: args.reason,
                requested_level: EffortLevel::from(args.level),
            })
            .map_err(CliError::internal)?,
            args.common.idempotency_key,
        ),
        ProposeCommand::Blocked(args) => (
            ProposalKind::Blocked,
            serde_json::to_value(BlockedProposalPayload { reason: args.reason }).map_err(CliError::internal)?,
            args.common.idempotency_key,
        ),
        ProposeCommand::DeferredScope(args) => {
            let idempotency_key = args.common.idempotency_key.clone();
            let payload = deferred_scope_payload_from_args(*args)?;
            (
                ProposalKind::DeferredScope,
                serde_json::to_value(payload).map_err(CliError::internal)?,
                idempotency_key,
            )
        }
        ProposeCommand::Attention(args) => {
            let body_markdown = resolve_text_or_file("body", args.body, args.body_file)?;
            (
                ProposalKind::Attention,
                serde_json::to_value(AttentionProposalPayload {
                    title: args.title,
                    body_markdown,
                    attention_kind: args.attention_kind,
                })
                .map_err(CliError::internal)?,
                args.common.idempotency_key,
            )
        }
        ProposeCommand::FollowupTask(args) => {
            let name = args
                .name
                .ok_or_else(|| CliError::usage("--name is required unless --list is passed"))?;
            let rationale = args
                .rationale
                .ok_or_else(|| CliError::usage("--rationale is required unless --list is passed"))?;
            let proposed_description = resolve_text_or_file("description", args.description, args.description_file)?;
            (
                ProposalKind::FollowupTask,
                serde_json::to_value(FollowupTaskProposalPayload {
                    proposed_name: name,
                    proposed_description,
                    rationale,
                    proposed_effort: args.effort.map(EffortLevel::from),
                    proposed_work_kind: args.work_kind.map(|k| k.as_str().to_owned()),
                })
                .map_err(CliError::internal)?,
                args.common.idempotency_key,
            )
        }
        ProposeCommand::DesignQuestion(args) => (
            ProposalKind::DesignQuestion,
            serde_json::to_value(DesignQuestionProposalPayload {
                question_type: args.question_type.as_str().to_owned(),
                prompt: args.question,
                heading: args.heading,
                recommendation: args.recommendation,
                choices: args.choices,
            })
            .map_err(CliError::internal)?,
            args.common.idempotency_key,
        ),
        ProposeCommand::AutomationOutcome(args) => {
            let payload = match (args.produced_task, args.skip, args.reason) {
                (Some(task_id), false, None) => AutomationOutcomeProposalPayload::ProducedTask { task_id },
                (None, true, Some(reason)) => AutomationOutcomeProposalPayload::Skip { reason },
                (None, true, None) => return Err(CliError::usage("--skip requires --reason")),
                (None, false, _) => {
                    return Err(CliError::usage(
                        "either --produced-task <task-id> or --skip --reason <reason> is required",
                    ));
                }
                (Some(_), true, _) => return Err(CliError::usage("--produced-task and --skip are mutually exclusive")),
                (Some(_), false, Some(_)) => return Err(CliError::usage("--reason is only used with --skip")),
            };
            (
                ProposalKind::AutomationOutcome,
                serde_json::to_value(payload).map_err(CliError::internal)?,
                args.common.idempotency_key,
            )
        }
        ProposeCommand::PrCreated(args) => (
            ProposalKind::PrCreated,
            serde_json::to_value(PrCreatedProposalPayload {
                pr_url: args.url,
                branch: args.branch,
            })
            .map_err(CliError::internal)?,
            args.common.idempotency_key,
        ),
        ProposeCommand::ProjectPlan(args) => (
            ProposalKind::ProjectPlan,
            read_json_object_file("--file", args.file)?,
            args.common.idempotency_key,
        ),
        ProposeCommand::ReviewGuide(args) => (
            ProposalKind::ReviewGuide,
            serde_json::to_value(boss_protocol::ReviewGuideProposalPayload {
                body_markdown: args.body,
            })
            .map_err(CliError::internal)?,
            None,
        ),
        ProposeCommand::ReviewReport(args) => (
            ProposalKind::ReviewReport,
            serde_json::to_value(ReviewReportProposalPayload {
                batch_id: args.batch,
                target_sha: args.target_sha,
                report: read_json_object_file("body", args.body_file)?,
            })
            .map_err(CliError::internal)?,
            args.common.idempotency_key,
        ),
        ProposeCommand::ReviewOutcomes(args) => (
            ProposalKind::ReviewOutcomes,
            read_json_object_file("outcomes", args.body_file)?,
            args.common.idempotency_key,
        ),
        ProposeCommand::ReviewVerdict(args) => (
            ProposalKind::ReviewVerdict,
            serde_json::to_value(ReviewVerdictProposalPayload {
                batch_id: args.batch,
                verdict: read_json_object_file("verdict", args.verdict_file)?,
            })
            .map_err(CliError::internal)?,
            args.common.idempotency_key,
        ),
        ProposeCommand::FindingDisposition(args) => (
            ProposalKind::FindingDisposition,
            serde_json::to_value(boss_protocol::FindingDispositionProposalPayload {
                finding_id: args.finding,
                disposition: boss_protocol::FindingDisposition::from(args.disposition),
                evidence: args.evidence,
            })
            .map_err(CliError::internal)?,
            args.common.idempotency_key,
        ),
        ProposeCommand::FindingDecision(args) => {
            let mut body = read_json_object_file("--file", args.file)?;
            if let Some(object) = body.as_object_mut() {
                match object.get("question_id") {
                    None => {
                        object.insert("question_id".to_owned(), serde_json::Value::String(args.question_id));
                    }
                    Some(existing) if existing.as_str() != Some(args.question_id.as_str()) => {
                        return Err(CliError::usage(
                            "question_id in --file does not match --question-id; omit question_id in --file or pass the same value",
                        ));
                    }
                    Some(_) => {}
                }
            }
            (ProposalKind::FindingDecision, body, args.common.idempotency_key)
        }
        ProposeCommand::MergeIntentReview(args) => (
            ProposalKind::MergeIntentReview,
            read_json_object_file("--file", args.file)?,
            args.common.idempotency_key,
        ),
        ProposeCommand::Done(args) => {
            let criterion = args.criterion.clone();
            let same_as = args.same_as.clone();
            let answer_actions = args
                .on_answer
                .iter()
                .map(|flag| boss_protocol::AnswerAction::parse(flag).map_err(CliError::usage))
                .collect::<Result<Vec<_>, _>>()?;
            let question = operator_question_from_flags(&args)?;
            let mut payload = serde_json::to_value(RunDoneProposalPayload {
                queue_ci_evidence: read_queue_ci_evidence(args.queue_ci_evidence_file)?,
                outcome: RunDoneOutcome::from(args.outcome),
                summary: args.summary,
                question,
                superseded_by: args.superseded_by,
            })
            .map_err(CliError::internal)?;
            if let Some(path) = args.blocked_command_evidence_file {
                let value = read_json_object_file("blocked command evidence", path)?;
                let evidence: boss_protocol::BlockedCommandEvidence =
                    serde_json::from_value(value).map_err(|err| CliError::usage(err.to_string()))?;
                evidence.validate().map_err(CliError::usage)?;
                payload.as_object_mut().expect("run-done object").insert(
                    "blocked_command_evidence".into(),
                    serde_json::to_value(evidence).map_err(CliError::internal)?,
                );
            }
            if let (Some(id), Some(object)) = (same_as, payload.as_object_mut()) {
                object.insert("same_as".to_owned(), serde_json::Value::String(id));
            }
            // The criterion rides beside the typed payload; see
            // `boss_protocol::run_done_question_criterion`.
            if let (Some(criterion), Some(object)) = (criterion, payload.as_object_mut()) {
                object.insert("criterion".to_owned(), serde_json::Value::String(criterion));
            }
            // So do the changes bound to answers; see
            // `boss_protocol::run_done_answer_actions`.
            if !answer_actions.is_empty()
                && let Some(object) = payload.as_object_mut()
            {
                object.insert(
                    boss_protocol::ANSWER_ACTIONS_KEY.to_owned(),
                    serde_json::json!(answer_actions),
                );
            }
            if let (Some(main_commit), Some(check_name), Some(object)) =
                (args.main_red_commit, args.main_red_check, payload.as_object_mut())
            {
                let claim = boss_protocol::MainRedClaim {
                    main_commit,
                    check_name,
                };
                object.insert(
                    boss_protocol::RUN_DONE_MAIN_RED_KEY.to_owned(),
                    serde_json::to_value(claim).map_err(CliError::internal)?,
                );
            }
            (ProposalKind::RunDone, payload, args.common.idempotency_key)
        }
        ProposeCommand::Revise(args) => {
            let brief = resolve_text_or_file("brief", args.brief, args.brief_file)?;
            (
                ProposalKind::Revise,
                serde_json::to_value(boss_protocol::ReviseProposalPayload { brief }).map_err(CliError::internal)?,
                args.common.idempotency_key,
            )
        }
        ProposeCommand::Precursor(args) => {
            let brief = resolve_text_or_file("brief", args.brief, args.brief_file)?;
            (
                ProposalKind::Precursor,
                serde_json::to_value(boss_protocol::PrecursorProposalPayload { name: args.name, brief })
                    .map_err(CliError::internal)?,
                args.common.idempotency_key,
            )
        }
        ProposeCommand::Depend(args) => (
            ProposalKind::Depend,
            serde_json::to_value(boss_protocol::DependProposalPayload { on: args.on }).map_err(CliError::internal)?,
            args.common.idempotency_key,
        ),
        ProposeCommand::Undepend(args) => (
            ProposalKind::Undepend,
            serde_json::to_value(boss_protocol::UndependProposalPayload { on: args.on }).map_err(CliError::internal)?,
            args.common.idempotency_key,
        ),
        ProposeCommand::Redispatch(args) => {
            let brief_addendum = match (args.brief_addendum, args.brief_addendum_file) {
                (None, None) => None,
                (text, file) => Some(resolve_text_or_file("brief-addendum", text, file)?),
            };
            (
                ProposalKind::Redispatch,
                serde_json::to_value(boss_protocol::RedispatchProposalPayload { brief_addendum })
                    .map_err(CliError::internal)?,
                args.common.idempotency_key,
            )
        }
        ProposeCommand::ClearSignal(args) => (
            ProposalKind::ClearSignal,
            serde_json::to_value(boss_protocol::ClearSignalProposalPayload { reason: args.reason })
                .map_err(CliError::internal)?,
            args.common.idempotency_key,
        ),
        ProposeCommand::SupersedeRevision(args) => (
            ProposalKind::SupersedeRevision,
            serde_json::to_value(boss_protocol::SupersedeRevisionProposalPayload {
                revision: args.revision,
                reason: args.reason,
            })
            .map_err(CliError::internal)?,
            args.common.idempotency_key,
        ),
        ProposeCommand::ArchiveRevision(args) => (
            ProposalKind::ArchiveRevision,
            serde_json::to_value(boss_protocol::ArchiveRevisionProposalPayload {
                revision: args.revision,
                reason: args.reason,
            })
            .map_err(CliError::internal)?,
            args.common.idempotency_key,
        ),
        ProposeCommand::Unblock(args) => (
            ProposalKind::Unblock,
            serde_json::to_value(boss_protocol::UnblockProposalPayload {}).map_err(CliError::internal)?,
            args.common.idempotency_key,
        ),
        ProposeCommand::Wait(args) => {
            let duration_secs = parse_wait_duration_secs(&args.duration).map_err(CliError::usage)?;
            (
                ProposalKind::Wait,
                serde_json::to_value(boss_protocol::WaitProposalPayload {
                    duration_secs,
                    reason: args.reason,
                    waiting_on: args.waiting_on,
                })
                .map_err(CliError::internal)?,
                args.common.idempotency_key,
            )
        }
    })
}

/// The outcome a `later` declaration proposes, if it states one.
fn proposed_outcome_from_args(args: &DeferredScopeArgs) -> Result<Option<boss_protocol::ProposedOutcome>, CliError> {
    use boss_protocol::{FollowupPart, ProposedOutcome};

    let has_file_flags = args.follow_up_title.is_some()
        || args.follow_up_description.is_some()
        || args.follow_up_description_file.is_some()
        || args.fits_one_pr.is_some();
    let outcome = match args.outcome.as_deref() {
        Some("file") => {
            if args.drop_reason.is_some() {
                return Err(CliError::usage("--drop-reason only applies to --outcome drop"));
            }
            let brief = match (&args.follow_up_description, &args.follow_up_description_file) {
                (Some(brief), _) => Some(brief.clone()),
                (None, Some(path)) => Some(read_text_path("follow-up-description-file", path)?),
                (None, None) => None,
            };
            let (Some(title), Some(brief)) = (args.follow_up_title.clone(), brief) else {
                return Err(CliError::usage(
                    "--outcome file requires --follow-up-title and --follow-up-description (or --follow-up-description-file)",
                ));
            };
            ProposedOutcome::File {
                parts: vec![FollowupPart {
                    title,
                    brief,
                    fits_one_pr: args.fits_one_pr.as_deref() != Some("no"),
                }],
            }
        }
        Some(_) => {
            if has_file_flags {
                return Err(CliError::usage("follow-up flags only apply to --outcome file"));
            }
            let reason = args
                .drop_reason
                .clone()
                .ok_or_else(|| CliError::usage("--outcome drop requires --drop-reason"))?;
            ProposedOutcome::Drop { reason }
        }
        None => {
            if has_file_flags || args.drop_reason.is_some() {
                return Err(CliError::usage(
                    "follow-up and drop flags require --outcome file or drop",
                ));
            }
            return Ok(None);
        }
    };
    outcome.validate().map_err(CliError::usage)?;
    Ok(Some(outcome))
}

fn deferred_scope_payload_from_args(
    args: DeferredScopeArgs,
) -> Result<boss_protocol::DeferredScopeProposalPayload, CliError> {
    use boss_protocol::{
        DeferredScopeBlockerKind, DeferredScopeCategory, DeferredScopeProposalPayload, OperatorAnswerType,
        OperatorQuestion,
    };

    let proposed_outcome = proposed_outcome_from_args(&args)?;
    let human_setup = args
        .human_setup_file
        .map(|path| {
            let value = read_json_object_file("human setup", path)?;
            let setup: boss_protocol::RequiredHumanSetup = serde_json::from_value(value)
                .map_err(|error| CliError::usage(format!("invalid human setup: {error}")))?;
            setup.validate().map_err(CliError::usage)?;
            Ok::<_, CliError>(setup)
        })
        .transpose()?;
    let category = DeferredScopeCategory::from(args.category);
    if human_setup.is_some()
        && (category != DeferredScopeCategory::Blocked
            || matches!(args.blocker_kind, Some(DeferredScopeBlockerKindArg::OwnerDecision)))
    {
        return Err(CliError::usage(
            "--human-setup-file requires a blocked capability gap, not an owner decision",
        ));
    }
    let raw_explanation = match (
        args.explanation_source.explanation.as_slice(),
        args.explanation_source.explanation_file.as_ref(),
    ) {
        ([], None) => None,
        (lines, None) if lines.len() == 1 && lines[0] == "-" => Some(read_text_path("explanation", Path::new("-"))?),
        (lines, None) => Some(lines.join("\n")),
        ([], Some(path)) => Some(read_text_path("explanation", path)?),
        (_, Some(_)) => unreachable!("clap group multiple = false rules out both explanation flags"),
    };
    let has_question_flags = args.question.is_some()
        || args.answer_type.is_some()
        || !args.choices.is_empty()
        || !args.dispositions.is_empty()
        || raw_explanation.is_some();

    if category == DeferredScopeCategory::Blocked && proposed_outcome.is_some() {
        return Err(CliError::usage(
            "--outcome and follow-up flags only apply when --category is later",
        ));
    }

    match category {
        DeferredScopeCategory::Later => {
            if args.blocker_kind.is_some() || args.unblock.is_some() || has_question_flags {
                return Err(CliError::usage(
                    "--blocker-kind, --unblock, and decision-question flags only apply when --category is blocked",
                ));
            }
            Ok(DeferredScopeProposalPayload {
                human_setup,
                category: Some(category),
                blocker_kind: None,
                finding: args.finding,
                proposed_outcome,
                question: None,
                reason: args.reason,
                summary: args.summary,
                unblock_condition: None,
            })
        }
        DeferredScopeCategory::Blocked => {
            let blocker_kind = args.blocker_kind.map(DeferredScopeBlockerKind::from).ok_or_else(|| {
                CliError::usage(
                    "--category blocked requires --blocker-kind <access|credentials|hardware-environment|owner-decision|other>",
                )
            })?;
            let unblock = args
                .unblock
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| CliError::usage("--category blocked requires --unblock \"<what would unblock it>\""))?;

            let question = if blocker_kind == DeferredScopeBlockerKind::OwnerDecision {
                let text = args
                    .question
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        CliError::usage(
                            "--blocker-kind owner-decision requires --question and --explanation (or --explanation-file)",
                        )
                    })?;
                let explanation = raw_explanation.ok_or_else(|| {
                    CliError::usage("--blocker-kind owner-decision requires --explanation or --explanation-file")
                })?;
                let effective_kind = match (args.answer_type.as_deref(), args.choices.is_empty()) {
                    (Some(kind), _) => kind,
                    (None, true) => "yes-no",
                    (None, false) => "multiple-choice",
                };
                let answer_type = match effective_kind {
                    "yes-no" => {
                        if !args.choices.is_empty() || !args.dispositions.is_empty() {
                            return Err(CliError::usage(
                                "--choices and --dispositions only apply to --answer-type multiple-choice",
                            ));
                        }
                        OperatorAnswerType::YesNo
                    }
                    "multiple-choice" => {
                        let dispositions = if args.dispositions.is_empty() {
                            vec!["resume".to_owned(); args.choices.len()]
                        } else {
                            args.dispositions.clone()
                        };
                        let options = worker_choice_options(&args.choices, &dispositions, &[], &[])?;
                        OperatorAnswerType::multiple_choice(options)
                    }
                    other => return Err(CliError::usage(format!("unsupported --answer-type `{other}`"))),
                };
                let built = OperatorQuestion {
                    text,
                    answer_type,
                    explanation,
                };
                boss_protocol::validate_gatekeeper_card(&built).map_err(CliError::usage)?;
                built.validate_no_cli_instructions().map_err(CliError::usage)?;
                Some(built)
            } else {
                if has_question_flags {
                    return Err(CliError::usage(
                        "decision-question flags (--question, --answer-type, --choices, --explanation) only apply when --blocker-kind is owner-decision",
                    ));
                }
                None
            };

            Ok(DeferredScopeProposalPayload {
                human_setup,
                category: Some(category),
                blocker_kind: Some(blocker_kind),
                finding: args.finding,
                proposed_outcome: None,
                question,
                reason: args.reason,
                summary: args.summary,
                unblock_condition: Some(unblock),
            })
        }
    }
}

pub(crate) fn read_queue_ci_evidence(
    path: Option<PathBuf>,
) -> Result<Option<boss_protocol::QueueCiEvidence>, CliError> {
    path.map(|path| {
        let value = read_json_object_file("queue CI evidence", path)?;
        serde_json::from_value(value).map_err(|err| CliError::usage(format!("invalid queue CI evidence: {err}")))
    })
    .transpose()
}

/// Validate parallel choice flags and build the worker-supplied answer options.
fn worker_choice_options(
    choices: &[String],
    dispositions: &[String],
    choice_addendums: &[String],
    choice_targets: &[String],
) -> Result<Vec<boss_protocol::OperatorChoiceOption>, CliError> {
    if dispositions.len() != choices.len() {
        return Err(CliError::usage(format!(
            "--dispositions count ({}) must match --choices count ({})",
            dispositions.len(),
            choices.len()
        )));
    }
    if !choice_addendums.is_empty() && choice_addendums.len() != choices.len() {
        return Err(CliError::usage(format!(
            "--choice-addendums count ({}) must match --choices count ({})",
            choice_addendums.len(),
            choices.len()
        )));
    }
    if !choice_targets.is_empty() && choice_targets.len() != choices.len() {
        return Err(CliError::usage(format!(
            "--choice-targets count ({}) must match --choices count ({})",
            choice_targets.len(),
            choices.len()
        )));
    }
    let mut options = Vec::with_capacity(choices.len());
    for (idx, (raw_label, raw_disposition)) in choices.iter().zip(dispositions).enumerate() {
        let disposition = raw_disposition
            .trim()
            .parse::<boss_protocol::ChoiceDisposition>()
            .map_err(|message| CliError::usage(format!("--dispositions: {message}")))?;
        let addendum = choice_addendums
            .get(idx)
            .map(|raw| raw.trim())
            .filter(|trimmed| !trimmed.is_empty())
            .map(str::to_owned);
        let target = choice_targets
            .get(idx)
            .map(|raw| raw.trim())
            .filter(|trimmed| !trimmed.is_empty())
            .map(str::to_owned);
        options.push(boss_protocol::OperatorChoiceOption {
            disposition,
            label: raw_label.trim().to_owned(),
            addendum,
            target,
        });
    }
    boss_protocol::OperatorAnswerType::validate_worker_options(&options)
        .map_err(|message| CliError::usage(format!("--choices: {message}")))?;
    Ok(options)
}

/// Assemble the blocked declaration's question from its flags. clap has
/// already enforced which flags must travel together; what it cannot express
/// is that the two question shapes exclude each other's flags.
fn operator_question_from_flags(args: &RunDoneArgs) -> Result<Option<boss_protocol::OperatorQuestion>, CliError> {
    let question = args.question.clone();
    let answer_type = args.answer_type.as_deref();
    let choices = args.choices.clone();
    let dispositions = args.dispositions.clone();
    let choice_addendums = args.choice_addendums.clone();
    let choice_targets = args.choice_targets.clone();
    let explanation = resolve_explanation_source(&args.explanation_source)?;
    let prerequisite_name = args.prerequisite_name.clone();
    let prerequisite_brief = args.prerequisite_brief.clone();
    let prerequisite_id = args.prerequisite_id.clone();
    let prerequisite_pr = args.prerequisite_pr.clone();
    let file_count_bypass = match (args.file_count, args.file_count_limit) {
        (Some(files), Some(limit)) => {
            let mut spec = boss_protocol::FileCountBypassSpec::new(files, limit);
            if let Some(reason) = args.split_clunky_reason.clone() {
                spec = spec.with_clunky_reason(reason);
            }
            Some(spec)
        }
        _ => None,
    };
    if args.split_clunky_reason.is_some() && file_count_bypass.is_none() {
        return Err(CliError::usage(
            "--split-clunky-reason only applies with --file-count and --file-count-limit",
        ));
    }
    // Near-limit + clunky is Split / Bypass limit. Auto-split has no option
    // sections. No-coherent-split is Yes/No plus Why no split. Ordinary
    // create-prerequisite-task stays Yes/No.
    let explanation = match answer_type {
        None => explanation.unwrap_or_default(),
        Some(kind) => {
            let no_split = kind == "create-prerequisite-task"
                && file_count_bypass.is_some()
                && prerequisite_name.as_deref().is_none_or(str::is_empty)
                && prerequisite_brief.as_deref().is_none_or(str::is_empty);
            let shape = match kind {
                "multiple-choice" => explanation::Shape::MultipleChoice,
                "create-prerequisite-task" if file_count_bypass.as_ref().is_some_and(|spec| spec.asks_bypass()) => {
                    explanation::Shape::SplitOrBypass
                }
                "create-prerequisite-task" if no_split => explanation::Shape::NoCoherentSplit,
                "create-prerequisite-task" if file_count_bypass.is_some() => explanation::Shape::MultipleChoice,
                "yes-no-wait" => explanation::Shape::YesNoWait,
                _ => explanation::Shape::YesNo,
            };
            explanation::validate_for(&explanation.unwrap_or_default(), shape).map_err(CliError::usage)?
        }
    };
    if answer_type != Some("multiple-choice")
        && (!choices.is_empty()
            || !dispositions.is_empty()
            || !choice_addendums.is_empty()
            || !choice_targets.is_empty())
    {
        return Err(CliError::usage(
            "--choices, --dispositions, --choice-addendums, and --choice-targets only apply to --answer-type multiple-choice",
        ));
    }
    if answer_type != Some("create-prerequisite-task") && file_count_bypass.is_some() {
        return Err(CliError::usage(
            "--file-count and --file-count-limit only apply to --answer-type create-prerequisite-task",
        ));
    }
    if prerequisite_pr.as_deref().is_some_and(|value| value.trim().is_empty()) {
        return Err(CliError::usage("--prerequisite-pr must name a pull request"));
    }
    let existing_id = nonempty_flag(prerequisite_id);
    let existing_pr = nonempty_flag(prerequisite_pr);
    let built = match answer_type {
        None => Ok(None),
        Some("yes-no" | "multiple-choice")
            if prerequisite_name.is_some()
                || prerequisite_brief.is_some()
                || existing_id.is_some()
                || existing_pr.is_some() =>
        {
            Err(CliError::usage(
                "--prerequisite-name, --prerequisite-brief, --prerequisite-id, and --prerequisite-pr only apply to create-prerequisite-task or link-prerequisite-task",
            ))
        }
        Some("multiple-choice") => {
            let options = worker_choice_options(&choices, &dispositions, &choice_addendums, &choice_targets)?;
            Ok(question.map(|text| boss_protocol::OperatorQuestion {
                text,
                answer_type: boss_protocol::OperatorAnswerType::multiple_choice(options),
                explanation,
            }))
        }
        Some("yes-no-wait") => {
            if existing_id.is_some() || existing_pr.is_some() {
                return Err(CliError::usage(
                    "yes-no-wait creates a human prerequisite; existing prerequisite references do not apply",
                ));
            }
            let name = nonempty_flag(prerequisite_name)
                .ok_or_else(|| CliError::usage("yes-no-wait requires --prerequisite-name"))?;
            let brief = nonempty_flag(prerequisite_brief)
                .ok_or_else(|| CliError::usage("yes-no-wait requires --prerequisite-brief"))?;
            let text = question.ok_or_else(|| CliError::usage("yes-no-wait requires --question"))?;
            Ok(Some(boss_protocol::OperatorQuestion {
                text,
                explanation,
                answer_type: boss_protocol::OperatorAnswerType::YesNoWait { name, brief },
            }))
        }
        Some("yes-no") => Ok(question.map(|text| boss_protocol::OperatorQuestion {
            text,
            answer_type: boss_protocol::OperatorAnswerType::YesNo,
            explanation,
        })),
        Some("create-prerequisite-task") => {
            if question.is_some() {
                return Err(CliError::usage(
                    "--question does not apply to --answer-type create-prerequisite-task; \
                     the engine words the question from --prerequisite-name",
                ));
            }
            if let Some(spec) = &file_count_bypass {
                spec.validate().map_err(CliError::usage)?;
            }
            let name = prerequisite_name.unwrap_or_default();
            let brief = prerequisite_brief.unwrap_or_default();
            if file_count_bypass.is_none() {
                if name.trim().is_empty() || brief.trim().is_empty() {
                    return Err(CliError::usage(
                        "--answer-type create-prerequisite-task requires --prerequisite-name and --prerequisite-brief",
                    ));
                }
            } else if name.trim().is_empty() != brief.trim().is_empty() {
                return Err(CliError::usage(
                    "an over-limit split needs both --prerequisite-name and --prerequisite-brief, or neither when no coherent split exists",
                ));
            }
            let text = match &file_count_bypass {
                Some(spec) if name.trim().is_empty() => {
                    boss_protocol::OperatorAnswerType::no_coherent_split_question_text(spec)
                }
                Some(spec) => boss_protocol::OperatorAnswerType::file_count_split_question_text(name.trim(), spec),
                None => boss_protocol::OperatorAnswerType::prerequisite_question_text(name.trim()),
            };
            let option_labels = file_count_bypass
                .as_ref()
                .is_some_and(boss_protocol::FileCountBypassSpec::asks_bypass)
                .then(boss_protocol::AnswerOptionLabels::split_or_bypass);
            Ok(Some(boss_protocol::OperatorQuestion {
                text,
                answer_type: boss_protocol::OperatorAnswerType::CreatePrerequisiteTask {
                    name,
                    brief,
                    file_count_bypass,
                    option_labels,
                    existing_id,
                    existing_pr,
                },
                explanation,
            }))
        }
        Some("link-prerequisite-task") => {
            if question.is_some() {
                return Err(CliError::usage(
                    "--question does not apply to --answer-type link-prerequisite-task; \
                     the engine words the question from the existing task it resolves",
                ));
            }
            if prerequisite_name.is_some() || prerequisite_brief.is_some() {
                return Err(CliError::usage(
                    "--prerequisite-name and --prerequisite-brief only apply to --answer-type create-prerequisite-task",
                ));
            }
            if existing_id.is_none() && existing_pr.is_none() {
                return Err(CliError::usage(
                    "--answer-type link-prerequisite-task requires --prerequisite-id and/or --prerequisite-pr",
                ));
            }
            Ok(Some(boss_protocol::OperatorQuestion {
                text: boss_protocol::OperatorAnswerType::link_prerequisite_unresolved_question_text(),
                answer_type: boss_protocol::OperatorAnswerType::LinkPrerequisiteTask {
                    existing_id,
                    existing_pr,
                    work_item_id: String::new(),
                    name: String::new(),
                    pr_url: None,
                },
                explanation,
            }))
        }
        Some(other) => Err(CliError::usage(format!("unsupported --answer-type `{other}`"))),
    };
    if let Ok(Some(question)) = &built {
        question.validate_no_cli_instructions().map_err(CliError::usage)?;
    }
    built
}

fn nonempty_flag(value: Option<String>) -> Option<String> {
    value.and_then(|value| {
        let trimmed = value.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    })
}

/// Parse `--duration` into seconds. Accepts a bare integer or a compact
/// duration (`30s`, `5m`, `2h`, `1h30m`); the engine enforces the upper bound.
pub(crate) fn parse_wait_duration_secs(raw: &str) -> Result<u64, String> {
    let trimmed = raw.trim();
    let secs = if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        trimmed
            .parse()
            .map_err(|_| format!("duration `{raw}` is not a valid integer number of seconds"))?
    } else {
        boss_engine_utils::duration::parse_compact_duration_secs(raw)?
    };
    if secs == 0 {
        return Err("duration must be at least 1 second".to_owned());
    }
    Ok(secs)
}

fn hub_rejection_error(value: &serde_json::Value) -> CliError {
    let decision = &value["receipt"]["decision"];
    let mut message = format!("Hub rejected proposal: {}", decision["reason"]);
    if let Some(errors) = decision["result"]["field_errors"].as_array() {
        for error in errors {
            message.push_str(&format!(
                "\n{}: {}",
                error["field"].as_str().unwrap_or("payload"),
                error["message"].as_str().unwrap_or("invalid value")
            ));
        }
    }
    CliError::application(message)
}

pub(crate) fn print_gateway_result(ctx: &RunContext, status: &str, value: &serde_json::Value) -> Result<(), CliError> {
    if status == "hub_decision" && value["receipt"]["decision"]["code"].as_i64() != Some(1) {
        return Err(hub_rejection_error(value));
    }
    print_entity(ctx, &serde_json::json!({"status": status, "value": value}), || {
        println!("Spoke worker API: {status}");
        if status == "hub_decision"
            && let Some(reason) = value["receipt"]["decision"]["reason"].as_str()
            && !reason.is_empty()
        {
            println!("{reason}");
        }
        if status == "queued" {
            // Only a proposal receipt lets the worker park. An attachment or a
            // guide outcome is queued evidence for the hub, not a finish line.
            if value.get("artifact").is_some() {
                println!("Registered for streaming to the hub; keep working.");
            } else if value["receipt"]["kind"] == "guide_outcome" {
                println!("Guide outcome durably queued for the hub; keep working.");
            } else if value["receipt"]["kind"] == "run_done" {
                println!(
                    "Durably queued for hub validation. Repeat the same command to retrieve the hub decision before finishing this turn; an allowance acknowledgement requires you to keep working."
                );
            } else if value["receipt"]["kind"] == "project_plan" {
                println!(
                    "Plan queued; hub decision is pending. Fetch it with boss propose list before treating the plan as accepted."
                );
            } else if value["receipt"]["kind"] != "wait" {
                println!("Durably queued for hub validation; keep working.");
            } else {
                println!(
                    "Durably queued for hub validation. You may finish this turn and park; the run and workspace remain assigned."
                );
            }
        }
        println!("{}", serde_json::to_string_pretty(value).unwrap_or_default());
    })
}

async fn run_propose_submit(ctx: &RunContext, command: ProposeCommand) -> Result<(), CliError> {
    let run_id = require_run_id()?;
    let (kind, payload, idempotency_key) = payload_for(command)?;

    let mut client = connect_for_work(ctx).await?;
    let response = client
        .send_request(&FrontendRequest::SubmitProposal {
            run_id,
            kind,
            payload,
            idempotency_key,
        })
        .await
        .map_err(|err| {
            CliError::engine_unavailable(format!("boss propose lost the engine connection mid-request: {err}"))
        })?;

    let limit_reached = refused_at_limit(&response);
    let result = match response {
        FrontendEvent::WorkerGatewayResult { status, value } => {
            crate::propose::print_gateway_result(ctx, &status, &value)
        }
        FrontendEvent::ProposalSubmitted { proposal, .. }
            if matches!(
                kind,
                ProposalKind::ReviewGuide | ProposalKind::RunDone | ProposalKind::ProjectPlan
            ) && (proposal.state == ProposalState::Rejected
                || (kind == ProposalKind::ProjectPlan && proposal.state == ProposalState::Superseded)) =>
        {
            Err(CliError::application(
                proposal
                    .decision_reason
                    .unwrap_or_else(|| format!("{kind} submission was rejected")),
            ))
        }
        FrontendEvent::ProposalSubmitted {
            proposal,
            already_submitted,
        } => print_entity(
            ctx,
            &serde_json::json!({ "proposal": proposal, "already_submitted": already_submitted }),
            || {
                if !ctx.quiet {
                    if already_submitted {
                        println!(
                            "{} already submitted ({}) — replayed, not duplicated.",
                            proposal.id, proposal.state
                        );
                    } else {
                        println!("{} submitted ({}).", proposal.id, proposal.state);
                    }
                    if let Some(reason) = proposal.decision_reason.as_deref() {
                        println!("{reason}");
                    }
                }
            },
        ),
        FrontendEvent::ProposalRejected { error } => Err(render_proposal_rejection(Some(kind), error)),
        FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
            Err(CliError::application(message))
        }
        other => Err(unexpected_event("propose", &other)),
    };
    if limit_reached {
        // Every other way to finish shares the limit, so there is no next
        // command to name. The refusal already says what happens now.
        return result;
    }
    result.map_err(|error| proposal_next_action(kind, error))
}

/// Whether a submission was refused because the run used up its allowance,
/// locally or by the hub of a remote run.
fn refused_at_limit(response: &FrontendEvent) -> bool {
    match response {
        FrontendEvent::ProposalRejected { error } => error.code == ProposalErrorCode::RateLimited,
        FrontendEvent::WorkerGatewayResult { value, .. } => {
            serde_json::from_value(value["receipt"]["decision"]["result"]["code"].clone())
                .is_ok_and(|code: ProposalErrorCode| code == ProposalErrorCode::RateLimited)
        }
        _ => false,
    }
}

/// Preserve the original failure and exit status while making a refused finish actionable.
fn proposal_next_action(kind: ProposalKind, mut error: CliError) -> CliError {
    if kind == ProposalKind::RunDone
        && let CliError::Usage(message) | CliError::Application(message) = &mut error
    {
        message.push_str(
            "\nNext action: correct the reported arguments or verification evidence and retry. \
                 If you cannot proceed, finish with `\"$BOSS_BIN\" propose done --outcome blocked \
                 --summary \"<refused command, exit code, error output, and blocker>\"`; include the \
                 question flags when a human decision is needed. For a merge-queue job that no accepted \
                 evidence command covers, start the summary with `evidence-unavailable:` and omit \
                 --queue-ci-evidence-file. A blocked declaration needs no verification evidence. Only if \
                 that blocked declaration cannot be accepted, run \
                 `\"$BOSS_BIN\" propose blocked --reason \"<the same detail>\"`, which records \
                 attention and does not end the run by itself; stopping with it unresolved records the run as blocked. Never substitute a printed marker for a proposal.",
        );
    }
    error
}

async fn run_propose_list(
    ctx: &RunContext,
    kind: Option<ProposalKind>,
    state: Option<ProposalState>,
) -> Result<(), CliError> {
    let run_id = require_run_id()?;
    let mut client = connect_for_work(ctx).await?;
    match client.call(rpc::ListProposals { run_id, kind, state }).await {
        Ok(rpc::replies::ProposalsList {
            work_item_id,
            proposals,
        }) => print_entity(
            ctx,
            &serde_json::json!({ "work_item_id": work_item_id, "proposals": proposals }),
            || {
                if !ctx.quiet {
                    if proposals.is_empty() {
                        println!("No proposals filed against {work_item_id}.");
                    } else {
                        print_proposals_table(&proposals);
                        for proposal in &proposals {
                            if proposal.kind != ProposalKind::ProjectPlan || proposal.state != ProposalState::Applied {
                                continue;
                            }
                            if let Ok(payload) =
                                serde_json::from_str::<ProjectPlanProposalPayload>(&proposal.payload_json)
                            {
                                println!(
                                    "\n{} — PR head: {}",
                                    proposal.id,
                                    payload.pr_head_sha.as_deref().unwrap_or("(not yet bound)")
                                );
                                println!("{}", payload.plan.render_markdown());
                            }
                        }
                    }
                }
            },
        ),
        Err(boss_client::RpcCallError::Transport(err)) => Err(CliError::engine_unavailable(format!(
            "boss propose lost the engine connection mid-request: {err}"
        ))),
        Err(boss_client::RpcCallError::Reply(event)) => match *event {
            FrontendEvent::WorkerGatewayResult { status, value } => {
                crate::propose::print_gateway_result(ctx, &status, &value)
            }
            FrontendEvent::ProposalRejected { error } => Err(render_proposal_rejection(None, error)),
            other => Err(CliError::rpc(
                "propose --list",
                boss_client::RpcCallError::Reply(Box::new(other)),
            )),
        },
    }
}

/// `pub(crate)`: reused by `context::run_context_command` to render the
/// proposals section of `boss context`'s human output.
pub(crate) fn print_proposals_table(proposals: &[WorkerProposal]) {
    let mut table = new_dynamic_table(["ID", "KIND", "STATE", "DECIDED BY", "REASON", "CREATED"]);
    for proposal in proposals {
        table.add_row([
            proposal.id.as_str(),
            proposal.kind.as_str(),
            proposal.state.as_str(),
            proposal.decided_by.map(|d| d.as_str()).unwrap_or(""),
            proposal.decision_reason.as_deref().unwrap_or(""),
            proposal.created_at.as_str(),
        ]);
    }
    print_table(table);
}

/// Map a payload field name (as the engine's validator names it) back to
/// the CLI flag that fills it, so a field-level error points the worker at
/// something they can actually type. Falls back to the raw field name for
/// kinds/fields with no direct flag (e.g. `payload` itself, for a
/// non-object submission — unreachable from this CLI, but the engine's
/// vocabulary is shared with any other caller of `SubmitProposal`).
fn flag_hint_for_field(kind: ProposalKind, field: &str) -> Option<&'static str> {
    match (kind, field) {
        (ProposalKind::Attention, "title") => Some("--title"),
        (ProposalKind::Attention, "body_markdown") => Some("--body / --body-file"),
        (ProposalKind::Attention, "attention_kind") => Some("--attention-kind"),
        (ProposalKind::EffortEscalation, "requested_level") => Some("--level"),
        (ProposalKind::EffortEscalation, "reason") => Some("--reason"),
        (ProposalKind::Blocked, "reason") => Some("--reason"),
        (ProposalKind::DeferredScope, "category") => Some("--category"),
        (ProposalKind::DeferredScope, "blocker_kind") => Some("--blocker-kind"),
        (ProposalKind::DeferredScope, "unblock_condition") => Some("--unblock"),
        (ProposalKind::DeferredScope, "finding") => Some("--finding"),
        (ProposalKind::DeferredScope, "summary") => Some("--summary"),
        (ProposalKind::DeferredScope, "reason") => Some("--reason"),
        (ProposalKind::DeferredScope, "question" | "question.text") => Some("--question"),
        (ProposalKind::DeferredScope, "question.answer_type.kind") => Some("--answer-type"),
        (ProposalKind::DeferredScope, "question.answer_type.choices" | "question.answer_type.options") => {
            Some("--choices")
        }
        (ProposalKind::DeferredScope, "question.explanation") => Some("--explanation / --explanation-file"),
        (ProposalKind::FollowupTask, "proposed_name") => Some("--name"),
        (ProposalKind::FollowupTask, "proposed_description") => Some("--description / --description-file"),
        (ProposalKind::FollowupTask, "rationale") => Some("--rationale"),
        (ProposalKind::FollowupTask, "proposed_effort") => Some("--effort"),
        (ProposalKind::FollowupTask, "proposed_work_kind") => Some("--work-kind"),
        (ProposalKind::DesignQuestion, "question_type") => Some("--type"),
        (ProposalKind::DesignQuestion, "prompt") => Some("--question"),
        (ProposalKind::DesignQuestion, "heading") => Some("--heading"),
        (ProposalKind::DesignQuestion, "recommendation") => Some("--recommendation"),
        (ProposalKind::DesignQuestion, "choices") => Some("--choices"),
        (ProposalKind::AutomationOutcome, "outcome") => Some("--produced-task / --skip"),
        (ProposalKind::AutomationOutcome, "task_id") => Some("--produced-task"),
        (ProposalKind::AutomationOutcome, "reason") => Some("--reason"),
        (ProposalKind::PrCreated, "pr_url") => Some("--url"),
        (ProposalKind::PrCreated, "branch") => Some("--branch"),
        (ProposalKind::ReviewGuide, "body_markdown") => Some("--body"),
        (ProposalKind::ReviewReport, "batch_id") => Some("--batch-id"),
        (ProposalKind::ReviewReport, "target_sha") => Some("--target-sha"),
        (ProposalKind::ReviewReport, "report") => Some("--body-file"),
        (ProposalKind::ReviewVerdict, "batch_id") => Some("--batch-id"),
        (ProposalKind::ReviewVerdict, "verdict") => Some("--verdict-file"),
        (ProposalKind::FindingDecision, "question_id") => Some("--question-id"),
        (ProposalKind::FindingDecision, _) => Some("--file"),
        (ProposalKind::MergeIntentReview, _) => Some("--file"),
        (ProposalKind::ReviewOutcomes, "outcomes") => Some("--body-file"),
        (ProposalKind::RunDone, "outcome") => Some("--outcome"),
        (ProposalKind::RunDone, "summary") => Some("--summary"),
        (ProposalKind::RunDone, "question" | "question.text") => Some("--question"),
        (ProposalKind::RunDone, "question.answer_type.kind") => Some("--answer-type"),
        (ProposalKind::RunDone, "question.answer_type.choices") => Some("--choices"),
        (ProposalKind::RunDone, "question.explanation") => Some("--explanation / --explanation-file"),
        (ProposalKind::RunDone, "question.answer_type.name") => Some("--prerequisite-name"),
        (ProposalKind::RunDone, "question.answer_type.brief") => Some("--prerequisite-brief"),
        (ProposalKind::RunDone, "question.answer_type.file_count_bypass") => Some("--file-count / --file-count-limit"),
        (ProposalKind::RunDone, "question.answer_type.existing_id" | "question.answer_type.work_item_id") => {
            Some("--prerequisite-id")
        }
        (ProposalKind::RunDone, "question.answer_type.existing_pr") => Some("--prerequisite-pr"),
        (ProposalKind::Wait, "reason") => Some("--reason"),
        (ProposalKind::Wait, "duration_secs") => Some("--duration"),
        (ProposalKind::Wait, "waiting_on") => Some("--waiting-on"),
        (ProposalKind::RunDone, "criterion") => Some("--criterion"),
        (ProposalKind::RunDone, "answer_actions") => Some("--on-answer"),
        (ProposalKind::RunDone, "main_red" | "main_red.main_commit") => Some("--main-red-commit"),
        (ProposalKind::RunDone, "main_red.check_name") => Some("--main-red-check"),
        (ProposalKind::Revise, "brief") => Some("--brief / --brief-file"),
        (ProposalKind::Precursor, "name") => Some("--name"),
        (ProposalKind::Precursor, "brief") => Some("--brief / --brief-file"),
        (ProposalKind::Depend | ProposalKind::Undepend, "on") => Some("--on"),
        (ProposalKind::Redispatch, "brief_addendum") => Some("--brief-addendum / --brief-addendum-file"),
        (ProposalKind::ClearSignal, "reason") => Some("--reason"),
        (ProposalKind::ArchiveRevision, "revision") => Some("<REVISION>"),
        (ProposalKind::ArchiveRevision, "reason") => Some("--reason"),
        (ProposalKind::ProjectPlan, _) => Some("--file"),

        _ => None,
    }
}

/// Render a [`ProposalSubmissionError`] as CLI output: every field-level
/// complaint gets its own line (pointing at the flag that fills it, when
/// known) before the summary message becomes the exit error. `kind` is
/// `None` for `--list` rejections, which never carry field errors.
///
/// `pub(crate)`: `boss context` reuses `ProposalRejected` for its own
/// attribution failures (see `engine/app/src/app/context.rs`'s doc
/// comment), so `context::run_context_command` renders them the same way
/// with `kind = None`.
pub(crate) fn render_proposal_rejection(kind: Option<ProposalKind>, error: ProposalSubmissionError) -> CliError {
    for field_error in &error.field_errors {
        match kind.and_then(|kind| flag_hint_for_field(kind, &field_error.field)) {
            Some(flag) => eprintln!("  {flag} ({}): {}", field_error.field, field_error.message),
            None => eprintln!("  {}: {}", field_error.field, field_error.message),
        }
    }
    match error.code {
        ProposalErrorCode::ValidationFailed => CliError::usage(error.message),
        // Nothing was stored, so the worker's next attempt is a fresh
        // submission. Same exit as a stored `rejected` review-guide /
        // run-done row, so a worker that keyed off exit 6 sees no change.
        ProposalErrorCode::RateLimited | ProposalErrorCode::NotAccepted => CliError::application(error.message),
        ProposalErrorCode::NoLocalPeer
        | ProposalErrorCode::AttributionUnresolved
        | ProposalErrorCode::AttributionMismatch
        | ProposalErrorCode::UnknownExecution => CliError::engine_unavailable(error.message),
        ProposalErrorCode::Internal => CliError::internal(anyhow::anyhow!(error.message)),
    }
}

#[cfg(test)]
#[path = "propose_tests.rs"]
mod tests;

#[cfg(test)]
mod review_outcomes_cli_tests {
    use clap::Parser;

    use super::*;
    use crate::{Cli, Commands};

    #[test]
    fn review_outcomes_reads_structured_file() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            file.path(),
            r#"{"outcomes":[{"finding_id":"C1","outcome":"not_applicable","reason":"Path removed"}]}"#,
        )
        .unwrap();
        let args = match Cli::parse_from([
            "boss",
            "propose",
            "review-outcomes",
            "--body-file",
            file.path().to_str().unwrap(),
        ])
        .command
        {
            Commands::Propose(args) => args,
            other => panic!("expected Commands::Propose, got {other:?}"),
        };
        let (kind, payload, _) = payload_for(args.command.unwrap()).unwrap();
        assert_eq!(kind, ProposalKind::ReviewOutcomes);
        assert_eq!(payload["outcomes"][0]["finding_id"], "C1");
        assert_eq!(payload["outcomes"][0]["outcome"], "not_applicable");
    }
}
