use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use boss_event_bus::{Event, EventBus};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};

use crate::event_publish::{PendingEvents, commit_and_publish};

/// How long sqlite will internally retry on `SQLITE_BUSY` before
/// surfacing the error to the caller. We funnel concurrent CLI writes
/// against the same `state.db` (multiple `boss chore bind-pr` etc.
/// landing in the engine in parallel) — without this the second writer
/// would fail with "database is locked" even though the first writer
/// finishes in microseconds. Five seconds is overkill for the in-engine
/// case (writes are tiny) but cheap when uncontended.
const SQLITE_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// SQL fragment for the set of task kinds that behave like chores: they own
/// their own PR and follow the active → in_review → done lifecycle. Used in
/// every `kind IN (...)` filter that drives the merge-poller and blocking
/// sweeps so a new kind only needs to be added here to be wired in everywhere.
pub const CHORE_LIKE_KINDS_SQL: &str =
    "'chore', 'project_task', 'design', 'investigation', 'followup', 'design_postmortem'";

/// The `boss task list --match` predicate: case-insensitive substring matching
/// against a work item's name or description. Shared so engine-side callers
/// (including developer-mode Boss-bug dedup) cannot drift from the list surface.
pub fn task_matches_match_term(name: &str, description: &str, term: &str) -> bool {
    let term = term.to_lowercase();
    name.to_lowercase().contains(&term) || description.to_lowercase().contains(&term)
}

/// A live engine-triggered CI-fix revision, plus its `ci_remediations`
/// ledger row when one exists (including a terminal ledger row whose
/// revision worker is still in flight).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InFlightCiFixRevision {
    pub revision_id: String,
    /// `ci_remediations.id` linked to this revision, or `None` when the
    /// live revision has no ledger row.
    pub remediation_attempt_id: Option<String>,
}

/// SQL boolean: `{alias}` is a live writer for the revision chain-tail gate,
/// [`WorkDb::has_in_flight_ci_fix_revision`], and same-chain revision
/// gating in [`crate::work_dependencies::gating_prereqs_for`].
///
/// Live = `todo` / `active`, or `blocked` for a reason other than a
/// terminal halt (`worker_failed`, `spawning_attempt_retired_unsuccessfully`),
/// or those halt reasons while a non-terminal execution is still attached.
/// A halted revision with no live execution is not a writer: gating a later
/// revision on it queues forever, and the parent sits in Review ▸ Blocked.
///
/// Parent PR CI is not part of this predicate. A dead halt has already
/// released the branch — there is no live worker to finish — whether the
/// head is green, red, or unknown. Requiring `ci_required_state = 'success'`
/// would leave later revisions queued behind a corpse while CI is red, which
/// is the case that most needs a new writer. A red head still places the
/// parent in Review ▸ Blocked via `classify_review_section`; that is the
/// CI failure itself, not this gate.
///
/// An `in_review` revision is finished unless a restarted implementation is
/// pending or live. Read-only reviews do not own the branch.
///
/// `alias` is a compile-time table alias from callers (`t`, `next`);
/// never user input.
pub fn live_chain_writer_sql(alias: &str) -> String {
    debug_assert!(
        alias.chars().all(|c| c.is_ascii_alphabetic()),
        "live_chain_writer_sql alias must be a SQL identifier, got {alias:?}"
    );
    format!(
        "({alias}.status IN ('todo', 'active')
          OR ({alias}.status = 'in_review' AND EXISTS (
              SELECT 1 FROM work_executions e
               WHERE e.work_item_id = {alias}.id
                 AND e.kind = 'revision_implementation'
                 AND e.status IN ('queued', 'ready', 'waiting_dependency', 'claimed', 'running', 'waiting_human')
          ))
          OR (
              {alias}.status = 'blocked'
              AND (
                  COALESCE({alias}.blocked_reason, '') NOT IN (
                      'worker_failed',
                      'spawning_attempt_retired_unsuccessfully'
                  )
                  OR EXISTS (
                      SELECT 1 FROM work_executions e
                       WHERE e.work_item_id = {alias}.id
                         AND e.status NOT IN (
                             'completed', 'failed', 'abandoned', 'cancelled', 'orphaned'
                         )
                  )
              )
          ))"
    )
}

/// True when `task_id` is a live writer per [`live_chain_writer_sql`].
pub(crate) fn is_live_chain_writer(conn: &Connection, task_id: &str) -> Result<bool> {
    let live = live_chain_writer_sql("t");
    Ok(conn.query_row(
        &format!(
            "SELECT EXISTS(
                 SELECT 1 FROM tasks t
                  WHERE t.id = ?1
                    AND t.deleted_at IS NULL
                    AND {live}
             )"
        ),
        [task_id],
        |row| row.get(0),
    )?)
}

/// Error of the single most recent terminal, non-superseded review-guide
/// attempt (`failed` or `cancelled`). Both the card-state query and the
/// summary query embed this so the two projections cannot drift. Empty
/// errors are returned as-is; there is no fallback to an older attempt.
pub const REVIEW_GUIDE_LATEST_TERMINAL_ERROR_SQL: &str = "CASE WHEN s.guide_lifecycle = 'failed' THEN (
                    SELECT a.error FROM pr_review_guide_attempts a
                    WHERE a.series_id = s.id AND a.status IN ('failed', 'cancelled')
                    ORDER BY a.finished_at DESC, a.id DESC LIMIT 1
                ) ELSE NULL END";

pub use boss_engine_storage_values::attention_kinds::{
    ATTENTION_KIND_RECOVERY_EXHAUSTED, ATTENTION_KIND_RECOVERY_PERMANENT, CHURN_GUARD_PARKED_ATTENTION_KIND,
    CONFLICT_REMEDIATION_STOPPED_ATTENTION_KIND, DISPATCH_STAGE_STALLED_ATTENTION_KIND,
    DRIVER_ALLOCATION_REFUSED_ATTENTION_KIND, LOCKFILE_REGENERATION_FAILED_ATTENTION_KIND,
    WORKSPACE_POSITIONING_REFUSED,
};
// Metrics vocabulary, owned by the metrics framework rather than by
// `work`. Re-exported here so the `WorkDb::metrics_*` signatures read
// the same as every other row type in this module.
pub use boss_metrics::{MetricsCounterRow, MetricsGaugeRow};
pub use boss_write_batch::Receipt as IngressReceipt;

