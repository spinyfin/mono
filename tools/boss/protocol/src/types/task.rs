//! Tasks: the status and kind vocabulary, the `Task` row itself, its
//! runtime projection, and the inputs used to create tasks and chores.

use super::attention::BlockedSignal;
use super::ci::CiFailureClassification;
use super::common::{
    EffortLevel, ReasoningMode, default_human_actor, default_priority, default_true, default_unknown_created_via,
    is_false, short_id_label,
};
use super::execution::ExecutionStatus;
use super::non_blocking_review::NonBlockingReviewRoutingSummary;
use super::project::ProjectDesignDocState;
use super::review_section::ReviewSection;
use super::work_item::WorkItemExternalRef;
use serde::{Deserialize, Serialize};

fn is_zero_i64(value: &i64) -> bool {
    *value == 0
}

/// Per-severity breakdown of findings from the selected persisted review verdict.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiReviewSeverityCounts {
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub critical: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub high: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub medium: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub low: i64,
}

/// The last reviewed commit of a PR and its verdict, sent as data so clients
/// compose the line and format the time in the viewer's locale and zone.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiReviewLastReview {
    pub reviewed_sha: String,
    /// Epoch seconds of the verdict, when recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewed_at: Option<i64>,
    /// Findings in the verdict. Absent when no verdict is recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finding_count: Option<i64>,
    /// The review gate completed clean, so any findings are non-blocking.
    #[serde(default, skip_serializing_if = "is_false")]
    pub completed_clean: bool,
}

/// Engine-authored card copy for any card with a resolved review state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct AiReviewBadge {
    pub label: String,
    pub system_image: String,
    /// Hover text. When `last_review` is set, this is only the part before
    /// that line.
    pub tooltip: String,
    /// Clients compose this into a line between `tooltip` and
    /// `tooltip_after_review`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_review: Option<AiReviewLastReview>,
    /// Hover text that follows the `last_review` line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tooltip_after_review: Option<String>,
    /// Findings from the selected persisted verdict, independent of its fix task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub findings_markdown: Option<String>,
    /// Numeric finding count when the selected verdict reported findings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finding_count: Option<u32>,
    /// Title of the revision addressing the findings, when one exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub findings_revision_title: Option<String>,
    /// Live status of that findings revision (e.g. `"running"`, `"queued"`,
    /// `"blocked"`, `"in review"`, `"done"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub findings_revision_status: Option<String>,
    /// Per-severity finding counts from the selected persisted verdict, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity_counts: Option<AiReviewSeverityCounts>,
    /// Skip gate outcome for the current head when the badge is a skip
    /// (`skipped_noop`, `skipped_cycle_cap`, `skipped_noop_clean`). Clients
    /// key off this instead of matching label copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_gate_outcome: Option<String>,
    /// Persisted routing summary for completed non-blocking review findings
    /// on the current head, carrying routed/remaining counts and destination
    /// work items (revisions and queued follow-ups).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub non_blocking_routing: Option<NonBlockingReviewRoutingSummary>,
}

impl AiReviewBadge {
    /// The hover text segment that new lines are appended to: the one after
    /// the `last_review` line when there is such a line.
    pub fn tooltip_tail_mut(&mut self) -> &mut String {
        match self.last_review {
            Some(_) => self.tooltip_after_review.get_or_insert_default(),
            None => &mut self.tooltip,
        }
    }

    pub fn push_tooltip_line(&mut self, line: &str) {
        let tail = self.tooltip_tail_mut();
        if !tail.is_empty() {
            tail.push('\n');
        }
        tail.push_str(line);
    }
}

/// Stable merge progress, independent of the copy displayed by clients.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MergePopoverStage {
    #[default]
    Unrequested,
    Requested,
    Merged,
    BaseUpdate,
    ConflictResolution,
    CiRepair,
    AiReview,
    Revision,
    GithubRetry,
    Checks,
    InQueue,
    HumanReview,
    Ended,
}

/// Complete engine-authored merge popover. Clients render these strings without
/// appending historical queue, conflict, or review diagnostics.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct MergePopoverStatus {
    #[serde(default)]
    #[builder(default)]
    pub stage: MergePopoverStage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_request: Option<super::MergeRequestEnded>,
    /// Offer a manual merge request after the earlier blocker cleared.
    #[serde(default, skip_serializing_if = "is_false")]
    pub request_merge: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repair_review: Option<super::MergeRepairReview>,
    pub summary: String,
    pub detail: String,
    /// Cards the merge is waiting on, when `detail` or `next_step` refers to
    /// them. Clients render each with its title, state and actions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub blockers: Vec<super::WaitBlockerRef>,
    /// Presentation tone: neutral, progress, pending (needs action), attention, or good.
    pub tone: String,
    /// Verbatim evidence, rendered only inside collapsed Details.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub details: Vec<String>,
    /// Who moves the merge forward from here: one of the `NEXT_ACTOR_*`
    /// values. Absent only when no step is pending on this card: the merge is
    /// finished, the status lives on another card, or no merge was requested
    /// and the item is not yet in review to take a request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_actor: Option<String>,
    /// Plain-language line saying who the merge is waiting on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_step: Option<String>,
    /// The step offered to the person as a button: one of the
    /// `MERGE_POPOVER_ACTION_*` values. Always present when `next_actor` is
    /// `"human"`, so a status that waits on a person names what to do.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// True when pressing `request_merge` retries a failed or paused conflict
    /// fix, so clients label the button accordingly without matching on prose.
    #[serde(default, skip_serializing_if = "is_false")]
    #[builder(default)]
    pub retry_conflict_fix: bool,
    /// Work-item id of the running conflict-fix revision while Boss is
    /// resolving conflicts, so clients can link directly to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_revision_id: Option<String>,
}

/// Admit an AI review of the current pull request head.
pub const MERGE_POPOVER_ACTION_START_REVIEW: &str = "start_review";
/// Request the merge (again) from the card (`MergePopoverStatus::action`).
pub const MERGE_POPOVER_ACTION_REQUEST_MERGE: &str = "request_merge";
/// Open the pull request to inspect or fix it on GitHub.
pub const MERGE_POPOVER_ACTION_OPEN_PULL_REQUEST: &str = "open_pull_request";
/// Open the in-progress revision that needs attention.
pub const MERGE_POPOVER_ACTION_OPEN_REVISION: &str = "open_revision";
/// Read the AI review findings.
pub const MERGE_POPOVER_ACTION_READ_REVIEW_FINDINGS: &str = "read_review_findings";
/// Unpark the item.
pub const MERGE_POPOVER_ACTION_UNPARK: &str = "unpark";
/// Unpark the item's project, which is what holds the item parked.
pub const MERGE_POPOVER_ACTION_UNPARK_PROJECT: &str = "unpark_project";
/// Resume paused dispatch so a queued review can start.
pub const MERGE_POPOVER_ACTION_RESUME_DISPATCH: &str = "resume_dispatch";
/// Every step a merge status can offer. Clients map each to a control.
pub const MERGE_POPOVER_ACTIONS: &[&str] = &[
    MERGE_POPOVER_ACTION_START_REVIEW,
    MERGE_POPOVER_ACTION_REQUEST_MERGE,
    MERGE_POPOVER_ACTION_OPEN_PULL_REQUEST,
    MERGE_POPOVER_ACTION_OPEN_REVISION,
    MERGE_POPOVER_ACTION_READ_REVIEW_FINDINGS,
    MERGE_POPOVER_ACTION_UNPARK,
    MERGE_POPOVER_ACTION_UNPARK_PROJECT,
    MERGE_POPOVER_ACTION_RESUME_DISPATCH,
];

/// Boss is resolving a merge conflict (`MergeBlockingState::kind`).
pub const MERGE_BLOCKING_KIND_RESOLVING_CONFLICT: &str = "resolving_conflict";
/// The bound PR currently conflicts with its base.
pub const MERGE_BLOCKING_KIND_CONFLICT: &str = "conflict";
/// A merge queue (Trunk or GitHub) evicted the PR because of a conflict.
pub const MERGE_BLOCKING_KIND_QUEUE_REJECTED_CONFLICT: &str = "queue_rejected_conflict";
/// A merge queue evicted the PR because required checks failed.
pub const MERGE_BLOCKING_KIND_QUEUE_REJECTED_CI: &str = "queue_rejected_ci";
/// Boss is fixing failing checks under a standing merge request, and no merge
/// queue rejected anything.
pub const MERGE_BLOCKING_KIND_REPAIRING_CHECKS: &str = "repairing_checks";
/// A merge queue rejected the PR for another reason (wrong base, exhausted
/// retries, submit failure, or a non-fix dequeue).
pub const MERGE_BLOCKING_KIND_QUEUE_REJECTED: &str = "queue_rejected";
/// An ended merge request still needs attention (`needs_review`, `lapsed`,
/// `invalidated`). Informational: does not move the card out of Ready.
pub const MERGE_BLOCKING_KIND_MERGE_BLOCKED: &str = "merge_blocked";
/// An ended/paused merge request where Boss is actively working on the next
/// step (e.g. a findings revision or re-review is queued/running).
pub const MERGE_BLOCKING_KIND_MERGE_PAUSED: &str = "merge_paused";

/// `tasks.blocked_reason` stamped when worker recovery gave up and parked the
/// item for a person.
pub const BLOCKED_REASON_EXECUTION_RECOVERY_FAILED: &str = "execution_recovery_failed";

/// Recorded small-overage file-count allowance for a work item (and rolled up
/// to the PR-owning chain root when a revision records one).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileCountAllowance {
    pub files: u32,
    pub limit: u32,
    pub execution_id: String,
    pub recorded_at: String,
    pub summary: String,
}

/// Engine-derived merge-blocking state for a PR card (conflicts, merge-queue
/// rejection/eviction, or blocked merge intent). Clients render this directly
/// without re-deriving from raw queue or intent states.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct MergeBlockingState {
    /// Machine key for styling. One of the `MERGE_BLOCKING_KIND_*` constants.
    pub kind: String,
    /// Compact plain-language badge label (e.g. `"Conflict"`,
    /// `"Queue rejected: conflict"`, `"Queue rejected: CI"`,
    /// `"Resolving conflict"`, `"Merge paused"`).
    pub badge_label: String,
    /// Plain-language status line for the card, replacing generic wait text.
    pub status_line: String,
    /// Plain-language tooltip explaining the blocking state.
    pub tooltip: String,
    /// Who acts next (`"boss"` or `"human"`), derived from engine state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_actor: Option<String>,
    /// Plain-language next-step line stating who acts next
    /// (`"Nothing for you to do yet: ..."` or `"Your action: ..."`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_step: Option<String>,
    /// Optional popover headline override (e.g. `"Merge paused: fixing review findings"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub popover_title: Option<String>,
    /// True when an automatic conflict-fix attempt failed or stopped and
    /// requesting merge again will retry it. Distinguishes a failed fix from a
    /// fresh queue conflict eviction without matching on prose.
    #[serde(default, skip_serializing_if = "is_false")]
    #[builder(default)]
    pub conflict_fix_failed: bool,
    /// Work-item id of the active conflict-fix revision when `kind == "resolving_conflict"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_revision_id: Option<String>,
}

