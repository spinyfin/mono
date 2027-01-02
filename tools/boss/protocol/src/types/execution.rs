//! Executions: the kind and status vocabulary, the `WorkExecution` row,
//! and the runs an execution is made of.

use super::attention::CreateAttentionItemInput;
use super::common::{BranchNaming, DispatchPauseScope};
use serde::{Deserialize, Serialize};

/// Opaque per-execution runtime state owned by an agent driver.
///
/// Returned from workspace provisioning and later handed back to the same
/// driver on every teardown path. Boss persists the payload without
/// interpreting it — a future Codex driver may record its Boss-owned
/// per-run `CODEX_HOME` (or archive root) here so teardown and retention
/// never scan a shared provider home or infer one from the engine
/// environment. Claude returns no state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DriverRuntimeState(pub serde_json::Value);

impl DriverRuntimeState {
    /// Wrap an arbitrary JSON value as driver-owned runtime state.
    pub fn new(value: serde_json::Value) -> Self {
        Self(value)
    }

    /// Borrow the underlying JSON value.
    pub fn as_value(&self) -> &serde_json::Value {
        &self.0
    }
}

impl From<serde_json::Value> for DriverRuntimeState {
    fn from(value: serde_json::Value) -> Self {
        Self(value)
    }
}

/// Declares [`ExecutionKind`] and its `ALL` list from one variant list, so
/// a new variant cannot be left out of `ALL`.
macro_rules! execution_kind_enum {
    ($(#[$em:meta])* pub enum $name:ident { $( $(#[$vm:meta])* $variant:ident ),+ $(,)? }) => {
        $(#[$em])*
        pub enum $name { $( $(#[$vm])* $variant ),+ }

        impl $name {
            /// Every variant, generated from the enum definition.
            pub const ALL: &'static [$name] = &[$($name::$variant),+];
        }
    };
}

execution_kind_enum! {
/// Discriminator for the `work_executions.kind` column.  Exhaustive
/// match enforces that every callsite handles new variants explicitly —
/// adding a new kind here produces a compile error at every kind-keyed
/// branch that must reason about it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionKind {
    /// Read-only "mini-coordinator" answer agent (P3a of
    /// `comment-triggered-document-revisions.md`). Spawned to answer a
    /// `question`-classified doc comment in its thread. Distinct from every
    /// implementation/design kind: it runs under a **capability-restricted
    /// dispatch surface** (allowlist, not blocklist) — read-only DB queries,
    /// a read-only workspace checkout, and the post-thread-reply command
    /// only; every mutating tool/RPC is omitted. See the `answer_agent_runs`
    /// tracking table and the engine's `answer_agent` module for the
    /// enforced tool table.
    AnswerAgent,
    AutomationTriage,
    ChoreImplementation,
    CiRemediation,
    ConflictResolution,
    InvestigationImplementation,
    PrReview,
    /// Generates one immutable, source-grounded explanation ("review guide")
    /// of a captured PR comparison, via the enforced read-only Astra
    /// (`codex`/`gpt-6-astra`/`high`) profile. Like [`Self::AnswerAgent`],
    /// this kind has no `tasks` row: `work_executions.work_item_id` is a
    /// `pr_review_guide_source_comparisons.id`, giving free per-comparison
    /// concurrency dedup via `get_live_execution_for_work_item`. Its job can
    /// only read the engine-collected immutable source packet and return
    /// Markdown; it never edits, pushes, comments, or merges. See
    /// `tools/boss/docs/designs/automatic-pr-review-guides.md`.
    PrReviewGuide,
    ProductDesign,
    ProjectDesign,
    /// Administrative agent that diagnoses and unsticks one non-parked work
    /// item that has no live work (design: task-persistence-parking-and-
    /// autonomous-progression, section 2.2). Bound to the stuck item itself
    /// (`work_executions.work_item_id`), minted by the engine's
    /// `progression_sweep` and run in its own pool. It never writes a repository
    /// or a PR branch: anything that needs a diff is expressed as a revision or
    /// a task for a coding agent.
    Progression,
    RevisionImplementation,
    TaskImplementation,
}

}

impl ExecutionKind {
    /// Kinds that never write to a PR branch: the read-only review kinds, which
    /// only read the PR, and `progression`, which holds no checkout at all. They
    /// cannot race a writer for the shared jj backing store, so per-PR writer
    /// serialization (chain serialization) does not apply to them, and a live
    /// one is never a writer on the PR chain.
    pub fn never_writes_pr_branch(&self) -> bool {
        matches!(self, Self::PrReview | Self::PrReviewGuide | Self::Progression)
    }

    /// Whether a run of this kind is given a cube workspace lease. A
    /// `progression` run holds no checkout: it runs in an engine-owned scratch
    /// directory, so lease-keyed spawn, reconcile and teardown paths must not
    /// expect a lease id or workspace for it.
    pub fn holds_cube_lease(&self) -> bool {
        !matches!(self, Self::Progression)
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::AnswerAgent => "answer_agent",
            Self::AutomationTriage => "automation_triage",
            Self::ChoreImplementation => "chore_implementation",
            Self::CiRemediation => "ci_remediation",
            Self::ConflictResolution => "conflict_resolution",
            Self::InvestigationImplementation => "investigation_implementation",
            Self::PrReview => "pr_review",
            Self::PrReviewGuide => "pr_review_guide",
            Self::ProductDesign => "product_design",
            Self::ProjectDesign => "project_design",
            Self::Progression => "progression",
            Self::RevisionImplementation => "revision_implementation",
            Self::TaskImplementation => "task_implementation",
        }
    }
}

impl std::fmt::Display for ExecutionKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ExecutionKind {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "answer_agent" => Ok(Self::AnswerAgent),
            "automation_triage" => Ok(Self::AutomationTriage),
            "chore_implementation" => Ok(Self::ChoreImplementation),
            "ci_remediation" => Ok(Self::CiRemediation),
            "conflict_resolution" => Ok(Self::ConflictResolution),
            "investigation_implementation" => Ok(Self::InvestigationImplementation),
            "pr_review" => Ok(Self::PrReview),
            "pr_review_guide" => Ok(Self::PrReviewGuide),
            "product_design" => Ok(Self::ProductDesign),
            "project_design" => Ok(Self::ProjectDesign),
            "progression" => Ok(Self::Progression),
            "revision_implementation" => Ok(Self::RevisionImplementation),
            "task_implementation" => Ok(Self::TaskImplementation),
            other => Err(format!(
                "unknown execution kind: `{other}`; expected one of: \
                 answer_agent, automation_triage, chore_implementation, ci_remediation, \
                 conflict_resolution, investigation_implementation, pr_review, pr_review_guide, \
                 product_design, project_design, progression, revision_implementation, task_implementation"
            )),
        }
    }
}

/// Declares [`ExecutionStatus`] and its `ALL` list from one variant list, so
/// a new variant cannot be left out of `ALL`.
macro_rules! execution_status_enum {
    ($(#[$em:meta])* pub enum $name:ident { $( $(#[$vm:meta])* $variant:ident ),+ $(,)? }) => {
        $(#[$em])*
        pub enum $name { $( $(#[$vm])* $variant ),+ }

        impl $name {
            /// Every variant, generated from the enum definition.
            pub const ALL: &'static [$name] = &[$($name::$variant),+];
        }
    };
}

execution_status_enum! {
    /// Discriminator for the `work_executions.status` column. Exhaustive
    /// match enforces that every callsite handles new variants explicitly —
    /// adding a new status here produces a compile error at every status-keyed
    /// branch that must reason about it.
    #[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum ExecutionStatus {
        #[default]
        Queued,
        Ready,
        WaitingDependency,
        /// The scheduler has claimed this execution for spawn: a worker slot is
        /// (or is about to be) held and cube setup may be in flight, but
        /// [`Self::Running`] has not been written yet because `start_execution_run`
        /// has not committed.
        ///
        /// This is the missing intermediate between [`Self::Ready`] and
        /// [`Self::Running`]. Without it the row stays `ready` for the whole
        /// 1–10s cube-setup window, and `reconcile_product_executions` — which
        /// rewrites any status [`Self::can_reconcile`] allows — can flip it to
        /// `waiting_dependency` mid-spawn. `can_reconcile` excludes this variant
        /// so that write is a no-op. It is not [`Self::is_live`]: there is no
        /// pane yet, and death sweeps that assume a workspace/pane exist must
        /// not treat a cube-setup row as a live worker.
        Claimed,
        /// The engine has dispatched this execution and its agent is working:
        /// either the engine is still inside `run_execution` (the spawn
        /// window), or the spawn completed and the worker's agent now owns the
        /// turn loop in its pane. Either way *something is making progress*,
        /// and nothing is blocked on a person.
        ///
        /// This is the status a healthy pane-hosted worker sits in for the bulk
        /// of its life. Until mono#2673 it was `WaitingHuman`, written
        /// unconditionally by `PaneSpawnRunner` the instant the pane came up —
        /// so the stored value contradicted the worker's own hook stream for
        /// the entire run.
        Running,
        /// The worker's agent is blocked on a person: it emitted its driver's
        /// awaiting-input signal (Claude's `Notification` hook) and will not
        /// make further progress until a human or the coordinator replies.
        ///
        /// This is the durable projection of
        /// `boss_protocol::WorkerActivity::WaitingForInput`, and the two are
        /// kept in agreement by the engine's worker-event dispatcher — see
        /// `tools/boss/docs/worker-liveness-contract.md`. It is written *only*
        /// on that transition and cleared the moment the worker resumes, so a
        /// row reading `waiting_human` means the pane really is waiting.
        ///
        /// It is NOT a post-spawn park state, and nothing may write it to mean
        /// "the engine has handed off". Use [`Self::Running`] for that.
        WaitingHuman,
        WaitingReview,
        WaitingMerge,
        Completed,
        Failed,
        Abandoned,
        Cancelled,
        Orphaned,
    }
}

impl ExecutionStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Ready => "ready",
            Self::WaitingDependency => "waiting_dependency",
            Self::Claimed => "claimed",
            Self::Running => "running",
            Self::WaitingHuman => "waiting_human",
            Self::WaitingReview => "waiting_review",
            Self::WaitingMerge => "waiting_merge",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Abandoned => "abandoned",
            Self::Cancelled => "cancelled",
            Self::Orphaned => "orphaned",
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Abandoned | Self::Cancelled | Self::Orphaned
        )
    }

    pub fn is_live(&self) -> bool {
        matches!(self, Self::Running | Self::WaitingHuman)
    }

    pub fn can_reconcile(&self) -> bool {
        matches!(self, Self::Queued | Self::Ready | Self::WaitingDependency)
    }

    /// No worker has started a run yet: the reconcilable queue states plus
    /// [`Self::Claimed`] (scheduler CAS covering cube setup). Use this
    /// instead of [`Self::can_reconcile`] at sites that must treat the
    /// spawn window as still pre-run — `can_reconcile` deliberately
    /// excludes [`Self::Claimed`] so the product reconciler cannot clobber
    /// an in-flight dispatch.
    pub fn is_pre_run(&self) -> bool {
        self.can_reconcile() || matches!(self, Self::Claimed)
    }

    /// Statuses from which `start_execution_run` and the pre-start-failure
    /// write may proceed. [`Self::Ready`] is the pre-claim queue state;
    /// [`Self::Claimed`] is the scheduler's CAS token covering cube setup.
    /// Everything else — including [`Self::WaitingDependency`] — is rejected.
    /// This is the readiness guard, updated for the claimed-status model;
    /// it is not a weakening of the `waiting_dependency` rejection.
    pub fn can_begin_run(&self) -> bool {
        matches!(self, Self::Ready | Self::Claimed)
    }
}

impl std::fmt::Display for ExecutionStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ExecutionStatus {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "queued" => Ok(Self::Queued),
            "ready" => Ok(Self::Ready),
            "waiting_dependency" => Ok(Self::WaitingDependency),
            "claimed" => Ok(Self::Claimed),
            "running" => Ok(Self::Running),
            "waiting_human" => Ok(Self::WaitingHuman),
            "waiting_review" => Ok(Self::WaitingReview),
            "waiting_merge" => Ok(Self::WaitingMerge),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "abandoned" => Ok(Self::Abandoned),
            "cancelled" => Ok(Self::Cancelled),
            "orphaned" => Ok(Self::Orphaned),
            other => Err(format!(
                "unknown execution status: `{other}`; expected one of: \
                 queued, ready, waiting_dependency, claimed, running, waiting_human, \
                 waiting_review, waiting_merge, completed, failed, abandoned, \
                 cancelled, orphaned"
            )),
        }
    }
}