pub use boss_protocol::ADMISSION_BLOCKER_AUTOSTART_DISABLED;
pub use boss_protocol::ADMISSION_BLOCKER_CHURN_GUARD_PARKED;
pub use boss_protocol::ADMISSION_BLOCKER_DELIBERATE_PARKED;
pub use boss_protocol::ADMISSION_BLOCKER_INELIGIBLE_STATUS;
pub use boss_protocol::ADMISSION_BLOCKER_INTERACTIVE_CONCURRENCY_CAP;
pub use boss_protocol::ADMISSION_BLOCKER_UNMET_DEPENDENCY;
pub use boss_protocol::ANSWER_AGENT_RUN_STATUS_FAILED;
pub use boss_protocol::ANSWER_AGENT_RUN_STATUS_REPLIED;
pub use boss_protocol::ANSWER_AGENT_RUN_STATUS_RUNNING;
pub use boss_protocol::ANSWER_AGENT_RUN_STATUS_SUPERSEDED;
pub use boss_protocol::AddDependencyInput;
pub use boss_protocol::AnswerAgentRun;
pub use boss_protocol::Attention;
pub use boss_protocol::AttentionGroup;
pub use boss_protocol::AttentionMerge;
pub use boss_protocol::Automation;
pub use boss_protocol::AutomationPatch;
pub use boss_protocol::AutomationRun;
pub use boss_protocol::AutomationTrigger;
pub use boss_protocol::BOOTHBY_OUTCOME_CAPPED;
pub use boss_protocol::BOOTHBY_OUTCOME_COMPLETED;
pub use boss_protocol::BOOTHBY_OUTCOME_FAILED;
pub use boss_protocol::BOOTHBY_OUTCOME_NOTHING_TO_DO;
pub use boss_protocol::BOOTHBY_OUTCOME_TIMED_OUT;
pub use boss_protocol::BOOTHBY_REVERSIBILITY_IRREVERSIBLE;
pub use boss_protocol::BOOTHBY_TARGET_ATTENTION;
pub use boss_protocol::BOOTHBY_TARGET_ATTENTION_ITEM;
pub use boss_protocol::BOOTHBY_TARGET_PROJECT;
pub use boss_protocol::BOOTHBY_TARGET_TASK;
pub use boss_protocol::BOOTHBY_TRIGGER_EVENT_PREFIX;
pub use boss_protocol::BOOTHBY_TRIGGER_MANUAL;
pub use boss_protocol::BOOTHBY_TRIGGER_SCHEDULE;
pub use boss_protocol::BlockedSignal;
pub use boss_protocol::BoothbyAction;
pub use boss_protocol::BoothbyCursor;
pub use boss_protocol::BoothbyFinding;
pub use boss_protocol::BoothbyPass;
pub use boss_protocol::BranchNaming;
pub use boss_protocol::COMMENT_STATUS_ACTIVE;
pub use boss_protocol::COMMENT_STATUS_ANSWER_FAILED;
pub use boss_protocol::COMMENT_STATUS_ANSWERED;
pub use boss_protocol::COMMENT_STATUS_ANSWERING;
pub use boss_protocol::COMMENT_STATUS_AWAITING_FOLLOWUP;
pub use boss_protocol::COMMENT_STATUS_DISMISSED;
pub use boss_protocol::COMMENT_STATUS_IN_REVISION;
pub use boss_protocol::COMMENT_STATUS_ORPHANED;
pub use boss_protocol::COMMENT_STATUS_RESOLVED;
pub use boss_protocol::CREATED_VIA_ATTENTION;
pub use boss_protocol::CREATED_VIA_BOOTHBY_PREFIX;
pub use boss_protocol::CREATED_VIA_CI_FIX_PREFIX;
pub use boss_protocol::CREATED_VIA_DOC_COMMENT_PREFIX;
pub use boss_protocol::CREATED_VIA_ENGINE_AUTO;
pub use boss_protocol::CREATED_VIA_GUIDE_COMMENT_PREFIX;
pub use boss_protocol::CREATED_VIA_IDEA_GRADUATION_PREFIX;
pub use boss_protocol::CREATED_VIA_MERGE_CONFLICT_PREFIX;
pub use boss_protocol::CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX;
pub use boss_protocol::CREATED_VIA_PR_REVIEW_PREFIX;
pub use boss_protocol::CREATED_VIA_UNKNOWN;
pub use boss_protocol::CiBudgetSnapshot;
pub use boss_protocol::CiRemediation;
pub use boss_protocol::CommentAnchor;
pub use boss_protocol::CommentResolution;
pub use boss_protocol::CommentThreadEntry;
pub use boss_protocol::CommentWithThread;
pub use boss_protocol::CommentsBannerState;
pub use boss_protocol::ConflictClassCount;
pub use boss_protocol::ConflictFileFrequency;
pub use boss_protocol::ConflictFilePairFrequency;
pub use boss_protocol::ConflictHotspotReport;
pub use boss_protocol::ConflictResolution;
pub use boss_protocol::CreateAttentionInput;
pub use boss_protocol::CreateAttentionItemInput;
pub use boss_protocol::CreateAutomationInput;
pub use boss_protocol::CreateChoreInput;
pub use boss_protocol::CreateCommentInput;
pub use boss_protocol::CreateDecisionInput;
pub use boss_protocol::CreateExecutionInput;
pub use boss_protocol::CreateIdeaInput;
pub use boss_protocol::CreateManyChoresInput;
pub use boss_protocol::CreateManyTasksInput;
pub use boss_protocol::CreateProductInput;
pub use boss_protocol::CreateProjectInput;
pub use boss_protocol::CreateRevisionInput;
pub use boss_protocol::CreateRunInput;
pub use boss_protocol::CreateTaskInput;
pub use boss_protocol::Decision;
pub use boss_protocol::DecisionKind;
pub use boss_protocol::DecisionStatus;
pub use boss_protocol::DeferredScopeAttention;
pub use boss_protocol::DependencyDirection;
pub use boss_protocol::DependencyEdge;
pub use boss_protocol::DependencyFilter;
pub use boss_protocol::DispatchAdmission;
pub use boss_protocol::DispatchAdmissionBlocker;
pub use boss_protocol::DispatchPauseSnapshot;
pub use boss_protocol::DocOwner;
pub use boss_protocol::DocOwnerPrLifecycle;
pub use boss_protocol::DriverTrafficSplit;
pub use boss_protocol::EditorialAction;
pub use boss_protocol::EditorialRules;
pub use boss_protocol::EffortLevel;
pub use boss_protocol::EngineAttemptListEntry;
pub use boss_protocol::ExecutionKind;
pub use boss_protocol::ExecutionReconcileResult;
pub use boss_protocol::ExecutionStatus;
pub use boss_protocol::FinishExecutionRunInput;
pub use boss_protocol::FollowupMemberOverride;
pub use boss_protocol::GuideCommentDisposition;
pub use boss_protocol::GuideCommentOutcome;
pub use boss_protocol::INTENT_QUESTION;
pub use boss_protocol::INTENT_REVISION;
pub use boss_protocol::Idea;
pub use boss_protocol::IdeaGraduationKind;
pub use boss_protocol::IdeaPatch;
pub use boss_protocol::IdeaStatus;
pub use boss_protocol::LAST_STATUS_ACTOR_BOOTHBY;
pub use boss_protocol::LAST_STATUS_ACTOR_HUMAN;
pub use boss_protocol::ListDependenciesInput;
pub use boss_protocol::PrWorkItemMatch;
pub use boss_protocol::Product;
pub use boss_protocol::Project;
pub use boss_protocol::ProjectDesignDocState;
pub use boss_protocol::ProjectStatus;
pub use boss_protocol::RESOLVED_WITH_EXACT;
pub use boss_protocol::RESOLVED_WITH_FUZZY;
pub use boss_protocol::RESOLVED_WITH_ORPHAN;
pub use boss_protocol::ReasoningMode;
pub use boss_protocol::RemoveDependencyInput;
pub use boss_protocol::RequestExecutionInput;
pub use boss_protocol::ResolveProjectDesignDocOutput;
pub use boss_protocol::ResolvedComment;
pub use boss_protocol::ResolvedDesignDoc;
pub use boss_protocol::ResolvedDesignDocKind;
pub use boss_protocol::ReviewBatch;
pub use boss_protocol::ReviewBatchMember;
pub use boss_protocol::ReviewBatchMemberRole;
pub use boss_protocol::ReviewBatchMemberStatus;
pub use boss_protocol::ReviewBatchPhase;
pub use boss_protocol::ReviewBatchStatus;
pub use boss_protocol::ReviewClassification;
pub use boss_protocol::ReviseDocInput;
pub use boss_protocol::ReviseDocOutcome;
pub use boss_protocol::SetProjectDesignDocInput;
pub use boss_protocol::SetTaskDocPointerInput;
pub use boss_protocol::StatusActor;
pub use boss_protocol::THREAD_ENTRY_AUTHOR_ENGINE;
pub use boss_protocol::THREAD_ENTRY_KIND_ANSWER;
pub use boss_protocol::THREAD_ENTRY_KIND_OPERATOR_FOLLOWUP;
pub use boss_protocol::Task;
pub use boss_protocol::TaskKind;
pub use boss_protocol::TaskRuntime;
pub use boss_protocol::TaskStatus;
pub use boss_protocol::WorkAttentionItem;
pub use boss_protocol::WorkComment;
pub use boss_protocol::WorkExecution;
pub use boss_protocol::WorkItem;
pub use boss_protocol::WorkItemDependency;
pub use boss_protocol::WorkItemDependencyDetail;
pub use boss_protocol::WorkItemDependencyView;
pub use boss_protocol::WorkItemExternalRef;
pub use boss_protocol::WorkItemPatch;
pub use boss_protocol::WorkRun;
pub use boss_protocol::WorkTree;
pub use boss_protocol::comment_status_is_closed;
pub use boss_protocol::is_known_created_via;

