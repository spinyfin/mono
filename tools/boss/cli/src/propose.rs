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
    FrontendEvent, FrontendRequest, ProposalErrorCode, ProposalKind, ProposalState, ProposalSubmissionError,
    RunDoneOutcome, WorkerProposal,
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
    /// Escalate this run's effort level. Applied synchronously at
    /// submission: files a worker-signal attention and pauses the
    /// auto-nudge loop until acknowledged.
    ///
    /// Example: `boss propose effort-escalation --level large --reason
    /// "multi-subsystem race; brief didn't mention the engine/app boundary"`
    EffortEscalation(EffortEscalationArgs),
    /// Declare that you cannot proceed without a human/coordinator
    /// decision. Applied synchronously at submission: files a
    /// worker-signal attention and pauses the auto-nudge loop.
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
    /// client" --description-file d.md --effort small --work-kind chore
    /// --rationale "observed transient 5xx during this task"`
    FollowupTask(FollowupTaskArgs),
    /// Record scope you consciously decided not to deliver from this run's
    /// task. Applied synchronously at submission: writes a durable audit
    /// line on the work item plus an attention.
    ///
    /// Example: `boss propose deferred-scope --summary "wiring for the
    /// third data source" --reason "needs a new ingestion pipeline"`
    DeferredScope(DeferredScopeArgs),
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
pub(crate) struct UnblockArgs {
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
    /// Requested effort level. `max` is normally reserved for a human
    /// decision — propose it only when the work genuinely needs Claude's
    /// maximum reasoning depth, regardless of how the task was originally
    /// sized.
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

#[derive(Debug, Clone, Args)]
pub(crate) struct DeferredScopeArgs {
    /// One-line description of the scope you did not deliver.
    #[arg(long)]
    summary: String,

    /// Why you deferred it (needs plumbing this run doesn't have, it's a
    /// separate concern, etc.).
    #[arg(long)]
    reason: String,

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
    /// Proposed task/chore name.
    #[arg(long)]
    name: String,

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

    /// Work-item kind the proposal should become: `task`, `chore`, or
    /// `project`. Omit for the engine default (`chore`).
    #[arg(long = "work-kind", value_enum)]
    work_kind: Option<ProposedWorkKindArg>,

    /// Why you're suggesting this follow-up.
    #[arg(long)]
    rationale: String,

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
    #[arg(long, value_enum)]
    outcome: RunDoneOutcomeArg,

    /// One line saying what you actually did, for the human reading the
    /// row later. Required — a bare "done" is the information vacuum this
    /// declaration exists to fill.
    #[arg(long)]
    summary: String,

    /// One specific decision in everyday words, without internal symbols,
    /// types, file names, API names, or review jargon. Required with
    /// `--answer-type yes-no` and `multiple-choice`; not accepted with
    /// `create-prerequisite-task` or `link-prerequisite-task`, whose question
    /// the engine words from the named or resolved task.
    #[arg(
        long,
        requires_all = ["answer_type", "explanation_source"],
        required_if_eq_any([("answer_type", "yes-no"), ("answer_type", "multiple-choice")])
    )]
    question: Option<String>,

    /// `yes-no` for a plain approval. `multiple-choice` when the decision is
    /// a pick among alternatives: also pass `--choices`. `create-prerequisite-task`
    /// when this task cannot proceed until some other, unrelated piece of work
    /// lands first: also pass `--prerequisite-name` and `--prerequisite-brief`,
    /// and explain the dependency and both answers in `--explanation`. For an
    /// over-limit file-count change, also pass `--file-count` and
    /// `--file-count-limit` so No authorizes a file-count exception for this PR.
    /// `link-prerequisite-task` when that work already belongs to an existing
    /// open task: pass `--prerequisite-id` and/or `--prerequisite-pr` (a GitHub
    /// URL, `owner/repo#n`, or PR number). The engine resolves the task from
    /// that id or PR, never by name.
    #[arg(
        long,
        value_parser = ["yes-no", "multiple-choice", "create-prerequisite-task", "link-prerequisite-task"],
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
    /// order: one of `resume`, `archive`, or `park`. Required with
    /// `--answer-type multiple-choice` so option behaviour is structured data
    /// rather than inferred from label wording.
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

    /// Labelled explanation source. Exactly one of `--explanation` /
    /// `--explanation-file` is required with `--answer-type`. Prefer
    /// `--explanation-file`, or `--explanation` with one argument per line,
    /// when the text has more than one line: some PreToolUse guards reject
    /// a command string that contains a newline, even inside quotes.
    #[command(flatten)]
    explanation_source: ExplanationSource,

    /// Name of the proposed prerequisite task (`create-prerequisite-task`).
    #[arg(
        long,
        requires = "answer_type",
        required_if_eq("answer_type", "create-prerequisite-task")
    )]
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
    /// shows it and the task's worker sees nothing else.
    #[arg(
        long,
        requires = "answer_type",
        required_if_eq("answer_type", "create-prerequisite-task")
    )]
    prerequisite_brief: Option<String>,

    /// Projected upper-bound non-deleted file count of the single-PR change.
    /// With `--file-count-limit`, this is a split-vs-bypass question: Yes
    /// creates the prerequisite; No authorizes a `change/file-count` exception
    /// for this PR only. Checkleft does not enforce the approved count: before
    /// pushing, compare the non-deleted count from `jj diff --stat` against
    /// the PR base with this bound, and ask again if it is over.
    #[arg(long, requires_all = ["answer_type", "file_count_limit"])]
    file_count: Option<u32>,

    /// The repository `change/file-count` `max_files` limit. Must travel with
    /// `--file-count`; both apply only to `create-prerequisite-task`.
    #[arg(long, requires_all = ["answer_type", "file_count"])]
    file_count_limit: Option<u32>,

    #[command(flatten)]
    common: IdempotencyArgs,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct WaitArgs {
    /// What you are waiting on (a background build, test gate, etc.).
    #[arg(long)]
    reason: String,

    /// How long to hold the produce-a-PR nudge. A compact duration such as
    /// `30s`, `5m`, `2h`, or `1h30m`, or a bare integer number of seconds.
    /// The engine rejects a value above 2 hours.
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
}