/// `work_executions.kind` discriminator for an automation triage execution
/// (Maint task 6). Kept as a constant alias; prefer `ExecutionKind::AutomationTriage`
/// in new code.
pub const EXECUTION_KIND_AUTOMATION_TRIAGE: &str = "automation_triage";

/// Execution kind for an independent reviewer agent. Kept as a constant
/// alias; prefer `ExecutionKind::PrReview` in new code.
pub const EXECUTION_KIND_PR_REVIEW: &str = "pr_review";

/// `work_executions.kind` discriminator for a read-only answer-agent run
/// (P3b of `comment-triggered-document-revisions.md`). Kept as a constant
/// alias, mirroring [`EXECUTION_KIND_AUTOMATION_TRIAGE`]; prefer
/// `ExecutionKind::AnswerAgent` in new code.
pub const EXECUTION_KIND_ANSWER_AGENT: &str = "answer_agent";

/// `task_blocked_signals.reason` literal stamped when a CI-remediation worker
/// classifies a failure as flaky/infra and re-triggers the failing job rather
/// than pushing a code change (`boss engine ci mark-retriggered`). Unlike the
/// `ci_failure` reasons this signal does NOT move the parent to
/// `status='blocked'`: the verdict is "the agent attributed the failure to
/// infra, re-ran CI, and there is nothing to push." It surfaces a flake tag on
/// the task card and tells the completion path to park the worker (awaiting the
/// CI retry / a human decision) instead of probing it for a diff that will
/// never exist. Cleared when the PR's CI resolves or a fresh remediation
/// attempt supersedes the verdict.
pub const BLOCKED_REASON_CI_FLAKY_RETRIGGERED: &str = "ci_flaky_retriggered";