/// Outcome of [`WorkDb::claim_execution_for_dispatch`]: the Ready → Claimed
/// compare-and-swap that keeps `reconcile_product_executions` from rewriting
/// a row the scheduler has already picked up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchClaimOutcome {
    /// This caller won the `ready → claimed` CAS.
    Won,
    /// The row was already `claimed` (another drain or `force_dispatch` holds it).
    AlreadyHeld,
    /// The row is no longer dispatchable — typically the reconciler won and
    /// moved it to `waiting_dependency`, or it left the ready set some other way.
    Rejected,
}

/// Outcome of `WorkDb::record_pre_start_failure`. The coordinator uses
/// this to decide whether to schedule a delayed kick (retry) or surface
/// a permanent failure to the operator.
///
/// Intermediate [`Self::Retry`] attempts do **not** insert a `work_runs`
/// row (retry state is on the execution). Only [`Self::PermanentFail`]
/// inserts a failed bookkeeping run — intermediate failed rows were a
/// major source of permanent `transcript_path IS NULL` on `work_runs`.
#[derive(Debug, Clone, PartialEq)]
pub enum PreStartFailureOutcome {
    /// The execution has been reset to `ready` with a `dispatch_not_before`
    /// delay. The coordinator should kick the scheduler after `delay`.
    /// No `work_runs` row was inserted.
    Retry { delay: Duration },
    /// All retry attempts exhausted. The execution is now `failed` and a
    /// single failed `work_runs` row was inserted for operator history.
    /// The coordinator should surface an attention item.
    PermanentFail,
}

/// Returned by `insert_task_in_tx` / `insert_chore_in_tx` when the
/// duplicate guard fires. Carried as an `anyhow::Error` so `app.rs` can
/// downcast and send a structured `WorkItemDuplicateBlocked` event.
#[derive(Debug)]
pub struct DuplicateTaskError {
    pub existing_id: String,
    pub existing_short_id: i64,
    pub name: String,
    pub age_secs: i64,
}

impl std::fmt::Display for DuplicateTaskError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "A task/chore named {:?} was created {} seconds ago (id: {}, short_id: T{}); \
             pass --force-duplicate to create another",
            self.name, self.age_secs, self.existing_id, self.existing_short_id,
        )
    }
}

impl std::error::Error for DuplicateTaskError {}

/// Returned by [`WorkDb::create_automation_task`] when the dedup gate
/// finds an open sibling of the same automation already tracking this
/// finding.
///
/// This is not the same condition as [`DuplicateTaskError`], which is the
/// 60-second same-name guard on human/agent task creation. That guard is
/// useless against automations: a cron re-fire lands half a day later and
/// re-words the title, so neither the window nor the exact-name match
/// applies. See `boss_engine_automation_dedup` for what is compared.
///
/// Surfaces to the triage agent as the error text of its
/// `boss task create --automation` call, which is the only channel that
/// reaches it — hence the [`Display`](std::fmt::Display) impl spelling out
/// the marker it should emit instead. A triage agent that got this far
/// believes it found real work, so telling it merely "rejected" would
/// leave it retrying or stopping with no marker at all.
#[derive(Debug)]
pub struct AutomationDuplicateTaskError {
    /// Canonical id of the open sibling that already tracks this finding.
    pub existing_id: String,
    /// Friendly `T<n>` number of that sibling, for the agent's marker.
    pub existing_short_id: i64,
    /// That sibling's title, so the agent can sanity-check the match.
    pub existing_name: String,
    /// Which dedup signal fired (`file_target` / `module_target` /
    /// `normalized_title`).
    pub matched_on: &'static str,
    /// The shared value that fired it — a path, a module name, or the
    /// normalized title.
    pub match_key: String,
}

impl std::fmt::Display for AutomationDuplicateTaskError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "duplicate suppressed: this automation already has an open task \
             covering {:?} — T{} {:?} (matched on {}). Do NOT file another. \
             End your run with the marker: `automation: skip — already tracked as T{}`",
            self.match_key, self.existing_short_id, self.existing_name, self.matched_on, self.existing_short_id,
        )
    }
}

impl std::error::Error for AutomationDuplicateTaskError {}

/// One row demoted by [`WorkDb::heal_ghost_active_chores`]. Carries the
/// owning `product_id` so the caller can publish a `work_item_changed`
/// invalidation on the product's topic — the kanban view subscribes on
/// product topics, not task ids, so the topic must be the product to
/// reach it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealedGhostActive {
    pub work_item_id: String,
    pub product_id: String,
}

/// One execution row abandoned by
/// [`WorkDb::abandon_stranded_executions_on_closed_work_items`] — a
/// `queued`/`ready`/`waiting_dependency`/`claimed` execution that pointed at a
/// work item already in a terminal status or soft-deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AbandonedStrandedExecution {
    pub execution_id: String,
    pub work_item_id: String,
}

/// One task recovered by
/// [`WorkDb::reconcile_orphaned_conflict_ladder_attempts`] at engine
/// startup — a `blocked: merge_conflict` parent whose `blocked_attempt_id`
/// pointed at a non-terminal `conflict_resolutions` attempt that no live
/// driver owns (an inline mechanical-rung attempt killed mid-flight by a
/// restart, or a missing row). The reconciler abandoned the orphaned
/// attempt, freed its idempotency slot, and flipped the parent back to
/// `in_review` so the merge poller re-detects the still-open conflict and
/// re-enters the ladder cleanly. Carries the owning `product_id` so the
/// caller can publish a `work_item_changed` invalidation on the product
/// topic, and the `rung`/`attempt_id` the death happened on for the
/// observability trace line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveredConflictLadderAttempt {
    pub work_item_id: String,
    pub product_id: String,
    pub pr_url: String,
    /// The orphaned attempt id, or `None` when `blocked_attempt_id`
    /// pointed at a row that no longer exists at all.
    pub attempt_id: Option<String>,
    /// The mechanical rung (0/1) the attempt was mid-flight on when it was
    /// orphaned, when known (`mechanical_rung_in_flight`); `None` for a
    /// pre-marker orphan or a missing row.
    pub rung: Option<i64>,
}

/// One work item returned by
/// [`WorkDb::list_dead_pr_review_candidates`] — a non-terminal work item
/// whose latest `pr_review` execution either died before finalizing
/// (`orphaned`/`abandoned`/`failed`/`cancelled`) or completed without a
/// durable judgement (`gave_up`, or a missing verdict on a post-verdicts-
/// table pass). `dropped_duplicate_head` is not this shape: that pass
/// produced a `ReviewResult` and an earlier informative row already
/// covers the head. The review died silently — host failure, cube-lease
/// reap, crash, or a give-up — and the PR it was reviewing may now merge
/// with no automated review and no visible signal that one is missing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeadPrReviewCandidate {
    pub work_item_id: String,
    pub execution_id: String,
    pub execution_status: ExecutionStatus,
}

/// A task returned by
/// [`WorkDb::list_in_review_tasks_for_doc_branch_backfill`] — an
/// `in_review` task whose doc-branch pointer is `NULL` and that has a
/// `pr_url` the design detector can scan.
///
/// - `project_id = Some(id)` → project-level design-doc path; call
///   `boss_engine::design_detector::on_design_pr_detected`.
/// - `project_id = None` → per-task `doc_*` path (any kind); call
///   `boss_engine::design_detector::on_task_doc_pr_detected`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocBranchBackfillCandidate {
    pub task_id: String,
    pub product_id: String,
    pub project_id: Option<String>,
    pub pr_url: String,
}

use crate::work_dependencies::{self as deps, EdgeInsertOutcome, RELATION_BLOCKS};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_MEM_DB_ID: AtomicU64 = AtomicU64::new(1);

/// Identifies a named shared-cache in-memory SQLite database. Kept for
/// `is_in_memory()` and error messages; the database itself is kept alive
/// by `WorkDb::conn` (below) holding the one live connection to it, not by
/// this struct.
#[derive(Clone)]
struct InMemoryAnchor {
    uri: String,
}