impl MergeBlockingState {
    /// Queue-rejection kinds that keep a Review card out of Ready and in
    /// Blocked. Conflict, resolving, and ended-intent labels stay on the
    /// card without changing section or `ready_for_review`.
    pub fn blocks_review_progress(&self) -> bool {
        matches!(
            self.kind.as_str(),
            MERGE_BLOCKING_KIND_QUEUE_REJECTED
                | MERGE_BLOCKING_KIND_QUEUE_REJECTED_CI
                | MERGE_BLOCKING_KIND_QUEUE_REJECTED_CONFLICT
                | MERGE_BLOCKING_KIND_REPAIRING_CHECKS
        )
    }
}

/// Discriminator for the `tasks.status` column. Exhaustive match enforces
/// that every callsite handles new variants explicitly — adding a new status
/// here produces a compile error at every status-keyed branch that must
/// reason about it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    #[default]
    Todo,
    Active,
    Blocked,
    InReview,
    Done,
    Archived,
}

macro_rules! task_status_variants {
    ($($variant:ident => $str:literal),+ $(,)?) => {
        impl TaskStatus {
            /// Every persisted status, sharing the exhaustive string mapping.
            pub const ALL: &'static [TaskStatus] = &[$(TaskStatus::$variant),+];
            pub fn as_str(&self) -> &'static str {
                match self { $(Self::$variant => $str),+ }
            }
        }
    };
}

task_status_variants! {
    Todo => "todo",
    Active => "active",
    Blocked => "blocked",
    InReview => "in_review",
    Done => "done",
    Archived => "archived",
}

impl TaskStatus {
    /// True for statuses that represent terminal/closed states where no further
    /// engine action is expected.
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Done | Self::Archived)
    }

    /// True when a revision can still push commits onto its parent PR.
    /// `in_review` has already published its branch; `done` and `archived`
    /// are closed. Used by the merge-when-ready confirmation gate.
    /// The macOS app mirrors this as `WorkTask.canStillChangePR`
    /// (`app-macos/Sources/Models.swift`); update both together.
    pub fn can_still_change_pr(&self) -> bool {
        matches!(self, Self::Todo | Self::Active | Self::Blocked)
    }

    /// True for statuses that represent work in progress (engine-owned dispatch
    /// slot is live or a PR is open awaiting review).
    pub fn is_live(&self) -> bool {
        matches!(self, Self::Active | Self::InReview)
    }

    /// Board (UI) display label — the human-facing name shown on the kanban
    /// board. Distinct from [`as_str`] for the three statuses whose UI name
    /// differs from the stored name (`todo` → `backlog`, `active` → `doing`,
    /// `in_review` → `review`). Use this method at CLI display boundaries;
    /// use [`as_str`] for DB writes and wire comparisons.
    pub fn display_label(&self) -> &'static str {
        match self {
            Self::Todo => "backlog",
            Self::Active => "doing",
            Self::Blocked => "blocked",
            Self::InReview => "review",
            Self::Done => "done",
            Self::Archived => "archived",
        }
    }
}

impl std::fmt::Display for TaskStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for TaskStatus {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "todo" => Ok(Self::Todo),
            "active" => Ok(Self::Active),
            "blocked" => Ok(Self::Blocked),
            "in_review" => Ok(Self::InReview),
            "done" => Ok(Self::Done),
            "archived" => Ok(Self::Archived),
            other => Err(format!(
                "unknown task status: `{other}`; expected one of: \
                 todo, active, blocked, in_review, done, archived"
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CreateChoreInput {
    pub product_id: String,
    /// When `false`, the engine creates the chore in `todo` but does
    /// NOT spin up a `ready` execution for the auto-dispatcher to pick
    /// up. The chore stays parked until something explicitly schedules
    /// it (`bossctl work start <id>` or a kanban drag-to-Doing). Older
    /// clients that omit this field get the historical behavior
    /// (`autostart = true`).
    #[serde(default = "default_true")]
    #[builder(default = true)]
    pub autostart: bool,

    /// See [`Task::deferred`]. When `true`, the chore is filed as
    /// future/not-yet-in-scope: the engine parks it (no auto-minted
    /// `ready` execution on any path) until a human explicitly approves
    /// it. Defaults to `false`.
    #[serde(default)]
    #[builder(default)]
    pub deferred: bool,

    /// See [`Task::human_driven`]. Defaults to `false`.
    #[serde(default)]
    #[builder(default)]
    pub human_driven: bool,

    /// See [`CreateTaskInput::force_duplicate`].
    #[serde(default)]
    #[builder(default)]
    pub force_duplicate: bool,

    /// Canonical ids of work items this chore must wait on. Each id
    /// becomes a `blocks` prerequisite edge declared **atomically with
    /// the row insert**, so the chore is born `blocked` (and never
    /// dispatched) while any prerequisite is unsatisfied. This closes
    /// the create→`depend add` race: there is no window where the chore
    /// autostarts before its gate exists. The caller (CLI) is
    /// responsible for resolving short selectors to canonical ids
    /// before sending — mirrors [`AddDependencyInput`]. Cross-product
    /// edges and cycles are rejected at insert time.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub depends_on: Vec<String>,

    pub name: String,
    /// See `CreateTaskInput::created_via`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_via: Option<String>,

    pub description: Option<String>,
    /// See [`CreateTaskInput::effort_level`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_level: Option<EffortLevel>,

    /// See [`CreateTaskInput::effort_matched_rule`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_matched_rule: Option<String>,

    /// See [`CreateTaskInput::effort_reasons`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_reasons: Option<String>,

    /// See [`CreateTaskInput::model_override`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_override: Option<String>,

    /// See [`CreateTaskInput::reasoning`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ReasoningMode>,

    /// See [`CreateTaskInput::driver`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,

    /// One of `low` / `medium` / `high` / `critical`. Omitted → engine
    /// default (`medium`). `critical` is accepted only from the human
    /// caller tier — see [`Task::priority`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,

    /// Per-work-item repo override. `None` → the chore inherits from
    /// its product. Canonical remote URL form (engine canonicalises
    /// caller-supplied URLs at write time). A bare registered cube repo
    /// slug (e.g. `bduff`) is also accepted and resolved to its origin
    /// URL at write time so the stored row is always dispatchable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_remote_url: Option<String>,

    /// Optional kind override. `None` → `'chore'` (the historical default).
    /// Pass `TaskKind::Followup` when creating a review-finding follow-up
    /// task; the engine uses this to write the correct `kind` column and
    /// to store provenance in `origin_task_short_id` / `origin_pr_number`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind_override: Option<TaskKind>,

    /// Short id of the work item this chore refers back to. Written for
    /// follow-ups (`kind_override = Followup`) and for review-scope decision
    /// chores (`created_via` starting `pr_review:scope:`), which record the
    /// PR-owning work item. Unused for other plain chores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_task_short_id: Option<i64>,

    /// GitHub PR number this chore refers back to. Written for follow-ups
    /// and for review-scope decision chores. Unused for other plain chores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_pr_number: Option<i64>,
}

/// Input for `boss task create --kind investigation`. Parallel to
/// [`CreateChoreInput`] but adds `project_id` (investigation tasks
/// are product-level work items optionally scoped to a project) and
/// uses `kind = 'investigation'` on insert.
#[derive(Debug, Clone, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CreateInvestigationInput {
    pub product_id: String,
    /// See [`CreateChoreInput::autostart`].
    #[serde(default = "default_true")]
    #[builder(default = true)]
    pub autostart: bool,

    /// See [`Task::deferred`]. Defaults to `false`.
    #[serde(default)]
    #[builder(default)]
    pub deferred: bool,

    /// See [`Task::human_driven`]. Defaults to `false`.
    #[serde(default)]
    #[builder(default)]
    pub human_driven: bool,

    #[serde(default)]
    #[builder(default)]
    pub force_duplicate: bool,

    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_via: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_level: Option<EffortLevel>,

    /// See [`CreateTaskInput::effort_matched_rule`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_matched_rule: Option<String>,

    /// See [`CreateTaskInput::effort_reasons`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_reasons: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_override: Option<String>,

    /// See [`CreateTaskInput::reasoning`]. Omitted → seeded to
    /// `investigation` by [`ReasoningMode::default_for`], since
    /// `kind = investigation` is investigation-shaped by definition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ReasoningMode>,

    /// See [`CreateTaskInput::driver`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,

    /// One of `low` / `medium` / `high` / `critical`. Omitted → engine
    /// default (`medium`). `critical` is accepted only from the human
    /// caller tier — see [`Task::priority`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,

    /// Optional project scope. When set, the investigation appears
    /// under the project on the kanban. `None` → product-level only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,

    /// Per-task repo override for the investigation deliverable. `None`
    /// → resolve from product `docs_repo`, then `BOSS_USER_DOCS_REPO`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_remote_url: Option<String>,
}

/// Batch counterpart of [`CreateChoreInput`]. See
/// [`CreateManyTasksInput`] for atomicity / event semantics.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateManyChoresInput {
    pub items: Vec<CreateChoreInput>,
}

/// Batch counterpart of [`CreateTaskInput`]. Items are fully resolved
/// inputs — the CLI merges any top-level `--product` / `--project` /
/// `--no-autostart` defaults into each entry before sending. The
/// engine inserts every item in one sqlite transaction and emits one
/// `WorkItemsCreated` response carrying the full list. On any
/// per-item validation failure the entire transaction is rolled back
/// — there is no partial state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateManyTasksInput {
    pub items: Vec<CreateTaskInput>,
}