/// `tasks.blocked_reason` literal stamped when a CI-fix revision (or a PR
/// whose only failing check is known-red on `main`) is waiting for a later
/// `main` build to pass the failing check before resuming.
pub const BLOCKED_REASON_WAITING_MAIN_CI: &str = "waiting_main_ci";

/// `work_executions.terminal_cause` for a run that ended because its worker
/// submitted a question for the owner. The run is an intentional outcome, not
/// a crash.
pub const TERMINAL_CAUSE_AWAITING_OWNER_ANSWER: &str = "awaiting_owner_answer";

#[derive(Debug, Clone, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CreateExecutionInput {
    pub work_item_id: String,
    /// When `true`, cube will be invoked with `--allow-dirty` so it
    /// reclaims the preferred workspace with uncommitted work intact.
    /// Set on recovery redispatches and merge-cancelled review followups.
    #[serde(default)]
    #[builder(default)]
    pub allow_dirty: bool,

    pub kind: ExecutionKind,
    /// When true, the cube lease fallback degrades silently to any free
    /// workspace if the preferred workspace is gone or leased. Used for
    /// `revision_implementation` warmth and merge-cancelled review followups.
    #[serde(default)]
    #[builder(default)]
    pub prefer_is_soft: bool,

    pub cube_lease_id: Option<String>,
    pub cube_repo_id: Option<String>,
    pub cube_workspace_id: Option<String>,
    pub finished_at: Option<String>,
    /// PR URL to bind to this execution row at creation time. For
    /// `revision_implementation` this is the chain root's `pr_url` so
    /// the SHA-delta gate can snapshot and verify the parent PR HEAD.
    #[serde(default)]
    pub pr_url: Option<String>,

    pub preferred_workspace_id: Option<String>,
    pub priority: Option<i64>,
    pub repo_remote_url: Option<String>,
    pub started_at: Option<String>,
    pub status: Option<ExecutionStatus>,
    pub workspace_path: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CreateRunInput {
    pub agent_id: String,
    pub execution_id: String,
    pub artifacts_path: Option<String>,
    pub error_text: Option<String>,
    pub finished_at: Option<String>,
    pub result_summary: Option<String>,
    pub started_at: Option<String>,
    pub status: Option<String>,
    pub transcript_path: Option<String>,
}

/// Why a worker-failure status write happened.
///
/// The shipped `blocked_reason` trigger records a new `worker_failed`
/// observation for every variant, even when the displayed reason is
/// unchanged; its repeat-observation list is generated from [`Self::ALL`].
/// [`Self::OperatorNo`] remains the historical basis for a declined answer
/// that parked the task; live No answers now redispatch.
/// A delivery whose conflict resolution cannot be verified is recorded as
/// [`Self::DeliveredWithoutPr`]: the worker declared delivery that the engine
/// could not confirm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerFailureBasis {
    BlockingDialogOnScreen,
    NudgeBreaker,
    DeclaredBlocked,
    DeliveredWithoutPr,
    ForeignPrBinding,
    /// A new bind of a PR that has already merged into a branch other than
    /// the repository default. Distinct from [`Self::ForeignPrBinding`]: the
    /// PR is not held by another work item; it is not a deliverable because
    /// it cannot be retargeted.
    MergedUnsupportedBase,
    OperatorNo,
}

macro_rules! worker_failure_basis_variants {
    ($($variant:ident => $str:literal),+ $(,)?) => {
        impl WorkerFailureBasis {
            /// Every basis, sharing the exhaustive string mapping.
            pub const ALL: &'static [WorkerFailureBasis] = &[$(WorkerFailureBasis::$variant),+];
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $str),+ }
            }
        }
    };
}

worker_failure_basis_variants! {
    BlockingDialogOnScreen => "blocking_dialog_on_screen",
    NudgeBreaker => "nudge_breaker",
    DeclaredBlocked => "declared_blocked",
    DeliveredWithoutPr => "delivered_without_pr",
    ForeignPrBinding => "foreign_pr_binding",
    MergedUnsupportedBase => "merged_unsupported_base",
    OperatorNo => "operator_no",
}

impl WorkerFailureBasis {
    /// Whether a failure with this basis is a worker's declared blocker that
    /// was never turned into a typed question (design section 2.9): the worker
    /// stopped and asked for a human without saying what it needs. Such a row
    /// is not a hold; it is a progression candidate with the
    /// `progression.stuck_after` grace waived, so it is picked up within one
    /// sweep interval. The other bases are real failures that age like any other
    /// stuck state, and `OperatorNo` is the owner's recorded refusal.
    pub fn waives_progression_grace(self) -> bool {
        matches!(self, Self::DeclaredBlocked | Self::NudgeBreaker)
    }

    /// Inverse of [`Self::as_str`]. Unknown strings are rejected so a
    /// caller cannot stamp an unattributed basis.
    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|basis| basis.as_str() == value)
    }
}

impl std::fmt::Display for WorkerFailureBasis {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for WorkerFailureBasis {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| format!("unknown worker failure basis `{s}`"))
    }
}

#[cfg(test)]
mod worker_failure_basis_tests {
    use super::WorkerFailureBasis;
    use std::str::FromStr;

    #[test]
    fn as_str_parse_and_from_str_roundtrip_every_variant() {
        for basis in WorkerFailureBasis::ALL {
            assert_eq!(WorkerFailureBasis::parse(basis.as_str()), Some(*basis));
            assert_eq!(WorkerFailureBasis::from_str(basis.as_str()).unwrap(), *basis);
            assert_eq!(basis.to_string(), basis.as_str());
        }
    }

    #[test]
    fn parse_rejects_unknown_values() {
        assert_eq!(WorkerFailureBasis::parse("not_a_basis"), None);
        assert!(WorkerFailureBasis::from_str("not_a_basis").is_err());
    }
}