/// A connection handle borrowed from [`WorkDb::connect`]'s pool. Derefs
/// transparently to [`Connection`], so existing call sites (`conn.execute`,
/// `conn.prepare`, `conn.transaction_with_behavior(..)` on a `mut` binding, …) are unaffected
/// by the switch from "fresh connection per call" to "one shared, cached
/// connection guarded by a mutex."
pub type PooledConnection<'a> = connection_wait::ConnectionGuard<'a>;

#[derive(bon::Builder)]
#[builder(on(String, into), builder_type(vis = "pub(self)"), start_fn(vis = "pub(self)"))]
pub struct WorkDb {
    path: PathBuf,
    #[builder(default = Arc::new(GhPrStateChecker))]
    pr_state_checker: Arc<dyn PrStateChecker>,
    /// Review-pool size review recovery admits against (the configured
    /// `BOSS_REVIEW_POOL_SIZE`); defaults to the compile-time pool size.
    #[builder(default = boss_engine_storage_values::pool_policy::DEFAULT_REVIEW_POOL_SIZE)]
    review_pool_size: usize,
    engine_build_identity: Option<String>,
    /// Present only when the database is in-memory (path == ":memory:").
    memory: Option<InMemoryAnchor>,
    /// The single connection this `WorkDb` (and every clone of it) uses for
    /// every operation. Opening a fresh `rusqlite::Connection` used to run
    /// 3 PRAGMAs and re-parse the entire schema on every `connect()` call —
    /// 337+ call sites deep, this was most of the SQLite mutex/malloc
    /// contention seen under parallel test load and adds needless overhead
    /// to production cold paths too. `Mutex` serializes access the same way
    /// SQLite's own connection locking already effectively did; `Arc` lets
    /// `WorkDb::clone` share the one connection across copies (`WorkDb` is
    /// cloned freely across the engine).
    conn: Arc<Mutex<Connection>>,
    #[builder(default)]
    ingress_writer: Arc<std::sync::OnceLock<boss_write_batch::Writer>>,
    /// The Boothby action the executor is currently performing, if any.
    /// Set by [`WorkDb::arm_boothby_action`] and read by the mutation layer
    /// when a write arrives with `actor = "boothby"`, which is how the
    /// executor's `verb` / `rationale` / `reversibility` reach the journal
    /// without threading them through every mutation signature.
    ///
    /// `Arc` so it is shared across clones rather than copied: `WorkDb` is
    /// cloned freely across the engine, and an arm on one handle must be
    /// visible to the mutation that runs through another.
    boothby_action: Arc<Mutex<Option<boothby::BoothbyActionContext>>>,
    /// PR chains the engine is rebasing in the shared jj store right now.
    /// Shared across clones so the conflict ladder's hold is visible to the
    /// dispatch chain guard; see [`EngineRebaseHold`].
    #[builder(default)]
    engine_rebase_holds: Arc<Mutex<engine_rebase_hold::EngineRebaseHolds>>,
    /// The engine event bus this `WorkDb` (and every clone of it) publishes
    /// state-transition events onto — see `crate::event_publish`. Defaults
    /// to a private bus with no subscribers when `WorkDb` is opened
    /// directly; callers that want other subsystems to observe published
    /// events (e.g. `ServerState`) construct the bus themselves and inject
    /// it via [`Self::with_event_bus`] so every clone shares the one
    /// instance subscribers attach to.
    event_bus: Arc<EventBus>,
    /// Decision provenance is written to this sink after commit so it is
    /// not lost when the in-process bus mailbox fills. Defaults to a no-op;
    /// tests and production inject a sink via [`Self::with_dispatch_events`].
    #[builder(default = default_dispatch_events())]
    dispatch_events: Arc<dyn boss_dispatch_events::DispatchEventSink>,
    persona_metrics: Arc<boss_metrics::Registry>,
    /// Registered once at boot via [`WorkDb::set_boothby_event_queue`]. Armed
    /// by [`WorkDb::create_attention_item`] when a new legacy attention item
    /// is created with a kind in
    /// [`crate::boothby_events::BOOTHBY_TRIGGER_ATTENTION_KINDS`]. `None` in
    /// every test `WorkDb` and any boot path that never registers one — a
    /// missing queue means "no one is listening," not an error.
    #[builder(default)]
    boothby_event_queue: Arc<Mutex<Option<Arc<crate::boothby_events::BoothbyEventQueue>>>>,
    /// Produces coordinator handoff write ids and tmux spawn authorizations.
    /// Defaults to the shared utility generator; callers can inject a fixture
    /// or an alternate generator at the open boundary.
    #[builder(default = default_token_generator())]
    token_generator: Arc<dyn Fn() -> String + Send + Sync>,
}

impl Clone for WorkDb {
    fn clone(&self) -> Self {
        Self {
            path: self.path.clone(),
            pr_state_checker: Arc::clone(&self.pr_state_checker),
            review_pool_size: self.review_pool_size,
            engine_build_identity: self.engine_build_identity.clone(),
            memory: self.memory.clone(),
            conn: Arc::clone(&self.conn),
            ingress_writer: Arc::clone(&self.ingress_writer),
            boothby_action: Arc::clone(&self.boothby_action),
            engine_rebase_holds: Arc::clone(&self.engine_rebase_holds),
            event_bus: Arc::clone(&self.event_bus),
            dispatch_events: Arc::clone(&self.dispatch_events),
            persona_metrics: Arc::clone(&self.persona_metrics),
            boothby_event_queue: Arc::clone(&self.boothby_event_queue),
            token_generator: Arc::clone(&self.token_generator),
        }
    }
}

pub(crate) fn default_dispatch_events() -> Arc<dyn boss_dispatch_events::DispatchEventSink> {
    Arc::new(boss_dispatch_events::NoopDispatchEventSink)
}

fn default_token_generator() -> Arc<dyn Fn() -> String + Send + Sync> {
    Arc::new(boss_engine_utils::token::generate_token)
}

impl WorkDb {
    /// Configure provenance for failures recorded by this database handle and its clones.
    pub fn with_engine_build_identity(mut self, build: &str) -> Self {
        self.engine_build_identity = Some(build.to_owned());
        self
    }

    /// The engine-wide metrics [`Registry`](boss_metrics::Registry) this
    /// handle (and every clone of it) publishes into — the same registry
    /// `ServerState` flushes and `bossctl metrics` reads. Sweeps that only
    /// hold a `&WorkDb` record their per-pass telemetry through this rather
    /// than threading a second `Arc<Registry>` through every spawn signature.
    pub fn metrics_registry(&self) -> &boss_metrics::Registry {
        &self.persona_metrics
    }

    /// Observe row writes made through this database's shared connection.
    /// The engine's live-worker board projection uses this to invalidate the
    /// inputs a snapshot would otherwise re-read. The observer must only bump
    /// in-memory state; see [`db_diagnostics::DataChangeObserver`].
    pub fn set_data_change_observer(&self, observer: Arc<db_diagnostics::DataChangeObserver>) -> Result<()> {
        let conn = self.connect()?;
        db_diagnostics::set_data_change_observer(&conn, observer);
        Ok(())
    }

    /// Commit `tx` and publish staged bus events plus decision provenance.
    pub(crate) fn commit_pending(&self, tx: rusqlite::Transaction<'_>, pending: PendingEvents) -> rusqlite::Result<()> {
        crate::event_publish::commit_and_publish_with_sink(tx, pending, &self.event_bus, self.dispatch_events.as_ref())
    }

    /// Flush staged bus events and decision provenance after a write that
    /// already auto-committed (no enclosing `Transaction`).
    pub(crate) fn flush_pending(&self, pending: PendingEvents) {
        pending.flush(&self.event_bus, self.dispatch_events.as_ref());
    }
}