#[derive(Debug, Clone, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CreateTaskInput {
    pub product_id: String,
    pub project_id: String,
    /// See `CreateChoreInput::autostart`. Project tasks honour the
    /// same flag, but the kanban already serialises them via
    /// `waiting_dependency` so only the first incomplete task is ever
    /// `ready`. Defaults to `true`.
    #[serde(default = "default_true")]
    #[builder(default = true)]
    pub autostart: bool,

    /// See [`Task::deferred`]. Defaults to `false`.
    #[serde(default)]
    #[builder(default)]
    pub deferred: bool,

    /// See [`Task::human_driven`]. Defaults to `false`. When `true`, the
    /// row is filed as human-driven (no agent worker; close via
    /// `boss task complete --summary`).
    #[serde(default)]
    #[builder(default)]
    pub human_driven: bool,

    /// Bypass the recent-duplicate guard. When `true`, the engine skips
    /// the 60-second same-name/same-product duplicate check and inserts
    /// a second row unconditionally. Intended as a CLI escape hatch for
    /// operators who explicitly want a second task with the same name.
    #[serde(default)]
    #[builder(default)]
    pub force_duplicate: bool,

    /// Canonical ids of work items this task must wait on. See
    /// [`CreateChoreInput::depends_on`] — same atomic-gate semantics.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub depends_on: Vec<String>,

    pub name: String,
    /// Surface that filed this task — `cli`, `bossctl`, `mac_app`,
    /// `engine_auto`. Documented callers always set it explicitly;
    /// when omitted, the engine falls back to a transport-layer hint
    /// so the row is never silently labeled `unknown`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_via: Option<String>,

    pub description: Option<String>,
    /// Effort estimate. `None` → leave NULL on the row; dispatcher
    /// falls through to product / engine default per design §Q3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_level: Option<EffortLevel>,

    /// See [`Task::effort_matched_rule`]. First-class replacement for
    /// stuffing an `[effort-classification]` tag into `description`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_matched_rule: Option<String>,

    /// See [`Task::effort_reasons`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_reasons: Option<String>,

    /// Explicit model slug override. `None` → no override; dispatcher
    /// resolves per design §Q3 precedence. Stored verbatim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_override: Option<String>,

    /// What kind of thinking this work needs, independent of how big it is.
    /// Set `Investigation` when the brief requires diagnosing or designing
    /// something before any code change — that is a *capability* request, and
    /// inflating `effort_level` to reach a stronger model instead lies about
    /// the size. `None` → the engine seeds one from `kind` + `effort_level`
    /// via [`ReasoningMode::default_for`] at insert time, so the stored row
    /// always carries an explicit value. See [`Task::reasoning`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ReasoningMode>,

    /// Explicit driver override. `None` → resolve via
    /// `product.default_driver` → `"claude"`. Stored verbatim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,

    /// One of `low` / `medium` / `high` / `critical`. Omitted → engine
    /// default (`medium`), which is the right answer for the vast majority
    /// of tasks; only callers who care should set this. `critical` is
    /// accepted only from the human caller tier — see [`Task::priority`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,

    /// Per-work-item repo override. `None` → the task inherits from
    /// its product. Canonical remote URL form (engine canonicalises
    /// caller-supplied URLs at write time). A bare registered cube repo
    /// slug (e.g. `bduff`) is also accepted and resolved to its origin
    /// URL at write time so the stored row is always dispatchable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_remote_url: Option<String>,
}

/// Discriminator for the `tasks.kind` column.  Exhaustive match
/// enforces that every callsite handles new variants explicitly —
/// adding a new kind here produces a compile error at every kind-keyed
/// branch that must reason about it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    Chore,
    Design,
    /// A review-finding follow-up task created when a PR-review revision's
    /// parent PR merges before all findings are addressed. Behaviorally
    /// identical to `Chore` for dispatch/execution purposes; distinct for
    /// UI rendering and provenance tracking.
    Followup,
    Investigation,
    /// Auto-scheduled by `project_postmortem_sweep` when a project's
    /// completion signal fires (open work closes or leaves the project, or
    /// the project is marked done) and nothing else is open. Also started by
    /// `boss project postmortem`. Reviews the project's merged PRs since the
    /// last postmortem and updates the project's design doc to reflect
    /// what actually shipped. Project-scoped only (always has a
    /// `project_id`); deliverable is a doc PR against the project's
    /// existing `design_doc_*` pointer, resolved the same way a `Design`
    /// task's doc is (see `completion.rs`'s doc-link gate).
    DesignPostmortem,
    ProjectTask,
    Revision,
    Task,
}

/// Generates `TaskKind::ALL`, `TaskKind::as_str`, and `TaskKind::from_str`
/// from one variant list, so there is exactly one hand-authored place that
/// can go stale when a new `TaskKind` variant is added (instead of the
/// previous scheme, where `ALL` was a second literal that could silently
/// omit a variant while everything else still compiled and tested clean —
/// see incident postmortem-archived-fanout-2026-07-20, where
/// `design_postmortem` and `followup` were invisible on every listing
/// surface for exactly that reason).
///
/// The enforcement is real, not aspirational: `as_str`'s match below
/// expands to `match self { Self::Chore => "chore", ... }` with one arm per
/// entry in this invocation. The compiler checks that expansion for
/// exhaustiveness against the *actual* `TaskKind` enum above — if a new
/// variant is added there but not to this macro invocation, `as_str` (and
/// `from_str`) fail to compile with "non-exhaustive patterns". There is no
/// way to add a variant to the enum without also adding it here, and `ALL`
/// is built from this same list, so it cannot fall out of sync with it.
macro_rules! task_kind_variants {
    ($($variant:ident => $str:literal),+ $(,)?) => {
        impl TaskKind {
            /// Every variant, generated from the list above this macro's
            /// invocation — not a separately hand-maintained literal.
            pub const ALL: &'static [TaskKind] = &[$(TaskKind::$variant),+];

            pub fn as_str(&self) -> &'static str {
                match self {
                    $(Self::$variant => $str),+
                }
            }
        }

        impl std::str::FromStr for TaskKind {
            type Err = String;
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                match s {
                    $($str => Ok(Self::$variant),)+
                    other => Err(format!(
                        "unknown task kind: `{other}`; expected one of: {}",
                        [$($str),+].join(", ")
                    )),
                }
            }
        }
    };
}

task_kind_variants! {
    Chore => "chore",
    Design => "design",
    Followup => "followup",
    Investigation => "investigation",
    DesignPostmortem => "design_postmortem",
    ProjectTask => "project_task",
    Revision => "revision",
    Task => "task",
}