/// Everything needed to finish the active run of an execution in one atomic
/// DB transaction (see `WorkDb::finish_execution_run`): the execution's new
/// status, the run's terminal status and result/error text, whether to clear
/// the workspace lease columns, and an optional execution-scoped attention
/// item to file. Bundled into a builder-constructed input so the DB method
/// stays under clippy's argument-count threshold, mirroring `CreateRunInput`.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct FinishExecutionRunInput {
    pub execution_id: String,
    pub run_id: String,
    pub execution_status: ExecutionStatus,
    pub run_status: String,
    pub result_summary: Option<String>,
    pub error_text: Option<String>,
    /// Completion delivery source recorded when `execution_status` is `Completed`.
    pub completion_source: Option<String>,
    /// Null the `cube_lease_id` / `cube_workspace_id` / `workspace_path`
    /// columns as part of finishing. Defaults to `false` (leave the lease
    /// intact) — only terminal/failure paths that release the workspace set
    /// this.
    #[builder(default)]
    pub clear_workspace_lease: bool,
    /// Increment the durable count of failures that occurred before a worker
    /// process became live. Pane-spawn and spawn-config failures happen after
    /// the run row starts, but still belong in this counter because no worker
    /// ever received the prompt. Independent of [`Self::record_last_error`]:
    /// a `SlotBusy` rejection still records the reason without counting as a
    /// retryable pre-start failure.
    #[builder(default)]
    pub increment_pre_start_failure_count: bool,
    /// Persist pre-start launch failure, including slot collisions, through teardown.
    #[builder(default)]
    pub launch_failed: bool,
    /// Write `error_text` onto `work_executions.last_error`. Decoupled from
    /// [`Self::increment_pre_start_failure_count`] so every pre-pane failure
    /// (including `SlotBusy`) persists the reason even when the counter is
    /// left alone.
    #[builder(default)]
    pub record_last_error: bool,
    /// Optional worker-failure basis recorded on the linked work item in
    /// this same transaction. A spawn-time blocking-dialog refusal uses
    /// this so the dispatcher is the only writer that terminalizes the
    /// execution: the task is parked `blocked` with that audit basis
    /// rather than demoted back onto the dispatch queue.
    pub worker_failure_basis: Option<WorkerFailureBasis>,
    pub attention: Option<CreateAttentionItemInput>,
}

/// One row in the unified `boss engine attempts list` v2 result —
/// design Phase 11 #36. A small projection across three attempt
/// subsystems (`conflict_resolutions`, `rebase_attempts`,
/// `ci_remediations`) with a `kind` discriminator. The full per-row
/// state still lives on its origin table; this view is the columns the
/// shared list view needs (id, kind, status, work item, PR, reason,
/// timestamps) — callers fetching deeper detail switch to the
/// kind-specific `show` verb.
///
/// `kind` is one of:
/// - `"conflict"`  — `conflict_resolutions` row (merge-conflict flow)
/// - `"rebase"`    — `rebase_attempts` row (auto-rebase flow)
/// - `"ci"`        — `ci_remediations` row (CI-failure flow)
///
/// `work_item_id` is the parent's id where the kind has one;
/// `rebase_attempts` is keyed on `dependent_pr_url`, so its
/// `work_item_id` may be `None` (depending on schema as it lands).
///
/// `extra` carries kind-specific scalar values that are useful in the
/// shared list view but don't justify a column — currently
/// `attempt_kind` for `ci` rows. The contract is "stringly typed
/// extras"; consumers index by key and tolerate absence.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct EngineAttemptListEntry {
    pub id: String,
    pub product_id: String,
    pub created_at: String,
    /// Kind-specific scalar columns the consumer may want to render
    /// (e.g. `attempt_kind` for `ci`). Stringly-typed; consumers
    /// fall back to the kind-specific `show` verb for deep detail.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub extra: std::collections::BTreeMap<String, String>,

    pub kind: String,
    pub pr_url: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item_id: Option<String>,
}

/// Typed discriminator for [`BackgroundWorkItem::kind`] — the two v1
/// sources of the "Background task visibility" toolbar badge (design
/// `background-task-visibility-toolbar-affordance-for-engine-background-work.md`).
/// Unlike [`EngineAttemptListEntry::kind`] this is a proper enum: the
/// badge's whole point is a closed, engine-decided membership, so a new
/// source must be a compile-time decision here rather than a new string
/// literal a consumer has to recognise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundWorkKind {
    /// A `planner_runs` row still `outcome = 'running'` and at least the
    /// engine's anti-flicker threshold old.
    ProjectPlanner,
    /// A `conflict_resolutions` row whose mechanical rung
    /// (`mechanical_rung_in_flight`) is executing right now in this
    /// process.
    ConflictRemediation,
}

/// One item in the global background-work snapshot returned by
/// [`crate::wire::FrontendRequest::ListEngineAttempts`] when
/// `include_background_work` is set — design "Background task
/// visibility: only long-lived, headless engine work enters the
/// toolbar badge". Deliberately minimal: only the fields the read-only
/// popover needs, with every value already fully engine-authored so the
/// app renders the snapshot without reconstructing source state.
///
/// Eligibility (what makes a row appear here at all) lives entirely in
/// the engine — see `crate::background_work` in `boss-engine-core` and
/// the design's "Eligibility invariant" section. This type carries no
/// filtering logic of its own.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct BackgroundWorkItem {
    /// Stable id namespaced by source: `"<kind>:<source_id>"`, so ids
    /// from the two sources can never collide even though their raw
    /// primary keys are drawn from different tables.
    pub id: String,
    pub kind: BackgroundWorkKind,
    /// Engine-authored phase text for the current state, e.g. `"Planning
    /// <project>"` or `"Rebasing <work item>"`. Changes over the item's
    /// lifetime (a conflict remediation can move between mechanical
    /// rungs); `title` does not.
    pub phase: String,
    pub product_id: String,
    /// The owning row's own primary key (`planner_runs.id` or
    /// `conflict_resolutions.id`) — how a consumer reconciles this item
    /// with the source-specific model it already has (e.g. the
    /// project-card planner affordance).
    pub source_id: String,
    /// Engine-authored, kind-derived heading — stable for the item's
    /// whole lifetime, unlike `phase`.
    pub title: String,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,

    /// Operation start time, populated only for `project_planner` items
    /// (`planner_runs.created_at`, the claim time). Mechanical conflict
    /// rungs omit it: neither source records lease-acquisition time, and
    /// fabricating one would misrepresent how long the rung has run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExecutionReconcileResult {
    pub created: Vec<WorkExecution>,
    pub updated: Vec<WorkExecution>,
}

/// Where a pause-only forced-dispatch request originated. Carried as
/// provenance on [`RequestExecutionInput::entry_point`] so the resulting
/// override / refusal dispatch event (see
/// `docs/designs/operator-forced-dispatch-while-dispatch-is-paused.md`)
/// records which caller exercised the override — `bossctl work start
/// --force` or a confirmed macOS drag-to-Doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchAdmissionEntryPoint {
    Cli,
    AppDrag,
    OperatorAnswer,
}