/// Argument bundle for [`crate::WorkDb::update_task_pr_poll_state`] — grouped to
/// keep the method under clippy's `too_many_arguments` threshold rather than
/// passing six positional `Option<&str>`/`&str` params.
#[derive(Debug, Clone, Copy, Default, bon::Builder)]
#[builder(on(String, into))]
pub struct PrPollStateInput<'a> {
    /// Origin of the observation, included in per-row state transition logs.
    #[builder(default = "unspecified")]
    pub caller: &'a str,
    pub ci_required_state: &'a str,
    pub review_required_state: &'a str,
    pub ci_required_detail: Option<&'a str>,
    pub review_required_detail: Option<&'a str>,
    pub merge_queue_state: Option<&'a str>,
    pub merge_queue_detail: Option<&'a str>,
    /// Raw GitHub mergeability (`"mergeable"` / `"conflicting"` / `"unknown"`)
    /// for this probe, independent of CI/review/merge-queue state — see
    /// `Task::pr_mergeable_state`. Defaults to `""` via `#[derive(Default)]`,
    /// matching the `ci_required_state`/`review_required_state` convention of
    /// treating an empty string as "not yet probed" at the DB layer (the
    /// protocol layer instead normalizes empty to `None`, per `map_task`).
    pub pr_mergeable_state: &'a str,
    /// GitHub's raw `mergeStateStatus` for this probe (`"CLEAN"`,
    /// `"DIRTY"`, `"BLOCKED"`, `"BEHIND"`, `"UNSTABLE"`, `"UNKNOWN"`) — see
    /// `tasks.pr_merge_state_status`'s migration doc for the stored column.
    /// `None` when the probe didn't carry one (rare). Missing / UNKNOWN
    /// observations retain a known value. Backs `boss pr status`.
    pub pr_merge_state_status: Option<&'a str>,
    /// The PR's `headRefOid` at probe time. `None` when GitHub didn't
    /// report one. Backs `boss pr status`'s `head_sha` field with the
    /// current observed head, distinct from
    /// `WorkExecution::pr_head_before` (the snapshot at a specific
    /// execution's run start).
    pub pr_head_sha: Option<&'a str>,
    /// GitHub's `updatedAt` for the PR at probe time (RFC 3339). `None` when
    /// GitHub didn't report one; the stored value is then kept. Backs
    /// `Task::pr_updated_at`, the Review column's Pending-section recency key.
    pub pr_updated_at: Option<&'a str>,
    /// When `true`, `merge_queue_state`/`merge_queue_detail` are left
    /// untouched regardless of the values above. Used for Trunk-owned rows
    /// and a GitHub-native intent's empty first observation; both have a
    /// separate authoritative owner for their next lane transition. Defaults
    /// to `false` (the pre-existing behaviour) via `#[derive(Default)]`.
    pub preserve_merge_queue_state: bool,
}

/// Result of [`crate::WorkDb::get_pr_status_snapshot`] — the columns the merge
/// poller (or a `boss pr status --refresh` call) last observed for a task's
/// PR. Every field beyond `pr_url` is `None` until at least one probe has
/// run. `app::pr_status` maps this into the wire-level `PrStatusView`.
#[derive(Debug, Clone, Default)]
pub struct PrStatusSnapshot {
    pub pr_url: Option<String>,
    pub mergeable: Option<String>,
    pub merge_state_status: Option<String>,
    pub head_sha: Option<String>,
    pub observed_at: Option<String>,
}

/// Outcome of [`crate::WorkDb::update_task_pr_poll_state`].
#[derive(Debug, Clone)]
pub struct PrPollStateOutcome {
    /// `true` when the CI, review, or merge-queue state actually changed
    /// (so the caller should emit a `pr_poll_state_updated` event).
    pub changed: bool,
    /// The `ci_required_state` value stored *before* this update, or `None`
    /// when the column was NULL / the row was absent. Lets the caller detect
    /// a `fail → success` transition and clear a stale "ci failing" badge.
    pub prior_ci_state: Option<String>,
    /// The `merge_queue_state` value stored *before* this update, or `None`
    /// when the column was NULL / the row was absent. Lets the caller detect
    /// merge-queue entry/exit (`_ → "queued"` or `"queued" → _`) and trigger
    /// a whole-queue renumbering pass (`merge_poller::renumber_merge_queue`)
    /// rather than patching only this row.
    pub prior_merge_queue_state: Option<String>,
    /// The `merge_queue_state` the row holds *after* this update. It is the
    /// prior value, not the probe's, whenever the stored lane was preserved:
    /// at the caller's request, or because a merge request is resolving a
    /// conflict or has just been stopped. Report lane changes from this, not
    /// from the probe, or a preserved lane reads as a change on every poll.
    pub merge_queue_state: Option<String>,
}

/// True when a work-database error should be retried rather than treated as a
/// durable refusal. Busy, locked, and I/O faults are transient; domain
/// `bail!` strings and constraint failures are not.
pub fn retryable_work_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        let Some(sql) = cause.downcast_ref::<rusqlite::Error>() else {
            return false;
        };
        matches!(
            sql.sqlite_error_code(),
            Some(
                rusqlite::ErrorCode::DatabaseBusy
                    | rusqlite::ErrorCode::DatabaseLocked
                    | rusqlite::ErrorCode::SystemIoFailure
                    | rusqlite::ErrorCode::DiskFull
                    | rusqlite::ErrorCode::DatabaseCorrupt
                    | rusqlite::ErrorCode::CannotOpen
                    | rusqlite::ErrorCode::OperationAborted
            )
        )
    })
}

/// Outcome of a run-scoped write that must not collapse a transient database
/// fault into a durable refusal.
#[derive(Debug)]
pub enum SpokeWriteError {
    Refused(String),
    Retry(anyhow::Error),
}

impl SpokeWriteError {
    pub fn from_work(err: anyhow::Error) -> Self {
        if retryable_work_error(&err) {
            Self::Retry(err)
        } else {
            Self::Refused(err.to_string())
        }
    }

    pub fn retry(reason: impl Into<String>) -> Self {
        Self::Retry(anyhow::anyhow!(reason.into()))
    }

    pub fn refused(reason: impl Into<String>) -> Self {
        Self::Refused(reason.into())
    }
}

/// Optional submission identity recorded atomically with a spoke run-write.
#[derive(Debug, Clone, Copy)]
pub struct SpokeWriteApplication<'a> {
    pub key: &'a str,
    pub host_id: &'a str,
    pub contract: &'a str,
}

// ---- module tree ----