impl std::fmt::Display for TaskKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl ReasoningMode {
    /// The reasoning mode to stamp on a **newly created** row whose caller did
    /// not name one explicitly. Lives here rather than in `common.rs` because
    /// it is keyed off [`TaskKind`].
    ///
    /// This is a *seed*, not a dispatch rule: it runs once at insert time and
    /// the stored value is what the dispatcher reads afterwards, so a later
    /// `--effort` change never silently re-models the row. Rows created before
    /// the column existed keep `NULL` and are resolved by the dispatcher's
    /// legacy path instead (see `boss_engine_effort::resolve_spawn_config`) —
    /// this function is deliberately never used to fill in a `NULL` at
    /// dispatch time.
    ///
    /// Two rules, in order:
    ///
    /// 1. **Design-family kinds** (`design`, `investigation`,
    ///    `design_postmortem`) are investigation-shaped by definition: the
    ///    deliverable *is* the thinking. This mirrors the model floor the
    ///    dispatcher already applied to these kinds before the column existed.
    /// 2. **`effort = max`** seeds `Investigation` as well. `max` is
    ///    documented as the human-only escape hatch for "Claude's maximum
    ///    reasoning depth regardless of what the scope markers suggest" (see
    ///    [`EffortLevel`]) — its meaning was always about capability, not
    ///    size, so honouring it here preserves what operators who type
    ///    `--effort max` have always got. It is only a default: an explicit
    ///    `--reasoning standard` on a `max` row still wins.
    ///
    /// Everything else — the bulk of Boss's throughput — seeds `Standard`.
    pub fn default_for(kind: &TaskKind, effort_level: Option<EffortLevel>) -> ReasoningMode {
        let design_family = matches!(
            kind,
            TaskKind::Design | TaskKind::Investigation | TaskKind::DesignPostmortem
        );
        if design_family || effort_level == Some(EffortLevel::Max) {
            ReasoningMode::Investigation
        } else {
            ReasoningMode::Standard
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct Task {
    pub id: String,
    /// Derived from the task's single open question; absent after answer or withdrawal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operator_question: Option<super::OperatorQuestionView>,
    /// Per-product short id allocated at insert time. Always `Some` after the
    /// schema migration runs; `None` only on rows predating it (which the
    /// migration backfills, so in practice this is never `None` at runtime).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short_id: Option<i64>,

    pub product_id: String,
    /// When `false`, the engine's auto-dispatcher will not turn this
    /// work item into a `ready` execution while it sits in `todo`.
    /// Existing rows from before this column was introduced default
    /// to `true` so legacy callers keep their old auto-start behavior.
    #[serde(default = "default_true")]
    #[builder(default = true)]
    pub autostart: bool,

    /// Durable classification marking this work item as **deferred /
    /// future scope** — filed now but explicitly not yet in scope to run.
    ///
    /// Distinct from [`autostart`](Self::autostart) (a one-shot
    /// dispatch-*timing* pause) and from `status` (lifecycle position): a
    /// deferred item is still auto-unblocked and made schedulable by the
    /// dependency cascade — it reaches `todo` and stays visible on the
    /// board — but the engine never *mints a `ready` execution* for it on
    /// any automatic path (normal reconcile, dependency auto-unblock, or
    /// automation retry). It becomes eligible only when a human explicitly
    /// approves it: an explicit `RequestExecution` (`bossctl work start` /
    /// a kanban drag-to-Doing) clears this flag as the approval, mirroring
    /// `autostart`'s single-shot clear, and `boss task update --deferred
    /// false` clears it directly. Existing rows from before this column
    /// was introduced default to `false`.
    ///
    /// Not to be confused with the transient `deferred_scope` *attention*
    /// item (the AI `[deferred-scope]` marker) — that is per-execution
    /// telemetry; this is a durable per-row property.
    #[serde(default)]
    #[builder(default)]
    pub deferred: bool,

    /// When `true`, this work item is **human-driven**: a person performs
    /// (or judges) the work, and no agent worker may close it out.
    ///
    /// Orthogonal to [`Task::kind`] (the deliverable axis). A human-driven
    /// row may still be a `project_task`, `chore`, or `investigation` —
    /// the kind describes *what* the deliverable is; this flag describes
    /// *who* does the work.
    ///
    /// Semantics:
    /// - Still schedulable: the row can sit in Doing (`status = active`)
    ///   and occupy a lane as "someone is on this".
    /// - Never auto-dispatched: the engine never mints a `ready` execution
    ///   and refuses `RequestExecution` / drag-to-Doing auto-spawn.
    /// - Never auto-completed: worker Stop, PR merge, and completion gates
    ///   do not move the row out of Doing. Only an explicit human close
    ///   (`boss task complete --summary …`) does.
    /// - Idle/ghost-active detectors skip the row while it sits in Doing
    ///   by design (often for days).
    ///
    /// Existing rows default to `false`. Distinct from [`autostart`]
    /// (dispatch timing) and [`deferred`] (future-scope parking).
    #[serde(default)]
    #[builder(default)]
    pub human_driven: bool,

    /// Coordinator-set escalation for a complex `kind = design` row. This is
    /// the driver's reasoning-effort setting, not the work-size
    /// [`EffortLevel`], and defaults to `false`. The engine rejects it for
    /// every non-design kind, including `design_postmortem`.
    #[serde(default)]
    #[builder(default)]
    pub design_reasoning_effort_xhigh: bool,

    /// Prose outcome supplied by the human at close time via
    /// `boss task complete --summary`. `None` until the row is closed
    /// through that ritual (or an older path that never set it). Cleared
    /// if the row is reopened out of a terminal status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_summary: Option<String>,

    /// Every active block reason currently in flight on this work
    /// item — the multi-signal companion to the scalar
    /// `blocked_reason` cache. Mirrors the `task_blocked_signals`
    /// side table. Empty when the row is not blocked. The scalar
    /// `blocked_reason` / `blocked_attempt_id` fields above remain the
    /// denormalised "primary reason" cache for UI rendering and resolve
    /// to the highest-priority entry in this list per the design's
    /// §Q2 priority order. Existing rows from before this column was
    /// introduced default to an empty list.
    #[serde(default)]
    #[builder(default)]
    pub blocked_signals: Vec<BlockedSignal>,

    /// Number of CI fix attempts the engine has already consumed for
    /// the current cycle. Reset to 0 when the parent transitions back
    /// to `in_review` after a successful auto-fix (or when the user
    /// runs `boss engine ci retry`). Only `attempt_kind = 'fix'`
    /// attempts that progressed past the worker's go/no-go decision
    /// count. Existing rows from before this column was introduced
    /// default to 0.
    #[serde(default)]
    #[builder(default)]
    pub ci_attempts_used: i64,

    pub created_at: String,
    /// The surface that filed this row — `cli`, `bossctl`, `mac_app`,
    /// `engine_auto`, or `unknown`. Stamped at insert time and never
    /// rewritten. `unknown` only appears on rows that predate this
    /// column (the migration default); fresh writes always carry one
    /// of the other values.
    #[serde(default = "default_unknown_created_via")]
    #[builder(default = default_unknown_created_via())]
    pub created_via: String,

    pub description: String,
    /// `true` when any descendant revision task in the chain can still change
    /// the PR (`todo`, `active` or `blocked`), or has a queued/dispatched/live
    /// revision writer despite retaining its published `in_review` status.
    /// Read-only reviews do not count. Derived projection, not stored. Only
    /// meaningful on chain-root tasks that carry a `pr_url`.
    #[serde(default, skip_serializing_if = "is_false")]
    #[builder(default)]
    pub has_in_progress_revision: bool,

    /// Current queued and running revision work, authored by the engine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_revision_work: Option<String>,

    /// `true` when `has_in_progress_revision` is set and every open
    /// descendant revision is `blocked`, with no queued/dispatched/live writer.
    /// Lets the card render the badge as "blocked" rather than as running work.
    /// Derived projection, not stored; always `false` when
    /// `has_in_progress_revision` is `false`.
    #[serde(default, skip_serializing_if = "is_false")]
    #[builder(default)]
    pub in_revision_blocked_only: bool,

    /// Engine-authored status/reason summary for open descendant revisions on a
    /// chain-root task (`has_in_progress_revision == true`). Names the concrete
    /// wait/block reason (including gating dependency title, PR link, and PR
    /// state) or explicitly reports `"reason unknown"` when unrecorded. Derived
    /// projection, not stored. Boxed to keep `Task` and async frames holding it
    /// within the default thread stack budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[builder(into)]
    pub in_progress_revision_status: Option<Box<StatusReasonSummary>>,

    /// Engine-authored concrete explanation for a `status == "blocked"` item
    /// (naming gating dependencies with title/PR/state, known block causes, or
    /// explicitly reporting `"reason unknown"` when unrecorded). Derived
    /// projection, not stored. Boxed to keep `Task` and async frames holding it
    /// within the default thread stack budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[builder(into)]
    pub blocked_status_summary: Option<Box<StatusReasonSummary>>,

    /// `true` when at least one non-blocked (`todo` or `active`) descendant
    /// revision in the chain has structured CI-fix intent (an engine-triggered
    /// `ci-fix:*` revision or a human-filed CI-fix revision) whose targeted
    /// PR head / attempt matches the chain root's current failure. Unrelated
    /// revisions — including unrelated human-filed revisions as well as
    /// automated PR review, merge-conflict, and comment-triggered revisions —
    /// and revisions targeting a different head or ended/superseded attempt
    /// leave this `false` so the card's CI indicator never masks a current CI
    /// failure or ended automatic repair as "repair in progress". Derived
    /// projection, not stored; always `false` when `has_in_progress_revision`
    /// is `false`.
    #[serde(default, skip_serializing_if = "is_false")]
    #[builder(default)]
    pub has_in_progress_ci_fix_revision: bool,

    /// Set while the run delivered this PR ahead of CI and the item waits for
    /// required checks: `waiting` while they run, `failed` once they have
    /// failed and a fix is due, or `failed_needs_attention` when no automatic
    /// repair will start (opt-out label, disabled `auto_pr_maintenance`, or
    /// an active conflict resolution). Derived at read time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ci_continuation: Option<String>,

    /// `true` when this row's own `work_attachments` (or, for a chain-root
    /// task, any direct revision child's own attachments) are non-empty.
    /// Derived projection, not stored — gates the kanban card's screenshot
    /// affordance so it never issues a per-card query. A revision's row
    /// reflects only its own attachments; it has no revisions of its own to
    /// roll up.
    #[serde(default, skip_serializing_if = "is_false")]
    #[builder(default)]
    pub has_attachments: bool,

    pub kind: TaskKind,
    /// Who made the most recent status change — `'human'`, `'boss'`,
    /// `'engine'`, or `'progression'`. See `Project.last_status_actor` for
    /// full semantics and [`StatusActor`] for the parsed vocabulary.
    #[serde(default = "default_human_actor")]
    #[builder(default = default_human_actor())]
    pub last_status_actor: String,

    pub name: String,
    /// One of `low` / `medium` / `high` / `critical`. The first three
    /// mirror `Project.priority` exactly so kanban surfaces can render
    /// every work-item kind with the same vocabulary. Existing rows from
    /// before this column was introduced default to `medium`.
    ///
    /// `critical` is the human owner's escape hatch above `high`: the
    /// engine accepts a raise to `critical` only from the human caller
    /// tier (never from the coordinator session, a worker, an engine
    /// sweep, or an automation), and a critical item is
    /// dispatched ahead of every non-critical item, is not held by the
    /// interactive concurrency cap, and still dispatches under an
    /// operator dispatch pause. Lowering from `critical` is an ordinary
    /// priority change. Provenance of the raise is in
    /// [`Self::critical_set_by`] / [`Self::critical_set_at`].
    #[serde(default = "default_priority")]
    #[builder(default = default_priority())]
    pub priority: String,

    /// Who raised this row to `critical` — the resolved caller tier
    /// (`"human"`). `None` unless [`Self::priority`] is currently
    /// `critical`; cleared when the row is lowered again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub critical_set_by: Option<String>,

    /// When this row was raised to `critical`. Same lifetime as
    /// [`Self::critical_set_by`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub critical_set_at: Option<String>,

    /// When the owner parked this row (epoch seconds, decimal string).
    /// `None` → not parked. Parking is orthogonal to [`Self::status`]: a
    /// parked row keeps its lifecycle position, leaves the default board,
    /// and is skipped by automatic dispatch and upkeep until un-parked.
    /// `parked_at IS NOT NULL` is the single load-bearing fact; the three
    /// fields below are provenance. A row can also be *effectively* parked
    /// without carrying this stamp (its project is parked, or its revision
    /// chain root is) — the engine's `is_parked` predicate is the authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parked_at: Option<String>,

    /// Status actor that parked the row (`human` or `boss`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parked_by: Option<String>,

    /// Optional free text from the owner explaining the park.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parked_reason: Option<String>,

    /// How the stamp got here: [`PARKED_VIA_DIRECT`] (the row itself was
    /// parked) or `project:<project_id>` (its project's park cascaded onto
    /// it; see [`parked_via_project`]). Un-parking a project clears only the
    /// rows whose stamp names that project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parked_via: Option<String>,

    /// When the engine will un-park this row (epoch seconds, decimal string,
    /// UTC). Only ever set on a row parked directly; `None` for a park with no
    /// date and for every unparked row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parked_until: Option<String>,

    pub status: TaskStatus,
    pub updated_at: String,

    /// Stable machine-readable mechanism that archived this row, e.g.
    /// `"revision_parent_close_sweep"` or `"ci_watch_supersession"`.
    /// Human `task update` archives carry `"manual_status_change"`; a
    /// Boss-worker archive carries `"boss_status_change"`. The actor is
    /// retained in [`Self::last_status_actor`]. `None` for
    /// non-archived rows and legacy rows whose archival predates
    /// provenance capture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_by: Option<String>,

    /// Timestamp of the transition into `status = 'archived'`, distinct from
    /// the row's general-purpose [`Self::updated_at`] timestamp. `None` for
    /// non-archived rows and legacy rows whose archival predates provenance
    /// capture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<String>,

    /// Human-readable, actionable condition that caused archival, e.g.
    /// `"parent PR merged: revision moot (created_via=merge-conflict:crz_123)"`
    /// or `"superseded: merge-conflict resolution pre-empts CI-fix for the
    /// same PR"`. Automated archival always records a non-empty reason.
    /// Manual archival has no required free-text reason, but still records
    /// [`Self::archived_by`], [`Self::archived_at`], and
    /// [`Self::last_status_actor`]. All three archival fields are cleared
    /// whenever the row leaves `archived`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_reason: Option<String>,

    /// Soft FK to the attempt row currently trying to clear the block —
    /// `conflict_resolutions.id` when `blocked_reason = 'merge_conflict'`,
    /// the review-iteration table's id when `blocked_reason = 'review_feedback'`,
    /// etc. `None` for `'dependency'` (the prereqs are queried via
    /// `work_item_dependencies` instead) and for any block without an
    /// engine-managed attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_attempt_id: Option<String>,

    /// When `status = 'blocked'`, an open-ended discriminator
    /// explaining *why*. Documented values: `'dependency'` (gated by a
    /// `work_item_dependencies` prereq), `'merge_conflict'` (an
    /// `in_review` PR's branch conflicts with `main`), `'review_feedback'`
    /// (a reviewer requested changes), `'ci_failure'` / `'ci_failure_exhausted'`
    /// (CI on the PR went red). `None` for non-`blocked` rows and for
    /// legacy `blocked` rows whose reason wasn't tracked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,

    /// Long-form, verbatim explanation of `blocked_reason` — never
    /// title-cased or truncated, rendered as a tooltip on the
    /// `blocked_reason` pill. `blocked_reason` stays a short label (title-cased,
    /// pill-rendered, length-limited); this field is where the prose goes.
    /// `None` when there is nothing beyond the label — the tooltip then falls
    /// back to showing the untruncated `blocked_reason` instead. Cleared
    /// whenever `blocked_reason` is cleared (a detail can't outlive its
    /// label). Not length-limited: this is precisely the field an
    /// over-long `blocked_reason` should be redirected to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_detail: Option<String>,

    /// Per-PR override of the CI auto-fix attempt budget. `None` →
    /// inherit the product default (`products.ci_attempt_budget`,
    /// default 3). `Some(0)` means "notify only" (no auto-fix on this
    /// PR). See `merge-conflict-handling-in-review.md` §Q3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ci_attempt_budget: Option<i64>,

    /// Structured detail for the CI indicator tooltip. JSON-encoded list of
    /// objects with `name` and `conclusion` keys, one per failing required
    /// check. `None` when `ci_required_state` is not `"fail"` or when no
    /// detail is available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ci_required_detail: Option<String>,

    /// Aggregate state of required CI checks at last poll. Three terminal
    /// values: `"in_progress"` (at least one required check is still
    /// running), `"success"` (all required checks passed), `"fail"` (at
    /// least one required check failed). `"unknown"` means the repo has no
    /// branch protection or the first poll hasn't run yet. `None` until the
    /// merge poller has performed at least one successful probe. Only
    /// meaningful when `status = "in_review"` and `pr_url` is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ci_required_state: Option<String>,

    /// Unix epoch seconds (decimal string) at which this task last
    /// transitioned into a terminal status (`done` or `archived`). Set once
    /// on transition; cleared when the task is
    /// re-opened. `None` for non-terminal rows. Existing terminal rows
    /// are backfilled with `created_at` by `migrate_tasks_completed_at`
    /// (NOT `updated_at`, which is re-stamped by any mutation).
    ///
    /// The kanban Done-lane date bucketing groups by this field so a
    /// bulk mutation that re-stamps `updated_at` on many done rows does
    /// not mis-count them as completed today.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<String>,

    pub deleted_at: Option<String>,
    /// Effort estimate for the work item. `None` means "no level set;
    /// dispatcher falls through to product / engine default per design
    /// §Q3." Set by the coordinator's heuristic at creation, or by an
    /// explicit `--effort` flag on `boss task/chore create|edit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_level: Option<EffortLevel>,

    /// Which §Q4 heuristic rule produced [`Self::effort_level`] when the
    /// level was derived by the coordinator/Planner (e.g.
    /// `"rule 3 (multi-subsystem)"`). `None` when the level was hand-set
    /// via `--effort` with no provenance, or when no level is set.
    ///
    /// First-class replacement for the free-text `[effort-classification]
    /// matched-rule=\`…\`` tag that used to be stuffed into
    /// [`Self::description`] — stuffing raced autostart (a follow-up
    /// description update after create re-probed a live worker). Presence
    /// of this field (or a legacy audit tag still sitting in `description`
    /// on pre-migration rows) is how `effort_is_hand_set` tells heuristic
    /// levels apart from hand-set ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_matched_rule: Option<String>,

    /// Short free-text reasons summary for the effort classification
    /// (e.g. `"names protocol types + engine core surfaces"`). Companion
    /// to [`Self::effort_matched_rule`]; `None` when the level was
    /// hand-set or never classified. First-class replacement for the
    /// free-text `reasons="…"` half of the `[effort-classification]` tag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_reasons: Option<String>,

    /// Stable pointer to the upstream tracker issue linked to this work item.
    /// `None` when no external tracker binding exists. Populated by the
    /// reconciler on import or manual link; cleared (with `unbound_at` set)
    /// when the upstream item leaves the product's configured scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_ref: Option<WorkItemExternalRef>,

    /// Merge-queue / auto-merge state at last poll. `Some("queued")` when
    /// the PR is currently in GitHub's merge queue; `Some("auto_merge_enabled")`
    /// when GitHub auto-merge is armed (the "Merge When Ready" request is
    /// still waiting on required checks, or the repo has no merge queue at
    /// all) but the PR hasn't reached a queue; `None` when neither. Either
    /// `Some` value moves the task into the macOS kanban's "Merging"
    /// section (rendered above "Today" in the Done column) — the task's
    /// own `status` stays `"in_review"` the whole time, so a drop-out (the
    /// PR leaves the queue/auto-merge without merging) needs no special
    /// transition: this field just reverts to `None` on the next poll and
    /// the task falls back to rendering under Review. It is also forced to
    /// `None` (regardless of what GitHub still reports) whenever the same
    /// poll observes `ci_required_state == "fail"` while this field was
    /// `Some("auto_merge_enabled")` (mono#2023): GitHub keeps
    /// auto-merge armed on red required checks — that's what "merge when
    /// ready" means — so without this override a card can sit in Merging
    /// with a simultaneous red CI chip. This override is deliberately
    /// scoped to the `auto_merge_enabled` bucket only — a `Some("queued")`
    /// row is left untouched by a failing check, per the invariant
    /// documented on `renumber_merge_queue`. GitHub's own arming is left
    /// untouched; the demotion is purely this field, and it lifts
    /// automatically on the next poll once CI reads
    /// `"success"`/`"in_progress"` again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_queue_state: Option<String>,

    /// Structured sub-state for the merge-queue/auto-merge indicator,
    /// JSON-encoded as `{"position": <i64>, "state": "<GitHub
    /// mergeQueueEntry.state>", "enqueued_at": "<RFC3339>", "section_order":
    /// <i64>}`. `Some` whenever `merge_queue_state` is `Some`; cleared
    /// (`None`) the moment the probe no longer sees a `mergeQueueEntry` or
    /// an armed `autoMergeRequest` for the PR (merged, or dropped out), or
    /// whenever `merge_queue_state` is cleared by the `auto_merge_enabled`
    /// CI-fail override described on that field's doc comment.
    /// `state` is GitHub's raw `mergeQueueEntry.state` enum value
    /// (`AWAITING_CHECKS`, `MERGEABLE`, `LOCKED`, `QUEUED`, `UNMERGEABLE`) —
    /// `None` while `merge_queue_state == Some("auto_merge_enabled")`, since
    /// that state has no queue entry. The client maps `state` to display
    /// text; `position` and `enqueued_at` are omitted from the JSON when
    /// GitHub didn't report them. `section_order` is the engine-computed
    /// sort key for the Merging section — ascending order matches the real
    /// merge-queue order, with `auto_merge_enabled` cards (no queue
    /// position) always sorting below every queued card; the client
    /// renders it as-is rather than deriving its own ordering rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_queue_detail: Option<String>,

    /// The standing merge request for this card's PR, when one says something
    /// about the card: a request that still stands (including through a failed
    /// merge attempt and the automatic fix that follows it), or one that ended
    /// with the card back in review and a reason the reader should see.
    /// `None` when no merge was requested, and once the card has merged, left
    /// review or been bound to another PR.
    ///
    /// Read from the engine's merge-intent record, not from a `tasks` column,
    /// and only on the single-item and board reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_intent: Option<crate::MergeIntent>,

    /// Raw GitHub mergeability at last poll, independent of CI/review/merge-
    /// queue state. One of `"mergeable"` (GitHub's `mergeable=MERGEABLE`),
    /// `"conflicting"` (`mergeable=CONFLICTING` — the PR cannot be merged as
    /// its head currently stands), or `"unknown"` (GitHub is still computing
    /// mergeability, typically right after a base-branch move). `None` until
    /// the merge poller has performed at least one successful probe on an
    /// open PR.
    ///
    /// This is the only mergeability-derived signal on `Task` — unlike
    /// `ci_required_state`, it says nothing about CI. A card can be
    /// `merge_queue_state = Some("auto_merge_enabled")` (CI passing, auto-merge
    /// armed) while this reads `"conflicting"`: that combination means "GitHub
    /// will merge the moment the conflict clears," not "safe to merge now,"
    /// and client badge logic must check both before claiming mergeability
    /// (mono#2303 — a card previously rendered a green "mergeable"
    /// checkmark derived from CI alone while GitHub reported the PR
    /// CONFLICTING).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_mergeable_state: Option<String>,

    /// Open conflict deferral, independent of review progress. Resolution starts on merge request.
    #[serde(default)]
    #[builder(default)]
    pub conflict_resolution_deferred: bool,

    /// The engine stopped this item on its own (turned off autostart, or
    /// abandoned a never-started execution without replacing it) and no
    /// human has acknowledged it. A previous finished run does not hide a
    /// later stop. A derived projection from the `task_status_audit` ledger,
    /// not a stored column: it clears when a later run starts, when an
    /// execution is queued again, or when
    /// [`WorkItemPatch::acknowledge_auto_stop_through`] covers it, and
    /// survives status changes in between.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_stop_notice: Option<AutoStopNotice>,

    /// Explicit model slug override. `None` → resolve via the design's
    /// Q3 precedence (effort default → product default → engine default).
    /// Stored verbatim — the engine does not validate the slug.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_override: Option<String>,

    /// Engine-computed Navigator Work-view projection: the section, ordering
    /// and reason of the row this task belongs to. A derived projection, not a
    /// stored column, populated by the same assembly (and incremental refresh)
    /// as the Kanban fields; absent for work the Work view excludes
    /// (automation-owned tasks) and from engines that predate it. Boxed so the
    /// card stays small: `Task` is held by value throughout the engine, and an
    /// inline projection is several hundred bytes on every copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub navigator: Option<Box<super::NavigatorProjection>>,

    /// What *kind of thinking* this work item needs, independent of how big
    /// it is (`effort_level`). See [`ReasoningMode`].
    ///
    /// `None` means the row was never classified — every row created before
    /// this column existed, plus any insert path that does not seed it. Those
    /// rows keep their pre-existing dispatch behaviour: the dispatcher falls
    /// through to the design-family kind floor and then the effort-level
    /// table, exactly as it did before. New rows are seeded at insert time by
    /// [`ReasoningMode::default_for`] or by an explicit `--reasoning` flag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ReasoningMode>,

    /// Explicit agent driver override. `None` → resolve via
    /// `product.default_driver` → engine default (`"claude"`).
    /// Stored verbatim (design §Mix-and-match).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,

    pub ordinal: Option<i64>,
    /// Soft FK to the `tasks.id` whose PR this revision targets. `None`
    /// for every non-`revision` row. Required (app-enforced) when
    /// `kind = 'revision'`; never set by `ALTER TABLE … ADD COLUMN`
    /// backfill, so pre-revision rows carry `NULL` as expected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_task_id: Option<String>,

    /// RFC 3339 timestamp of the most recent successful poll that wrote
    /// `ci_required_state` / `review_required_state`. `None` until the first
    /// probe completes. The UI uses this to render "last checked: N ago".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_state_polled_at: Option<String>,

    pub pr_url: Option<String>,
    pub project_id: Option<String>,
    /// Per-work-item repo override. `None` → inherit from the parent
    /// `Product.repo_remote_url`. Stored as a canonical remote URL
    /// (e.g. `git@github.com:myorg/repo.git` or
    /// `https://github.com/myorg/repo.git`); short-name display is
    /// derived on the client.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_remote_url: Option<String>,

    /// Current lifecycle of this task's PR review-guide series, one of
    /// `"idle"` / `"queued"` / `"ready"` / `"failed"` — see
    /// `tools/boss/docs/designs/automatic-pr-review-guides.md`. `None` when
    /// no series has been captured for this task's PR yet (including every
    /// non-root/non-PR row: a series is always keyed by the chain-root
    /// task id). Independent of `ci_required_state` / `review_required_state`
    /// / merge readiness (design invariant #6) — this says nothing about
    /// whether the PR is approved or mergeable, only whether an explanation
    /// is available. `"queued"` means awaiting execution binding;
    /// `"generating"` means an attempt has bound to an execution. Both render
    /// as indeterminate progress while preserving any readable version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_guide_lifecycle: Option<String>,

    /// The series' currently readable guide version id, if any — pass to
    /// `GetReviewGuideContent` to fetch its Markdown. `Some` even while
    /// `review_guide_lifecycle` is `"queued"`, `"generating"`, or `"failed"`: an older
    /// version can remain open/readable while a refresh is in flight or
    /// has failed (design's "Job state and concurrency" table). `None`
    /// until the first guide for this PR has ever published.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_guide_readable_version_id: Option<String>,

    /// The series' current `selected_comparison_id`. The long-lived viewer
    /// pins whatever version the user opened, which may lag the readable
    /// pointer; comparing that version's own `comparison_id` against this
    /// field is how the viewer derives *displayed* source-staleness (the
    /// `review_guide_stale_source` flag is computed only for the current
    /// readable version). `None` until a series exists for this root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_guide_selected_comparison_id: Option<String>,

    /// `true` when `review_guide_readable_version_id` was generated against
    /// a source comparison that is no longer the series' current one — i.e.
    /// the PR's head genuinely moved since that version was produced, not
    /// merely a same-comparison prompt/prose retry. Distinguishes "this
    /// guide covers an older revision" (source staleness) from "Explanation
    /// refresh failed" (a retry of the same source failed) per the design's
    /// "Review card and viewer" section — lifecycle plus the presence of a
    /// readable version id cannot tell those apart on their own. `None`
    /// until a readable version exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_guide_stale_source: Option<bool>,
    /// Engine-rendered incremental update status, scoped to this PR.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_guide_update_status: Option<String>,

    /// Engine-recorded reason the series is `"failed"`, taken from the
    /// latest failed attempt's `error` (the pre-start / spawn / generation
    /// text, not a client-inferred label). `None` when lifecycle is not
    /// `"failed"` or the attempt stored no error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_guide_error: Option<String>,

    /// Whether this root card is eligible for automatic review-guide generation.
    /// With the file-based rule enabled, only a captured comparison containing
    /// exclusively Markdown changes is skipped. Revisions never own a series.
    /// Clients use this projection instead of inferring eligibility from kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_guide_eligible: Option<bool>,

    /// Human-readable automatic skip reason for a bound PR without a readable
    /// guide. An explicit Generate request may override the automatic rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_guide_skip_reason: Option<String>,

    /// Reviewer names for the review indicator tooltip. JSON-encoded list of
    /// login strings. For `"approved"`: the approving reviewers. For
    /// `"changes_requested"`: the requesting reviewers. `None` otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_required_detail: Option<String>,

    /// State of required-review gating at last poll. Values:
    /// `"required"` (awaiting at least one required review),
    /// `"approved"` (all required reviews approved),
    /// `"changes_requested"` (at least one reviewer requested changes),
    /// `"unknown"` (review state could not be determined). `None` until the
    /// merge poller has performed at least one successful probe. Only
    /// meaningful when `status = "in_review"` and `pr_url` is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_required_state: Option<String>,

    /// How many automated reviewer passes have completed for this PR.
    /// Starts at 0; incremented after each `pr_review` execution finishes.
    /// The engine skips enqueueing a new reviewer pass when this value
    /// reaches `max_review_cycles` (config knob; default 3). Only
    /// meaningful on tasks that carry a `pr_url`.
    #[serde(default)]
    #[builder(default)]
    pub review_cycle: i64,

    /// HEAD SHA of the PR at the time the most recent reviewer pass
    /// completed. Used by the no-op skip gate
    /// to detect pure rebases and skip re-review when nothing meaningful
    /// changed since the last pass. `None` until at least one reviewer
    /// pass has finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_reviewed_sha: Option<String>,

    /// Denormalised PR URL of the chain-root task for fast revision-card
    /// rendering. `None` for non-revision rows and for revisions whose chain
    /// root has no PR yet (rare — the create gate normally blocks that).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_parent_pr_url: Option<String>,

    /// Engine-computed R-number for revision tasks. 1-based, chain-root-scoped,
    /// creation-ordered: the N-th revision filed against a given chain root
    /// gets `revision_seq = N`. `None` for every non-`revision` row. This is
    /// a derived projection — not a stored column — computed fresh on every
    /// `get_work_tree` call so deletions and soft-deletes stay consistent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_seq: Option<i64>,

    /// FK to the `automations.id` that produced this task via the triage
    /// phase. `None` for every task not produced by an automation. When set:
    /// (1) links the task back to its automation for per-automation task
    /// listing, (2) drives backlog/kanban exclusion, (3) routes the
    /// execution to the automations pool, (4) is the denominator for the
    /// automation's open-task limit. `None` on all pre-automation rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_automation_id: Option<String>,

    /// True while a reviewer is running for this task, or a held revision's
    /// started review batch is awaiting reviewers, consolidation or verdict apply.
    /// First admission to the review pool remains queued. Derived by the engine
    /// together with Doing membership so the card explains the entire hold.
    #[serde(default, skip_serializing_if = "is_false")]
    #[builder(default)]
    pub ai_reviewing: bool,

    /// The revision is represented by its parent card and has no standalone board card.
    #[serde(default, skip_serializing_if = "is_false")]
    #[builder(default)]
    pub board_folded_revision: bool,

    /// Which stage of the AI review cycle this is: `"reviewers"` (the
    /// parallel reviewers) or `"consolidation"` (the agent merging their
    /// findings into one review), or `"applying"` (verdict application), using
    /// [`crate::ReviewStage::as_str`]. Set
    /// only while `ai_reviewing` is true; a derived projection, not a stored
    /// column. Clients render it and never infer it themselves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ai_review_stage: Option<String>,

    /// Engine-resolved AI review for the PR owner's current observed head.
    /// States: reviewing, review_queued, not_reviewed, reviewed_with_findings,
    /// reviewed_all_clear, reviewed_clean_pending, review_not_required.
    /// A clean current-head verdict is green only when CI passes, the PR is
    /// mergeable, and no implementation or revision is pending. Otherwise reviewed_clean_pending
    /// preserves the clean AI result without implying readiness.
    /// None means the card has no applicable review state. Historical verdicts
    /// for another SHA never establish the outcome of the current head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ai_review_state: Option<String>,

    /// Review-lane presentation derived by the engine, including review history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ai_review_badge: Option<Box<AiReviewBadge>>,

    /// The revision task that carries the review comments for
    /// `ai_review_state == "reviewed_with_findings"`, when one was
    /// successfully created. `None` for every other `ai_review_state`
    /// value, and also `None` for `"reviewed_with_findings"` itself when the
    /// findings were computed but revision creation failed (parent PR
    /// merged/closed between review and revision-create) — there is nothing
    /// to reveal in that case.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ai_review_findings_revision_id: Option<String>,

    /// `true` when this is a Review-lane card waiting on *the operator* and
    /// nothing else — it could be reviewed and merged right now. All of:
    /// `status == "in_review"` with a `pr_url` set, `blocked_reason` is
    /// `None` (no blocked pill / merge-conflict lock), `has_in_progress_revision`
    /// is `false` (no `in revision` badge), `ci_required_state ==
    /// Some("success")` (a still-running or unknown CI state is NOT ready —
    /// there is nothing to merge yet), and `pr_mergeable_state ==
    /// Some("mergeable")` (not conflicting with the base branch).
    ///
    /// This is a derived projection set by the engine's `get_work_tree`
    /// path (not a stored DB column), computed straight from the same
    /// polled PR facts (`ci_required_state`, `pr_mergeable_state`) that
    /// back the CI/mergeability indicators — deliberately NOT derived from
    /// `blocked_reason`/`status` alone, which only reflect the last
    /// reconciliation pass over those facts and can lag a fresher poll.
    /// Because those facts are themselves refreshed by the periodic merge
    /// poller (`merge_poller::sweep`), this field can be stale by up to one
    /// poll interval — the same staleness window every other PR-state
    /// affordance on the card already has.
    #[serde(default, skip_serializing_if = "is_false")]
    #[builder(default)]
    pub ready_for_review: bool,

    /// The labelled Review-column section this card is grouped under:
    /// `ready` / `in_revision` / `ai_review` / `pending` / `blocked`. `None`
    /// for a row that is not a Review-lane card.
    ///
    /// A derived projection set by the engine's `get_work_tree` path (not a
    /// stored DB column), resolved after `ready_for_review`,
    /// `conflict_resolution_deferred`, `has_in_progress_revision` and
    /// `ai_review_state` because it reads all of them. Each card lands in
    /// exactly one section by first match, in the order owner review, named block, in revision,
    /// AI review, ready, pending — see `classify_review_section` in the engine
    /// for the rule and why it is in that order.
    ///
    /// Always serialized — as `null` for a non-Review row — unlike the other
    /// derived projections. The macOS client uses the key's presence to tell
    /// an engine that predates the field (key absent: the client may fall
    /// back) from a section-aware engine that sent a Review card with no
    /// section (key `null`: a defect the client reports rather than hides).
    #[serde(default)]
    pub review_section: Option<ReviewSection>,

    /// GitHub's `updatedAt` for this card's bound PR (RFC 3339), as of the
    /// merge poller's last probe. `None` until a probe has reported one, or
    /// when the row has no PR. Read by the macOS client, together with
    /// `updated_at`, to order the Review column's Pending section by most
    /// recent activity. Unlike `pr_state_polled_at` it moves only when the PR
    /// itself changes, not on every poll.
    ///
    /// Populated from the `tasks.pr_updated_at` column by the engine's
    /// `attach_pr_updated_at` on the `get_work_tree` path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_updated_at: Option<String>,

    /// Visible Review-card action and blocking facts, computed with the section.
    /// Owner review requests precede any concurrent CI or revision failures.
    /// Every Blocked section has a nonempty reason explaining what clears it;
    /// clients show the full text in details without reconstructing it from badges.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_blocked_reason: Option<String>,

    /// Compact card subtitle for Review or blocked cards; full explanations remain
    /// in review_blocked_reason or blocked_status_summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_card_summary: Option<String>,

    /// Machine key for `review_blocked_reason` (`ci_transient_retrying`,
    /// `merge_conflict_no_remediation`, `revision_dead`, …), so a client can
    /// style or group by cause without parsing the sentence. Same lifetime as
    /// `review_blocked_reason`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_blocked_category: Option<String>,

    /// Pre-dispatch CI failure classifications recorded for this work item's
    /// current PR head (or most recent failing head), freshest first.
    /// Derived on read; never stored on `tasks`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub ci_failure_classifications: Vec<CiFailureClassification>,

    /// Engine's current structured view of this work item's PR CI state
    /// (overall state, per-check breakdown, observed head SHA, and
    /// observation timestamp). Derived on single-item reads from existing
    /// stored merge-poller observations; never triggers new GitHub calls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ci_state: Option<super::TaskCiState>,

    /// Engine-derived merge-blocking state for a PR card (conflicts, merge-queue
    /// rejection/eviction, or blocked merge intent). `None` when no
    /// merge-blocking condition applies. Derived during board/item projection;
    /// never stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_blocking_state: Option<Box<MergeBlockingState>>,

    /// Coherent user-facing merge status, derived after all card projections.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_popover_status: Option<MergePopoverStatus>,

    /// Active background-reviewer evaluation, derived for card presentation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_review_state: Option<super::GatekeeperEventState>,

    /// Latest recorded small-overage file-count allowance for this work item
    /// (and rolled up to the PR-owning chain root for revisions). Derived
    /// projection from `work_item_file_count_allowances`, not a stored column.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_count_allowance: Option<FileCountAllowance>,

    /// Structured plan-size and scope-decision disclosures projected for a
    /// design task whose plan is approved through the Merge action in Review.
    /// Derived projection from `project_plan_proposals`, not a stored column.
    /// Boxed to keep `Task` stack footprint small in unoptimised async frames.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub design_plan_signoff: Option<Box<crate::DesignPlanMergeSignoff>>,

    /// Resolved doc-link state for this work item, derived from the
    /// task's own `doc_*` columns. Independent of `kind`: any work item
    /// may carry a per-task doc pointer. The engine resolves those
    /// columns into the same `ProjectDesignDocState` the kanban already
    /// renders for project design docs (a separate, project-level
    /// pointer — not this field).
    ///
    /// A derived projection the engine resolves on every read path that
    /// returns a task (`get_work_tree`, `get_work_item`,
    /// `get_work_item_by_short_id`, `list_tasks`, `list_chores`,
    /// `list_revisions`) and on `set_task_doc`'s return — not a stored
    /// DB column. `None` when the item has no per-task pointer (the
    /// common case), which hides the affordance exactly like
    /// `ProjectDesignDocState::NotSet`. Always serialized (JSON `null`
    /// when unset) so consumers can distinguish "no doc" from "field
    /// missing".
    #[serde(default)]
    pub doc_link_state: Option<ProjectDesignDocState>,

    /// Per-product short id of the work item this row refers back to.
    /// Set on `kind = 'followup'` rows created when a reviewed PR merges
    /// before findings are addressed, and on review-scope decision chores
    /// (the PR-owning work item). `None` otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_task_short_id: Option<i64>,

    /// GitHub PR number this row refers back to. Set on follow-up rows
    /// and on review-scope decision chores; `None` otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_pr_number: Option<i64>,

    /// Machine discriminator for a dispatch failure the engine gave up
    /// retrying — e.g. `"cube_workspace_lease_failed"`, matching the
    /// `WorkAttentionItem.kind` raised for the same failure. Set by
    /// `WorkDb::bounce_dispatch_failed_to_backlog` when a pre-start
    /// dispatch attempt (cube repo ensure, workspace lease, change
    /// create, run start, …) fails non-transiently; distinguishes this
    /// from a task that is merely queued behind a full worker pool
    /// (which never sets this field). `None` when there is no
    /// unresolved dispatch failure. Cleared the next time a fresh
    /// dispatch is requested for this work item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_failed_reason: Option<String>,

    /// Human-readable error text for `dispatch_failed_reason` (e.g. the
    /// underlying cube lease error message), rendered directly on the
    /// kanban card so the operator can see why dispatch is stuck
    /// without digging into dispatch logs. `None` whenever
    /// `dispatch_failed_reason` is `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_failed_error: Option<String>,

    /// RFC 3339 timestamp of the dispatch failure recorded in
    /// `dispatch_failed_reason`. `None` whenever that field is `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_failed_at: Option<String>,

    /// Free-form operator/agent labels on this leaf work item (task, chore,
    /// revision, design, investigation, …). Ordered, de-duplicated at write
    /// time. Empty when none are set. Owned by the leaf row that owns the
    /// kanban card — revisions do **not** inherit parent tags. Caps:
    /// [`crate::WORK_ITEM_TAG_MAX_LEN`] chars per tag,
    /// [`crate::WORK_ITEM_TAG_MAX_COUNT`] tags per item.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub tags: Vec<String>,

    /// Engine-assembled structured provenance explaining who or what created
    /// this work item, when, why, and typed references to its source(s).
    /// Derived projection populated on single-item, creation, and board reads;
    /// `None` on older engines. Boxed to keep `Task` compact on the stack.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<Box<super::WorkProvenance>>,
}

impl Task {
    /// Operator-facing short form for embedding in human-readable
    /// text — never the canonical `task_*` id, which is an internal
    /// implementation detail. Falls back to a generic, non-identifying label
    /// on the (in-practice-unreachable) `short_id = None` case rather than
    /// leaking the canonical id.
    pub fn short_label(&self) -> String {
        short_id_label(self.short_id).unwrap_or_else(|| "a task".to_owned())
    }

    /// `true` when the row itself carries a park stamp and is still open.
    /// Terminal rows (`done` / `archived`) are never reported as parked: a
    /// parked PR that merges keeps its stamp as history, but the card is
    /// finished work and must not hide behind the parked filter. This reads
    /// only the row's own stamp. A revision of a parked parent is born with
    /// a copy of that stamp, so list and show agree with dispatch. The
    /// engine's SQL predicate remains the backstop for a row whose project
    /// is parked and whose stamp has not yet been written.
    pub fn is_parked(&self) -> bool {
        self.parked_at.is_some() && !self.status.is_terminal()
    }

    /// One-line CLI headline for this row's dispatch failure, or `None`
    /// when `dispatch_failed_reason` is unset.
    ///
    /// A deliberate park is a wait, not a failure, so it must not share the
    /// "Dispatch failed" prefix every other reason uses. `boss task show`
    /// and `bossctl agents status` both print this, so a third reason added
    /// later cannot regress the same "failed" mislabel. Mirrors
    /// `WorkDispatchFailureBanner.headline` on the kanban card (colon here,
    /// em dash there).
    pub fn dispatch_halt_headline(&self) -> Option<String> {
        let reason = self.dispatch_failed_reason.as_deref()?;
        Some(if reason == crate::DELIBERATE_PARK_DISPATCH_FAILED_REASON {
            "Waiting on you: deliberate park".to_owned()
        } else {
            format!("Dispatch failed: {reason}")
        })
    }
}

/// `parked_via` for a row the owner parked directly.
pub const PARKED_VIA_DIRECT: &str = "direct";

/// `parked_via` for a row stamped by its project's park cascade.
pub fn parked_via_project(project_id: &str) -> String {
    format!("project:{project_id}")
}

/// [`TaskRuntime::dispatch_wait_reason`] for a wait the engine could not
/// name. Not a reason: it marks a break in the engine's state model, which the
/// engine logs and raises as a `dispatch_wait_unclassified` attention item. A
/// client shows it as an unexpected state, never as an ordinary queue reason.
pub const DISPATCH_WAIT_REASON_UNCLASSIFIED: &str = "unclassified";

/// One recorded change to a task's `deferred` or `autostart` flag, or one
/// engine abandonment of an execution (`property` `execution_abandoned`), from
/// the engine's field-change ledger. A `status` row appears only when it was
/// written in the same operation as one of those. `actor` is who the engine attributes the write
/// to (`human`, `boss`, `engine`, `progression`, ...); `basis` names the code
/// path that made it and, for a write that arrived over the socket, the
/// calling process and request so it can be joined to the engine logs. A
/// `basis` of `unattributed_write` marks a write that bypassed the engine's
/// attribution helper; `unknown_legacy` marks the baseline row of an item that
/// predates the ledger, whose `changed_at` is only a lower bound.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct TaskFieldAuditRow {
    /// `deferred`, `autostart`, `execution_abandoned` (an execution moved to
    /// `abandoned`; `old_value` is its previous status), or `status` (a status
    /// move that shares `operation_id` with one of the others).
    pub property: String,
    /// Value before the change; `None` for the row recorded at creation.
    pub old_value: Option<String>,
    pub new_value: Option<String>,
    pub actor: String,
    pub basis: String,
    /// Unix epoch seconds (decimal string).
    pub changed_at: String,
    #[serde(default)]
    #[builder(default)]
    pub age_is_lower_bound: bool,
    /// Stable machine-readable cause (for example `deferred`,
    /// `ghost_active_demoted`, `unattributed_write`), kept apart from the
    /// reword-able `detail`. `None` for rows recorded before the engine
    /// captured causes: nothing is inferred for them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
    /// Human-readable diagnostic text for the cause; not stable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Shared by every row written by one atomic operation, so a combined
    /// change (abandon, autostart off, status demotion) can be told apart from
    /// unrelated writes in the same second.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    /// The execution an `execution_abandoned` row is about. The execution row
    /// may since have been pruned; this row is retained.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_id: Option<String>,
    /// The task's recorded dispatch-failure time at the moment of the change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_stamp: Option<String>,
    /// The execution's last error, else the task's dispatch-failure diagnostic
    /// text (`dispatch_failed_error`), at the moment of the change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_error: Option<String>,
    /// Whether the abandoned execution had ever started or produced a run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_ever_ran: Option<bool>,
    /// Whether any execution of the item had ever started or produced a run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_ever_ran: Option<bool>,
}

/// An unacknowledged engine-initiated stop of a work item, shown on its
/// card. Built from the ledger rows behind `boss task show --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct AutoStopNotice {
    /// Highest ledger row id the notice covers. Send it back as
    /// `acknowledge_auto_stop_through`; a stop recorded after it stays visible.
    pub audit_id: i64,
    /// Stable code of the writer behind the most recent covered row.
    pub reason_code: String,
    /// Human-readable cause of that row; may be reworded. `None` when the
    /// writer recorded none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Unix epoch seconds (decimal string) of the most recent covered row.
    pub changed_at: String,
    /// The engine cleared the item's autostart flag.
    #[serde(default)]
    #[builder(default)]
    pub autostart_disabled: bool,
    /// The engine abandoned a never-started execution that was not replaced.
    #[serde(default)]
    #[builder(default)]
    pub execution_abandoned: bool,
}

/// Live runtime status for a single task/chore — the current execution
/// and most recent run, summarized for the kanban view. `None` fields
/// mean no execution (or no run) exists yet for the work item.
///
/// `execution_id` is the active or most recent execution row; the
/// engine uses the same value as `run_id` when registering live
/// worker state, so UI consumers can join `task → execution_id →
/// LiveWorkerState`. `current_run_id` is the latest `work_runs` row
/// attached to that execution (`None` until the dispatch loop has
/// progressed past the cube-workspace-lease stage and called
/// `start_execution_run`).
#[derive(Debug, Clone, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct TaskRuntime {
    pub work_item_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_run_id: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_id: Option<String>,

