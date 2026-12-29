//! The per-request replay, admission, and authorization contract.
//!
//! Every [`FrontendRequest`] has five independent per-request properties:
//! whether a request whose outcome is unknown may be sent again (replay),
//! which engine admission lane it uses, whether a worker session may call it,
//! whether a progression session may call it, and whether an interactive
//! coordinator session may call it or the action is human-only.
//! [`request_contract`] answers all five for each request.
//!
//! [`request_contract`] is a single exhaustive `match` with no catch-all, so a
//! new `FrontendRequest` variant does not compile until someone deliberately
//! chooses every answer for it. Requests whose answers depend on their payload
//! (`force_duplicate`, `redeliver`, `refresh`, `UpdateWorkItem` patch fields,
//! `CoordinatorChat` operation)
//! are classified by the branch that applies. This crate only states the
//! contract; the client turns [`ReplayContract`] into replay windows, the
//! engine turns [`AdmissionLane`] into queueing behavior, and worker-policy
//! turns [`WorkerAccess`] / [`ProgressionAccess`] into denial objects. None of
//! those consumers are imported here.
//!
//! Worker allow never implies progression allow: each row names both. Nothing
//! here trusts a tier supplied in an RPC payload; the engine still classifies
//! the authenticated connection and still scopes rows and handler authorization
//! itself.
//!
//! ## Replay
//!
//! A connect-phase failure means nothing was sent, so every request is safe to
//! retry then. The hard case is a drop **after** (or possibly after) the
//! request was written: the engine may have applied it before dying, and
//! sending it again could apply it twice.
//!
//! * [`ReplayContract::Always`]: a second send is harmless.
//!   * *Reads*: every `Get*` and `List*` request, plus the few read-only verbs
//!     that do not follow that naming (`CommentsGet`, `CommentsList`,
//!     `CommentsBannerState`, `TailRunTranscript`, `ExecutionTranscript`,
//!     `FindWorkItemsByPr`, `WorkerPoolSummary`, `WorkspacePoolSummary`,
//!     `TrunkStatus`, `GitHubAuthStatus`, `ProbeStatus`, `MetricsListLive`,
//!     `MetricsShowLive`, `DebugLiveStatusPipeline`,
//!     `VerifyCoordinatorResetRequest`, `CoordinatorChat` fetch).
//!   * `RecheckWorkerLiveness` repeats liveness reconciliation safely; it uses
//!     the ordered lane because it probes terminals and updates persisted attention.
//!   * *Declarative setters*: every `Set*` request writes an absolute value, so
//!     repeating it leaves the same state.
//!   * *Documented idempotent writes* (each is called out as idempotent in its
//!     `FrontendRequest` doc comment): `AbandonCiRemediation`,
//!     `AbandonConflictResolution`, `AddDependency`, `DisableAutomation`,
//!     `EnableAutomation`, `MarkCiRemediationSucceededViaRebase`,
//!     `ReleaseHoldRun`, `RestoreWorkItem`, `RetirePane`, `RevealWorkItem`,
//!     `RevokeDecision`, `StopRun`.
//!   * *Keyed by an engine-side idempotency key*: `SubmitProposal` (unique on
//!     `(execution_id, idempotency_key)`, and the engine derives a key from the
//!     payload when the caller gives none) and `SubmitAttachment` (unique on
//!     `(execution_id, content_digest, caption)`). A replay returns the
//!     original row instead of making a second one.
//!   * `GetCoordinatorHandoff` only when `redeliver` is false; a redelivery
//!     re-pushes the handoff to the coordinator and is [`Never`](ReplayContract::Never).
//! * [`ReplayContract::DuplicateGuarded`]: protected by the engine's
//!   duplicate-create guard, which refuses a same-named task/chore/
//!   investigation in the same product created within its look-back window.
//!   Applies to `CreateTask`, `CreateChore` and `CreateInvestigation`, and only
//!   when `force_duplicate` is false: with it set the guard is off. The window
//!   itself is the client's concern, not part of this contract.
//! * [`ReplayContract::Never`]: creates without a guard, state transitions,
//!   fan-out commands, and `Shutdown`.
//!
//! ## Admission
//!
//! * [`AdmissionLane::Bulk`]: reads that may touch the network or large
//!   result sets and queue behind the bounded bulk lane.
//! * [`AdmissionLane::Live`]: the audited set of cheap, local-only reads that
//!   must stay responsive while the bulk lane is saturated. Membership needs
//!   an audit: the handler may read only local process state, local SQL, or the
//!   local cube socket. Test-only live names are read from the explicit helper
//!   calls; the tests compare them with an independently written audit list.
//!   `Live` is constructed only by `live_read`.
//! * [`AdmissionLane::Ordered`]: everything else, handled in request order and
//!   never subject to read admission. `GetPrStatus` is `Bulk` unless `refresh`
//!   is set, since a refresh probe must not hold a bulk slot. `GetPrChecks`
//!   is `Bulk` unless `wait` (or a timeout) is set, since a wait must not
//!   hold a bulk slot.
//!
//! ## Worker access
//!
//! * [`WorkerAccess::Allow`]: taxonomy/comment/execution/proposal reads, the
//!   sanctioned telemetry writes, `SubmitProposal`, and `GetEngineVersion`.
//! * [`WorkerAccess::Redirect`]: a taxonomy write with a `boss propose …` the
//!   worker should call instead. `UpdateWorkItem` selects the redirect from
//!   the patch (`pr_url` → pr-created, `effort_level` → effort-escalation,
//!   otherwise the general propose route).
//! * [`WorkerAccess::Taxonomy`]: a taxonomy write with no worker-facing route.
//! * [`WorkerAccess::Runtime`]: dispatch, panes, transcripts, hosts, engine
//!   config — the runtime half of worker isolation.
//! * [`WorkerAccess::Coordinator`]: coordinator/app verbs (session, planner,
//!   automation management, operator comment actions).
//!
//! Per design §"Read-only model access and the exposure boundary", workers
//! can read the model half: products, projects, sibling work items, dependency
//! edges, PR bindings, attentions, comments, and sanitized execution/run rows.
//! This lets them discover existing work and avoid acting on stale briefs.
//! The runtime half stays isolated: dispatch, slots, panes, live status,
//! transcripts, hosts, engine configuration, and session control remain denied.
//! Execution rows are sanitized by worker-policy; GetRun/ListRuns additionally
//! require the caller's own execution at the engine connection gate.
//! Writes normally go through proposals; the narrow direct exceptions below
//! are provenance-checked declarations or evidence from the caller's own run.
//! See `tools/boss/docs/designs/worker-proposal-api-replace-fragile-worker-to-engine-seams.md`,
//! §"Transport and authn: the worker RPC tier" and §"Non-goals".
//!
//! ## Progression access
//!
//! An independent Allow/Deny for every variant. Progression may read the work
//! taxonomy and submit proposals; worker-only sanctioned writes stay denied.