mod answer_actions;
mod answer_agent_runs;
mod attachments;
mod attention_filing;
mod attention_reconcile;
mod attentions;
mod audit_misc;
mod auto_stop_notice;
mod automations;
pub mod bg_coordinator;
mod blocked_workspace;
mod blocking;
pub mod board_caches;
mod board_notifications;
mod board_patch;
pub mod board_projection;
pub mod board_projection_schema;
pub mod board_review_cache;
pub mod board_runtime_cache;
mod boothby;
pub mod boothby_events;
mod boothby_passes;
mod cached_task_runtimes;
pub mod candidate_tasks;
mod chain_helpers;
mod ci_coordinator_judgement;
mod ci_failure_classifications;
mod ci_failure_identity;
mod ci_merge_rebase;
mod ci_remediation_insert;
mod ci_repair_outcomes;
mod ci_superseded_budget;
mod comment_thread_entries;
mod comments;
mod conflict_deferral;
mod conflict_ladder_telemetry;
mod conflict_mismatch;
mod conflict_res;
mod conflict_resume;
mod conflict_stop;
mod connection_wait;
mod coordinator_guidance_cache;
mod coordinator_handoff_store;
mod coordinator_tmux;
pub mod coordinator_usage;
mod cost_report_db;
mod create_entities;
mod critical_priority;
mod critical_requests;
pub mod db_diagnostics;
mod decision_terminal;
mod decisions;
pub mod deferred_scope;
pub mod deferred_scope_triage;
mod dep_helpers;
mod description_guard;
mod design_postmortem;
mod dispatch;
mod dispatch_admission;
mod dispatch_claim;
mod dispatch_class;
mod dispatch_focus;
mod dispatch_helpers;
mod dispatch_review_recovery;
mod done_sections;
mod driver_allocation;
mod driver_cli_admission;
mod driver_credentials;
mod driver_exhaustion;
mod driver_lookup;
mod driver_quota_failures;
mod driver_quota_history;
mod editorial;
mod effort_escalation_release;
mod engine_rebase_hold;
pub mod event_publish;
mod exec_status_helpers;
mod exec_tail;
mod execution_bookmarks;
mod execution_experiments;
mod execution_guardrails;
mod execution_launch_config;
mod execution_query;
mod execution_recovery_rearm;
mod execution_retention;
mod execution_wait_history;
mod executions_runs;
mod explicit_start_queue;
mod family_outcomes;
mod feedback_target;
pub mod file_count_allowance;
mod finding_confirmation;
pub mod finding_decision;
mod finding_decision_reconcile;
mod finding_disposition_report;
mod finding_dispositions;
mod finding_identity;
mod followup_shape;
pub mod gatekeeper;
mod gatekeeper_bugs;
pub mod gatekeeper_guard;
mod gatekeeper_mutations;
mod gatekeeper_resolution;
mod github_api_usage_db;
mod github_dequeue_identity;
mod github_merge_intents;
mod guard_reasons;
mod guide_comments;
mod guide_feedback;
mod held_revision_release;
mod host_load_db;
mod host_reconcile_queries;
mod host_storage;
mod host_timing;
mod ideas;
mod ingress_writer;
mod insert_helpers;
mod launch_evidence;
mod legacy_store_cleanup;
mod list_filter;
pub mod lock_stats;
mod mappers;
mod merge_blocking;
pub mod merge_conflict_handoff;
mod merge_conflict_merging;
pub mod merge_evidence;
mod merge_intent;
mod merge_intent_audit;
mod merge_intent_continuation;
mod merge_popover;
mod metrics_db;
mod navigator_projection;
mod operator_answer_outcome;
mod operator_disposition;
mod output_types;
pub mod parking;
pub mod parking_reconcile;
pub mod personas;
mod planner_runs;
mod pr_binding;
mod pr_flow;
mod pr_state;
mod pr_terminal_watch;
mod pre_start_failure;
mod prerequisite_decisions;
mod prerequisite_edge_resolution;
mod prerequisite_link;
mod prerequisite_question;
mod prerequisite_wait;
mod preserved_cleanup;
mod preserved_work;
mod products_design;
mod progression_brief_reads;
mod progression_calibration;
mod progression_calibration_data;
mod progression_candidates;
mod progression_done;
mod progression_events;
mod progression_ladder;
mod progression_network;
mod progression_scope;
mod progression_verbs;
mod project_postmortem;
mod prompt_confirmation;
mod proposal_apply;
mod proposals;
mod provider_credits;
mod query_ensure;
mod question_dedup;
pub mod queue_ci_evidence;
pub mod queue_ci_success;
mod queued_display;
mod queued_wait;
mod quota_token_captures;
mod reconcile_history;
mod recurring_read_indexes;
mod remediation_state;
pub mod remote_input_cleanup;
mod review_badge;
mod review_batch_member_lookup;
mod review_batch_quota;
mod review_batch_solo;
mod review_batches;
mod review_drivers;
mod review_findings_followup;
mod review_guide;
mod review_outcomes;
mod review_quota_policy;
mod review_recovery_eligibility;
mod review_scope_gate;
mod review_section;
mod review_section_reason;
mod review_skip_policy;
mod review_verdict_apply;
mod review_verdicts;
mod review_yield_db;
mod revise_doc;
mod revision_ai_review;
mod revision_helpers;
pub mod revision_sequencing;
mod run_rows;
mod schema_automation_provenance;
mod schema_gatekeeper;
mod schema_gatekeeper_guard;
mod schema_gatekeeper_withdrawal;
mod schema_init;
mod schema_provider_credits;
mod semantic_progress;
mod signal_retirement;
mod spoke_custody;
mod spoke_hub;
mod spoke_ingress;
mod spoke_probe;
mod spoke_projection;
mod status_reason;
mod stuck_activity;
mod stuck_report;
mod stuck_snapshot;
pub mod sweep_handles;
mod sweep_reads;
mod task_insert;
mod task_status_audit;
mod task_status_backfill;
mod task_targets;
mod teardown_preservation_attention;
mod trunk_merge_intents;
mod turn_timing;
mod unscheduled_wait;
mod unverified_local_workers;
mod updates;
mod wait_diagnostics;
mod wait_root;
pub mod work_dependencies;
mod workitems;

// ---- local re-exports ----