    pub execution_status: Option<ExecutionStatus>,
    pub run_status: Option<String>,

    /// Unix epoch seconds (decimal string), set only while the current
    /// execution is `ready` but withheld from dispatch by the engine's
    /// in-process backoff after a pre-spawn dispatch failure. `None`
    /// otherwise — including the ordinary "no failure yet, no free slot"
    /// queue wait, which is a genuinely different state. Distinguishes
    /// "dispatch is retrying after a failure" from "waiting for a slot"
    /// so the kanban card doesn't render the misleading "Waiting for a
    /// slot" label during the retry backoff window. The *post*-give-up
    /// bounced state was already correctly labeled (clears `autostart`,
    /// surfaces `dispatch_failed_reason` instead) before this field
    /// existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_retry_at: Option<String>,

    /// Why the item is waiting rather than running: a wait code (dependency
    /// gating, project order, a scheduler hold, a future dispatch deadline,
    /// ...) or the scheduler's own sentence for one hold. Present for every
    /// pending execution and for a queued item with no execution; absent only
    /// when the item is not waiting on dispatch (running, claimed, finished).
    /// `unclassified` marks a wait the engine could not name, which it reports
    /// as an anomaly. Consumers must not infer capacity from an absent reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_wait_reason: Option<String>,

    /// The phrase to show for `dispatch_wait_reason`, produced by the same
    /// engine classifier. Clients render it as given; they never map a wait
    /// code to text themselves. Present whenever `dispatch_wait_reason` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_wait_label: Option<String>,