use crate::CoordinatorChatOperation;
use crate::CoordinatorThreadsOperation;
use crate::FrontendRequest;
use crate::FrontendRequest as R;
use crate::WorkItemPatch;

/// Whether a request that was already sent may be sent again after the
/// connection dropped with its outcome unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayContract {
    /// Safe to resend at any time.
    Always,
    /// Safe to resend only while the engine's duplicate-create guard can still
    /// see the original, so a replay is refused instead of creating a twin.
    DuplicateGuarded,
    /// Never resend; report the outcome as unknown.
    Never,
}

/// Which engine admission lane a request uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmissionLane {
    /// A bounded read that queues behind the bulk lane.
    Bulk,
    /// An audited local-only read that has its own lane.
    Live,
    /// Handled in request order, outside read admission.
    Ordered,
}

/// The `boss propose …` a denied worker should call instead of a taxonomy write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerRedirect {
    FollowupTask,
    Attention,
    PrCreated,
    EffortEscalation,
    DeferredScope,
    General,
}

impl WorkerRedirect {
    /// The command string carried on the typed denial.
    pub const fn as_command(self) -> &'static str {
        match self {
            Self::FollowupTask => "boss propose followup-task",
            Self::Attention => "boss propose attention",
            Self::PrCreated => "boss propose pr-created",
            Self::EffortEscalation => "boss propose effort-escalation",
            Self::DeferredScope => "boss propose deferred-scope",
            Self::General => "boss propose (pr-created, effort-escalation, blocked, ...)",
        }
    }
}

/// Whether a worker-tier connection may execute a request, and how a denial is
/// classified. Independent of replay, admission, and progression.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerAccess {
    Allow,
    Redirect(WorkerRedirect),
    Taxonomy,
    Runtime,
    Coordinator,
}

/// Whether a progression-tier connection may execute a request. Independent of
/// worker access: worker allow never implies progression allow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressionAccess {
    Allow,
    Deny,
}

/// Whether a coordinator session (`RpcTier::Coordinator`, descendants of
/// `current_boss_pid` or `current_bg_coordinator_pid`) may execute a request,
/// or whether the action requires the human directly. Independent of worker,
/// progression, and background-coordinator event-mutation confinement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoordinatorAccess {
    /// Allowed for interactive coordinator callers (background coordinator
    /// still enforces its own read/event-mutation confinement).
    Allow,
    /// Allowed for interactive coordinator callers while the coordinator
    /// permission switch is on. The switch itself stays human-only; the
    /// background coordinator, workers, and progression sessions do not
    /// inherit the interactive exception.
    InteractiveConditional,
    /// Human-only: interactive and background coordinator callers are denied.
    HumanOnly,
}