/// Stable reason code naming one constraint [`DispatchAdmission`] (or a
/// refused pause-bypass [`RequestExecutionInput`]) reports as blocking
/// dispatch. This list mixes two different kinds of constraint — see the
/// design doc's "Exactly what force overrides" section:
///
/// - `INTERACTIVE_CONCURRENCY_CAP`, `UNMET_DEPENDENCY`,
///   `INELIGIBLE_STATUS`, and `FOCUS_MODE` are genuinely enforced: force never
///   bypasses them.
/// - `CHURN_GUARD_PARKED`, `AUTOSTART_DISABLED`, and `DELIBERATE_PARKED`
///   are informational only (see `INFORMATIONAL_ONLY_BLOCKER_CODES` in
///   `coordinator/dispatch_admission.rs`) — an explicit dispatch request
///   (`bossctl work start`, kanban drag-to-Doing) has always cleared them,
///   forced or not, so they are reported here purely for confirmation-dialog
///   transparency, never as a refusal reason. Automatic mint paths consult
///   `DELIBERATE_PARKED` as a **blocking** fact.
///
/// The dispatch pause itself is reported separately via
/// [`DispatchPauseSnapshot`], not as a blocker code, since a pause is the
/// one thing that *can* be overridden.
pub const ADMISSION_BLOCKER_INTERACTIVE_CONCURRENCY_CAP: &str = "interactive_concurrency_cap";
pub const ADMISSION_BLOCKER_UNMET_DEPENDENCY: &str = "unmet_dependency";
pub const ADMISSION_BLOCKER_CHURN_GUARD_PARKED: &str = "churn_guard_parked";
pub const ADMISSION_BLOCKER_AUTOSTART_DISABLED: &str = "autostart_disabled";
pub const ADMISSION_BLOCKER_DELIBERATE_PARKED: &str = "deliberate_parked";
pub const ADMISSION_BLOCKER_INELIGIBLE_STATUS: &str = "ineligible_status";
/// The work item is outside the dispatch focus set (`bossctl dispatch
/// focus`). Genuinely enforced, like the concurrency cap: a pause-only force
/// start never bypasses it. `bossctl agents launch` is the explicit override.
pub const ADMISSION_BLOCKER_FOCUS_MODE: &str = "focus_mode";

/// One non-overridable reason [`DispatchAdmission`] found dispatch would
/// currently refuse for, independent of the dispatch pause.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DispatchAdmissionBlocker {
    /// One of the `ADMISSION_BLOCKER_*` constants above.
    pub code: String,
    /// Operator-facing text naming the blocker, ready to render verbatim.
    pub message: String,
}

/// Snapshot of the global dispatch pause as observed by
/// [`DispatchAdmission`]. `paused_since_epoch_s` doubles as the pause's
/// "generation": the app echoes it back on
/// [`RequestExecutionInput::observed_pause_since_epoch_s`] so the engine
/// can tell a stale confirmation (the pause was lifted, or re-raised with a
/// different reason) from a fresh one — see the design's "pause-generation
/// race" handling.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct DispatchPauseSnapshot {
    #[builder(default)]
    pub active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_since_epoch_s: Option<u64>,
    /// What the pause holds (`"new_work"` / `"all_spawns"`); see
    /// [`DispatchPauseScope`]. `None` when not `active`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<DispatchPauseScope>,
    /// `true` only when `active`, `origin == "operator"`, and `scope` is
    /// `new_work` — a breaker-originated pause is never overridable, since
    /// it signals the spawn path itself is unhealthy rather than an operator
    /// decision to hold work back, and an operator `all_spawns` pause says
    /// the same thing in the operator's own words.
    pub overridable: bool,
}