    /// Unix epoch seconds (as a string) since `dispatch_wait_reason` took
    /// its current value. `None` whenever `dispatch_wait_reason` is `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_wait_since: Option<String>,

    /// Future dispatch deadline, including non-failure scheduling delays.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_not_before: Option<String>,

    /// Engine-selected queued label and the absolute instants for its hover.
    /// Absent for live/terminal executions; clients render `text` and localize
    /// each `tooltip_times` epoch without choosing hold precedence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_display: Option<QueuedDisplay>,

    /// Currently gating work item, resolved by the engine's dispatch rules.
    /// Boxed to keep `TaskRuntime` and `Task` compact on async frames.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[builder(into)]
    pub dispatch_wait_blocker: Option<Box<DispatchWaitBlocker>>,

    /// Failed attempts that produced the current failure-backoff wait.
    /// Empty unless `dispatch_wait_reason` is `failure_backoff`. Newest last.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub dispatch_failures: Vec<DispatchFailureAttempt>,

    /// Who acts next to unblock this wait: `"boss"`, `"human"`, or `"external"`.
    /// Present when the engine walked the wait to a root blocker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_actor: Option<String>,

    /// Compact wait chain from the immediate parent to the root blocker
    /// (`A waits on B waits on C`). Empty when there is no chain.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub wait_chain: Vec<WaitBlockerRef>,
}