impl CoordinatorAccess {
    /// True when a non-coordinator peer inside the coordinator's process
    /// ancestry must keep the human-only refusal rather than inheriting the
    /// interactive coordinator's conditional permission.
    pub const fn is_coordinator_gated(self) -> bool {
        !matches!(self, Self::Allow)
    }
}
/// Everything the client and the engine need to know about a request before
/// they handle it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestContract {
    pub replay: ReplayContract,
    pub admission: AdmissionLane,
    pub worker: WorkerAccess,
    pub progression: ProgressionAccess,
    pub coordinator: CoordinatorAccess,
}

impl RequestContract {
    const fn new(
        replay: ReplayContract,
        admission: AdmissionLane,
        worker: WorkerAccess,
        progression: ProgressionAccess,
        coordinator: CoordinatorAccess,
    ) -> Self {
        Self {
            replay,
            admission,
            worker,
            progression,
            coordinator,
        }
    }

    const fn with_coordinator(mut self, coordinator: CoordinatorAccess) -> Self {
        self.coordinator = coordinator;
        self
    }
}

const fn bulk_read(worker: WorkerAccess, progression: ProgressionAccess) -> RequestContract {
    RequestContract::new(
        ReplayContract::Always,
        AdmissionLane::Bulk,
        worker,
        progression,
        CoordinatorAccess::Allow,
    )
}

const fn ordered_replayable(worker: WorkerAccess, progression: ProgressionAccess) -> RequestContract {
    RequestContract::new(
        ReplayContract::Always,
        AdmissionLane::Ordered,
        worker,
        progression,
        CoordinatorAccess::Allow,
    )
}

const fn ordered_replayable_human_only(worker: WorkerAccess, progression: ProgressionAccess) -> RequestContract {
    RequestContract::new(
        ReplayContract::Always,
        AdmissionLane::Ordered,
        worker,
        progression,
        CoordinatorAccess::HumanOnly,
    )
}

const fn ordered_unreplayable_human_only(worker: WorkerAccess, progression: ProgressionAccess) -> RequestContract {
    RequestContract::new(
        ReplayContract::Never,
        AdmissionLane::Ordered,
        worker,
        progression,
        CoordinatorAccess::HumanOnly,
    )
}

const fn bulk_unreplayable(worker: WorkerAccess, progression: ProgressionAccess) -> RequestContract {
    RequestContract::new(
        ReplayContract::Never,
        AdmissionLane::Bulk,
        worker,
        progression,
        CoordinatorAccess::Allow,
    )
}

const fn ordered_unreplayable(worker: WorkerAccess, progression: ProgressionAccess) -> RequestContract {
    RequestContract::new(
        ReplayContract::Never,
        AdmissionLane::Ordered,
        worker,
        progression,
        CoordinatorAccess::Allow,
    )
}

fn guarded_create(force_duplicate: bool, worker: WorkerAccess, progression: ProgressionAccess) -> RequestContract {
    RequestContract::new(
        if force_duplicate {
            ReplayContract::Never
        } else {
            ReplayContract::DuplicateGuarded
        },
        AdmissionLane::Ordered,
        worker,
        progression,
        CoordinatorAccess::Allow,
    )
}

fn update_work_item_worker_access(patch: &WorkItemPatch) -> WorkerAccess {
    WorkerAccess::Redirect(if patch.pr_url.is_some() {
        WorkerRedirect::PrCreated
    } else if patch.effort_level.is_some() {
        WorkerRedirect::EffortEscalation
    } else {
        WorkerRedirect::General
    })
}

/// Cheap local reads still expose runtime state: admission priority does
/// not grant workers access to pools, health, live status or metrics.
const fn live_read(worker: WorkerAccess, progression: ProgressionAccess) -> RequestContract {
    RequestContract::new(
        ReplayContract::Always,
        AdmissionLane::Live,
        worker,
        progression,
        CoordinatorAccess::Allow,
    )
}

#[cfg(test)]
pub(crate) fn live_variants() -> impl Iterator<Item = &'static str> {
    include_str!("request_contract.rs").lines().filter_map(|line| {
        let row = line.trim().strip_prefix("R::")?;
        row.contains("=> live_read(")
            .then(|| row.split([' ', '{']).next().unwrap())
    })
}