pub use attachments::{SubmitAttachmentInput, SubmitAttachmentOutcome, check_attachment_caps};
pub use attention_filing::reraise_open_work_item_attention;
// Exported for core's attention_lifecycle; its references to this helper use plain
// code spans rather than intra-doc links.
pub use attention_filing::{UnregisteredAttentionKind, require_registered_attention_kind};
pub use attention_reconcile::AttentionReconcileOutcome;
pub use attentions::ActionedAttentionGroup;
pub use audit_misc::AUDIT_ACTOR_DESIGN_DETECTOR;
pub use audit_misc::AUDIT_ACTOR_HUMAN;
pub use audit_misc::ProjectPropertyAuditEntry;
pub use audit_misc::canonicalize_repo_remote_url;
pub use audit_misc::canonicalize_worker_branch_prefix;
pub use audit_misc::*;
pub use automations::AutomationFireRecord;
pub use board_patch::WorkRuntimePatch;
pub use boothby::{BoothbyActionContext, BoothbyActionGuard};
pub use candidate_tasks::{CandidateIntake, CandidateIntakeOutcome, CandidateOrigin, CandidateTask};
pub use chain_helpers::*;
pub use ci_coordinator_judgement::{CiCoordinatorExtraAttempt, CiJudgementLookup, ResolvedAmbiguousClassification};
pub use ci_failure_classifications::{CiFailureClassificationInsertInput, CiFailureClassificationPatch};
pub use ci_merge_rebase::CiMergeRebase;
pub use ci_repair_outcomes::{
    CiRepairBandaid, CiRepairCiResult, CiRepairExclusion, CiRepairOutcome, CiRepairOutcomeTotals, CiRepairPush,
};
pub use conflict_deferral::{
    CONFLICT_DEFERRAL_ARM_DEFERRED, CONFLICT_STATUS_DEFERRAL_ENDED, CONFLICT_STATUS_DEFERRED, ConflictDeferralEnd,
    ConflictDeferralRecord, ConflictDeferralState,
};
pub use conflict_stop::{
    CONFLICT_WORKSPACE_FAILURE, DeadConflictRevisionVerdict, MAX_RUNG1_LEASE_FAILURES,
    REPEATED_DECLARED_BLOCKER_REASON, conflict_workspace_failed,
};
pub use coordinator_guidance_cache::{
    COORDINATOR_GUIDANCE_CACHE_NAMESPACE, CachedGuidance, REPO_BOSS_GUIDANCE_CACHE_NAMESPACE,
};
pub use coordinator_handoff_store::HANDOFF_METADATA_KEY;
pub use coordinator_tmux::CoordinatorTmuxRecord;
pub use coordinator_usage::{
    COORDINATOR_EXECUTION_ID_PREFIX, COORDINATOR_UNREADABLE_SPAWN_PREFIX, CoordinatorSessionSnapshot,
    CoordinatorUsageSlice, coordinator_slice_id,
};
pub use cost_report_db::RunQueryFilter;
pub use critical_priority::{
    PRIORITY_CRITICAL, authorize_priority_write, critical_refusal, inherited_priority, is_critical,
    refuse_worker_critical_raise,
};
pub use decision_terminal::DecisionAuditContext;
pub use dep_helpers::*;
pub use dispatch::{BoardExecutionPreparation, BoardExecutionRollback, ReviewBatchDispatchFailure};
pub use dispatch_claim::PrerequisiteDispatchHold;
pub use dispatch_class::DispatchClass;
pub use dispatch_helpers::*;
pub use driver_allocation::*;
pub use driver_credentials::*;
pub use driver_exhaustion::*;
pub use driver_quota_history::{DRIVER_QUOTA_RETENTION_DAYS, DRIVER_QUOTA_SAMPLE_INTERVAL};
pub use effort_escalation_release::EffortEscalationRelease;
pub use engine_rebase_hold::{EngineRebaseBlocker, EngineRebaseHold};
pub use event_publish::set_engine_audit_sink;
pub use exec_status_helpers::*;
pub use exec_tail::ClearedExecutionWorkspace;
pub use exec_tail::content_checksum;
pub use execution_bookmarks::RecoverySource;
pub use execution_experiments::LaunchPromptView;
pub use execution_guardrails::{
    DeclareDurableWaitInput, DurableWaitRow, DurableWaitState, EXECUTION_GUARDRAILS_SINCE_METADATA_KEY,
    ExecutionGuardrailEvent, ExecutionGuardrailEventKind, ExecutionGuardrailSummary, GuardrailWaitReconcileOutcome,
    RecordedDurableWait, StaleReapCleanupFailureInput, StaleReapCleanupStage, StaleReapGuardrailInput, StaleReapPath,
    WaitExpiryTransition, WaitSettleOutcome, stale_reap_cleanup_failed_event_key, stale_reap_event_key,
    wait_expired_event_key,
};
pub use execution_launch_config::{ExecutionLaunchRecord, StoredExperimentArms};
pub use execution_retention::{
    DEFAULT_RETENTION_KEEP_PER_WORK_ITEM, DEFAULT_RETENTION_MAX_AGE_SECS, ExecutionPruneOutcome,
    ExecutionRetentionPolicy,
};
pub use executions_runs::{CancelExecutionOpts, ProviderLimitRequeue};
pub use feedback_target::FeedbackTarget;
pub use finding_confirmation::{ANSWER_CONFIRMED, ANSWER_OVERTURNED, CONFIRM_REJECTIONS, OVERTURN_REJECTIONS};
pub use finding_dispositions::FindingDispositionRecord;
pub use gatekeeper::{
    FOLLOWUP_BACKLOG_MAX_ACTIVE_EVENTS, FollowupBacklogProgress, GATEKEEPER_EVALUATION_DEADLINE_SECS,
    GATEKEEPER_QUEUE_BOUND_SECS, GATEKEEPER_QUEUED_DEADLINE_SECS, GatekeeperDeadlineBasis, GatekeeperIngressOutcome,
    GatekeeperPromotionSummary, GatekeeperSessionEndOutcome, GatekeeperStartupReconciliation, GatekeeperTimeoutBound,
    MAX_CONSECUTIVE_AUTONOMOUS_RESOLUTIONS, MAX_GATEKEEPER_EVALUATION_ATTEMPTS, MAX_GATEKEEPER_EVENTS_PER_ITEM_HOUR,
    MAX_LIVE_GATEKEEPER_TURNS_PER_EXECUTION,
};
pub use gatekeeper_mutations::GatekeeperMutationResult;
pub use gatekeeper_resolution::{BG_COORDINATOR_NOTES_KEY, MAX_GATEKEEPER_NOTES_BYTES};
pub use github_api_usage_db::{GithubApiCallRow, GithubApiUsageBucket};
pub use github_merge_intents::{GithubMergeIntent, GithubMergeIntentInsertInput, GithubMergeIntentRecordOutcome};
pub use guard_reasons::*;
pub use host_storage::{HOST_HEALTH_FAILURE_THRESHOLD, Host, HostCapability, HostHealthOutcome};
pub use host_timing::{
    BeginEngineHostSessionOutcome, EngineAvailabilityInterval, EngineAvailabilityKind, EngineHostSession,
    EngineHostSessionExitKind, HOST_TIMING_SINCE_METADATA_KEY, HOST_TIMING_WINDOW_QUERY_MAX, HostClockSampleTrigger,
    HostTimingWindowQuery, OpenEngineHostSession, PersistHostTimingStep, PersistedHostTimingStep,
    RecordOrderlyEngineShutdown, RecoveredEngineGap, StoredHostClockSample, StoredHostTimingBracket,
    StoredHostTimingBracketOutcome,
};
pub use insert_helpers::*;
pub use launch_evidence::{
    LAUNCH_PROMPT_RETENTION_SECS, LaunchEvidenceInput, LaunchEvidenceSummary, LaunchPrompt, StoredLaunchEvidence,
    TreatmentApplication, TreatmentApplications,
};
pub use legacy_store_cleanup::{LegacyStoreCleanup, LegacyStoreCleanupStatus};
pub use mappers::CiInFlightObservation;
pub use mappers::CiRemediationInsertInput;
pub use mappers::ConflictResolutionInsertInput;
pub use mappers::ProducerConflictInsertInput;
pub use mappers::SpeculativeConflictInsertInput;
pub use mappers::*;
pub use merge_conflict_merging::human_reason as human_conflict_stop_reason;
pub use merge_evidence::{MergeEvidence, MergeObservation};
pub use merge_intent::{
    MERGE_INTENT_CLAIMED_REASON, MERGE_QUEUE_ENGINE_FIXABLE_REASONS, MergeIntentCiFixDecline, MergeIntentEnd,
    MergeIntentRearm, MergeIntentRemediation, MergeIntentReviewClearance, MergeQueueDeparture,
    merge_queue_reason_keeps_request,
};
pub use merge_intent_continuation::MergeIntentReviewFixContext;
pub use output_types::AutomationDedupSuppression;
pub use output_types::AutomationSiblingTask;
pub use output_types::HostBoundExecution;
pub use output_types::LatePrCandidate;
pub use output_types::LiveRunCostSnapshot;
pub use output_types::PendingMergeCheck;
pub use output_types::RemoteRunHandle;
pub use output_types::SetRunTranscriptPathOutcome;
pub use output_types::StoredExternalRef;
pub use output_types::StrandedCiRemediationAttempt;
pub use output_types::TmuxIdentity;
pub use output_types::TmuxPaneObservationKind;
pub use output_types::TmuxPaneObservationRecord;
pub use output_types::TmuxPaneObservationWrite;
pub use output_types::TmuxRunHandle;
pub use output_types::WorkerPrCompletion;
pub use output_types::WorkerPrCompletionTarget;
pub use output_types::{ProgressionCompletion, WorkerFailureCompletion};
pub use planner_runs::ClaimPlannerRunInput;
pub use planner_runs::PLANNER_RUN_ENGINE_RESTART_SUMMARY;
pub use planner_runs::PlannerRunPatch;
pub use planner_runs::RunningPlannerRun;
pub use pr_binding::{BLOCKED_REASON_PR_BINDING_UNRESOLVED, PrBindingRepairCandidate, PrBindingSuspicion};
pub use pr_flow::DeferredReviewAdmissionCandidate;
pub use pr_flow::OperatorAnswerOutcome;
pub use pr_flow::QueuedMergeQueueMember;
pub use pr_flow::WorkerFailureBasis;
pub use pr_state::GhPrStateChecker;
pub use pr_state::PR_QUERY_TIMEOUT;
pub use pr_state::PrBaseVerdict;
pub use pr_state::PrInspect;
pub use pr_state::PrMergeClass;
pub use pr_state::PrOpenState;
pub use pr_state::PrStateChecker;
pub use pr_state::RevisionGateError;
pub use pr_state::StaticPrStateChecker;
pub use pr_state::bounded_base_verdict;
pub use pr_state::classify_pr_merge_state;
pub use pr_state::stored_pr_number;
pub use pr_terminal_watch::{
    ORPHANED_REVISION_PR_CLOSED_UNMERGED_BASIS, ORPHANED_REVISION_PR_MERGED_BASIS, OrphanedRevisionChain, PrClose,
};
pub use pre_start_failure::PositioningHold;
pub use preserved_cleanup::{CLOSED_CHAIN_RETENTION_SECS, PreservedCleanup, PreservedCleanupReason};
pub use products_design::{
    attach_task_doc_link_state, attach_task_doc_link_states, attach_task_doc_link_states_for_groups,
    parse_pr_doc_artifact_id, project_for_work_item_updated,
};
pub use progression_brief_reads::{ExecutionDiagnosis, ProductPrCiSnapshot, ProgressionCreateBudget, StatusAuditRow};
pub use progression_candidates::{ProgressionCandidate, ProgressionClauses, ProgressionLaunchBackoff, ProgressionMint};
pub use progression_ladder::{
    ARCHIVE_IT, KEEP_TRYING, LADDER_ATTEMPT_CAP, LadderQuestion, LadderReason, LadderRun, LadderState,
    NO_ACTION_STREAK_CAP, PARK_IT, QUESTION_TEXT, compute_stuck_fingerprint,
};
pub use progression_network::{
    CREATED_VIA_NETWORK_RETRY, NetworkCandidate, NetworkFailureEvidence, NetworkItemRecord, NetworkObservation,
    NetworkRetryOutcome, NetworkSignal, NetworkSignalKind, NetworkVerdict, StoredNetworkProbe,
};
pub use progression_verbs::ProgressionVerbRefusal;
pub use proposal_apply::*;
pub use proposals::AppliedEffortEscalation;
pub use proposals::ProposalApplyFlags;
pub use proposals::SubmitWorkerProposalInput;
pub use proposals::SubmitWorkerProposalOutcome;
pub use query_ensure::*;
pub use queued_display::QueuedDisplaySnapshot;
pub use queued_wait::DispatchWaitSnapshot;
pub use review_batch_quota::ReviewBatchQuotaReconcileOutcome;
pub use review_batch_solo::SOLO_PRE_MERGE_BATCH_RESERVATION_UNITS;
pub use review_batches::{
    MAX_AUTOMATIC_PRE_MERGE_BATCH_GENERATIONS, PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND,
    PR_REVIEW_BATCH_STALE_ATTENTION_KIND, PR_REVIEW_REPORTED_MEMBER_LIVE_ATTENTION_KIND,
    PRE_MERGE_BATCH_RESERVATION_UNITS, REVIEW_BATCH_REPORTED_MEMBER_GRACE_SECS, REVIEW_BATCH_STALE_SECS,
    RetryDeadReviewBatchMember, ReviewBatchCreateInput, ReviewBatchDispatch, ReviewBatchMemberCreateInput,
    ReviewBatchQuorumOutcome, ReviewHoldSettlement,
};
pub use review_drivers::eligible_review_drivers;
pub use review_findings_followup::ReviewFindingsFollowupInsert;
pub use review_findings_followup::*;
pub use review_guide::*;
pub use review_outcomes::ReviewRemediationIncomplete;
pub use review_scope_gate::{
    CHOICE_FOLLOW_UP, CHOICE_IN_SCOPE, CHOICE_OUT_OF_SCOPE, CREATED_VIA_ACCEPTED_PREFIX, CREATED_VIA_FOLLOWUP_PREFIX,
    CREATED_VIA_PREFIX, ReviewScopeAnswerCounts, ReviewScopeProductStats, ReviewScopeStatsBucket,
    ReviewScopeStatsFilter, ReviewScopeStatsReport, ReviewScopeTriggerCounts,
};
pub use review_section::*;
pub use review_verdict_apply::ReviewVerdictApplyStats;
pub use review_verdict_apply::*;
pub use review_verdicts::{
    REVIEW_GATE_OUTCOME_COMPLETED_CLEAN, REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS,
    REVIEW_GATE_OUTCOME_DROPPED_DUPLICATE_HEAD, REVIEW_GATE_OUTCOME_GAVE_UP,
    REVIEW_GATE_OUTCOME_REVISION_CREATION_FAILED, REVIEW_GATE_OUTCOME_SKIPPED_CYCLE_CAP,
    REVIEW_GATE_OUTCOME_SKIPPED_NOOP, REVIEW_GATE_OUTCOME_SKIPPED_NOOP_CLEAN, REVIEW_GATE_OUTCOME_STALE_HEAD,
    ReviewVerdict, ReviewVerdictInput, is_informative_gate_outcome,
};
pub use revision_helpers::normalize_priority;
pub use revision_helpers::*;
pub use run_rows::REDISPATCH_PID_TRUST_SECS;
pub use schema_init::table_exists;
pub use signal_retirement::{ClearResolvedSignal, SignalRetirement};
pub use spoke_custody::{CustodyState, SpokeCustody};
pub use spoke_hub::{
    AmbiguousSpokeAssignment, HOST_COMMAND_LEASE_PREFIX, HOST_COMMAND_SPAWN_PREFIX, HOST_COMMAND_STOP_PREFIX,
    HostOutboxFault, HostTransport, LegacyDestinationHeld, MAX_UNSETTLED_HOST_COMMAND_BYTES,
    MAX_UNSETTLED_HOST_COMMANDS, MIN_RETAINED_SETTLED_HOST_COMMANDS, RunAdmission, SETTLED_HOST_COMMAND_RETENTION_MS,
    SpokeAssignment, SpokeHeldByOtherHost, SpokeHostInUse, SpokeRelease, SpokeRunKey, StoredHostCommand,
    StoredLeaseCommand, host_command_lease_id, host_command_spawn_id, host_command_stop_id,
};
pub use spoke_ingress::{
    MAX_HOST_INGRESS_BYTES, MAX_HOST_INGRESS_RECORDS, SpokeIngressCommit, SpokeIngressResult, SpokeJournalAdmission,
};
pub use spoke_projection::{
    NewSpokeEffect, SpokeAdvance, SpokeAppliedWrite, SpokeEffect, SpokeEffectOutcome, SpokeEffectState,
    SpokeIngressRow, SpokePaneObservation, SpokeProjectionFault, SpokeProjectionPosition, SpokeProjectionStatus,
    SpokeTurnState,
};
pub use sweep_reads::{TaskWaitLabel, TerminalExecutionRef};
pub use task_status_audit::RECONCILIATION_PROPERTY;
pub use task_targets::*;
pub use trunk_merge_intents::{ActiveTrunkMergeIntent, TrunkMergeIntent, TrunkMergeIntentInsertInput};
pub use trunk_merge_intents::{
    TRUNK_INTENT_AWAITING_RESUBMIT, TRUNK_INTENT_SUBMIT_FAILED, TRUNK_INTENT_SUPERSEDED_BY_CONFLICT,
    TRUNK_INTENT_WITHDRAW,
};
pub use turn_timing::{
    RunTurnTimingCapture, RunTurnTimingRecord, StoredRunTurnTiming, TURN_TIMING_SINCE_METADATA_KEY, TurnDurationSource,
    TurnTimingProvider, TurnTimingStatus,
};
pub use unverified_local_workers::INTERRUPTED_SPAWN_REASON;