/// One recorded failure that fed a `failure_backoff` wait.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchFailureAttempt {
    /// Error text, orphaning reason, or attention body. Never empty.
    pub error_text: String,
    /// Unix epoch seconds (as a string) when this failure was recorded; empty
    /// for a legacy failure whose time was never recorded.
    pub happened_at: String,
}

/// One absolute instant the client localizes for the queued-status hover.
/// `label` is the engine-chosen wording; `epoch` is Unix seconds.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QueuedTooltipTime {
    pub epoch: i64,
    pub label: String,
}

/// Display-ready pending status, refreshed by the engine as time advances.
/// `text` is the card line. `tooltip_times` are absolute instants the client
/// formats in the viewer's local timezone.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QueuedDisplay {
    pub text: String,
    /// Next-up line preserves restart context and suppresses only a plain dispatch-pass wait.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_up_text: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tooltip_times: Vec<QueuedTooltipTime>,
}

/// A prerequisite selected by the same gating rules used for dispatch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct DispatchWaitBlocker {
    pub work_item_id: String,
    pub product_id: String,
    pub short_id: Option<i64>,
    /// `"task"` or `"project"`, so clients render `T<n>` vs `P<n>` correctly.
    pub kind: String,
    /// Human-readable title of the blocking item when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Pull request URL of the blocking item when it has an open PR.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
    /// Short display label for `pr_url` (e.g. `"isse#259"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_label: Option<String>,
    /// Concise state of the blocking item or its PR (e.g. `"in review"`,
    /// `"in merge queue, position 2"`, `"CI running"`, `"in progress"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_label: Option<String>,
    /// Who acts next on this blocker (`"boss"`, `"human"`, `"external"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_actor: Option<String>,
}