/// Read-only answer to "would this work item dispatch right now, and if
/// not, why not?" — returned by `EvaluateDispatchAdmission` and computed by
/// the exact same reason-producing function the mutating
/// `RequestExecution` pause-bypass path consults, so the confirmation this
/// backs never promises something the mutating request doesn't also honor.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct DispatchAdmission {
    pub work_item_id: String,
    /// `true` when the work item would dispatch right now with no override
    /// at all (not paused, and `blockers` is empty).
    pub would_dispatch: bool,
    pub pause: DispatchPauseSnapshot,
    /// Every blocker currently present, independent of the pause — a mix
    /// of enforced and informational-only codes; see the
    /// `ADMISSION_BLOCKER_*` doc above for which is which. Force never
    /// clears an enforced one; it has always cleared the informational-only
    /// ones regardless of force. The app renders the enforced subset (the
    /// Swift `DispatchAdmission.hardBlockers` computed property) as reasons
    /// a confirmation cannot promise to overcome, and the rest for
    /// transparency only.
    #[serde(default)]
    #[builder(default)]
    pub blockers: Vec<DispatchAdmissionBlocker>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct RequestExecutionInput {
    /// Internal pending-work start: reuse any execution that has already run
    /// instead of recovering or restarting it. Checked under the request's
    /// write transaction so a concurrent lost-response retry cannot mint a run.
    #[serde(skip)]
    #[builder(default)]
    pub never_restart: bool,
    /// Internal board intent captured before review preparation restores status.
    #[serde(skip)]
    #[builder(default)]
    pub restore_review: bool,
    pub work_item_id: String,
    /// Request cube to reclaim the preferred workspace with its dirty
    /// working copy intact (passed through to `CreateExecutionInput`
    /// and stored on the `work_executions` row). Set `true` on the
    /// orphan recovery re-dispatch path; `false` everywhere else.
    #[serde(default)]
    #[builder(default)]
    pub allow_dirty: bool,

    /// Skip the dispatcher's pool-cap deferral. With `force = false`
    /// (the default), `RequestExecution` is the soft "queue this and
    /// dispatch when a slot frees up" verb. With `force = true`
    /// (`bossctl agents launch`), the engine grows the worker pool by
    /// one slot up to its regular hard cap. [`Self::allow_overflow`] also
    /// permits bounded main-pool overflow when every regular slot is busy.
    ///
    /// Distinct from [`Self::bypass_dispatch_pause`]: this bit is
    /// pool-growth only and never touches the dispatch pause; the two
    /// must never be conflated on the wire or by any CLI flag path.
    #[serde(default)]
    #[builder(default)]
    pub force: bool,

    /// Allow up to eight main-pool overflow slots for this explicit launch.
    /// Requires `force`; never inherited by background dispatch or retries.
    #[serde(default)]
    #[builder(default)]
    pub allow_overflow: bool,

    /// Bypass an active *operator*-originated global dispatch pause for
    /// this request only — see
    /// `docs/designs/operator-forced-dispatch-while-dispatch-is-paused.md`.
    /// Never grows a worker pool, never skips the interactive concurrency
    /// cap, dependency gating, or any other admission constraint — see
    /// [`DispatchAdmission`] for the full list this does not touch. A
    /// breaker-originated pause is never overridable regardless of this
    /// flag. Requires [`Self::entry_point`] to be set.
    #[serde(default)]
    #[builder(default)]
    pub bypass_dispatch_pause: bool,

    /// Who is asking for [`Self::bypass_dispatch_pause`] — required
    /// whenever that flag is set, so the resulting override/refusal
    /// dispatch event carries provenance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_point: Option<DispatchAdmissionEntryPoint>,

    /// The pause's `paused_since_epoch_s` "generation" the caller observed
    /// before deciding to bypass it — normally populated from a prior
    /// `EvaluateDispatchAdmission` response. `None` (the CLI's case, which
    /// has no prior observation to go stale) means "don't compare, just
    /// evaluate the current pause fresh." When `Some` and the engine's
    /// current pause state no longer matches (lifted, or re-raised with a
    /// different origin/reason/generation), the engine does not treat this
    /// as a confirmed override of the *current* pause — see the design's
    /// pause-generation race handling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_pause_since_epoch_s: Option<u64>,

    /// `true` when a human-initiated start (kanban drag, `bossctl work
    /// start`, an affirmative answer to the item's question) is asking for
    /// this execution. Only an explicit start re-opens a retired spawning
    /// attempt of an engine-spawned revision and lifts the block that
    /// retirement left; automatic recovery sweeps leave it `false`.
    #[serde(default)]
    #[builder(default)]
    pub explicit_start: bool,

    /// Actor for every status and flag write this request makes, including
    /// `last_status_actor`; the RequestExecution handler overwrites it from
    /// the socket peer. Automatic callers leave it unset so those writes
    /// record `engine`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit_actor: Option<String>,

    /// Ledger caller identity for those writes (`rpc:request_execution …` or
    /// `board_drop:request_execution …`). Combined with the helper name
    /// (`explicit_start_clears_deferred`) at the write. Automatic callers
    /// set this to the code path that requested the execution
    /// (`reconcile_active_dispatch`, `rescan_active_dispatch`,
    /// `dispatch_failure_recovery`, `preemption_requeue`,
    /// `slot_busy_replacement`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit_basis: Option<String>,

    pub preferred_workspace_id: Option<String>,
    pub priority: Option<i64>,
    /// Host selected for this one dispatch request. This is intentionally
    /// request-scoped: the coordinator applies it only to the execution it
    /// creates or refreshes, and does not copy it onto the work item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_host_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct WorkExecution {
    /// Recorded experiments, populated by execution RPC read projections.
    /// Boxed to keep `WorkExecution` (and `FrontendEvent` variants carrying it)
    /// off the async stack in debug/fastbuild test frames.
    #[serde(default)]
    #[builder(default)]
    pub experiments: Box<crate::ExecutionExperiments>,
    pub id: String,
    pub work_item_id: String,
    /// The task this execution should be filed under in a task-scoped
    /// executions/transcripts view, when that differs from `work_item_id`.
    /// For [`ExecutionKind::PrReviewGuide`] this is the stored
    /// `work_executions.owner_task_id` (the task that owns the PR the guide
    /// explains). `None` means `work_item_id` already names the owning task
    /// (every other kind), the execution has no task, or a guide's owner
    /// was never recorded (the comparison was already pruned before the
    /// owner column was backfilled, or the root task row no longer exists).
    /// Read paths that list executions for a task (`WorkDb::list_executions`,
    /// `WorkDb::list_executions_for_chain`) populate this from the stored
    /// column; the comparison id in `work_item_id` remains the run's owner
    /// for dedup and finalize.
    #[serde(default)]
    pub owning_task_id: Option<String>,
    /// The agent driver that actually launched this execution. `None` means
    /// the execution predates launch-configuration recording or never made it
    /// as far as a worker spawn; it must not be presented as a default driver.
    #[serde(default)]
    pub driver: Option<String>,
    /// The model slug the launched driver actually received. This is frozen
    /// with [`Self::driver`] rather than re-resolved from current policy, so a
    /// later model-policy edit cannot rewrite execution history.
    #[serde(default)]
    pub model: Option<String>,
    /// The work-item effort level at the moment this execution launched.
    /// `None` with a recorded driver means the run was intentionally
    /// unclassified; `None` with no driver is a pre-recording execution.
    #[serde(default)]
    pub effort_level: Option<super::common::EffortLevel>,
    /// Recorded when the row is created on the orphan recovery re-dispatch
    /// path (when the predecessor execution was `orphaned`) and for
    /// merge-cancelled review followups. Dispatch does not read it: it
    /// always leases a clean workspace (never `--allow-dirty`) and recovers
    /// the predecessor's work through its preserved tip. The transient-recovery
    /// auto-resume path (`WorkDb::request_resume_execution`) does not set it.
    /// Normal first-time dispatches leave this `false`.
    #[serde(default)]
    #[builder(default)]
    pub allow_dirty: bool,

    /// Branch-naming strategy snapshotted from the owning product's
    /// `editorial_rules.branch_naming` at execution spawn time. Frozen
    /// here so that the engine can reconstruct the expected branch name
    /// from `state.db` alone, even after the product's rule changes.
    /// `NULL` in the DB (pre-migration rows) deserialises as the default
    /// [`BranchNaming::BossExecPrefix`], preserving historical behaviour.
    #[serde(default)]
    #[builder(default)]
    pub branch_naming: BranchNaming,

    pub created_at: String,
    pub kind: ExecutionKind,
    /// Number of pre-start failures (cube_repo_ensure, workspace_lease,
    /// change_create, run_start, spawn-config composition, pane spawn)
    /// accumulated on this execution row. The
    /// engine retries up to N times before marking the execution `failed`
    /// permanently. Reset to 0 on a fresh `ready` execution.
    #[serde(default)]
    #[builder(default)]
    pub pre_start_failure_count: i64,

    /// Most recent pre-start / pane-spawn failure text the engine recorded
    /// for this execution. Set at the same moment the engine logs
    /// `spawn aborted` / `record_pre_start_failure`, including intermediate
    /// retries that write no `work_runs` row, and by requested-host
    /// pre-start cancels that opt into recording their failure reason.
    /// Ordinary cancels (parent PR merged, pause-only refusal, explicit
    /// `executions cancel`) leave this unset. Cleared when a run actually
    /// starts. `None` when this execution has never failed to start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,

    /// Superseding PR reference recorded when this execution closed its bound
    /// PR as superseded with approval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by_pr: Option<String>,

    /// The host the scheduler selected for the most recent attempt.
    /// `None` for an execution that has never been placed (still waiting
    /// for a worker) and for rows that ran on the engine's own machine
    /// before host binding was recorded. This is a runtime-half field: the
    /// worker-tier sanitizer strips it from every row sent to a worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,

    /// Id of the work item or execution the current dispatch wait is held
    /// behind (for example the predecessor an `awaiting_predecessor_*`
    /// reason names). `None` whenever [`Self::dispatch_wait_reason`] is
    /// `None` or the reason has no single blocker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_wait_blocker_id: Option<String>,

    /// Which producer minted this execution (`progression_sweep` for a
    /// progression pass). `None` for an execution created by the ordinary
    /// reconcile and request paths, and for rows that predate the column.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_via: Option<String>,

    /// `true` when this execution failed before a worker process became
    /// live (workspace lease, spawn-config, or pane-spawn failure) and the
    /// failure persisted through teardown. Distinguishes "the launch never
    /// started" from "a worker started and then failed".
    #[serde(default)]
    #[builder(default)]
    pub launch_failed: bool,

    /// `true` when this execution was force-launched (`--force`) past the pool
    /// and pause gates.
    #[serde(default)]
    #[builder(default)]
    pub force_launched: bool,

    /// Set while a non-terminal execution holds a forced admission over a
    /// conflicting-state refusal. Cleared when it reaches a terminal status,
    /// so `false` on a terminal row says nothing about how it was admitted.
    #[serde(default)]
    #[builder(default)]
    pub operator_forced_admission: bool,

    /// The progression-pass disposition recorded when a progression run
    /// declared done (`progressed`, `no_action`, `asked`, `withdrawn`).
    /// `None` for every execution that is not a progression run, or whose
    /// run has not declared yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progression_disposition: Option<String>,

    /// When `true`, the cube workspace preference (`preferred_workspace_id`)
    /// is treated as a warmth hint only: if the preferred workspace is
    /// unavailable or busy, the coordinator falls back silently to any free
    /// workspace rather than failing terminally. Set `true` for
    /// `revision_implementation` executions (warmth ≠ correctness; the
    /// branch is always recoverable via `jj git fetch`). Pre-revision rows
    /// default to `false`, preserving the existing hard-prefer semantics
    /// used by orphan-resume. Merge-cancelled review followups also use a
    /// soft preference: their partial edits are valuable, but the followup
    /// remains dispatchable on a fresh workspace if the original is busy.
    #[serde(default)]
    #[builder(default)]
    pub prefer_is_soft: bool,

    #[serde(default)]
    #[builder(default)]
    pub priority: i64,

    pub repo_remote_url: String,
    pub status: ExecutionStatus,
    /// Number of times the engine has auto-resumed this work item's
    /// chain of executions because a worker stalled or died on a
    /// *transient* Claude API error (socket closed, connection reset,
    /// 5xx, `overloaded_error`, `rate_limit`/429, request timeout).
    /// Carried forward onto each fresh resume execution by
    /// [`crate::WorkExecution`]'s recovery path so the engine can cap
    /// retries and back off — distinct from
    /// [`Self::pre_start_failure_count`], which counts failures that
    /// happen *before* a worker ever runs. Reset to 0 on a human-
    /// initiated or first dispatch.
    #[serde(default)]
    #[builder(default)]
    pub transient_failure_count: i64,

    /// Which completion path delivered this execution's `completed` status
    /// (`proposal`, `pr_artifact`, `done_prose`, `stop_staged`, etc.).
    /// `None` for executions that have not completed or predate the column.
    #[serde(default)]
    pub completion_source: Option<String>,

    pub cube_lease_id: Option<String>,
    pub cube_repo_id: Option<String>,
    pub cube_workspace_id: Option<String>,
    /// Unix epoch seconds (as a string) before which this `ready`
    /// execution must not be dispatched. `None` means dispatchable
    /// immediately. Set during pre-start retry backoff windows.
    #[serde(default)]
    pub dispatch_not_before: Option<String>,

    /// The dispatcher's current defer reason for this `ready`
    /// execution (`chain_serialized`, `pool_exhausted`, ...) — i.e. why
    /// it hasn't claimed a worker slot yet, distinct from a pool-capacity
    /// wait vs. a serialization/gating wait. `None` when the execution
    /// isn't currently deferred (never attempted yet, or already
    /// claimed a slot).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_wait_reason: Option<String>,

    /// Unix epoch seconds (as a string) when `dispatch_wait_reason` was
    /// first set to its current value — the start of the *current*
    /// wait, not the most recent poll. `None` whenever
    /// `dispatch_wait_reason` is `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_wait_since: Option<String>,

    /// Opaque driver-owned per-execution runtime state returned by
    /// workspace provisioning and later handed to teardown. Boss
    /// persists this without interpreting it: Claude returns none; a
    /// future Codex driver records its Boss-owned per-run `CODEX_HOME`
    /// (or archive root) so teardown and retention never scan a shared
    /// provider home or infer one from the engine environment. Survives
    /// engine restart, orphan recovery, and workspace release (the
    /// column is *not* cleared when `workspace_path` is nulled).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver_runtime_state: Option<DriverRuntimeState>,

    pub finished_at: Option<String>,
    /// SHA of the bound chore PR's head ref at the moment this
    /// execution started running. Captured once at run start when
    /// `Task.pr_url` is already populated (i.e. this is a resume /
    /// bounce-back of an already-bound chore). Used by the Stop
    /// boundary's SHA-delta gate to decide whether the run actually
    /// contributed to the bound PR before falling through to the
    /// `PROBE_NO_PR` nudge — fixes the runtime-nudge-loop bug where
    /// resume runs that pushed a fix commit got re-nudged forever.
    /// `None` when `Task.pr_url` was empty at run start (new-PR
    /// flow), when the snapshot fetch failed, or on rows that
    /// predate this column.
    #[serde(default)]
    pub pr_head_before: Option<String>,

    /// SHA of the PR head observed immediately before this execution's
    /// successful PR-completion terminalization. Unlike [`Self::pr_head_before`],
    /// this is a teardown-time forensic snapshot rather than a run-start
    /// contribution baseline. `None` when the fresh REST read failed or was
    /// unparseable, on executions that did not complete through a producing
    /// PR transition (including `pr_review` teardowns, which do not record
    /// a post-teardown head — reviewers are not the class that loses work
    /// mid-turn), or on rows that predate this column.
    #[serde(default)]
    pub pr_head_after: Option<String>,

    /// The PR URL captured at the end of this execution's run, if any.
    /// Set when the worker successfully opens a PR and the engine
    /// records the `completed` transition for this execution.
    #[serde(default)]
    pub pr_url: Option<String>,

    pub preferred_workspace_id: Option<String>,
    pub started_at: Option<String>,
    /// Worker branch-name prefix frozen onto this execution at creation
    /// time, denormalised from the owning product's
    /// `worker_branch_prefix` (same pattern as `repo_remote_url`).
    /// Freezing it here keeps the engine-supplied branch name
    /// reconstructible from `state.db` alone and immune to a product
    /// prefix change between spawn and PR detection. `None` → the
    /// engine default `boss/`. The branch name is
    /// `<worker_branch_prefix>exec_<id>`; only the prefix varies.
    #[serde(default)]
    pub worker_branch_prefix: Option<String>,

    pub workspace_path: Option<String>,
}