// ---- crate-internal re-exports ----

// Private on purpose: only the create-path gate that needs to file an attention item
// inside its own transaction (WorkDb::create_automation_task) reaches for the in-tx
// variant; every other caller uses the public, tx-owning WorkDb::create_attention.
use attentions::create_attention_in_tx;
use board_notifications::stage_task_board_change;
use cached_task_runtimes::*;
use create_entities::create_project_in_tx;
pub(crate) use decision_terminal::{DoomedExecution, stage_decision_terminal, stage_doomed_audit_only};
use ideas::list_ideas_in_tx;
// Private on purpose: only the list-read submodules in this crate build these queries.
use list_filter::ListFilterQuery;
pub(crate) use query_ensure::{parse_epoch_opt, read_metadata_epoch};

// ---- test support and unit tests ----

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
#[cfg(test)]
use boss_prose_vocabulary as prose_vocabulary;
#[cfg(any(test, feature = "test-support"))]
pub use pr_flow::insert_question;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use pr_state::FakePrStateChecker;
// Only the unit-test suite (and the resolver itself) call this directly; production
// attach sites go through attach_task_doc_link_state.
#[cfg(test)]
pub use products_design::resolve_task_doc_pointer;
#[cfg(test)]
use schema_init::table_has_column;
#[cfg(test)]
mod answer_proposed_edit_tests;
#[cfg(test)]
mod dispatch_review_recovery_tests;
#[cfg(test)]
mod driver_credentials_tests;
#[cfg(test)]
mod driver_exhaustion_tests;
#[cfg(test)]
mod execution_guardrails_tests;
#[cfg(test)]
mod read_only_tests;
#[cfg(test)]
mod reconcile_history_tests;
#[cfg(test)]
mod sorted_lib_blocks_test;
#[cfg(test)]
mod tests;