/// Who must act next to unblock a waiting card or advance a merge.
pub const NEXT_ACTOR_BOSS: &str = "boss";
/// The person using Boss: merge, answer a question, or clear a hold.
pub const NEXT_ACTOR_HUMAN: &str = "human";
/// CI, a merge queue, or an external provider — not Boss and not the person.
pub const NEXT_ACTOR_EXTERNAL: &str = "external";

/// A concrete work item or pull request being waited on by a blocked or waiting
/// item (for example a gating dependency or same-PR writer).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct WaitBlockerRef {
    pub work_item_id: String,
    pub product_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short_id: Option<i64>,
    /// `"task"` or `"project"`.
    pub kind: String,
    pub title: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_label: Option<String>,
    /// Who acts next on this hop (`"boss"`, `"human"`, `"external"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_actor: Option<String>,
}

/// Engine-owned structured reason summary for a blocked or waiting card or
/// revision surface. Clients render `summary`, `detail`, and `blockers`
/// directly without reconstructing prose from raw status fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct StatusReasonSummary {
    /// Visual tone matching card status icons: `"progress"`, `"pending"`,
    /// `"attention"`, or `"neutral"`.
    pub tone: String,
    /// Concrete single-line summary owned by the engine.
    pub summary: String,
    /// Optional single-line sentence naming who acts next and where.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_step: Option<String>,
    /// Optional multi-line supporting details (dependency title/state,
    /// `blocked_detail`, multiple revisions, wait chain, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Concrete blocking items/PRs so popovers can render clickable links.
    /// Root blockers when the engine walked a wait chain.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub blockers: Vec<WaitBlockerRef>,
    /// Compact wait chain from the immediate parent to the root
    /// (`A waits on B waits on C`). Empty when there is no chain.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub wait_chain: Vec<WaitBlockerRef>,
    /// Who acts next: `"boss"`, `"human"`, or `"external"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_actor: Option<String>,
    /// `true` when the underlying block reason was missing or unrecognized.
    #[serde(default, skip_serializing_if = "is_false")]
    #[builder(default)]
    pub reason_unknown: bool,
    /// Dispatch reason behind an open revision summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_wait_reason: Option<String>,
    /// Optional external URL explaining the block/wait (e.g. a failing `main`
    /// CI build when waiting for `main` to go green).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_url: Option<String>,
    /// Optional label for `link_url` (e.g. `"Failing main build"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_label: Option<String>,
}

/// Input to the `SetTaskDocPointer` RPC: point a work item at its
/// deliverable markdown doc. Independent of `kind` — any leaf work item
/// may carry a per-task pointer. Three optional fields (mirroring the
/// three `tasks.doc_*` columns), plus an `unset` switch that clears the
/// pointer.
///
/// Resolution semantics (also enforced engine-side; mirror
/// [`crate::SetProjectDesignDocInput`]):
/// - `doc_path = Some(p)` with non-empty `p` → set the pointer;
///   `repo_remote_url` / `branch` are best-effort overrides (any `None`
///   falls back to the product's defaults at resolve time).
/// - `doc_path = None` with `unset = false` → only the non-path fields
///   are updated; the existing path stays put (detector branch-only
///   advance).
/// - `unset = true` → clear all three columns. Any explicit field
///   values supplied alongside are ignored.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SetTaskDocPointerInput {
    pub task_id: String,
    /// When `true`, clear the pointer entirely (all three columns set
    /// to NULL). Takes precedence over any explicit field values.
    #[serde(default)]
    pub unset: bool,

    /// `None` means "inherit from product defaults, falling back to
    /// `"main"`" at resolve time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc_branch: Option<String>,

    /// Repo-relative path. Setting `Some("")` is rejected by the
    /// engine (use `unset = true` to clear). `None` leaves the
    /// existing path unchanged unless `unset` is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc_path: Option<String>,

    /// `None` means "inherit from `product.repo_remote_url`" (the
    /// in-repo case) at resolve time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc_repo_remote_url: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `TaskKind::ALL` is generated by the `task_kind_variants!` macro
    /// invocation above (see its doc comment), which the compiler already
    /// forces to stay in sync with the enum's variant set — a variant
    /// missing from that invocation fails the crate build, not just this
    /// test. What the compiler does *not* catch is the same variant being
    /// listed twice in that invocation (a duplicate match arm is only an
    /// `unreachable_patterns` warning, not a hard error), which would leave
    /// a stale/duplicate entry in `ALL`. This test guards that remaining
    /// gap.
    #[test]
    fn all_has_no_duplicate_entries() {
        let unique: std::collections::HashSet<_> = TaskKind::ALL.iter().collect();
        assert_eq!(unique.len(), TaskKind::ALL.len(), "TaskKind::ALL has a duplicate entry");
    }

    fn bare_task() -> Task {
        Task::builder()
            .id("task_1")
            .product_id("prod_1")
            .kind(TaskKind::Chore)
            .name("n")
            .description("")
            .status(TaskStatus::InReview)
            .created_at("")
            .updated_at("")
            .build()
    }

    #[test]
    fn dispatch_halt_headline_does_not_label_a_park_as_failed() {
        let mut task = bare_task();
        assert_eq!(task.dispatch_halt_headline(), None);

        task.dispatch_failed_reason = Some(crate::DELIBERATE_PARK_DISPATCH_FAILED_REASON.to_owned());
        assert_eq!(
            task.dispatch_halt_headline().as_deref(),
            Some("Waiting on you: deliberate park")
        );

        task.dispatch_failed_reason = Some(crate::CHURN_GUARD_DISPATCH_FAILED_REASON.to_owned());
        assert_eq!(
            task.dispatch_halt_headline().as_deref(),
            Some("Dispatch failed: churn_guard")
        );

        task.dispatch_failed_reason = Some("spawn_timeout".to_owned());
        assert_eq!(
            task.dispatch_halt_headline().as_deref(),
            Some("Dispatch failed: spawn_timeout")
        );
    }

    /// The macOS client tells an engine that predates `review_section` (key
    /// absent) from a section-aware engine that sent a Review card with no
    /// section (key `null`) by the key's presence. Re-adding
    /// `skip_serializing_if` here would make every sectionless Review card
    /// look like it came from an old engine and silence the client's defect
    /// report.
    #[test]
    fn review_section_key_is_always_serialized() {
        let mut task = bare_task();
        task.review_section = None;
        let value = serde_json::to_value(&task).unwrap();
        assert_eq!(
            value.as_object().unwrap().get("review_section"),
            Some(&serde_json::Value::Null),
            "a non-Review row must serialize review_section as null, not omit it",
        );

        task.review_section = Some(ReviewSection::Ready);
        let value = serde_json::to_value(&task).unwrap();
        assert_eq!(value["review_section"], serde_json::json!("ready"));
        let back: Task = serde_json::from_value(value).unwrap();
        assert_eq!(back.review_section, Some(ReviewSection::Ready));
    }
}