impl WorkExecution {
    /// `started_at` parsed as Unix epoch seconds. The column stores the
    /// epoch as a string; this encapsulates the
    /// `as_deref().and_then(parse::<i64>)` dance shared by every sweep that
    /// applies a grace window against the worker's start time. `None` when
    /// `started_at` is unset or unparseable.
    pub fn started_epoch(&self) -> Option<i64> {
        self.started_at.as_deref().and_then(|s| s.parse::<i64>().ok())
    }

    /// `finished_at` parsed as Unix epoch seconds, mirroring
    /// [`Self::started_epoch`]. `None` when `finished_at` is unset or
    /// unparseable.
    pub fn finished_epoch(&self) -> Option<i64> {
        self.finished_at.as_deref().and_then(|s| s.parse::<i64>().ok())
    }

    /// `created_at` parsed as Unix epoch seconds. Unlike `started_at` /
    /// `finished_at`, `created_at` is a non-optional column, so this is
    /// `None` only when the stored value is unparseable.
    pub fn created_epoch(&self) -> Option<i64> {
        self.created_at.parse::<i64>().ok()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct WorkRun {
    /// Durable crew persona; absent on rows created before persona leasing.
    #[serde(default)]
    pub persona: Option<String>,
    pub id: String,
    pub agent_id: String,
    pub execution_id: String,
    pub created_at: String,
    pub status: String,
    pub artifacts_path: Option<String>,
    pub error_text: Option<String>,
    pub finished_at: Option<String>,
    pub result_summary: Option<String>,
    pub started_at: Option<String>,
    pub transcript_path: Option<String>,
}

// ── Execution labels ─────────────────────────────────────────────────────────
//
// The human label of an execution (the work item it ran for, that item's PR
// and what the run was for), resolved by the engine from the durable
// execution → work item → PR binding via `ResolveExecutionLabels`. A frontend
// must not keep its own copy: a raw execution id is never an acceptable label.

/// How an execution's label resolved. `Resolved` is the only state in which
/// the work-item fields are filled; every other state is rendered as words
/// by the frontend (never as the execution id).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionLabelStatus {
    /// The work item the run was bound to still exists.
    Resolved,
    /// The run is bound to a work item that has since been deleted (or whose
    /// row can no longer be read).
    WorkItemDeleted,
    /// The execution kind is not bound to a work item at all (an answer
    /// agent or an automation triage run). `purpose` still says what it was.
    NoWorkItem,
    /// The engine has no execution row with this id.
    ExecutionUnknown,
}

/// The engine-resolved label for one execution.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct ExecutionWorkLabel {
    pub execution_id: String,
    pub status: ExecutionLabelStatus,
    /// [`crate::ExecutionKind::as_str`] of the run, when the execution row
    /// exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Product that owns the work item, so the frontend can reveal its card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product_id: Option<String>,
    /// Display name of the product, as the left nav shows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product_name: Option<String>,
    /// Name of the project the work item belongs to; `None` when unfiled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_name: Option<String>,
    /// PR bound to the work item (or, for a revision, to its chain root).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
    /// What the run was for, for the runs where the work-item title alone
    /// would not say: `"Review"`, `"Review guide"`, `"Revision"`, … `None`
    /// for plain implementation runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item_short_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item_title: Option<String>,
}