impl From<RunDoneOutcomeArg> for RunDoneOutcome {
    fn from(value: RunDoneOutcomeArg) -> Self {
        match value {
            RunDoneOutcomeArg::Delivered => RunDoneOutcome::Delivered,
            RunDoneOutcomeArg::NoChangesNeeded => RunDoneOutcome::NoChangesNeeded,
            RunDoneOutcomeArg::Blocked => RunDoneOutcome::Blocked,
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
    AutomationOutcome,
    PrCreated,
    ReviewGuide,
    ReviewReport,
    ReviewVerdict,
    FindingDisposition,
    RunDone,
    Wait,
    Revise,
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
            ProposalKindArg::AutomationOutcome => ProposalKind::AutomationOutcome,
            ProposalKindArg::PrCreated => ProposalKind::PrCreated,
            ProposalKindArg::ReviewGuide => ProposalKind::ReviewGuide,
            ProposalKindArg::ReviewReport => ProposalKind::ReviewReport,
            ProposalKindArg::ReviewVerdict => ProposalKind::ReviewVerdict,
            ProposalKindArg::FindingDisposition => ProposalKind::FindingDisposition,
            ProposalKindArg::RunDone => ProposalKind::RunDone,
            ProposalKindArg::Wait => ProposalKind::Wait,
            ProposalKindArg::Revise => ProposalKind::Revise,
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

/// Build the `(kind, payload, idempotency_key)` triple for a submission,
/// with no side effects besides `--*-file` reads. Payloads are built from
/// the typed `boss_protocol` structs (not hand-assembled `json!` literals)
/// so a field rename in the protocol crate is a compile error here instead
/// of a runtime "unknown field" rejection from the engine's validator.
fn payload_for(command: ProposeCommand) -> Result<(ProposalKind, serde_json::Value, Option<String>), CliError> {
    use boss_protocol::{
        AttentionProposalPayload, AutomationOutcomeProposalPayload, BlockedProposalPayload,
        DeferredScopeProposalPayload, EffortEscalationProposalPayload, EffortLevel, FollowupTaskProposalPayload,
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
        ProposeCommand::DeferredScope(args) => (
            ProposalKind::DeferredScope,
            serde_json::to_value(DeferredScopeProposalPayload {
                reason: args.reason,
                summary: args.summary,
            })
            .map_err(CliError::internal)?,
            args.common.idempotency_key,
        ),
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
            let proposed_description = resolve_text_or_file("description", args.description, args.description_file)?;
            (
                ProposalKind::FollowupTask,
                serde_json::to_value(FollowupTaskProposalPayload {
                    proposed_name: args.name,
                    proposed_description,
                    rationale: args.rationale,
                    proposed_effort: args.effort.map(EffortLevel::from),
                    proposed_work_kind: args.work_kind.map(|k| k.as_str().to_owned()),
                })
                .map_err(CliError::internal)?,
                args.common.idempotency_key,
            )
        }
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
        ProposeCommand::Done(args) => {
            let criterion = args.criterion.clone();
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

pub(crate) fn read_queue_ci_evidence(
    path: Option<PathBuf>,
) -> Result<Option<boss_protocol::QueueCiEvidence>, CliError> {
    path.map(|path| {
        let value = read_json_object_file("queue CI evidence", path)?;
        serde_json::from_value(value).map_err(|err| CliError::usage(format!("invalid queue CI evidence: {err}")))
    })
    .transpose()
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
    let explanation = resolve_explanation_source(&args.explanation_source)?;
    let prerequisite_name = args.prerequisite_name.clone();
    let prerequisite_brief = args.prerequisite_brief.clone();
    let prerequisite_id = args.prerequisite_id.clone();
    let prerequisite_pr = args.prerequisite_pr.clone();
    let file_count_bypass = match (args.file_count, args.file_count_limit) {
        (Some(files), Some(limit)) => Some(boss_protocol::FileCountBypassSpec { files, limit }),
        _ => None,
    };
    // A split-vs-bypass question names its two actions, so its explanation
    // sections and the card's buttons say Split / Bypass limit, not Yes / No.
    let option_labels = (answer_type == Some("create-prerequisite-task") && file_count_bypass.is_some())
        .then(boss_protocol::AnswerOptionLabels::split_or_bypass);
    let explanation = match answer_type {
        None => explanation.unwrap_or_default(),
        Some(kind) => {
            let shape = match (kind, &option_labels) {
                ("multiple-choice", _) => explanation::Shape::MultipleChoice,
                (_, Some(labels)) => explanation::Shape::Labelled(labels),
                _ => explanation::Shape::YesNo,
            };
            explanation::validate_for(&explanation.unwrap_or_default(), shape).map_err(CliError::usage)?
        }
    };
    if answer_type != Some("multiple-choice")
        && (!choices.is_empty() || !dispositions.is_empty() || !choice_addendums.is_empty())
    {
        return Err(CliError::usage(
            "--choices, --dispositions, and --choice-addendums only apply to --answer-type multiple-choice",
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
    match answer_type {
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
            let mut options = Vec::with_capacity(choices.len());
            for (idx, (raw_label, raw_disposition)) in choices.into_iter().zip(dispositions).enumerate() {
                let disposition = raw_disposition
                    .trim()
                    .parse::<boss_protocol::ChoiceDisposition>()
                    .map_err(|message| CliError::usage(format!("--dispositions: {message}")))?;
                let addendum = choice_addendums
                    .get(idx)
                    .map(|raw| raw.trim())
                    .filter(|trimmed| !trimmed.is_empty())
                    .map(str::to_owned);
                options.push(boss_protocol::OperatorChoiceOption {
                    disposition,
                    label: raw_label.trim().to_owned(),
                    addendum,
                });
            }
            boss_protocol::OperatorAnswerType::validate_options(&options)
                .map_err(|message| CliError::usage(format!("--choices: {message}")))?;
            Ok(question.map(|text| boss_protocol::OperatorQuestion {
                text,
                answer_type: boss_protocol::OperatorAnswerType::multiple_choice(options),
                explanation,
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
            if let Some(spec) = file_count_bypass {
                spec.validate().map_err(CliError::usage)?;
            }
            let name = prerequisite_name.unwrap_or_default();
            let text = match file_count_bypass {
                Some(spec) => boss_protocol::OperatorAnswerType::file_count_split_question_text(name.trim(), spec),
                None => boss_protocol::OperatorAnswerType::prerequisite_question_text(name.trim()),
            };
            Ok(Some(boss_protocol::OperatorQuestion {
                text,
                answer_type: boss_protocol::OperatorAnswerType::CreatePrerequisiteTask {
                    name,
                    brief: prerequisite_brief.unwrap_or_default(),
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
    }
}

fn nonempty_flag(value: Option<String>) -> Option<String> {
    value.and_then(|value| {
        let trimmed = value.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    })
}

/// Parse `--duration` into seconds. Accepts a bare integer or a compact
/// duration (`30s`, `5m`, `2h`, `1h30m`); the engine enforces the upper bound.
fn parse_wait_duration_secs(raw: &str) -> Result<u64, String> {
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

pub(crate) fn print_gateway_result(ctx: &RunContext, status: &str, value: &serde_json::Value) -> Result<(), CliError> {
    if status == "hub_decision" && value["receipt"]["decision"]["code"].as_i64() != Some(1) {
        return Err(CliError::application(format!(
            "Hub rejected proposal: {}",
            value["receipt"]["decision"]["reason"]
        )));
    }
    print_entity(ctx, &serde_json::json!({"status": status, "value": value}), || {
        println!("Spoke worker API: {status}");
        if status == "queued" {
            // Only a proposal receipt lets the worker park. An attachment or a
            // guide outcome is queued evidence for the hub, not a finish line.
            if value.get("artifact").is_some() {
                println!("Registered for streaming to the hub; keep working.");
            } else if value["receipt"]["kind"] == "guide_outcome" {
                println!("Guide outcome durably queued for the hub; keep working.");
            } else if !matches!(value["receipt"]["kind"].as_str(), Some("run_done" | "wait")) {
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

    match response {
        FrontendEvent::WorkerGatewayResult { status, value } => {
            crate::propose::print_gateway_result(ctx, &status, &value)
        }
        FrontendEvent::ProposalSubmitted { proposal, .. }
            if matches!(kind, ProposalKind::ReviewGuide | ProposalKind::RunDone)
                && proposal.state == ProposalState::Rejected =>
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
                }
            },
        ),
        FrontendEvent::ProposalRejected { error } => Err(render_proposal_rejection(Some(kind), error)),
        FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
            Err(CliError::application(message))
        }
        other => Err(unexpected_event("propose", &other)),
    }
}

async fn run_propose_list(
    ctx: &RunContext,
    kind: Option<ProposalKind>,
    state: Option<ProposalState>,
) -> Result<(), CliError> {
    let run_id = require_run_id()?;
    let mut client = connect_for_work(ctx).await?;
    let response = client
        .send_request(&FrontendRequest::ListProposals { run_id, kind, state })
        .await
        .map_err(|err| {
            CliError::engine_unavailable(format!("boss propose lost the engine connection mid-request: {err}"))
        })?;

    match response {
        FrontendEvent::WorkerGatewayResult { status, value } => {
            crate::propose::print_gateway_result(ctx, &status, &value)
        }
        FrontendEvent::ProposalsList {
            work_item_id,
            proposals,
        } => print_entity(
            ctx,
            &serde_json::json!({ "work_item_id": work_item_id, "proposals": proposals }),
            || {
                if !ctx.quiet {
                    if proposals.is_empty() {
                        println!("No proposals filed against {work_item_id}.");
                    } else {
                        print_proposals_table(&proposals);
                    }
                }
            },
        ),
        FrontendEvent::ProposalRejected { error } => Err(render_proposal_rejection(None, error)),
        FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
            Err(CliError::application(message))
        }
        other => Err(unexpected_event("propose --list", &other)),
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
        (ProposalKind::DeferredScope, "summary") => Some("--summary"),
        (ProposalKind::DeferredScope, "reason") => Some("--reason"),
        (ProposalKind::FollowupTask, "proposed_name") => Some("--name"),
        (ProposalKind::FollowupTask, "proposed_description") => Some("--description / --description-file"),
        (ProposalKind::FollowupTask, "rationale") => Some("--rationale"),
        (ProposalKind::FollowupTask, "proposed_effort") => Some("--effort"),
        (ProposalKind::FollowupTask, "proposed_work_kind") => Some("--work-kind"),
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
        (ProposalKind::Revise, "brief") => Some("--brief / --brief-file"),
        (ProposalKind::Precursor, "name") => Some("--name"),
        (ProposalKind::Precursor, "brief") => Some("--brief / --brief-file"),
        (ProposalKind::Depend | ProposalKind::Undepend, "on") => Some("--on"),
        (ProposalKind::Redispatch, "brief_addendum") => Some("--brief-addendum / --brief-addendum-file"),
        (ProposalKind::ClearSignal, "reason") => Some("--reason"),
        (ProposalKind::ArchiveRevision, "revision") => Some("<REVISION>"),
        (ProposalKind::ArchiveRevision, "reason") => Some("--reason"),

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
mod tests {
    use clap::Parser;

    use super::*;
    use crate::{Cli, Commands, commands::TaskCommand};

    #[test]
    fn operator_question_flags_require_a_complete_question_and_typed_answer() {
        let base = [
            "boss",
            "propose",
            "done",
            "--outcome",
            "blocked",
            "--summary",
            "Need approval",
        ];
        for flags in [
            vec!["--question", "Approve?"],
            vec!["--answer-type", "yes-no"],
            vec!["--explanation", explanation::tests::VALID],
            vec![
                "--question",
                "Approve?",
                "--answer-type",
                "prompt",
                "--explanation",
                explanation::tests::VALID,
            ],
        ] {
            assert!(Cli::try_parse_from(base.iter().copied().chain(flags)).is_err());
        }
        let flags = [
            "--question",
            "Approve?",
            "--answer-type",
            "yes-no",
            "--explanation",
            explanation::tests::VALID,
        ];
        let cli = Cli::try_parse_from(base.iter().copied().chain(flags)).unwrap();
        let Commands::Propose(args) = cli.command else {
            panic!("expected propose")
        };
        let (_, payload, _) = payload_for(args.command.unwrap()).unwrap();
        assert_eq!(payload["question"]["answer_type"]["kind"], "yes_no");
        assert_eq!(payload["question"]["text"], "Approve?");
        assert_eq!(payload["question"]["explanation"], explanation::tests::VALID);
        for flags in [vec![], vec!["--yes", "--no"]] {
            assert!(Cli::try_parse_from(["boss", "task", "answer", "oq_example"].into_iter().chain(flags)).is_err());
        }
        for flag in ["--yes", "--no"] {
            assert!(Cli::try_parse_from(["boss", "task", "answer", "oq_example", flag]).is_ok());
        }
    }

    #[test]
    fn multiple_choice_flags_build_the_typed_question_and_enforce_the_choice_rules() {
        let base = [
            "boss",
            "propose",
            "done",
            "--outcome",
            "blocked",
            "--summary",
            "Need a decision",
            "--question",
            "Which rollout should I use?",
            "--answer-type",
            "multiple-choice",
            "--explanation",
            explanation::tests::VALID_CHOICE,
        ];
        let payload = |extra: &[&str]| {
            let Commands::Propose(args) = Cli::try_parse_from(base.iter().chain(extra)).ok()?.command else {
                panic!("expected propose")
            };
            payload_for(args.command.unwrap()).ok().map(|(_, payload, _)| payload)
        };
        // The options and dispositions are required with the multiple-choice type.
        assert!(Cli::try_parse_from(base).is_err());
        assert!(Cli::try_parse_from(base.iter().chain(&["--choices", "a", "b"])).is_err());
        // A multiple-choice explanation has no Yes/No sections.
        let mut with_yes_no = base;
        *with_yes_no.last_mut().unwrap() = explanation::tests::VALID;
        let Commands::Propose(args) = Cli::try_parse_from(with_yes_no.iter().chain(&[
            "--choices",
            "a",
            "b",
            "--dispositions",
            "resume",
            "resume",
        ]))
        .unwrap()
        .command
        else {
            panic!("expected propose")
        };
        assert!(payload_for(args.command.unwrap()).is_err());
        let built = payload(&[
            "--choices",
            " Gradual ",
            "Chore is obsolete, archive it",
            "--dispositions",
            "resume",
            "archive",
        ])
        .unwrap();
        assert_eq!(
            built["question"]["answer_type"],
            serde_json::json!({
                "kind": "multiple_choice",
                "choices": ["Gradual", "Chore is obsolete, archive it"],
                "options": [
                    {"disposition": "resume", "label": "Gradual"},
                    {"disposition": "archive", "label": "Chore is obsolete, archive it"}
                ]
            })
        );
        assert_eq!(built["question"]["text"], "Which rollout should I use?");
        // Repeating the flag accumulates, like listing the values after one flag.
        let repeated = payload(&[
            "--choices",
            "a",
            "--choices",
            "b",
            "--dispositions",
            "resume",
            "--dispositions",
            "park",
        ])
        .unwrap();
        assert_eq!(
            repeated["question"]["answer_type"]["choices"],
            serde_json::json!(["a", "b"])
        );
        for bad in [
            vec!["--choices", "only one", "--dispositions", "resume"],
            vec!["--choices", "a", "a", "--dispositions", "resume", "resume"],
            vec!["--choices", "a", " ", "--dispositions", "resume", "resume"],
            vec!["--choices", "a", "b", "--dispositions", "resume"],
            vec!["--choices", "a", "b", "--dispositions", "resume", "merge"],
            vec![
                "--choices",
                "a",
                "b",
                "--dispositions",
                "archive",
                "resume",
                "--choice-addendums",
                "not executable on archive",
                "",
            ],
            vec![
                "--choices",
                "a",
                "b",
                "c",
                "d",
                "e",
                "f",
                "g",
                "--dispositions",
                "resume",
                "resume",
                "resume",
                "resume",
                "resume",
                "resume",
                "resume",
            ],
        ] {
            assert!(payload(&bad).is_none(), "{bad:?}");
        }
        // The options belong to the multiple-choice type only.
        let yes_no_with_choices = [
            "boss",
            "propose",
            "done",
            "--outcome",
            "blocked",
            "--summary",
            "s",
            "--question",
            "Approve?",
            "--answer-type",
            "yes-no",
            "--explanation",
            explanation::tests::VALID,
            "--choices",
            "a",
            "b",
        ];
        let Commands::Propose(args) = Cli::try_parse_from(yes_no_with_choices).unwrap().command else {
            panic!("expected propose")
        };
        assert!(payload_for(args.command.unwrap()).is_err());
        for flag in [vec!["--yes"], vec!["--choice", "Gradual"]] {
            assert!(Cli::try_parse_from(["boss", "task", "answer", "oq_example"].into_iter().chain(flag)).is_ok());
        }
        assert!(Cli::try_parse_from(["boss", "task", "answer", "oq_example", "--yes", "--choice", "a"]).is_err());
        // A named option answers a question whose answers are named actions.
        let Commands::Task {
            command: TaskCommand::Answer(args),
        } = Cli::try_parse_from(["boss", "task", "answer", "oq_example", "--choice", "Bypass limit"])
            .unwrap()
            .command
        else {
            panic!("expected task answer")
        };
        assert_eq!(args.choice.as_deref(), Some("Bypass limit"));
        assert!(!args.yes && !args.no);
    }

    #[test]
    fn prerequisite_question_flags_travel_together_and_build_the_typed_question() {
        let base = [
            "boss",
            "propose",
            "done",
            "--outcome",
            "blocked",
            "--summary",
            "CI needs a fix on main first",
            "--answer-type",
            "create-prerequisite-task",
            "--explanation",
            explanation::tests::VALID,
        ];
        // Name and brief are both required with the prerequisite type.
        assert!(Cli::try_parse_from(base).is_err());
        assert!(Cli::try_parse_from(base.iter().copied().chain(["--prerequisite-name", "Fix fixture"])).is_err());
        let flags = [
            "--prerequisite-name",
            " Fix fixture ",
            "--prerequisite-brief",
            "Stand-alone brief",
        ];
        let cli = Cli::try_parse_from(base.iter().copied().chain(flags)).unwrap();
        let Commands::Propose(args) = cli.command else {
            panic!("expected propose")
        };
        let (_, payload, _) = payload_for(args.command.unwrap()).unwrap();
        let answer_type = &payload["question"]["answer_type"];
        assert_eq!(answer_type["kind"], "create_prerequisite_task");
        assert_eq!(answer_type["brief"], "Stand-alone brief");
        assert_eq!(
            payload["question"]["text"],
            "Create prerequisite task 'Fix fixture'? This task will wait for it."
        );

        // The two shapes do not mix flags.
        let with_question = base.iter().copied().chain(flags).chain(["--question", "Approve?"]);
        let Commands::Propose(args) = Cli::try_parse_from(with_question).unwrap().command else {
            panic!("expected propose")
        };
        assert!(payload_for(args.command.unwrap()).is_err());
        let yes_no_with_prerequisite = [
            "boss",
            "propose",
            "done",
            "--outcome",
            "blocked",
            "--summary",
            "s",
            "--question",
            "Approve?",
            "--answer-type",
            "yes-no",
            "--explanation",
            explanation::tests::VALID,
            "--prerequisite-name",
            "x",
            "--prerequisite-brief",
            "y",
        ];
        let Commands::Propose(args) = Cli::try_parse_from(yes_no_with_prerequisite).unwrap().command else {
            panic!("expected propose")
        };
        assert!(payload_for(args.command.unwrap()).is_err());
    }

    #[test]
    fn create_prerequisite_flags_preserve_explicit_pr() {
        let argv = [
            "boss",
            "propose",
            "done",
            "--outcome",
            "blocked",
            "--summary",
            "Need existing work",
            "--answer-type",
            "create-prerequisite-task",
            "--prerequisite-name",
            "Different proposed name",
            "--prerequisite-brief",
            "Finish the existing work",
            "--prerequisite-pr",
            "https://github.com/acme/widget/pull/9",
            "--explanation",
            explanation::tests::VALID,
        ];
        let Commands::Propose(args) = Cli::try_parse_from(argv).unwrap().command else {
            panic!("expected propose")
        };
        let (_, payload, _) = payload_for(args.command.unwrap()).unwrap();
        assert_eq!(
            payload["question"]["answer_type"]["existing_pr"],
            "https://github.com/acme/widget/pull/9"
        );
        assert_eq!(payload["question"]["answer_type"]["kind"], "create_prerequisite_task");
        let blank = argv.map(|arg| {
            if arg == "https://github.com/acme/widget/pull/9" {
                " "
            } else {
                arg
            }
        });
        let Commands::Propose(args) = Cli::try_parse_from(blank).unwrap().command else {
            panic!("expected propose");
        };
        assert!(payload_for(args.command.unwrap()).is_err());
    }

    #[test]
    fn link_prerequisite_flags_require_an_id_or_pr_and_build_the_typed_question() {
        let base = [
            "boss",
            "propose",
            "done",
            "--outcome",
            "blocked",
            "--summary",
            "Need the other PR first",
            "--answer-type",
            "link-prerequisite-task",
            "--explanation",
            explanation::tests::VALID,
        ];
        assert!(Cli::try_parse_from(base).is_ok());
        let Commands::Propose(args) = Cli::try_parse_from(base).unwrap().command else {
            panic!("expected propose")
        };
        assert!(payload_for(args.command.unwrap()).is_err());
        let flags = ["--prerequisite-pr", " https://github.com/acme/widget/pull/9 "];
        let Commands::Propose(args) = Cli::try_parse_from(base.iter().copied().chain(flags)).unwrap().command else {
            panic!("expected propose")
        };
        let (_, payload, _) = payload_for(args.command.unwrap()).unwrap();
        let answer_type = &payload["question"]["answer_type"];
        assert_eq!(answer_type["kind"], "link_prerequisite_task");
        assert_eq!(answer_type["existing_pr"], "https://github.com/acme/widget/pull/9");
        assert_eq!(
            payload["question"]["text"],
            "Wait for the existing work this request names? This task will wait for it."
        );
        let with_name =
            base.iter()
                .copied()
                .chain(flags)
                .chain(["--prerequisite-name", "x", "--prerequisite-brief", "y"]);
        let Commands::Propose(args) = Cli::try_parse_from(with_name).unwrap().command else {
            panic!("expected propose")
        };
        assert!(payload_for(args.command.unwrap()).is_err());
    }

    #[test]
    fn file_count_flags_mark_a_split_vs_bypass_prerequisite_question() {
        let base = [
            "boss",
            "propose",
            "done",
            "--outcome",
            "blocked",
            "--summary",
            "The change is over the file-count limit",
            "--answer-type",
            "create-prerequisite-task",
            "--explanation",
            explanation::tests::VALID_SPLIT,
            "--prerequisite-name",
            "Extract the first PR",
            "--prerequisite-brief",
            "Land the first capability as its own PR.",
        ];
        assert!(Cli::try_parse_from(base.iter().copied().chain(["--file-count", "48"])).is_err());
        let flags = ["--file-count", "48", "--file-count-limit", "30"];
        let Commands::Propose(args) = Cli::try_parse_from(base.iter().copied().chain(flags)).unwrap().command else {
            panic!("expected propose")
        };
        let (_, payload, _) = payload_for(args.command.unwrap()).unwrap();
        let answer_type = &payload["question"]["answer_type"];
        assert_eq!(answer_type["kind"], "create_prerequisite_task");
        assert_eq!(answer_type["file_count_bypass"]["files"], 48);
        assert_eq!(answer_type["file_count_bypass"]["limit"], 30);
        assert_eq!(
            payload["question"]["text"],
            "Split this 48-file change (limit 30) by landing 'Extract the first PR' first, or bypass the limit and keep it in one PR?"
        );
        // The question names its two actions; the engine and the card render these.
        assert_eq!(
            answer_type["option_labels"],
            serde_json::json!({"yes": "Split", "no": "Bypass limit"})
        );
        // A split question is explained in terms of its options, never Yes/No.
        let explained_as = |text: &'static str| -> Vec<&'static str> {
            base.iter()
                .map(|arg| {
                    if *arg == explanation::tests::VALID_SPLIT {
                        text
                    } else {
                        *arg
                    }
                })
                .collect()
        };
        let Commands::Propose(args) =
            Cli::try_parse_from(explained_as(explanation::tests::VALID).into_iter().chain(flags))
                .unwrap()
                .command
        else {
            panic!("expected propose")
        };
        let error = payload_for(args.command.unwrap()).unwrap_err().to_string();
        assert!(error.contains("Split:") && error.contains("Bypass limit:"), "{error}");
        // An ordinary prerequisite stays a Yes/No question with no option names.
        let Commands::Propose(args) = Cli::try_parse_from(explained_as(explanation::tests::VALID))
            .unwrap()
            .command
        else {
            panic!("expected propose")
        };
        let (_, ordinary, _) = payload_for(args.command.unwrap()).unwrap();
        assert!(ordinary["question"]["answer_type"].get("option_labels").is_none());
        for bad in [
            ["--file-count", "30", "--file-count-limit", "30"],
            ["--file-count", "0", "--file-count-limit", "30"],
            ["--file-count", "48", "--file-count-limit", "0"],
        ] {
            let Commands::Propose(args) = Cli::try_parse_from(base.iter().copied().chain(bad)).unwrap().command else {
                panic!("expected propose")
            };
            assert!(payload_for(args.command.unwrap()).is_err(), "{bad:?}");
        }
        let yes_no_with_file_count = [
            "boss",
            "propose",
            "done",
            "--outcome",
            "blocked",
            "--summary",
            "s",
            "--question",
            "Approve?",
            "--answer-type",
            "yes-no",
            "--explanation",
            explanation::tests::VALID,
            "--file-count",
            "48",
            "--file-count-limit",
            "30",
        ];
        let Commands::Propose(args) = Cli::try_parse_from(yes_no_with_file_count).unwrap().command else {
            panic!("expected propose")
        };
        assert!(payload_for(args.command.unwrap()).is_err());
    }

    #[test]
    fn blocked_question_rejects_a_remain_blocked_no() {
        let args = [
            "boss",
            "propose",
            "done",
            "--outcome",
            "blocked",
            "--summary",
            "The scope needs authorization",
            "--question",
            "Approve the extra files?",
            "--answer-type",
            "yes-no",
            "--explanation",
            explanation::tests::REMAIN_BLOCKED,
        ];
        let Commands::Propose(args) = Cli::try_parse_from(args).unwrap().command else {
            panic!("expected propose")
        };
        let err = payload_for(args.command.unwrap()).unwrap_err();
        assert!(err.to_string().contains("remain blocked"), "{err}");
    }

    fn parse_propose(args: &[&str]) -> ProposeArgs {
        let mut full = vec!["boss", "propose"];
        full.extend_from_slice(args);
        match Cli::parse_from(full).command {
            Commands::Propose(args) => args,
            other => panic!("expected Commands::Propose, got {other:?}"),
        }
    }

    #[test]
    fn effort_escalation_parses() {
        let args = parse_propose(&[
            "effort-escalation",
            "--level",
            "large",
            "--reason",
            "multi-subsystem race",
        ]);
        match args.command {
            Some(ProposeCommand::EffortEscalation(a)) => {
                assert_eq!(a.level, EffortLevelArg::Large);
                assert_eq!(a.reason, "multi-subsystem race");
            }
            other => panic!("expected EffortEscalation, got {other:?}"),
        }
    }

    #[test]
    fn blocked_parses() {
        let args = parse_propose(&["blocked", "--reason", "need direction"]);
        match args.command {
            Some(ProposeCommand::Blocked(a)) => assert_eq!(a.reason, "need direction"),
            other => panic!("expected Blocked, got {other:?}"),
        }
    }

    #[test]
    fn attention_body_and_body_file_are_mutually_exclusive() {
        let result = Cli::try_parse_from([
            "boss",
            "propose",
            "attention",
            "--title",
            "t",
            "--body",
            "b",
            "--body-file",
            "b.md",
        ]);
        assert!(result.is_err());
    }

    #[test]
    fn attention_body_file_parses() {
        let args = parse_propose(&["attention", "--title", "t", "--body-file", "b.md"]);
        match args.command {
            Some(ProposeCommand::Attention(a)) => {
                assert_eq!(a.title, "t");
                assert_eq!(a.body, None);
                assert_eq!(a.body_file, Some(PathBuf::from("b.md")));
            }
            other => panic!("expected Attention, got {other:?}"),
        }
    }

    #[test]
    fn followup_task_parses_all_fields() {
        let args = parse_propose(&[
            "followup-task",
            "--name",
            "n",
            "--description-file",
            "d.md",
            "--effort",
            "small",
            "--work-kind",
            "chore",
            "--rationale",
            "r",
        ]);
        match args.command {
            Some(ProposeCommand::FollowupTask(a)) => {
                assert_eq!(a.name, "n");
                assert_eq!(a.description_file, Some(PathBuf::from("d.md")));
                assert_eq!(a.effort, Some(EffortLevelArg::Small));
                assert_eq!(a.work_kind, Some(ProposedWorkKindArg::Chore));
                assert_eq!(a.rationale, "r");
            }
            other => panic!("expected FollowupTask, got {other:?}"),
        }
    }

    #[test]
    fn followup_task_catalogue_shape_parses_and_brief_is_not_a_flag() {
        // The progression verb catalogue teaches this invocation; clap must
        // accept it so a progression agent following its brief does not get a
        // usage error.
        assert!(
            Cli::try_parse_from([
                "boss",
                "propose",
                "followup-task",
                "--name",
                "n",
                "--description",
                "d",
                "--rationale",
                "r",
            ])
            .is_ok()
        );
        assert!(
            Cli::try_parse_from(["boss", "propose", "followup-task", "--name", "n", "--brief", "d"]).is_err(),
            "followup-task takes --description, not --brief"
        );
    }

    #[test]
    fn automation_outcome_produced_task_parses() {
        let args = parse_propose(&["automation-outcome", "--produced-task", "task_abc"]);
        match args.command {
            Some(ProposeCommand::AutomationOutcome(a)) => {
                assert_eq!(a.produced_task, Some("task_abc".to_owned()));
                assert!(!a.skip);
            }
            other => panic!("expected AutomationOutcome, got {other:?}"),
        }
    }

    #[test]
    fn automation_outcome_skip_requires_reason() {
        let result = Cli::try_parse_from(["boss", "propose", "automation-outcome", "--skip"]);
        assert!(result.is_err());
    }

    #[test]
    fn automation_outcome_produced_task_and_skip_conflict() {
        let result = Cli::try_parse_from([
            "boss",
            "propose",
            "automation-outcome",
            "--produced-task",
            "task_abc",
            "--skip",
        ]);
        assert!(result.is_err());
    }

    #[test]
    fn pr_created_parses() {
        let args = parse_propose(&["pr-created", "--url", "https://github.com/o/r/pull/123"]);
        match args.command {
            Some(ProposeCommand::PrCreated(a)) => {
                assert_eq!(a.url, "https://github.com/o/r/pull/123");
                assert_eq!(a.branch, None);
            }
            other => panic!("expected PrCreated, got {other:?}"),
        }
    }

    #[test]
    fn review_guide_payload_uses_literal_markdown_without_an_execution_flag() {
        let body = "# Guide\n## Problem\nA `code` example and an apostrophe.";
        let (kind, payload, key) = payload_for(command_for(&["review-guide", "--body", body])).unwrap();
        assert_eq!(kind, ProposalKind::ReviewGuide);
        assert_eq!(payload["body_markdown"], body);
        assert!(key.is_none());
        assert!(Cli::try_parse_from(["boss", "propose", "review-guide", "--body", body, "--run-id", "other"]).is_err());
    }

    #[test]
    fn review_ingress_commands_parse() {
        let args = parse_propose(&[
            "review-report",
            "--batch-id",
            "rvb_1",
            "--target-sha",
            "head_1",
            "--body-file",
            "report.json",
        ]);
        match args.command {
            Some(ProposeCommand::ReviewReport(args)) => {
                assert_eq!(args.batch, "rvb_1");
                assert_eq!(args.target_sha, "head_1");
                assert_eq!(args.body_file, PathBuf::from("report.json"));
            }
            other => panic!("expected ReviewReport, got {other:?}"),
        }

        let args = parse_propose(&[
            "review-verdict",
            "--batch-id",
            "rvb_1",
            "--verdict-file",
            "verdict.json",
        ]);
        match args.command {
            Some(ProposeCommand::ReviewVerdict(args)) => {
                assert_eq!(args.batch, "rvb_1");
                assert_eq!(args.verdict_file, PathBuf::from("verdict.json"));
            }
            other => panic!("expected ReviewVerdict, got {other:?}"),
        }
    }

    #[test]
    fn list_parses_with_kind_and_state_filters() {
        let args = parse_propose(&["--list", "--kind", "blocked", "--state", "rejected"]);
        assert!(args.list);
        assert_eq!(args.kind, Some(ProposalKindArg::Blocked));
        assert_eq!(args.state, Some(ProposalStateArg::Rejected));
        assert!(args.command.is_none());
    }

    #[test]
    fn list_kind_filter_without_list_flag_is_rejected() {
        let result = Cli::try_parse_from(["boss", "propose", "--kind", "blocked"]);
        assert!(result.is_err());
    }

    #[test]
    fn idempotency_key_override_parses() {
        let args = parse_propose(&["blocked", "--reason", "r", "--idempotency-key", "my-key"]);
        match args.command {
            Some(ProposeCommand::Blocked(a)) => assert_eq!(a.common.idempotency_key, Some("my-key".to_owned())),
            other => panic!("expected Blocked, got {other:?}"),
        }
    }

    #[test]
    fn resolve_text_or_file_reads_file_contents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("body.md");
        std::fs::write(&path, "hello\nworld\n").unwrap();
        let resolved = resolve_text_or_file("body", None, Some(path)).unwrap();
        assert_eq!(resolved, "hello\nworld\n");
    }

    #[test]
    fn resolve_text_or_file_requires_one() {
        let err = resolve_text_or_file("body", None, None).unwrap_err();
        assert!(matches!(err, CliError::Usage(_)));
    }

    #[test]
    fn read_json_object_file_requires_a_json_object() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.json");
        std::fs::write(&path, "[]").unwrap();
        assert!(matches!(read_json_object_file("report", path), Err(CliError::Usage(_))));
    }

    #[test]
    fn flag_hint_maps_known_fields() {
        assert_eq!(
            flag_hint_for_field(ProposalKind::EffortEscalation, "requested_level"),
            Some("--level")
        );
        for (kind, field, flag) in [
            (ProposalKind::RunDone, "question", "--question"),
            (ProposalKind::RunDone, "question.text", "--question"),
            (ProposalKind::RunDone, "question.answer_type.kind", "--answer-type"),
            (
                ProposalKind::RunDone,
                "question.explanation",
                "--explanation / --explanation-file",
            ),
            (ProposalKind::Wait, "reason", "--reason"),
            (ProposalKind::Wait, "duration_secs", "--duration"),
            (ProposalKind::Wait, "waiting_on", "--waiting-on"),
        ] {
            assert_eq!(flag_hint_for_field(kind, field), Some(flag));
        }
        assert_eq!(flag_hint_for_field(ProposalKind::PrCreated, "unknown_field"), None);
    }

    fn command_for(args: &[&str]) -> ProposeCommand {
        parse_propose(args).command.expect("expected a subcommand")
    }

    #[test]
    fn progression_verbs_pin_their_wire_shapes() {
        let dir = tempfile::tempdir().unwrap();
        let brief = dir.path().join("brief.md");
        std::fs::write(&brief, "Fix the fixture.\n").unwrap();
        let brief = brief.to_str().unwrap();
        let shape = |args: &[&str]| {
            let (kind, payload, key) = payload_for(command_for(args)).unwrap();
            assert!(key.is_none());
            (kind, payload)
        };
        assert_eq!(
            shape(&["revise", "--brief-file", brief]),
            (ProposalKind::Revise, serde_json::json!({"brief": "Fix the fixture.\n"}))
        );
        assert_eq!(
            shape(&["precursor", "--name", "Fix it on main", "--brief", "Standalone."]),
            (
                ProposalKind::Precursor,
                serde_json::json!({"name": "Fix it on main", "brief": "Standalone."})
            )
        );
        assert_eq!(
            shape(&["depend", "--on", "task_12"]),
            (ProposalKind::Depend, serde_json::json!({"on": "task_12"}))
        );
        assert_eq!(
            shape(&["undepend", "--on", "task_x"]),
            (ProposalKind::Undepend, serde_json::json!({"on": "task_x"}))
        );
        assert_eq!(
            shape(&["redispatch"]),
            (ProposalKind::Redispatch, serde_json::json!({}))
        );
        assert_eq!(
            shape(&["redispatch", "--brief-addendum", "The blocker is stale."]),
            (
                ProposalKind::Redispatch,
                serde_json::json!({"brief_addendum": "The blocker is stale."})
            )
        );
        assert_eq!(
            shape(&["clear-signal", "--reason", "merge_conflict"]),
            (
                ProposalKind::ClearSignal,
                serde_json::json!({"reason": "merge_conflict"})
            )
        );
        let revision = "T9";
        assert_eq!(
            shape(&["archive-revision", revision, "--reason", "dead; parent is green"]),
            (
                ProposalKind::ArchiveRevision,
                serde_json::json!({"revision": revision, "reason": "dead; parent is green"})
            )
        );
        assert_eq!(shape(&["unblock"]), (ProposalKind::Unblock, serde_json::json!({})));
    }

    #[test]
    fn progression_verbs_reject_malformed_invocations() {
        for args in [
            vec!["revise", "--brief", "a", "--brief-file", "b.md"],
            vec!["precursor", "--brief", "no name"],
            vec!["depend"],
            vec!["clear-signal", "--reason", "worker_failed"],
            vec!["archive-revision", "T1"],
            vec!["redispatch", "--brief-addendum", "a", "--brief-addendum-file", "b.md"],
        ] {
            let mut full = vec!["boss", "propose"];
            full.extend(&args);
            assert!(Cli::try_parse_from(full).is_err(), "{args:?} should not parse");
        }
        // A brief is required, as text or as a readable file.
        assert!(payload_for(command_for(&["revise"])).is_err());
        assert!(payload_for(command_for(&["revise", "--brief-file", "/nonexistent/brief.md"])).is_err());
    }

    #[test]
    fn explanation_file_builds_the_same_question_as_inline_explanation() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("explanation.txt");
        std::fs::write(&file, explanation::tests::VALID).unwrap();
        let path = file.to_str().unwrap();
        let question_from = |args: &[&str]| {
            let (_, payload, _) = payload_for(command_for(args)).unwrap();
            payload["question"].clone()
        };
        let inline = [
            "done",
            "--outcome",
            "blocked",
            "--summary",
            "Need a decision",
            "--question",
            "Approve the retry?",
            "--answer-type",
            "yes-no",
            "--explanation",
            explanation::tests::VALID,
        ];
        let from_file = [
            "done",
            "--outcome",
            "blocked",
            "--summary",
            "Need a decision",
            "--question",
            "Approve the retry?",
            "--answer-type",
            "yes-no",
            "--explanation-file",
            path,
        ];
        assert_eq!(question_from(&inline), question_from(&from_file));
        let mut from_lines = vec![
            "done",
            "--outcome",
            "blocked",
            "--summary",
            "Need a decision",
            "--question",
            "Approve the retry?",
            "--answer-type",
            "yes-no",
            "--explanation",
        ];
        from_lines.extend(explanation::tests::VALID.lines());
        assert_eq!(question_from(&inline), question_from(&from_lines));
        assert!(
            Cli::try_parse_from([
                "boss",
                "propose",
                "done",
                "--outcome",
                "blocked",
                "--summary",
                "Need a decision",
                "--question",
                "Approve the retry?",
                "--answer-type",
                "yes-no",
                "--explanation",
                explanation::tests::VALID,
                "--explanation-file",
                path,
            ])
            .is_err(),
            "inline and file forms are mutually exclusive"
        );
        std::fs::write(&file, "not a labelled explanation").unwrap();
        let error = payload_for(command_for(&from_file)).unwrap_err();
        assert!(error.to_string().contains("Context:"), "{error}");
    }

    #[test]
    fn explanation_dash_is_the_stdin_sentinel() {
        let cli = Cli::try_parse_from([
            "boss",
            "propose",
            "done",
            "--outcome",
            "blocked",
            "--summary",
            "Need a decision",
            "--question",
            "Approve the retry?",
            "--answer-type",
            "yes-no",
            "--explanation",
            "-",
        ])
        .unwrap();
        let Commands::Propose(args) = cli.command else {
            panic!("expected propose")
        };
        let ProposeCommand::Done(done) = args.command.unwrap() else {
            panic!("expected done")
        };
        assert_eq!(done.explanation_source.explanation, vec!["-".to_owned()]);
        assert!(done.explanation_source.explanation_file.is_none());
        let from_file = Cli::try_parse_from([
            "boss",
            "propose",
            "done",
            "--outcome",
            "blocked",
            "--summary",
            "Need a decision",
            "--question",
            "Approve the retry?",
            "--answer-type",
            "yes-no",
            "--explanation-file",
            "-",
        ])
        .unwrap();
        let Commands::Propose(args) = from_file.command else {
            panic!("expected propose")
        };
        let ProposeCommand::Done(done) = args.command.unwrap() else {
            panic!("expected done")
        };
        assert!(done.explanation_source.explanation.is_empty());
        assert_eq!(
            done.explanation_source.explanation_file.as_deref(),
            Some(Path::new("-"))
        );
    }

    #[test]
    fn done_criterion_is_carried_beside_the_typed_payload_and_needs_a_question() {
        let base = [
            "done",
            "--outcome",
            "blocked",
            "--summary",
            "Needs the owner",
            "--question",
            "Merge it?",
            "--answer-type",
            "yes-no",
            "--explanation",
        ];
        let explanation = "Context:\nThe PR is ready.\nYes:\nMerge it.\nNo:\nLeave it.\nRecommendation:\nI recommend Yes because CI is green.";
        let mut args = base.to_vec();
        args.extend([explanation, "--criterion", "1"]);
        let (kind, payload, _) = payload_for(command_for(&args)).unwrap();
        assert_eq!(kind, ProposalKind::RunDone);
        assert_eq!(payload["criterion"], "1");
        assert_eq!(payload["question"]["text"], "Merge it?");
        // Without the flag the payload is unchanged.
        let mut plain = base.to_vec();
        plain.push(explanation);
        let (_, payload, _) = payload_for(command_for(&plain)).unwrap();
        assert!(payload.get("criterion").is_none());
        // The criterion only accompanies a question, and only 1 to 4 are meaningful.
        assert!(
            Cli::try_parse_from([
                "boss",
                "propose",
                "done",
                "--outcome",
                "delivered",
                "--summary",
                "s",
                "--criterion",
                "1"
            ])
            .is_err()
        );
        let mut out_of_range = base.to_vec();
        out_of_range.extend([explanation, "--criterion", "5"]);
        let mut full = vec!["boss", "propose"];
        full.extend(&out_of_range);
        assert!(Cli::try_parse_from(full).is_err());
    }

    #[test]
    fn done_on_answer_binds_a_board_change_to_an_answer() {
        let base = [
            "done",
            "--outcome",
            "blocked",
            "--summary",
            "Needs the owner",
            "--question",
            "Skip the build-fix?",
            "--answer-type",
            "yes-no",
            "--criterion",
            "2",
            "--explanation",
            "Context:\nc\nYes:\nIt is skipped.\nNo:\nIt runs first.\nRecommendation:\nI recommend Yes because CI is green.",
        ];
        let revision = String::from("task-rev");
        let archive = format!("yes=archive-revision {revision}");
        let start = format!("no=start {revision}");
        let mut args = base.to_vec();
        args.extend(["--on-answer", archive.as_str(), "--on-answer", start.as_str()]);
        let (kind, payload, _) = payload_for(command_for(&args)).unwrap();
        assert_eq!(kind, ProposalKind::RunDone);
        let bound = boss_protocol::run_done_answer_actions(&payload.to_string()).unwrap();
        assert_eq!(bound.len(), 2);
        assert_eq!(bound[0].answer, "yes");
        assert_eq!(
            bound[0].action,
            boss_protocol::OwnerAction::ArchiveRevision {
                revision: revision.clone()
            }
        );
        assert_eq!(
            bound[1].action,
            boss_protocol::OwnerAction::Start { item: revision.clone() }
        );
        // Without the flag the payload carries no key.
        let (_, payload, _) = payload_for(command_for(&base)).unwrap();
        assert!(payload.get(boss_protocol::ANSWER_ACTIONS_KEY).is_none());
        // A change the engine cannot make is a usage error naming the ones it can.
        let mut unknown = base.to_vec();
        let delete = format!("yes=delete {revision}");
        unknown.extend(["--on-answer", delete.as_str()]);
        let error = payload_for(command_for(&unknown)).unwrap_err().to_string();
        assert!(error.contains("archive-revision <id>"), "{error}");
        // A change is bound to an answer, so it needs a question.
        let start_only = format!("yes=start {revision}");
        assert!(
            Cli::try_parse_from([
                "boss",
                "propose",
                "done",
                "--outcome",
                "delivered",
                "--summary",
                "s",
                "--on-answer",
                start_only.as_str()
            ])
            .is_err()
        );
    }

    #[test]
    fn payload_for_effort_escalation_pins_wire_shape() {
        let (kind, payload, _) = payload_for(command_for(&[
            "effort-escalation",
            "--level",
            "large",
            "--reason",
            "multi-subsystem race",
        ]))
        .unwrap();
        assert_eq!(kind, ProposalKind::EffortEscalation);
        assert_eq!(
            payload,
            serde_json::json!({ "requested_level": "large", "reason": "multi-subsystem race" })
        );
    }

    #[test]
    fn payload_for_blocked_pins_wire_shape() {
        let (kind, payload, _) = payload_for(command_for(&["blocked", "--reason", "need direction"])).unwrap();
        assert_eq!(kind, ProposalKind::Blocked);
        assert_eq!(payload, serde_json::json!({ "reason": "need direction" }));
    }

    #[test]
    fn payload_for_deferred_scope_pins_wire_shape() {
        let (kind, payload, _) = payload_for(command_for(&[
            "deferred-scope",
            "--summary",
            "wiring for the third data source",
            "--reason",
            "needs a new ingestion pipeline",
        ]))
        .unwrap();
        assert_eq!(kind, ProposalKind::DeferredScope);
        assert_eq!(
            payload,
            serde_json::json!({
                "summary": "wiring for the third data source",
                "reason": "needs a new ingestion pipeline",
            })
        );
    }

    #[test]
    fn payload_for_attention_pins_wire_shape() {
        let (kind, payload, _) = payload_for(command_for(&["attention", "--title", "t", "--body", "b"])).unwrap();
        assert_eq!(kind, ProposalKind::Attention);
        assert_eq!(payload, serde_json::json!({ "title": "t", "body_markdown": "b" }));
    }

    #[test]
    fn payload_for_followup_task_pins_wire_shape() {
        let (kind, payload, _) = payload_for(command_for(&[
            "followup-task",
            "--name",
            "n",
            "--description",
            "d",
            "--effort",
            "small",
            "--work-kind",
            "chore",
            "--rationale",
            "r",
        ]))
        .unwrap();
        assert_eq!(kind, ProposalKind::FollowupTask);
        assert_eq!(
            payload,
            serde_json::json!({
                "proposed_name": "n",
                "proposed_description": "d",
                "rationale": "r",
                "proposed_effort": "small",
                "proposed_work_kind": "chore",
            })
        );
    }

    #[test]
    fn payload_for_automation_outcome_produced_task_pins_wire_shape() {
        let (kind, payload, _) =
            payload_for(command_for(&["automation-outcome", "--produced-task", "task_abc"])).unwrap();
        assert_eq!(kind, ProposalKind::AutomationOutcome);
        assert_eq!(
            payload,
            serde_json::json!({ "outcome": "produced_task", "task_id": "task_abc" })
        );
    }

    #[test]
    fn payload_for_automation_outcome_skip_pins_wire_shape() {
        let (kind, payload, _) = payload_for(command_for(&[
            "automation-outcome",
            "--skip",
            "--reason",
            "repo is clean",
        ]))
        .unwrap();
        assert_eq!(kind, ProposalKind::AutomationOutcome);
        assert_eq!(
            payload,
            serde_json::json!({ "outcome": "skip", "reason": "repo is clean" })
        );
    }

    #[test]
    fn payload_for_pr_created_pins_wire_shape() {
        let (kind, payload, _) =
            payload_for(command_for(&["pr-created", "--url", "https://github.com/o/r/pull/123"])).unwrap();
        assert_eq!(kind, ProposalKind::PrCreated);
        assert_eq!(
            payload,
            serde_json::json!({ "pr_url": "https://github.com/o/r/pull/123" })
        );
    }

    #[test]
    fn payload_for_review_ingress_pins_wire_shapes() {
        let dir = tempfile::tempdir().unwrap();
        let report = dir.path().join("report.json");
        let verdict = dir.path().join("verdict.json");
        std::fs::write(
            &report,
            r#"{"batch_id":"rvb_1","pr_url":"https://github.com/o/r/pull/1","target_sha":"head_1","phase":"pre_merge","summary":"Clean.","coverage":{"files_inspected":[],"files_omitted":[],"limitations":[]},"findings":[]}"#,
        )
        .unwrap();
        std::fs::write(&verdict, r#"{"outcome":"approved"}"#).unwrap();

        let (kind, payload, _) = payload_for(command_for(&[
            "review-report",
            "--batch-id",
            "rvb_1",
            "--target-sha",
            "head_1",
            "--body-file",
            report.to_str().unwrap(),
        ]))
        .unwrap();
        assert_eq!(kind, ProposalKind::ReviewReport);
        assert_eq!(
            payload,
            serde_json::json!({"batch_id":"rvb_1","target_sha":"head_1","report":{"batch_id":"rvb_1","pr_url":"https://github.com/o/r/pull/1","target_sha":"head_1","phase":"pre_merge","summary":"Clean.","coverage":{"files_inspected":[],"files_omitted":[],"limitations":[]},"findings":[]}})
        );

        let (kind, payload, _) = payload_for(command_for(&[
            "review-verdict",
            "--batch-id",
            "rvb_1",
            "--verdict-file",
            verdict.to_str().unwrap(),
        ]))
        .unwrap();
        assert_eq!(kind, ProposalKind::ReviewVerdict);
        assert_eq!(
            payload,
            serde_json::json!({"batch_id":"rvb_1","verdict":{"outcome":"approved"}})
        );
    }

    #[test]
    fn payload_for_finding_disposition_pins_wire_shapes() {
        for disposition in [
            "rejected_premise",
            "not_reproducible",
            "already_handled",
            "scope_disposition",
        ] {
            let (kind, payload, _) = payload_for(command_for(&[
                "finding-disposition",
                "--finding",
                "f_1",
                "--disposition",
                disposition,
                "--evidence",
                "src/lib.rs:42 already guards null",
            ]))
            .unwrap();
            assert_eq!(kind, ProposalKind::FindingDisposition);
            assert_eq!(
                payload,
                serde_json::json!({
                    "finding_id": "f_1",
                    "disposition": disposition,
                    "evidence": "src/lib.rs:42 already guards null",
                })
            );
        }
    }

    #[test]
    fn payload_for_wait_parses_compact_duration() {
        let (kind, payload, _) = payload_for(command_for(&[
            "wait",
            "--reason",
            "bazel test still compiling",
            "--duration",
            "30m",
            "--waiting-on",
            "pid:12",
        ]))
        .unwrap();
        assert_eq!(kind, ProposalKind::Wait);
        assert_eq!(
            payload,
            serde_json::json!({
                "duration_secs": 1800,
                "reason": "bazel test still compiling",
                "waiting_on": "pid:12",
            })
        );
    }

    #[test]
    fn parse_wait_duration_accepts_units_and_compounds() {
        assert_eq!(parse_wait_duration_secs("90").unwrap(), 90);
        assert_eq!(parse_wait_duration_secs("30s").unwrap(), 30);
        assert_eq!(parse_wait_duration_secs("5m").unwrap(), 300);
        assert_eq!(parse_wait_duration_secs("2h").unwrap(), 7200);
        assert_eq!(parse_wait_duration_secs("1h30m").unwrap(), 5400);
        assert!(parse_wait_duration_secs("0").is_err());
        assert_eq!(parse_wait_duration_secs("2d").unwrap(), 172_800);
        assert!(parse_wait_duration_secs("").is_err());
    }

    #[test]
    fn require_run_id_rejects_empty_value() {
        // SAFETY: single-threaded test setting/removing an env var scoped to this test.
        unsafe {
            std::env::set_var("BOSS_RUN_ID", "");
        }
        let result = require_run_id();
        unsafe {
            std::env::remove_var("BOSS_RUN_ID");
        }
        assert!(matches!(result, Err(CliError::Usage(_))));
    }
}