/// The replay, admission, and authorization contract of `request`; see the
/// module docs.
pub fn request_contract(request: &FrontendRequest) -> RequestContract {
    match request {
        // Retry/abandon, automation configuration and decisions are operator
        // controls, distinct from the worker's own result declarations.
        R::AbandonCiRemediation { .. } => ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::AbandonConflictResolution { .. } => ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        // Deferred work needs a proposal, not acceptance by its own author.
        R::AcceptCandidate { .. } => ordered_replayable_human_only(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
        R::AcceptDeferredScopeAttention { .. } => ordered_unreplayable(
            WorkerAccess::Redirect(WorkerRedirect::DeferredScope),
            ProgressionAccess::Deny,
        ),
        // Structural edits, dependency surgery and actions on others'
        // attentions have no worker-facing equivalent; denials point to the
        // blocked proposal escape hatch.
        R::ActionAttentionGroup { .. } => ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
        // Structural taxonomy changes have no direct worker route. This also
        // covers priority confirmation and product defaults: a worker cannot
        // approve its own escalation or change policy for sibling work.
        R::AddDependency { .. } => ordered_replayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
        R::AddGatekeeperHumanGate { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        // Runtime mutations include hosts, execution creation/cancellation,
        // pane input and subscriptions; the firehose must remain isolated.
        R::AddHost { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::AddHostTag { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::AnswerAttention { .. } => ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
        // An answer is operator authorization; a worker cannot grant its own.
        // Other comment actions and planner/merge controls drive the operator's
        // workflow; the worker may reply, but cannot resolve or rewrite it.
        R::AnswerOperatorQuestion { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        // Operator diagnostics, editorial evaluation and label resolution
        // drive coordinator workflows, rather than exposing work-model reads.
        R::AuditProductEffort { .. } => bulk_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::CancelCapture { .. } => ordered_replayable(WorkerAccess::Allow, ProgressionAccess::Deny),
        R::CancelExecution { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        // Capture status and watch are job-scoped reads. Submit and cancel are
        // keyed by request UUID; upload chunks replay the same offset.
        R::CaptureStatus { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Deny),
        R::CaptureSubmit { .. } => ordered_replayable(WorkerAccess::Allow, ProgressionAccess::Deny),
        R::CaptureUploadSourceChunk { .. } => ordered_replayable(WorkerAccess::Allow, ProgressionAccess::Deny),
        // A bounded network wait must not retain a bulk slot/query connection.
        R::CaptureWatch { .. } => ordered_replayable(WorkerAccess::Allow, ProgressionAccess::Deny),
        // CI classifications and marks are attempt-scoped worker declarations.
        R::ClassifyCiRemediation { .. } => ordered_unreplayable(WorkerAccess::Allow, ProgressionAccess::Deny),
        R::ClearPredecessor { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::CommentsApproveEdit { .. } => ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        // Model reads expose sibling work, dependencies and prior attentions
        // so workers can understand context and avoid duplicate proposals.
        // Comment reads include the thread a revision/answer worker must read.
        // Execution rows expose status, PR bindings and timestamps while the
        // outbound sanitizer strips transcript paths and other runtime fields.
        R::CommentsBannerState { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        R::CommentsCreate { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::CommentsDismiss { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::CommentsDismissEdit { .. } => ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::CommentsGet { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        R::CommentsList { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        // The answer handler binds comment and run to the caller's execution.
        R::CommentsPostAnswer { .. } => ordered_unreplayable(WorkerAccess::Allow, ProgressionAccess::Deny),
        R::CommentsPostFollowup { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        // Grounded review dispositions are bound to the caller's revision run.
        R::CommentsRecordGuideOutcome { .. } => ordered_unreplayable(WorkerAccess::Allow, ProgressionAccess::Deny),
        R::CommentsResolve { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::CommentsReviseDoc { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::CommentsSetIntent { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::CommentsSetStatus { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::CommentsUpdateAnchor { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        // Fetch reads the conversation projection. Send, cancel and permission
        // answers are app-only mutations and must not be replayed. The tier
        // only excludes worker tiers; the handler enforces app-only.
        R::CoordinatorChat { operation } => match operation {
            CoordinatorChatOperation::Fetch { .. }
            | CoordinatorChatOperation::FetchHistory { .. }
            | CoordinatorChatOperation::ListThreads { .. } => {
                bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny)
            }
            CoordinatorChatOperation::Send { .. }
            | CoordinatorChatOperation::Cancel
            | CoordinatorChatOperation::SetCleared { .. }
            | CoordinatorChatOperation::WithdrawMessage { .. }
            | CoordinatorChatOperation::AnswerPermission { .. }
            | CoordinatorChatOperation::CloseThread { .. }
            | CoordinatorChatOperation::ReopenThread { .. }
            | CoordinatorChatOperation::MarkThreadSeen { .. } => {
                ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny)
            }
        },
        // Consolidated CLI/coordinator threads RPC: read operations use the
        // bulk lane and are replay-safe; mutations stay ordered and
        // unreplayable. Refused to Worker and Progression here and to
        // BackgroundCoordinator in background_confinement.rs.
        R::CoordinatorThreads { operation } => match operation {
            CoordinatorThreadsOperation::List { .. } | CoordinatorThreadsOperation::Show { .. } => {
                bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny)
            }
            CoordinatorThreadsOperation::Tag { .. }
            | CoordinatorThreadsOperation::Untag { .. }
            | CoordinatorThreadsOperation::Rename { .. }
            | CoordinatorThreadsOperation::Close { .. }
            | CoordinatorThreadsOperation::Reopen { .. } => {
                ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny)
            }
        },
        // Attention writes must use the mediated human-attention proposal.
        R::CreateAttention { .. } => ordered_unreplayable(
            WorkerAccess::Redirect(WorkerRedirect::Attention),
            ProgressionAccess::Deny,
        ),
        R::CreateAttentionItem { .. } => ordered_unreplayable(
            WorkerAccess::Redirect(WorkerRedirect::Attention),
            ProgressionAccess::Deny,
        ),
        R::CreateAutomation { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        // Triage creates stay direct and provenance-checked; only outcome
        // declarations are mediated (design §"Risks / open questions").
        R::CreateAutomationTask { .. } => ordered_unreplayable(WorkerAccess::Allow, ProgressionAccess::Deny),
        R::CreateChore { input } => guarded_create(
            input.force_duplicate,
            WorkerAccess::Redirect(WorkerRedirect::FollowupTask),
            ProgressionAccess::Deny,
        ),
        R::CreateDecision { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::CreateExecution { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::CreateIdea { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::CreateInvestigation { input } => guarded_create(
            input.force_duplicate,
            WorkerAccess::Redirect(WorkerRedirect::FollowupTask),
            ProgressionAccess::Deny,
        ),
        R::CreateManyChores { .. } => ordered_unreplayable(
            WorkerAccess::Redirect(WorkerRedirect::FollowupTask),
            ProgressionAccess::Deny,
        ),
        R::CreateManyTasks { .. } => ordered_unreplayable(
            WorkerAccess::Redirect(WorkerRedirect::FollowupTask),
            ProgressionAccess::Deny,
        ),
        R::CreateProduct { .. } => ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
        R::CreateProject { .. } => ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
        R::CreateRevision { .. } => ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
        R::CreateRun { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        // Payload-dependent: the duplicate guard is off under `force_duplicate`.
        // Worker/progression do not follow that flag.
        // New work goes through followup-task proposals, including CreateManyChores
        // and CreateManyTasks; workers cannot directly expand the work taxonomy.
        R::CreateTask { input } => guarded_create(
            input.force_duplicate,
            WorkerAccess::Redirect(WorkerRedirect::FollowupTask),
            ProgressionAccess::Deny,
        ),
        R::CreateTaskFromDeferredScopeAttention { .. } => ordered_unreplayable(
            WorkerAccess::Redirect(WorkerRedirect::DeferredScope),
            ProgressionAccess::Deny,
        ),
        // Runtime reads stay isolated (design §"Non-goals"). Transcripts are
        // especially sensitive: they could expose another worker's session.
        R::DebugLiveStatusPipeline => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::DeleteAutomation { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::DeleteIdea { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::DeleteWorkItem { .. } => ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
        R::DisableAutomation { .. } => ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::DismissAttention { .. } => ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
        R::DismissOperatorQuestion { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::DownloadCaptureResultChunk { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Deny),
        R::EnableAutomation { .. } => ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::EngineResponse { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        // Admission evaluation exposes runtime dispatch policy.
        R::EvaluateDispatchAdmission { .. } => bulk_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::EvaluateEditorialRules { .. } => bulk_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::ExecutionTranscript { .. } => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::FeatureFlagCleanup { .. } => ordered_unreplayable_human_only(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::FindWorkItemsByPr { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        R::FixNonBlockingReviewFindings { .. } => {
            ordered_unreplayable_human_only(WorkerAccess::Coordinator, ProgressionAccess::Deny)
        }
        R::FocusWorkerPane { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::FollowUpNonBlockingReviewFindings { .. } => {
            ordered_unreplayable_human_only(WorkerAccess::Coordinator, ProgressionAccess::Deny)
        }
        R::GatekeeperBossBug { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::GenerateReviewGuide { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::GetActivityFeed { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::GetAttentionGroup { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        R::GetAttentionItem { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        // Attention health report is an operator/coordinator diagnostic read,
        // matching GetStuckReport and GetGatekeeperDigest.
        R::GetAttentionReport { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        // Coordinator diagnostics/control reads are outside the exposed model:
        // planner, editorial, CI/conflict operator state, auth and merge state.
        // Automation state is coordinator configuration. Triage gets its id in
        // its brief; CreateAutomationTask rechecks caps and dedup engine-side.
        R::GetAutomation { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::GetAutomationOpenTaskCount { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::GetAutomationState => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::GetCiBudget { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::GetCiRemediation { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::GetCodexSolPercentage => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::GetConditions => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::GetConflictHotspots { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::GetConflictResolution { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::GetConflictRules { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        R::GetCoordinatorConversation(_) => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        // Payload-dependent: a redelivery re-pushes the handoff.
        // The handoff contains the operator's standing instructions to the
        // coordinator's successor; workers may neither read nor rewrite it.
        R::GetCoordinatorHandoff { redeliver } => RequestContract::new(
            if *redeliver {
                ReplayContract::Never
            } else {
                ReplayContract::Always
            },
            AdmissionLane::Bulk,
            WorkerAccess::Coordinator,
            ProgressionAccess::Deny,
            CoordinatorAccess::Allow,
        ),
        // Cost and usage reports are operator/coordinator diagnostics, not work context.
        R::GetCostWindowReport { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::GetDecision { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        R::GetDispatchConcurrency => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::GetDispatchFocus => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::GetDispatchState => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::GetDoneHistory { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        R::GetDriverQuotaUsage { .. } => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::GetDriverTrafficSplit => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::GetEngineHealth => live_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::GetEnginePoolConfig => live_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
        // Engine version permits version-skew diagnosis without runtime state.
        R::GetEngineVersion => live_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        R::GetExecution { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        // A launch prompt is the full text a worker was given, which is
        // runtime state like the transcript.
        R::GetExecutionLaunchPrompt { .. } => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::GetExperimentOutcomes { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        // Work-item-scoped finding dispositions are part of `boss task show`
        // (same read boundary as `ListOperatorQuestions` / `ListTaskFieldAudit`);
        // aggregate reports without a `work_item_id` stay Coordinator-only.
        R::GetFindingDispositionReport { filter } => {
            if filter.work_item_id.is_some() {
                bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow)
            } else {
                bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny)
            }
        }
        R::GetGatekeeperDigest { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::GetGatekeeperEvent { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::GetGatekeeperPrFile { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::GetHost { .. } => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
        // Ideas are human/coordinator drafts, deliberately not work items;
        // a worker's task does not depend on reading or editing those drafts.
        R::GetIdea { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        // Merge click history is a read of app-recorded clicks and engine
        // merge receipts; the restricted `boss` session may read it.
        R::GetMergeClickHistory { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        R::GetNonBlockingReviewFindings { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::GetOffsiteBackup => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::GetPrBody { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        // Payload-dependent: a wait must not hold a bulk slot. Snapshot
        // reads share the merge poller's already-published observation and
        // never probe GitHub from the handler. Own-PR attribution matches
        // GetWorkerContext/GetPrBody/GetPrStatus.
        R::GetPrChecks { wait, timeout_secs, .. } => RequestContract::new(
            ReplayContract::Always,
            if *wait || timeout_secs.is_some() {
                AdmissionLane::Ordered
            } else {
                AdmissionLane::Bulk
            },
            WorkerAccess::Allow,
            ProgressionAccess::Allow,
            CoordinatorAccess::Allow,
        ),
        // Read-only cached GitHub PR diff for the app / coordinator viewer.
        // Takes an arbitrary PR URL (not peer-attributed to a worker's own
        // execution), so workers and progression sessions stay denied.
        R::GetPrDiff { .. } | R::GetPrFileContents { .. } => {
            bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny)
        }
        // Payload-dependent: a refresh probe must not hold a bulk slot.
        // Own-PR reads use peer pid → execution → work item, with a run_id
        // cross-check, just like GetWorkerContext/GetPrBody. Refresh stays on
        // the engine's bounded, rate-limited probe path; it grants no raw
        // GitHub access to the caller.
        R::GetPrStatus { refresh, .. } => RequestContract::new(
            ReplayContract::Always,
            if *refresh {
                AdmissionLane::Ordered
            } else {
                AdmissionLane::Bulk
            },
            WorkerAccess::Allow,
            ProgressionAccess::Allow,
            CoordinatorAccess::Allow,
        ),
        // Product design docs read the product's own repo, already accessible
        // through the worker's shell; this adds no authority over other repos.
        R::GetProductDesignDoc { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        // Quota weights are a cost diagnostic, like the cost and usage reports.
        R::GetQuotaCalibration { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::GetReviewDrivers => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::GetReviewGuideContent { .. } => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::GetReviewGuideSummary { .. } => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::GetReviewYieldReport(_) => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        // GetRun/ListRuns require own-execution scoping at the connection gate;
        // GetExecution/ListExecutions intentionally expose sibling model rows.
        R::GetRun { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        R::GetRunHistory(_) => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::GetSelectedProduct => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::GetSettings => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::GetSolComparisonReport { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::GetStuckReport { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::GetTaskRuntime { .. } => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::GetTokenUsageRows(_) => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::GetTokenUsageSeries(_) => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::GetTokenUsageStageBreakdown(_) => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::GetTopCostConsumers { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::GetWorkItem { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        R::GetWorkItemByShortId { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        R::GetWorkItemCostReport { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::GetWorkItemHistory { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::GetWorkRepositoryUrls { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        R::GetWorkRuntimePatch { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        R::GetWorkTree { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        R::GetWorkerContext { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        R::GitHubAuthCancel => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::GitHubAuthDisconnect => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::GitHubAuthStart => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::GitHubAuthStatus => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::GraduateIdea { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::GrantCiFixAttempt(_) => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::HoldRun { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::InterruptWorkerPane { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::KickPrReconcilers => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::LinkWorkItemExternalRef { .. } => ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
        R::ListAnswerAgentRuns { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        // Peer-attributed evidence listing resolves the caller's own execution.
        R::ListAttachments { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        // Unscoped app listing names any work item; workers already have the
        // peer-attributed ListAttachments surface for their own evidence.
        R::ListAttachmentsForWorkItem { .. } => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::ListAttentionGroups { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        R::ListAttentionItems { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        R::ListAttentionItemsForWorkItem { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        R::ListAttentionMerges { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::ListAutomationDedupSuppressions { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::ListAutomationRuns { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::ListAutomationTasks { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::ListAutomations { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::ListCandidates { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::ListChores { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        R::ListCiRemediations { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::ListConflictResolutions { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        // BOSS_COORDINATOR.md is coordinator-facing by construction, keeping
        // coordinator instructions out of worker context.
        R::ListCoordinatorGuidance { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::ListCriticalPriorityRequests => ordered_replayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
        R::ListDecisions { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        R::ListDeferredScopeAttentions { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        R::ListDependencies { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        R::ListDependenciesDetailed { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        R::ListEditorialActions { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::ListEngineAttempts { .. } => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::ListExecutions { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        R::ListFeatureFlags => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::ListHostedPaneStatuses => live_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::ListHosts => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::ListIdeas { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::ListLiveStatusDisabledSlots => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::ListOperatorQuestions { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        R::ListPlannerRuns { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::ListProductDesignDocs { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        R::ListProducts => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        R::ListProjects { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        // Proposal reads independently re-derive the execution from the peer.
        R::ListProposals { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        R::ListRevisions { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        R::ListRuns { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        R::ListTaskFieldAudit { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        R::ListTasks { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
        R::ListTmuxWorkerStatuses => live_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::ListWorkerLiveStates => live_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::MarkCiRemediationFailed { .. } => ordered_unreplayable(WorkerAccess::Allow, ProgressionAccess::Deny),
        R::MarkCiRemediationNoop { .. } => ordered_unreplayable(WorkerAccess::Allow, ProgressionAccess::Deny),
        R::MarkCiRemediationRetriggered { .. } => ordered_unreplayable(WorkerAccess::Allow, ProgressionAccess::Deny),
        // Sanctioned direct writes declare results from the caller's own run;
        // handlers enforce provenance independently of this pure contract.
        // CI marks are scoped to the attempt supplied to the remediation worker.
        R::MarkCiRemediationSucceededViaRebase { .. } => {
            ordered_replayable(WorkerAccess::Allow, ProgressionAccess::Deny)
        }
        // Conflict-worker telemetry records its own attempt's result.
        R::MarkConflictResolutionFailed { .. } => ordered_unreplayable(WorkerAccess::Allow, ProgressionAccess::Deny),
        R::MergeWhenReady { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::MetricsListLive => live_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::MetricsReset { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::MetricsShowLive { .. } => live_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
        // A kanban drag is a human gesture, not an UpdateWorkItem redirect.
        // Workers request explicit status changes through proposals instead.
        R::MoveWorkItemOnBoard { .. } => ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
        R::OpenDocument { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::OpenLiveWorkspaceTerminal { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::OpenReviewTerminal { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::ParkWorkItem { .. } => ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
        R::PlanProject { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::PreviewDriverTrafficLevel { .. } => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::ProbeRun { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::ProbeStatus { .. } => live_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::QueryExecutions { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::ReadCiJobLog { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Deny),
        R::ReapRun { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::RecheckPrChecks { .. } | R::RecheckWorkerLiveness { .. } => {
            ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny)
        }
        // Effort changes require the explicit escalation proposal.
        R::RecordEffortEscalation { .. } => ordered_unreplayable(
            WorkerAccess::Redirect(WorkerRedirect::EffortEscalation),
            ProgressionAccess::Deny,
        ),
        // Producer conflict telemetry is required by the merge-conflict
        // worker instructions and attributed to the caller's execution.
        R::RecordProducerSideConflict { .. } => ordered_unreplayable(WorkerAccess::Allow, ProgressionAccess::Deny),
        R::RecreateCoordinator { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        // Registration establishes trust roots. Workers cannot repoint the
        // engine's notion of its app, capabilities or coordinator session.
        R::RegisterAppSession => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::RegisterCapabilities { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::RejectCandidate { .. } => ordered_unreplayable_human_only(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
        R::ReleaseHoldRun { .. } => ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::ReleaseProject { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::ReleaseReviewTerminal { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::RemoveDependency { .. } => ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
        R::RemoveHost { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::RemoveHostTag { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::ReorderProjectTasks { .. } => ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
        R::RepairMisfiledItem { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::ReportCoordinatorDraftState { .. } => {
            ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny)
        }
        R::ReportSelectedProduct { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::RequestCriticalPriority { .. } => ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
        R::RequestExecution { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::RequestWorkerPaneAttach { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::ResearchWorkspace { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::ResolveCriticalPriorityRequest { .. } => {
            ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny)
        }
        R::ResolveExecutionLabels { .. } => bulk_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::ResolveGatekeeperEvent { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        // Resolving a project's own design document has the same read-only
        // authority as GetProductDesignDoc/ListProductDesignDocs.
        R::ResolveProjectDesignDoc { .. } => bulk_unreplayable(WorkerAccess::Allow, ProgressionAccess::Allow),
        R::RestoreCandidate { .. } => ordered_unreplayable_human_only(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
        R::RestoreWorkItem { .. } => ordered_replayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
        // Runtime setters control dispatch, panes, hosts and engine config;
        // read access to model rows grants no authority over their execution.
        R::RetirePane { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::RetryCiJob { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::RetryCiRemediation { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::RetryConflictResolution { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::RetryReviewGuide { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::RevealWorkItem { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::RevokeDecision { .. } => ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::RunAutomation { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::SendInputToWorker { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::SetAutomationPaused { .. } => ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::SetBedrockMaxWorkers { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny)
            .with_coordinator(CoordinatorAccess::InteractiveConditional),
        R::SetBedrockMonthlyBudget { .. } => {
            ordered_replayable_human_only(WorkerAccess::Runtime, ProgressionAccess::Deny)
        }
        R::SetCiBudget { .. } => ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::SetCodexSolPercentage { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny)
            .with_coordinator(CoordinatorAccess::InteractiveConditional),
        R::SetCoordinatorHandoff { .. } => ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::SetDispatchConcurrency { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::SetDispatchPaused { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::SetDriverPacingOverride { .. } => {
            ordered_replayable_human_only(WorkerAccess::Runtime, ProgressionAccess::Deny)
        }
        R::SetDriverTrafficLevel { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny)
            .with_coordinator(CoordinatorAccess::InteractiveConditional),
        R::SetDriverTrafficSplit { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny)
            .with_coordinator(CoordinatorAccess::InteractiveConditional),
        R::SetExperimentState { .. } => ordered_replayable_human_only(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::SetFeatureFlag { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny)
            .with_coordinator(CoordinatorAccess::InteractiveConditional),
        R::SetHostEnabled { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::SetLiveStatusEnabled { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::SetOffsiteBackup { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::SetOpenRouterMaxWorkers { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny)
            .with_coordinator(CoordinatorAccess::InteractiveConditional),
        R::SetOpenRouterWeeklyBudget { .. } => {
            ordered_replayable_human_only(WorkerAccess::Runtime, ProgressionAccess::Deny)
        }
        R::SetProductDefaultDriver { .. } => ordered_replayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
        R::SetProductDefaultModel { .. } => ordered_replayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
        R::SetProductEditorialRules { .. } => ordered_replayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
        R::SetProductExternalTracker { .. } => ordered_replayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
        R::SetProductMergeMechanism { .. } => ordered_replayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
        // Design workers record where they wrote the project deliverable,
        // explicitly permitted by the design's worker-tier verb policy.
        R::SetProjectDesignDoc { .. } => ordered_replayable(WorkerAccess::Allow, ProgressionAccess::Deny),
        R::SetReviewDrivers { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::SetSetting { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        // Task-level counterpart: record the worker's deliverable document.
        R::SetTaskDocPointer { .. } => ordered_replayable(WorkerAccess::Allow, ProgressionAccess::Deny),
        R::Shutdown { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::SpawnCapabilityRestored => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::StartProjectPostmortem { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::StopRun { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        // Evidence is a sanctioned write, not a taxonomy edit needing judgment.
        // The handler confines the resolved path to the peer's own workspace
        // and attributes the attachment to that execution, like proposals.
        R::SubmitAttachment { .. } => ordered_replayable(WorkerAccess::Allow, ProgressionAccess::Deny),
        // The mediated write API re-derives the caller's execution from the
        // socket peer, so a payload cannot target another execution's work.
        R::SubmitProposal { .. } => ordered_replayable(WorkerAccess::Allow, ProgressionAccess::Allow),
        R::Subscribe { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::SupersedeDecision { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::SyncProductExternalTracker { .. } => {
            ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny)
        }
        R::TailRunTranscript { .. } => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::TriageFollowupProposal { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::TriggerPrReview { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::TrunkSetToken { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::TrunkStatus => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::UnlinkWorkItemExternalRef { .. } => ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
        R::UnpopulateProject { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::UnsetFeatureFlag { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny)
            .with_coordinator(CoordinatorAccess::InteractiveConditional),
        R::Unsubscribe { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::UpdateAutomation { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::UpdateDispatchFocus { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::UpdateIdea { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        // Payload-dependent: the redirect names the propose verb that matches
        // the field the worker was trying to set.
        R::UpdateWorkItem { patch, .. } => RequestContract::new(
            ReplayContract::Never,
            AdmissionLane::Ordered,
            update_work_item_worker_access(patch),
            ProgressionAccess::Deny,
            CoordinatorAccess::Allow,
        ),
        R::VerifyCoordinatorResetRequest { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::WorkerConversation { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
        R::WorkerPoolSummary => live_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::WorkspacePoolSummary => live_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
        R::WriteGatekeeperNotes { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
    }
}

#[cfg(test)]
#[path = "request_contract_tests.rs"]
mod tests;