/// Canonical `work_executions.completion_source` values naming which engine
/// path delivered an execution's `completed` status. Non-completed executions
/// and historical rows predating the column keep `None`.
pub mod execution_completion_source {
    /// Worker completed through `boss propose` (`done`, `pr-created`,
    /// `automation-outcome`, `review-guide`, `review-report`, `review-verdict`).
    pub const PROPOSAL: &str = "proposal";
    /// Legacy path that detected a PR URL from the structured-output PR artifact.
    pub const PR_ARTIFACT: &str = "pr_artifact";
    /// Legacy free-text / final-message prose fallback delivered completion.
    pub const DONE_PROSE: &str = "done_prose";
    /// Engine finalized at a Stop boundary from a `PostToolUse` hook-staged PR URL.
    pub const STOP_STAGED: &str = "stop_staged";
    /// Engine finalized at a Stop boundary because the bound PR's head SHA moved.
    pub const STOP_SHA_DELTA: &str = "stop_sha_delta";
    /// Engine finalized at a Stop boundary via cold-path branch PR detection.
    pub const STOP_PR_DETECT: &str = "stop_pr_detect";
    /// Engine finalized at a Stop boundary because the bound PR was already merged.
    pub const STOP_SATISFIED_MERGED: &str = "stop_satisfied_merged";
    /// Engine finalized at a Stop boundary because the bound PR was open and clean.
    pub const STOP_SATISFIED_CLEAN: &str = "stop_satisfied_clean";
    /// Engine finalized at a Stop boundary because the blocking merge conflict cleared.
    pub const STOP_CONFLICT_CLEARED: &str = "stop_conflict_cleared";
    /// Engine finalized at a Stop boundary because the blocking CI failure cleared.
    pub const STOP_CI_CLEARED: &str = "stop_ci_cleared";
    /// Engine finalized at a Stop boundary after a metadata-only PR fix.
    pub const METADATA_ONLY_FIX: &str = "metadata_only_fix";
    /// Merge-poller recheck finalized from a `PostToolUse` hook-staged PR URL.
    pub const PR_RECHECK_STAGED: &str = "pr_recheck_staged";
    /// Merge-poller recheck finalized because the bound PR's head SHA moved.
    pub const PR_RECHECK_SHA_DELTA: &str = "pr_recheck_sha_delta";
    /// Merge-poller recheck finalized via cold-path branch PR detection.
    pub const PR_RECHECK_DETECT: &str = "pr_recheck_detect";
    /// Engine backstop closed an idle primary worker with a recorded PR and no `done` declaration.
    pub const RUN_UNDECLARED_PR: &str = "run_undeclared_pr";
    /// Single-pass PR review finalized from its structured-output `ReviewResult` artifact.
    pub const REVIEW_ARTIFACT: &str = "review_artifact";
    /// Single-pass PR review finalized after exhausting nudges without a parseable result.
    pub const REVIEW_GIVEUP: &str = "review_giveup";
    /// Review-batch member finalized at Stop without a submitted report/verdict proposal.
    pub const REVIEW_BATCH_STOP: &str = "review_batch_stop";
    /// Review-guide execution finalized at Stop without a submitted guide proposal.
    pub const REVIEW_GUIDE_STOP: &str = "review_guide_stop";
    /// Automation triage finalized from its structured-output decision artifact.
    pub const TRIAGE_ARTIFACT: &str = "triage_artifact";
    /// Automation triage finalized at Stop with no proposal, artifact, or prose marker.
    pub const TRIAGE_NO_DECISION: &str = "triage_no_decision";
    /// Answer-agent execution finalized at its Stop boundary.
    pub const ANSWER_AGENT_STOP: &str = "answer_agent_stop";
    /// Answer-agent execution finalized by the periodic completion reconciliation sweep.
    pub const ANSWER_AGENT_RECONCILE: &str = "answer_agent_reconcile";
    /// Progression timeout sweep completed a run whose disposition was already declared.
    pub const PROGRESSION_DEADLINE: &str = "progression_deadline";
    /// Dependency-edge answer reconciled and completed the asking execution.
    pub const DEPENDENCY_EDGE: &str = "dependency_edge";
    /// Synchronous execution runner returned a terminal completed wait state directly.
    pub const RUNNER_TERMINAL: &str = "runner_terminal";
}

/// Wording shared by the engine's force-dispatch refusal and the CLI's
/// `--wait-for-slot` retry predicate, so the two cannot drift apart.
pub const POOL_HARD_CAP_REFUSAL: &str = "pool already at hard cap";

/// Error text for a force-dispatch refused because `pool_label`'s pool is at
/// its hard cap of `cap` slots.
pub fn pool_hard_cap_refusal_message(pool_label: &str, cap: usize, execution_id: &str) -> String {
    format!("{pool_label} {POOL_HARD_CAP_REFUSAL} ({cap}); cannot force-dispatch {execution_id}")
}

/// Whether an engine error message is the pool-at-hard-cap refusal built by
/// [`pool_hard_cap_refusal_message`].
pub fn is_pool_hard_cap_refusal(message: &str) -> bool {
    message.contains(POOL_HARD_CAP_REFUSAL)
}

#[cfg(test)]
mod pool_hard_cap_refusal_tests {
    use super::*;

    #[test]
    fn built_message_is_recognised() {
        let message = pool_hard_cap_refusal_message("main", 16, "exec_1");
        assert!(message.contains("cannot force-dispatch exec_1"));
        assert!(is_pool_hard_cap_refusal(&message));
        assert!(!is_pool_hard_cap_refusal("unmet dependency"));
    }
}
