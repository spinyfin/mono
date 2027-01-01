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
    pub(crate) const fn new(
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
    let legacy = include_str!("request_contract.rs").lines().filter_map(|line| {
        let row = line.trim().strip_prefix("R::")?;
        row.contains("=> live_read(")
            .then(|| row.split([' ', '{']).next().unwrap())
    });
    let declared = crate::rpc::CONTRACT_ROWS
        .iter()
        .filter(|row| row.contains("live_read"))
        .map(|row| {
            row.split("::")
                .nth(1)
                .unwrap()
                .trim()
                .split([' ', '{', '='])
                .next()
                .unwrap()
        });
    legacy.chain(declared)
}

/// The replay, admission, and authorization contract of `request`; see the
/// module docs.
pub fn request_contract(request: &FrontendRequest) -> RequestContract {
    crate::rpc::rpc_contract! { request; }
}

#[cfg(test)]
#[path = "request_contract_tests.rs"]
mod tests;
