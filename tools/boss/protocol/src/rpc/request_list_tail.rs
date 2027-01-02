//! Remaining typed RPC requests; joined with the first partition before expansion.

macro_rules! rpc_request_list_tail {
    ({ $($requests:tt)* } { $($replies:tt)* }) => {
        boss_protocol_macros::define_rpcs! {
        {
            $($requests)*
#[rpc(reply = WorkRuntimePatch, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// Re-read a few cards of one product without assembling its board. The
/// reply ([`FrontendEvent::WorkRuntimePatch`]) carries each named card
/// and the other members of its revision chain (their derived flags
/// depend on each other), each projected as `GetWorkTree` projects it,
/// plus its `TaskRuntime`, all from one database snapshot. Ids that are
/// not live cards of the product (deleted, archived, moved to another
/// product) come back in `absent` rather than as an error. Backs the
/// app's handling of a runtime-class [`InvalidationClass`] push.
GetWorkRuntimePatch { product_id: String, item_ids: Vec<String> },
#[rpc(reply = [WorkTree, WorkTreeUpdate], contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
GetWorkTree {
    product_id: String,
    /// Opt in to session-local snapshot/delta replies.
    #[serde(default)]
    delta: bool,
    /// App-side per-product population-fetch sequence number. Purely a correlation id: the macOS app mints a 1-based
    /// per-product `fetch_seq` for every `GetWorkTree` it issues and
    /// stamps it on its `population-timing-*.jsonl` lines. Propagating
    /// it here lets the engine stamp the same value on its
    /// `engine-population-timing-*.jsonl` segment events, so the two
    /// sides can be joined on `(product_id, fetch_seq)` for one fetch.
    /// Optional for backward compatibility: older app builds omit it
    /// and the engine falls back to its own envelope `request_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fetch_seq: Option<i64>,
    /// Optional selective Done-section loading contract; when omitted, returns the full board tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    done_sections: Option<crate::DoneSectionSelection>,
},
// Auth, run control and external links are not worker actions.
#[rpc(reply = GitHubAuthState, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Abort an in-progress device-flow authorization. The engine
/// stops the poll loop and transitions to `Disconnected`. No-op
/// if no flow is in progress.
GitHubAuthCancel,
#[rpc(reply = GitHubAuthState, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Delete the stored OAuth token and return to `Disconnected`.
/// The deletion is local only (no server-side revocation).
GitHubAuthDisconnect,
#[rpc(reply = GitHubAuthState, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Begin the GitHub OAuth device-flow authorization for github.com.
/// The engine starts the flow, requests a device code, and pushes
/// [`FrontendEvent::GitHubAuthState`] events as the flow advances.
/// If a flow is already in progress this is a no-op.
GitHubAuthStart,
#[rpc(reply = GitHubAuthState, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// Request the current GitHub auth state. The engine replies
/// immediately with a [`FrontendEvent::GitHubAuthState`] push
/// reflecting the latest known state.
GitHubAuthStatus,
#[rpc(reply = IdeaGraduated, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Graduate a `draft` idea into a chore or project: a thin,
/// deterministic wrapper — not a general promote/convert mechanism —
/// that inserts the target row and flips the idea to `graduated` with
/// `graduated_to_id` set, in one transaction. Graduating to a project
/// puts the idea's markdown into the auto-minted design seed task's
/// description, born `autostart = false` so the gesture never silently
/// dispatches a design worker. `effort_level` / `reasoning` apply only
/// to `target = chore` (a project's design task has no such knobs) —
/// supplying either with `target = project` is a `WorkError`. `name`
/// overrides the idea's own name as the produced row's title; `None`
/// reuses the idea's name. Refuses (`WorkError`) unless the idea is
/// currently `draft`. Replies with [`FrontendEvent::IdeaGraduated`].
GraduateIdea {
    id: String,
    target: IdeaGraduationKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    effort_level: Option<crate::EffortLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reasoning: Option<crate::ReasoningMode>,
},
#[rpc(reply = CiFixAttemptGranted, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Grant one extra CI-fix attempt after automatic repair is exhausted.
GrantCiFixAttempt(crate::GrantCiFixAttempt),
#[rpc(reply = RunHeld, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Boss-tier RPC: place an explicit hold on the live run
/// `run_id`, exempting it from the idle-park
/// ([`crate::LiveWorkerState`]'s owning
/// `WorkerCompletionHandler::nudge_or_park`) and auto-reap
/// (`stale_worker_sweep`) sweeps until released
/// ([`Self::ReleaseHoldRun`]) or the run ends. `reason` is an
/// optional free-text note surfaced on `agents list`/`agents status`.
/// Does NOT protect the run from a direct `bossctl agents stop` /
/// `agents reap` — those break-glass verbs still work on a held run.
/// Used by `bossctl agents hold`. Replies with
/// [`FrontendEvent::RunHeld`], or `WorkError` if `run_id` is not a
/// live run.
HoldRun {
    run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
},
#[rpc(reply = WorkerPaneInterrupted, contract = ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// Boss-tier RPC: interrupt the worker pane hosting `run_id` —
/// equivalent to the human pressing Esc inside that pane.
/// Resolves `run_id → slot_id` and delivers Esc through tmux.
/// Cancels the worker's in-flight turn without killing the run.
/// Used by `bossctl agents interrupt`. Returns a `WorkError` if
/// the run is unknown or has no tmux-hosted pane.
InterruptWorkerPane {
    run_id: String,
},
#[rpc(reply = PrReconcilersKicked, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// App sends this when its window becomes active (user switching back
/// from another app, e.g. after reviewing a PR on GitHub). The engine
/// schedules an immediate pass of every PR-state reconciler so the
/// kanban reflects upstream changes without waiting for the next
/// periodic tick. Engine-side quiescing (15 s window) prevents
/// repeated GitHub API calls on rapid focus-toggle events.
/// Replies with [`FrontendEvent::PrReconcilersKicked`].
KickPrReconcilers,
#[rpc(reply = WorkItemUpdated, contract = ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
/// Manually link a work item to a specific upstream tracker issue.
/// The engine stores `kind`/`canonical_id` on the row; `raw` and
/// `web_url` are populated on the next reconcile tick via
/// `fetch_item`. Replies with [`FrontendEvent::WorkItemUpdated`]
/// carrying the updated row, or [`FrontendEvent::WorkError`] if the
/// work item or tracker kind is not found.
LinkWorkItemExternalRef {
    #[serde(flatten)]
    input: LinkExternalRefInput,
},
#[rpc(reply = AnswerAgentRunsList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// Read-only: every `answer_agent_runs` row for a comment, oldest
/// first. Backs `boss comment runs` (and is the answer-agent half of
/// `boss comment show`). Replies with
/// [`FrontendEvent::AnswerAgentRunsList`], or
/// [`FrontendEvent::WorkError`] when the comment id is unknown.
ListAnswerAgentRuns { comment_id: String },
// Peer-attributed evidence listing resolves the caller's own execution.
#[rpc(reply = AttachmentsList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// Worker → engine, read-only: every `work_attachments` row filed
/// against the caller's own work item, **across executions**, newest
/// first.
///
/// Scope is the work item, not the execution, for the same reason
/// [`FrontendRequest::ListProposals`] is: a revision chain produces several runs
/// against one work item, and the local-inspection question is "what
/// evidence exists for this work item", not "what did this one run
/// render". The caller
/// cannot widen the scope — the work item is derived from the socket
/// peer's attributed execution, never from a field on this request.
///
/// `run_id` is the caller's own `BOSS_RUN_ID` and is a **cross-check,
/// not a credential** — see [`FrontendRequest::SubmitProposal`]. Replies with
/// [`FrontendEvent::AttachmentsList`], or
/// [`FrontendEvent::ProposalRejected`] when attribution fails.
ListAttachments { run_id: String },
// Unscoped app listing names any work item; workers already have the
// peer-attributed ListAttachments surface for their own evidence.
#[rpc(reply = AttachmentsList, contract = bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// App-facing, read-only counterpart of [`FrontendRequest::ListAttachments`]: every
/// `work_attachments` row for `work_item_id`, newest first, including
/// reclaimed tombstones.
///
/// `ListAttachments` resolves its caller from the socket peer, which
/// only works for a worker's own run — the app is not a registered
/// worker run, so it needs a verb that names the work item explicitly,
/// exactly as [`FrontendRequest::ListExecutions`] does for execution history.
///
/// When `include_revision_chain` is `true` and `work_item_id` names a
/// chain root, the response also includes every revision task's own
/// attachments — the screenshot viewer's grouped "Original" / "R1" /
/// "R2" display needs the whole chain in one call. Replies with
/// [`FrontendEvent::AttachmentsList`].
ListAttachmentsForWorkItem {
    work_item_id: String,
    #[serde(default)]
    include_revision_chain: bool,
},
#[rpc(reply = AttentionGroupsList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// List attention groups for a product, with optional filters.
/// Replies with [`FrontendEvent::AttentionGroupsList`].
ListAttentionGroups {
    product_id: String,
    /// Filter to groups associated with this project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project_id: Option<String>,
    /// Filter to groups associated with this task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    task_id: Option<String>,
    /// Filter by kind (`"question"` | `"followup"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
    /// Filter by state. Defaults to open + partially_answered when
    /// `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    state: Option<String>,
},
#[rpc(reply = AttentionItemsList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
ListAttentionItems { execution_id: String },
#[rpc(reply = AttentionItemsForWorkItemList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
ListAttentionItemsForWorkItem { work_item_id: String },
#[rpc(reply = AttentionMergesList, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// List the `attention_merges` provenance rows recorded against one
/// canonical `Attention` id — every fold that was reconciled into it.
/// Feeds the Notifications UI's merge-provenance affordance ("edited by
/// merge" marker + "folded N duplicate reports" detail). Replies with
/// [`FrontendEvent::AttentionMergesList`].
ListAttentionMerges { attention_id: String },
#[rpc(reply = AutomationDedupSuppressionsList, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// List the `automation_dedup_suppressions` trace for an automation,
/// newest first — every candidate task the dedup gate refused because
/// an open sibling already tracked the finding. Replies with
/// [`FrontendEvent::AutomationDedupSuppressionsList`].
ListAutomationDedupSuppressions { automation_id: String },
#[rpc(reply = AutomationRunsList, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// List the `automation_runs` history for an automation, newest first.
/// Replies with [`FrontendEvent::AutomationRunsList`].
ListAutomationRuns { automation_id: String },
#[rpc(reply = AutomationsList, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// List all automations for a product, ordered `created_at ASC`.
/// Replies with [`FrontendEvent::AutomationsList`].
ListAutomations { product_id: String },
#[rpc(reply = AutomationTasksList, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// List tasks that were produced by a specific automation
/// (`tasks.source_automation_id = automation_id`), ordered by
/// `created_at DESC`. Replies with [`FrontendEvent::AutomationTasksList`].
ListAutomationTasks { automation_id: String },
#[rpc(reply = CandidatesList, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// List all candidates, including closed candidates that the owner can restore.
ListCandidates { product_id: String },
#[rpc(reply = ChoresList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
ListChores {
    product_id: String,
    /// Dependency filter. See [`FrontendRequest::ListProjects`].
    #[serde(default)]
    dep_filter: Option<DependencyFilter>,
    /// See [`FrontendRequest::ListTasks::include_deleted`].
    #[serde(default)]
    include_deleted: bool,
},
#[rpc(reply = CiRemediationsList, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// Read-only: list `ci_remediations` rows. The CLI surface is
/// `boss engine ci list`. Filters are AND-ed;
/// an empty `status` list matches every status. Ordering is
/// `created_at DESC, id DESC` so the freshest attempt is first.
ListCiRemediations {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    product_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    status: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    work_item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    limit: Option<u32>,
},
#[rpc(reply = ConflictResolutionsList, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// Read-only: list `conflict_resolutions` rows. The CLI surface is
/// `boss engine conflicts list`. Filters are
/// AND-ed; an empty `status` list matches every status. Ordering is
/// `created_at DESC, id DESC` so the freshest attempt is first.
ListConflictResolutions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    product_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    status: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    work_item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    limit: Option<u32>,
},
// BOSS_COORDINATOR.md is coordinator-facing by construction, keeping
// coordinator instructions out of worker context.
#[rpc(reply = CoordinatorGuidanceList, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// Read-only, coordinator-only: each product's `BOSS_COORDINATOR.md`
/// (see [`CoordinatorGuidanceView`]) read from GitHub at the default
/// branch's current HEAD. Backs `boss guidance show`. `product_id`
/// narrows to one product; `None` covers every non-archived product.
/// Every outcome — loaded, missing, over the size cap, fetch failed,
/// no repo — is reported per product; a GitHub failure is a
/// [`crate::CoordinatorGuidanceState::Failed`] entry, never an omission.
/// Replies with [`FrontendEvent::CoordinatorGuidanceList`]; an unknown
/// `product_id` is a [`FrontendEvent::WorkError`].
ListCoordinatorGuidance {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    product_id: Option<String>,
},
// Priority confirmation: a worker cannot approve its own escalation.
#[rpc(reply = CriticalPriorityRequests, contract = ordered_replayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
/// Pending critical-priority confirmations, visible only to the app.
ListCriticalPriorityRequests,
#[rpc(reply = DecisionsList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// List product-scoped decision records, newest first. By default
/// only `active` rows are returned; set `include_inactive` to also
/// include `superseded` / `revoked`. Replies with
/// [`FrontendEvent::DecisionsList`].
ListDecisions {
    product_id: String,
    #[serde(default)]
    include_inactive: bool,
},
#[rpc(reply = DeferredScopeAttentionsList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// List every open `deferred_scope` item across a product, paired with
/// the id of the work item whose execution recorded it.
ListDeferredScopeAttentions { product_id: String },
#[rpc(reply = DependencyList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// Return the prerequisite and/or dependent edges for one work
/// item. `direction` defaults to `both`.
ListDependencies {
    #[serde(flatten)]
    input: ListDependenciesInput,
},
#[rpc(reply = DependencyDetail, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// Resolved counterpart of [`FrontendRequest::ListDependencies`]: returns
/// the same incoming / outgoing split, but each entry carries the
/// peer's status and name already joined in. Used by `boss
/// <kind> show` so the human / JSON renderer needs one round-trip
/// instead of N+1.
ListDependenciesDetailed {
    #[serde(flatten)]
    input: ListDependenciesInput,
},
#[rpc(reply = EditorialActionsList, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// List recorded editorial-action audit rows for a product, ordered
/// `created_at DESC` (freshest first). `limit` caps the result set;
/// defaults to 50 when absent. Returns
/// [`FrontendEvent::EditorialActionsList`].
ListEditorialActions {
    product_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    limit: Option<u32>,
},
#[rpc(reply = EngineAttemptsList, contract = bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// Read-only: list rows from any of the three attempt subsystems
/// (`conflict_resolutions`, `rebase_attempts`, `ci_remediations`),
/// projected through the [`EngineAttemptListEntry`] shape with a
/// `kind` discriminator.
///
/// `kinds` is the set of `kind` values to include; an empty vec
/// matches all three. `status` is AND-ed across all included
/// kinds (each row is filtered by its own table's `status`
/// column). Ordering: `created_at DESC` across the merged set.
///
/// `include_background_work` (default `false`) additionally
/// populates [`FrontendEvent::EngineAttemptsList`]'s
/// `background_work` snapshot — the "Background task visibility"
/// toolbar badge (design
/// `background-task-visibility-toolbar-affordance-for-engine-background-work.md`).
/// It is independent of `kinds`/`status`/`work_item_id`, which
/// filter only the `attempts` list. `limit: Some(0)` is the
/// background-only polling form: `attempts` comes back empty
/// while `background_work` is still populated when requested, so
/// a five-second poller does not re-fetch attempt history it
/// already has.
ListEngineAttempts {
    /// Recover card state for current PRs, without reading history or blobs.
    #[serde(default)]
    open_prs_only: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    kinds: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    product_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    status: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    work_item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    limit: Option<u32>,
    #[serde(default)]
    include_background_work: bool,
},
#[rpc(reply = ExecutionsList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
ListExecutions {
    work_item_id: Option<String>,
    /// When `true` and `work_item_id` names a chain root, the
    /// response includes executions from every revision task in
    /// the chain as well as the root's own executions.
    #[serde(default)]
    include_revision_chain: bool,
},
#[rpc(reply = FeatureFlagsList, contract = bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// Snapshot of every registered engine feature flag and its current
/// value. Backs the macOS app's Feature Flags debug pane (incident
/// 001 AI #5) and `bossctl flags list`. Replies with
/// [`FrontendEvent::FeatureFlagsList`]. Read-only; no side effects.
ListFeatureFlags,
#[rpc(reply = HostedPaneStatusList, contract = live_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// Read-only query: every slot the app currently hosts a session in,
/// classified against the engine's live registry AND its durable
/// state — live, "engine lost track of it but durable state still
/// corroborates a running process" (`LiveProcessNoRegistry`),
/// "durable status says a worker should exist; no live-state entry"
/// (`DurableOccupantNoRegistry`), occupancy that live tmux could not
/// corroborate (`OccupancyInconclusive`), or a true husk. Powers
/// `bossctl agents list --all` and worker-reference
/// resolution (crew name / slot id / run id) for every `agents` verb,
/// both of which are otherwise structurally blind to a pane the live
/// registry has dropped — `ListWorkerLiveStates` only reflects the
/// engine's own `LiveWorkerStateRegistry`, which by definition has no
/// entry for one. Replies with
/// [`FrontendEvent::HostedPaneStatusList`]; an empty list (not an
/// error) when no app session is registered or the app hosts
/// nothing.
ListHostedPaneStatuses,
#[rpc(reply = HostsList, contract = bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// All registered hosts with their enabled state and capabilities.
/// Includes the built-in `local` host. Replies with
/// [`FrontendEvent::HostsList`].
ListHosts,
#[rpc(reply = IdeasList, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// List ideas for a product, newest first. `status` filters to one
/// lifecycle state (draft / graduated / archived); `None` returns
/// every idea regardless of status. Replies with
/// [`FrontendEvent::IdeasList`].
ListIdeas {
    product_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    status: Option<crate::IdeaStatus>,
},
#[rpc(reply = LiveStatusDisabledSlotsList, contract = bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// Snapshot of which slots currently have the live-status
/// summarizer disabled. The UI uses this to render the toggle
/// state on the Agents-tab worker row.
ListLiveStatusDisabledSlots,
#[rpc(reply = OperatorQuestionsList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// Open and historical questions requiring a decision for a task.
ListOperatorQuestions { id: String },
#[rpc(reply = PlannerRunsList, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// All `planner_runs` audit rows for a project, newest first. Backs
/// `boss project plan-runs <project>`, an audit view of auto-populate
/// invocations. See
/// `tools/boss/docs/designs/auto-populate-project-tasks-on-design-pr-merge.md`
/// §"Durable audit trail". Replies with [`FrontendEvent::PlannerRunsList`].
ListPlannerRuns { project_id: String },
#[rpc(reply = ProductDesignDocsList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// Read-only: list the markdown files at HEAD of the repo
/// configured on `product_id`, for the Designs tab.
///
/// The engine resolves the repo from the product's
/// `repo_remote_url` (never from its name), reads the tree from
/// GitHub, and classifies the outcome into
/// [`DesignDocTreeState`] so the UI never has to interpret a raw
/// GitHub error. No local checkout is consulted at any point.
///
/// The engine keeps a per-repo listing cache validated against the
/// repo's current HEAD sha on every call, so a normal request is
/// cheap but never stale. `refresh` additionally evicts the cached
/// entry (including the memoised default branch) before resolving —
/// it is the "reload" affordance, not a staleness workaround.
/// Replies with [`FrontendEvent::ProductDesignDocsList`].
ListProductDesignDocs {
    product_id: String,
    #[serde(default)]
    refresh: bool,
},
#[rpc(reply = ProductsList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
ListProducts,
#[rpc(reply = ProjectsList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
ListProjects {
    product_id: String,
    /// Restricts the returned list to
    /// rows that match a dependency-graph predicate before any
    /// CLI-side filters (status / match / id). Omit to leave the list
    /// unrestricted by dependencies.
    #[serde(default)]
    dep_filter: Option<DependencyFilter>,
},
// Proposal reads independently re-derive the execution from the peer.
#[rpc(reply = ProposalsList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// Worker → engine, read-only: every `worker_proposals` row filed
/// against the caller's own work item, **across executions**, with its
/// current disposition (`state`, `decision_reason`, `applied_ref`).
///
/// Scope is the work item, not the execution, deliberately: a resumed or
/// successor run must be able to see "rejected: duplicate of an existing
/// task" from a prior execution and adjust, rather than re-proposing
/// into the same wall (dispositions must be visible across executions,
/// not just in-run — see
/// `tools/boss/docs/designs/worker-proposal-api-replace-fragile-worker-to-engine-seams.md`).
/// The caller cannot widen the scope — the work item is derived from
/// the socket peer's attributed execution, never from a field on this
/// request.
///
/// `run_id` is the caller's own `BOSS_RUN_ID` (i.e. `work_executions.id`)
/// and is a **cross-check, not a credential** — see [`FrontendRequest::SubmitProposal`].
/// Replies with [`FrontendEvent::ProposalsList`], or
/// [`FrontendEvent::ProposalRejected`] when attribution fails.
ListProposals {
    run_id: String,
    /// Restrict to one kind. `None` returns every kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kind: Option<ProposalKind>,
    /// Restrict to one disposition. `None` returns every state,
    /// including `rejected` / `expired` history — which is the point of
    /// the verb.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    state: Option<ProposalState>,
},
#[rpc(reply = RevisionsList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// Read-only: enumerate `kind = 'revision'` rows for a product.
/// Revisions are also returned by [`FrontendRequest::ListTasks`]; this request
/// remains the dedicated bulk path that can scope to a single parent
/// via `parent_id`. Replies with [`FrontendEvent::RevisionsList`].
ListRevisions {
    product_id: String,
    /// Dependency filter. See [`FrontendRequest::ListProjects`].
    #[serde(default)]
    dep_filter: Option<DependencyFilter>,
    /// Restrict results to revisions whose `parent_task_id` matches this
    /// canonical task id. When absent, all revisions in the product are
    /// returned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent_id: Option<String>,
    /// See [`FrontendRequest::ListTasks::include_deleted`].
    #[serde(default)]
    include_deleted: bool,
},
#[rpc(reply = RouteDecisions, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Deny), background = true)]
/// Read-only routing diagnostics from stored engine state.
ListRouteDecisions {
    #[serde(default, flatten)]
    filter: crate::RouteDecisionFilter,
},

// GetRun/ListRuns require own-execution scoping at the connection gate.
#[rpc(reply = RunsList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
ListRuns { execution_id: String },
#[rpc(reply = TaskFieldAuditList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
/// Every recorded change to a task's `deferred` and `autostart` flags,
/// oldest first, each with its actor and basis. Backs the
/// `field_audit` key of `boss task show --json`. Replies with
/// [`FrontendEvent::TaskFieldAuditList`].
ListTaskFieldAudit { id: String },
#[rpc(reply = TasksList, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow), background = true)]
ListTasks {
    #[serde(default)]
    query: TaskListQuery,
    product_id: String,
    project_id: Option<String>,
    /// Dependency filter. See [`FrontendRequest::ListProjects`].
    #[serde(default)]
    dep_filter: Option<DependencyFilter>,
    /// When `true`, soft-deleted rows (`deleted_at IS NOT NULL`) are
    /// included so a tombstoned task can be found and restored.
    /// Defaults to `false` — pre-existing callers omit the field and
    /// keep the historical live-only view.
    #[serde(default)]
    include_deleted: bool,
},
// Live worker state is runtime state. CI marks are attempt-scoped worker
// declarations.
#[rpc(reply = TmuxWorkerStatusesList, contract = live_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// Read tmux's current session evidence for every live worker. This is
/// intentionally on-demand rather than part of the hook-driven live-state
/// push, because every response shells out to tmux.
/// Replies with [`FrontendEvent::TmuxWorkerStatusesList`].
ListTmuxWorkerStatuses,
#[rpc(reply = WorkerLiveStatesList, contract = live_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// Snapshot of every allocated worker slot's live state — what
/// model it's running, what activity (working / waiting / idle /
/// errored / terminated), most recent tool, etc. Source of truth
/// for the kanban Doing-icon and the per-pane titlebar pill.
/// Subscribers can also listen on the `worker.live_states` topic
/// for push updates whenever any slot's state changes.
ListWorkerLiveStates,
#[rpc(reply = CiRemediationMarkedFailed, contract = ordered_unreplayable(WorkerAccess::Allow, ProgressionAccess::Deny), background = false)]
/// Worker → engine marker: flip a non-terminal
/// `ci_remediations` attempt to `failed` with a reason. Mirrors
/// [`Self::MarkConflictResolutionFailed`] — the worker calls
/// this when it classifies the failure as `unfixable` (or
/// otherwise gives up without pushing). The parent stays
/// `blocked: ci_failure`.
MarkCiRemediationFailed {
    attempt_id: String,
    reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    queue_ci_evidence: Option<crate::QueueCiEvidence>,
},
#[rpc(reply = [CiRemediationNoopValidated, CiRemediationNoopRejected], contract = ordered_unreplayable(WorkerAccess::Allow, ProgressionAccess::Deny), background = false)]
/// Worker → engine, *validated* terminal signal: "there is no CI
/// to fix — the PR's required checks are already green." CLI:
/// `boss engine ci mark-noop --attempt-id <cir_…> [--observed-sha
/// <sha>] [--reason <r>]`. Unlike other `Mark*` verbs, the engine
/// does NOT take the worker's word: it re-probes LIVE CI for the
/// PR's CURRENT head SHA (the merge-poller's `gh pr view …
/// statusCheckRollup` source) and only honors the claim when
/// every required check is verified passing on that exact SHA.
/// Verified-green retires the attempt and unblocks the parent
/// ([`FrontendEvent::CiRemediationNoopValidated`]); red/pending
/// (or a moved SHA) rejects and keeps the row actionable
/// ([`FrontendEvent::CiRemediationNoopRejected`]).
///
/// `observed_sha` is advisory only — the verdict always re-derives
/// from the live head SHA. `reason` is free-form (default `already_green`).
MarkCiRemediationNoop {
    attempt_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    observed_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
},
#[rpc(reply = CiRemediationRetriggered, contract = ordered_unreplayable(WorkerAccess::Allow, ProgressionAccess::Deny), background = false)]
/// Worker → engine marker: record that the worker
/// re-triggered the failing build via the per-provider CLI
/// (`bk build retry` / `gh run rerun --failed`). `new_id` is the
/// provider-emitted identifier for the new run/build (Buildkite
/// returns a fresh build id; GHA reuses the original run id).
/// The engine stamps it as a debug breadcrumb; the merge-poller's
/// CI probe observes the re-run's outcome on the next sweep.
/// `retrigger`-kind attempts stay `running` after this call
/// because their terminal status is set by the next probe; no
/// status flip happens here.
MarkCiRemediationRetriggered {
    attempt_id: String,
    new_id: String,
},
// Sanctioned direct writes declare results from the caller's own run;
// handlers enforce provenance independently of this pure contract.
// CI marks are scoped to the attempt supplied to the remediation worker.
#[rpc(reply = [CiRemediationSucceededViaRebase, CiRemediationSucceededViaRebaseRejected], contract = {
            ordered_replayable(WorkerAccess::Allow, ProgressionAccess::Deny)
        }, background = false)]
/// Worker → engine, *validated* terminal signal: the worker claims it
/// rebased onto base HEAD, force-pushed, and CI came back green
/// without changing any code. Unlike a trust-the-worker marker, the
/// engine does NOT honor this claim on say-so: it independently
/// re-probes LIVE CI for the PR's CURRENT head SHA (the same gate
/// [`Self::MarkCiRemediationNoop`] uses) and only flips the attempt
/// to `succeeded` — with `consumes_budget = 0`, refunding the
/// detection-side `ci_attempts_used` bump, and publishing
/// `CiRemediationSucceeded` — when every required check is verified
/// passing on that exact SHA
/// ([`FrontendEvent::CiRemediationSucceededViaRebase`]). A claim made
/// before the re-run has settled (still pending) or on a head that is
/// actually red is rejected with the live status and the row stays
/// actionable — no budget refund, no auto-merge re-arm, no
/// `CiRemediationSucceeded` event
/// ([`FrontendEvent::CiRemediationSucceededViaRebaseRejected`]).
/// Idempotent — a second call on the already-`succeeded` row echoes
/// the existing receipt without re-probing.
MarkCiRemediationSucceededViaRebase {
    attempt_id: String,
},
// Conflict-worker telemetry records its own attempt's result.
#[rpc(reply = [ConflictResolution, ConflictResolutionMarkedFailed], contract = ordered_unreplayable(WorkerAccess::Allow, ProgressionAccess::Deny), background = false)]
/// Worker-facing escape hatch for the merge-conflict resolution
/// flow: flip a `conflict_resolutions` attempt to `failed` with a
/// reason. The CLI surface is `boss engine conflicts mark-failed
/// <attempt-id> --reason <r>` — workers call it when they hit one
/// of the stop conditions (semantic obsolescence, product decision
/// required, architectural mismatch) and decide not to push. `reason`
/// must be one of [`crate::CONFLICT_MARK_FAILED_REASONS`]; any other
/// string is rejected. See
/// `tools/boss/docs/designs/merge-conflict-handling-in-review.md`
/// Q4 / Q11.
MarkConflictResolutionFailed {
    attempt_id: String,
    reason: String,
    /// Required (and validated) when `reason` is
    /// `architectural_mismatch`; ignored for every other reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    evidence: Option<crate::ArchitecturalMismatchEvidence>,
},
#[rpc(reply = [MergeConfirmationRequired, MergeWhenReadyAccepted], contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// User-initiated "Merge When Ready" for a Review-lane task's PR.
/// The engine resolves the task's PR and its product's merge
/// mechanism, then fires the appropriate operation:
/// - `direct` (default; also covers a GitHub-native merge queue):
///   - repo has a merge queue → enqueue the PR
///   - no merge queue, checks passing → merge directly
///   - no merge queue, checks pending → enable auto-merge
/// - `trunk_queue`: submit the PR to the product's Trunk merge queue
///   (`POST submitPullRequest`) and record a standing merge intent the
///   queue poller tracks to a terminal state. A missing/rejected Trunk
///   API token surfaces as a loud [`FrontendEvent::WorkError`] — never
///   a silent fallback to the `direct` verb. A second click while an
///   intent is already active is a no-op that re-reports success
///   without re-submitting.
///
/// Pre-flight guards: the task must be a task/chore (not a project),
/// have `status == "in_review"`, and carry a non-empty `pr_url`.
/// Any failure returns [`FrontendEvent::WorkError`]. On success,
/// replies with [`FrontendEvent::MergeWhenReadyAccepted`] and kicks
/// the PR-reconciler so the kanban reflects the new state promptly.
MergeWhenReady {
    work_item_id: String,
    /// Revisions explicitly acknowledged by the human. New revisions
    /// or changed statuses require another confirmation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    confirmed_revisions: Vec<crate::OpenMergeRevision>,
    /// Design plan the person reviewed when they clicked Merge, when known.
    /// JSON that omits the key deserializes as `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    design_plan_consent: Option<crate::DesignPlanMergeConsent>,
},
#[rpc(reply = MetricsListLiveResult, contract = live_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// Bulk snapshot of every registered counter and gauge, bypassing
/// the 30s flush-staleness window. Used by the macOS app's Metrics
/// debug pane to render a full listing in one round-trip instead of
/// one `MetricsShowLive` call per metric. Replies with
/// [`FrontendEvent::MetricsListLiveResult`]. Includes stale
/// (rehydrated from `state.db` but no current handle) entries so
/// the pane can surface historical counters that no longer exist in
/// the running binary.
MetricsListLive,
#[rpc(reply = MetricsResetDone, contract = ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// Reset one or all counter / gauge values to zero — both
/// in-memory and in `state.db` — in a single atomic step.
/// `name = None` means "reset everything". Routes through engine
/// RPC so the in-memory atomic and the database row are cleared in
/// lockstep; a direct SQLite write would leave the atomic stale
/// until the next flush. Replies with
/// [`FrontendEvent::MetricsResetDone`].
MetricsReset {
    name: Option<String>,
},
#[rpc(reply = MetricsShowLiveResult, contract = live_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// Read a single metric's current in-memory value, bypassing the
/// 30s flush-staleness window. Used by `bossctl metrics show
/// --live`. The engine replies with
/// [`FrontendEvent::MetricsShowLiveResult`]; `entry` is `None`
/// when no counter or gauge with `name` is registered.
MetricsShowLive {
    name: String,
},
// A kanban drag is a human gesture, not an UpdateWorkItem redirect.
// Workers request explicit status changes through proposals instead.
#[rpc(reply = WorkItemUpdated, contract = ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
/// A kanban drag-and-drop landed on the board. The app reports *where*
/// the card was dropped ([`BoardDropTarget`] — column, plus the group
/// within it when the drop landed on one); the engine decides what that
/// drop *means*.
///
/// This exists because a status patch cannot express a drop. Both board
/// levels are derived from engine state, so the same drop is a reorder or
/// a transition depending on where the card already was — and the app,
/// which sees only the layout, cannot tell the two apart. Concretely: an
/// `in_review` row whose PR is in a merge queue renders in the Done
/// column's "Merging" group, so "dropped on Done" says nothing about
/// whether that row is finished. See the `boss-engine-board-gesture`
/// crate docs for the whole argument.
///
/// The engine resolves the drop against the row's own derived board
/// position and then applies at most one of: nothing (a reorder), a
/// status transition, or an autostart change. Replies with
/// [`FrontendEvent::WorkItemUpdated`] carrying the row as it stands
/// afterwards — unchanged, for a reorder — or
/// [`FrontendEvent::WorkError`] when the drop names no meaningful
/// gesture.
///
/// This is the drag path only. An *explicit* status choice (the work
/// card popover's "Move" buttons, `boss chore update --status`) still
/// goes through [`FrontendRequest::UpdateWorkItem`], where "set this
/// status" is exactly what the caller meant and no inference is needed.
MoveWorkItemOnBoard {
    id: String,
    target: BoardDropTarget,
    /// Set when the app confirmed a pause-only override dialog for this
    /// drop (see `EvaluateDispatchAdmission` /
    /// `docs/designs/operator-forced-dispatch-while-dispatch-is-paused.md`).
    /// Only meaningful when this drop resolves to a transition that
    /// would request execution; ignored otherwise. Entry-point
    /// provenance is implicitly `app_drag` for every request on this
    /// RPC, so it is not repeated on the wire here.
    #[serde(default)]
    bypass_dispatch_pause: bool,
    /// The pause `paused_since_epoch_s` generation the app observed
    /// from `EvaluateDispatchAdmission` before showing the confirmation
    /// — `None` when `bypass_dispatch_pause` is `false`. See
    /// [`RequestExecutionInput::observed_pause_since_epoch_s`] for the
    /// staleness contract this feeds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    observed_pause_since_epoch_s: Option<u64>,
    /// An explicit status choice (the work-card popover's Move buttons)
    /// for a card the board already shows in the target column — e.g.
    /// unblocking a blocked card from its own column. Bypasses drop
    /// resolution (which reads a same-column drop as a reorder) and
    /// applies this status through the same patch path, so refusals still
    /// return as [`FrontendEvent::WorkItemRefused`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    explicit_status: Option<crate::TaskStatus>,
},
#[rpc(reply = DocumentOpened, contract = ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// Boss-tier RPC: ask the macOS app to open `path` (an absolute or
/// caller-cwd-relative markdown file, resolved to absolute by the
/// `bossctl open` caller before it reaches the wire) in the same
/// in-app renderer window File ▸ Open uses. The engine — not the
/// app — validates that the path exists, is readable, and has a
/// markdown extension, so the SwiftUI layer stays a thin reader.
/// Opening the same path twice focuses the existing renderer
/// window rather than opening a duplicate (the window is keyed by
/// its content, which is identical for a repeat open). Replies
/// with [`FrontendEvent::DocumentOpened`] on success or
/// [`FrontendEvent::WorkError`] on failure (path not found, not
/// readable, not markdown, or no app session registered).
OpenDocument {
    path: String,
},
#[rpc(reply = LiveWorkspaceTerminalReady, contract = ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// App asks the engine for a terminal into the workspace of a work
/// item's already-live execution (Doing-column debugging affordance).
/// Unlike [`Self::OpenReviewTerminal`], this does NOT lease a new
/// workspace — it reads the `workspace_path` already held by the
/// running worker's execution row, so the terminal opens alongside
/// the worker without disturbing its session. The engine replies with
/// [`FrontendEvent::LiveWorkspaceTerminalReady`] on success or
/// [`FrontendEvent::WorkError`] if the work item has no live
/// execution / leased workspace.
OpenLiveWorkspaceTerminal {
    work_item_id: String,
},
#[rpc(reply = ReviewTerminalReady, contract = ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// App asks the engine to lease a workspace for the given Review-
/// column work item, fetch the PR branch, and create a fresh jj
/// commit off `<branch>@origin`. The engine replies with
/// [`FrontendEvent::ReviewTerminalReady`] on success or
/// [`FrontendEvent::WorkError`] on failure.
OpenReviewTerminal {
    work_item_id: String,
},
#[rpc(reply = WorkItemUpdated, contract = ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
ParkWorkItem {
    id: String,
    parked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    /// Set, move or remove the date the engine un-parks the item on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    wake: Option<ParkWake>,
},
#[rpc(reply = PlanProjectResult, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Materialise a worker-submitted project plan. When no plan exists, an
/// explicit request routes recovery to a design worker. `dry_run` only
/// validates the stored plan and never creates work. `force` allows
/// additive materialisation beside existing tasks; `cap` overrides the
/// task-count guardrail. Replies with [`FrontendEvent::PlanProjectResult`].
PlanProject {
    project_id: String,
    #[serde(default)]
    force: bool,
    #[serde(default)]
    dry_run: bool,
    /// Override the planner task cap. `None` (or omitted) uses the
    /// engine default (`DEFAULT_MAX_TASKS`). Maps from CLI `--cap`.
    #[serde(default)]
    cap: Option<usize>,
},
#[rpc(reply = DriverTrafficSplitResult, contract = bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// Preview one driver's traffic level without persisting. Replies with
/// [`FrontendEvent::DriverTrafficSplitResult`] whose flattened levels
/// status has `preview = true`. Does not publish on
/// `TOPIC_DRIVER_TRAFFIC_SPLIT`. The last driver that is on cannot be
/// previewed as Off.
PreviewDriverTrafficLevel { driver: String, level: DriverTrafficLevel },
#[rpc(reply = [ProbeDelivered, ProbeQueued, ProbeRefused], contract = ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// Boss-tier RPC: queue a probe prompt for `run_id` and deliver it at the
/// earliest opportunity the worker's pane actually offers.
///
/// Transport follows the worker's pane posture, not the caller: if the
/// pane will take a write — parked at its prompt, or mid-turn on a driver
/// that buffers pane input, as Claude Code does — the engine writes the
/// text during this call and the agent takes it as a prompt without
/// needing a boundary. Only a pane that cannot be written to holds the
/// text for the next `PostToolUse` boundary and then the next `Stop`.
/// Waiting for a `Stop` was the old default, and for a worker in a long
/// autonomous run that is effectively its terminal one — so a probe meant
/// to steer arrived after the work it was meant to redirect.
///
/// The engine evaluates deliverability **before** accepting, and answers
/// with exactly one of two events. On acceptance,
/// [`FrontendEvent::ProbeQueued`] carries the engine-minted `probe_id`
/// and the [`crate::ProbeDeliveryExpectation`] the engine believes it can
/// keep. When the probe cannot be delivered at all — no live pane for the
/// run, or a terminal worker — it answers
/// [`FrontendEvent::ProbeRefused`] and queues nothing. Accepting a probe
/// that will never arrive is the failure mode this split exists to
/// prevent: the caller could not distinguish it from "arriving shortly".
///
/// One probe is delivered per reply cycle: while a probe is in flight
/// (written, reply not yet emitted) the rest of the run's queue waits, so
/// several probes arrive in order rather than piling into the composer at
/// once. A chore-update notice is written on a separate path and is not
/// serialized against probes — the agent consumes whichever text reached
/// its composer first, exactly as it would for a human typing.
///
/// The worker's reply is surfaced asynchronously via
/// [`FrontendEvent::ProbeReplied`] on the [`probe_topic`] for
/// `run_id`, and delivery progress can be polled with
/// [`FrontendRequest::ProbeStatus`]. Mid-turn probes are prefixed with
/// `[nudge]` in the transcript so the worker and human
/// readers can identify coordinator-injected text.
ProbeRun {
    run_id: String,
    text: String,
    /// Queue **priority**, not transport: when `true` the probe is pushed
    /// to the front of the run's queue so it lands before any probe
    /// already waiting there. It does not select a delivery boundary —
    /// the engine picks the earliest one the pane allows either way — and
    /// it is not a precondition for mid-turn delivery.
    #[serde(default)]
    urgent: bool,
    /// Interrupt the worker's in-flight turn so the text lands **now**,
    /// rather than waiting for a boundary the worker may never reach.
    ///
    /// Defaults to `true`, including for a payload from a client too old
    /// to send the field, because that is the behaviour the common case
    /// needs: a probe exists to redirect a worker that is *currently*
    /// going the wrong way, and the boundary a non-interrupting probe
    /// waits for is — for an autonomous run that ends by opening its PR —
    /// the run's last. Waiting for it means the text is read by nobody.
    ///
    /// When `true` the engine answers [`FrontendEvent::ProbeDelivered`]
    /// with the *settled* delivery state: the call blocks for the
    /// driver's declared interrupt budget plus the injection's
    /// verification window, so the caller is told what actually happened
    /// instead of what was accepted. When `false` the engine queues the
    /// probe and answers [`FrontendEvent::ProbeQueued`] exactly as before.
    ///
    /// Setting this to `false` is a real choice with a real cost on the
    /// other side: interrupting aborts whatever the worker was doing —
    /// possibly a partial edit or an in-flight build — so a probe that
    /// genuinely can wait for a boundary should say so and let the
    /// worker finish.
    #[serde(default = "crate::wire::serde_defaults::default_probe_interrupt")]
    interrupt: bool,
},
#[rpc(reply = ProbeStatusResult, contract = live_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// Boss-tier RPC: read the current delivery state of one probe, by the
/// `probe_id` a prior [`FrontendRequest::ProbeRun`] returned.
///
/// Answers [`FrontendEvent::ProbeStatusResult`], or [`FrontendEvent::WorkError`]
/// when the id is unknown to this engine process (probe ids are minted per
/// process and are not persisted). This is the queryable half of honest probe
/// reporting: acceptance says where the engine intends to deliver, this says
/// how far it actually got.
ProbeStatus {
    probe_id: String,
},
#[rpc(reply = ExecutionQueryResult, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Read-only cross-item execution filtering and count cross-tabs.
QueryExecutions { query: crate::ExecutionQuery },
#[rpc(reply = CiJobLog, contract = bulk_read(WorkerAccess::Allow, ProgressionAccess::Deny), background = true)]
/// `bossctl ci log`. Replies with [`crate::CiJobLogExcerpt`].
ReadCiJobLog {
    /// The calling worker's run id (`boss ci log`), confining the
    /// read to that run's own PR. `None` from non-worker callers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    run_id: Option<String>,
    /// A PR reference; workers may also pass a bare number.
    pr: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    job: Option<String>,
},
#[rpc(reply = RunReaped, contract = ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// Boss-only RPC: mark the execution backing `run_id` as the
/// terminal `orphaned` status and preserve its cube workspace
/// lease so a fresh execution can resume against the same branch.
/// Used by `bossctl agents reap` for orphans that the engine
/// startup heuristics missed — e.g. when the cube lease is still
/// within its TTL because the previous app crash was recent.
/// Returns `WorkError` if the run id is unknown or already
/// terminal.
ReapRun {
    run_id: String,
},
#[rpc(reply = WorkRuntimePatch, contract = {
            ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny)
        }, background = false)]
/// Re-fetch the bound pull request's check, mergeability, and merge-queue
/// state from GitHub and return a fresh runtime card patch for the chain.
/// Replies with [`FrontendEvent::WorkRuntimePatch`] or
/// [`FrontendEvent::WorkError`].
RecheckPrChecks {
    work_item_id: String,
},
#[rpc(reply = WorkerLiveStatesList, contract = {
            ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny)
        }, background = false)]
/// Re-evaluate current pane/driver liveness and return a fresh worker snapshot.
RecheckWorkerLiveness {
    run_id: String,
},

// Effort changes require the explicit escalation proposal.
#[rpc(reply = EffortEscalationRecorded, contract = ordered_unreplayable( WorkerAccess::Redirect(WorkerRedirect::EffortEscalation), ProgressionAccess::Deny, ), background = false)]
/// Append an effort-level escalation event. The engine assigns `id`
/// and `created_at`; the caller passes the original and new levels
/// and the markers recorded against the row at creation.
/// Replies with [`FrontendEvent::EffortEscalationRecorded`].
RecordEffortEscalation {
    work_item_id: String,
    original_level: crate::EffortLevel,
    new_level: crate::EffortLevel,
    markers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rule_id: Option<String>,
},
// Producer conflict telemetry is required by the merge-conflict
// worker instructions and attributed to the caller's execution.
#[rpc(reply = ConflictResolution, contract = ordered_unreplayable(WorkerAccess::Allow, ProgressionAccess::Deny), background = false)]
/// Worker-facing telemetry closes the producer-side blind spot in
/// `conflict_resolutions`: a normal (non-conflict-resolution) worker's
/// `cube workspace rebase` reported `REBASED_WITH_CONFLICTS` mid-task,
/// resolved inline and never surfaced to `conflict_watch`. The CLI
/// surface is `boss engine conflicts record-producer`. The engine
/// resolves `product_id` / `work_item_id` / any existing `pr_url`
/// from `execution_id`; the row is inserted already terminal
/// (`status = 'succeeded'`, `event_source = 'producer_rebase'`) —
/// by the time a worker calls this it has already resolved the
/// conflict, so there is no separate pending/running lifecycle to
/// track. Replies with [`FrontendEvent::ConflictResolution`].
///
/// `deterministic_resolvers` maps each conflicted file to the resolver
/// class that resolved it, when `boss engine conflicts resolve-rebase`
/// resolved the conflict mechanically; the row is then recorded at the
/// deterministic rung. Empty when the worker resolved it by hand.
RecordProducerSideConflict {
    execution_id: String,
    head_branch: String,
    base_branch: String,
    conflicted_files: Vec<String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    deterministic_resolvers: HashMap<String, String>,
},
#[rpc(reply = CoordinatorRecreated, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// App-only acknowledgement of a destructive coordinator recreate — either
/// the model-mismatch prompt or a manually initiated reset. The expected
/// token prevents a delayed confirmation from destroying a coordinator
/// that recovery (or another confirmed recreate) has already replaced.
RecreateCoordinator {
    expected_spawn_token: String,
    #[serde(default)]
    reason: CoordinatorRecreateReason,
    /// Explicit override when no fresh handoff is available.
    #[serde(default)]
    force_without_handoff: bool,
},
// Registration establishes trust roots. Workers cannot repoint the
// engine's notion of its app, capabilities or coordinator session.
#[rpc(reply = AppSessionRegistered, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// App self-identifies as the singleton app session. The engine
/// rejects this unless `LOCAL_PEERPID` matches the app's pid (the
/// engine's parent). After registration, `EngineRequest` events
/// flow to this session only.
RegisterAppSession,
#[rpc(reply = FeatureFlagsList, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// App reports the capability IDs compiled into this build. The
/// engine updates its in-memory capability registry so the flag
/// system can detect when a flag is enabled but its backing
/// capability is absent. Sent once per session immediately after
/// [`Self::RegisterAppSession`] is acknowledged. Replies with
/// [`FrontendEvent::FeatureFlagsList`] so the flag pane
/// immediately reflects accurate `capability_present` state.
RegisterCapabilities {
    capability_ids: Vec<String>,
},
#[rpc(reply = CandidateUpdated, contract = ordered_unreplayable_human_only(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
/// Close a candidate without creating work.
RejectCandidate {
    id: String,
    reason: Option<crate::CandidateRejectReason>,
},
#[rpc(reply = RunHoldReleased, contract = ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Boss-tier RPC: release a previously-placed [`Self::HoldRun`] hold
/// on `run_id`, restoring the idle-park/auto-reap sweeps' normal
/// behavior for it. Idempotent — releasing a run with no hold in
/// place still replies `RunHoldReleased`. Used by `bossctl agents
/// release-hold`. Replies with [`FrontendEvent::RunHoldReleased`].
ReleaseHoldRun {
    run_id: String,
},
#[rpc(reply = ReleaseProjectResult, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Release a project's staged auto-populate batch (design
/// §"Operator review checkpoint"): flips `autostart = true` on every
/// non-deleted task tagged with the project's live `planner_runs`
/// row (`outcome = 'staged'`), so the normal dispatcher picks them up
/// on its next pass. Errors if there is no staged run for the
/// project (nothing to release, or it was already released).
/// Replies with [`FrontendEvent::ReleaseProjectResult`].
ReleaseProject {
    project_id: String,
},
#[rpc(reply = [], contract = ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// App notifies the engine that a review terminal window has closed
/// and the associated workspace lease should be released. This is
/// fire-and-forget: the engine logs failures but does not reply.
ReleaseReviewTerminal {
    lease_id: String,
},
#[rpc(reply = DependencyRemoved, contract = ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
/// Drop the `(dependent, prerequisite, relation)` edge. No-op if
/// the edge does not exist (mirrors `boss <kind> delete` on an
/// already-archived row).
RemoveDependency {
    #[serde(flatten)]
    input: RemoveDependencyInput,
},
#[rpc(reply = HostRemoved, contract = ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// Deregister a remote host. Fails for the built-in `local` host
/// (matching the `bossctl hosts remove` invariant). Replies with
/// [`FrontendEvent::HostRemoved`] on success or
/// [`FrontendEvent::Error`] on failure.
RemoveHost {
    id: String,
},
#[rpc(reply = HostUpdated, contract = ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// Remove one user-defined capability tag from a host. Only user
/// tags can be removed; auto-discovered tags are managed by the
/// engine heartbeat. Replies with [`FrontendEvent::HostUpdated`].
RemoveHostTag {
    host_id: String,
    tag: String,
},
#[rpc(reply = ProjectTasksReordered, contract = ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
ReorderProjectTasks {
    project_id: String,
    task_ids: Vec<String>,
    /// The card the user moved, set by the board's Move Up/Down. When
    /// present a refusal comes back as [`FrontendEvent::WorkItemRefused`]
    /// naming this card; when absent (the CLI) it is a plain `WorkError`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    moved_task_id: Option<String>,
},
#[rpc(reply = WorkItemCreated, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Background coordinator only: replace an item filed in the wrong product with one in the product that owns
/// the named repository (or the named product), in one transaction. The replacement carries the brief,
/// effort, reasoning and autostart setting; dependency edges move to it (new edge first, then the old one is
/// removed); open worker questions on the old item close and it is archived with a reason naming the
/// replacement. Refused when the old item has a live run or a pull request. Replies with
/// [`FrontendEvent::WorkItemCreated`] for the replacement.
RepairMisfiledItem {
    event_id: String,
    item_id: String,
    #[serde(default)]
    product_id: Option<String>,
    #[serde(default)]
    target_repo: Option<String>,
    reason: String,
},
#[rpc(reply = [], contract = {
            ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny)
        }, background = false)]
/// App-only: report whether the coordinator chat composer currently has an
/// unsent draft (`true`) or is empty (`false`). The engine holds this in
/// memory for the lifetime of the registered app session and clears it to
/// `None` when the app disconnects or re-registers; idle auto-upgrade only
/// treats the coordinator as idle when `Some(false)` was explicitly
/// reported. Fire-and-forget.
ReportCoordinatorDraftState {
    has_draft: bool,
},
#[rpc(reply = SelectedProductReported, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// App reports which product its chooser is now set to, so the
/// engine — not the app, and not a coordinator-side cache — is the
/// system of record for the current selection. `product_id` is
/// `None` when nothing is selected (the app cleared its chooser,
/// e.g. after the selected product was archived).
///
/// Sent on every selection change and once on (re)connect, so a
/// restarted engine relearns the selection from the app rather than
/// persisting it. The engine holds it in memory for the lifetime of
/// the reporting app session and drops it when that session goes
/// away — a stale selection from a dead app would be exactly the
/// confident-but-wrong answer [`Self::GetSelectedProduct`] exists to
/// prevent.
///
/// Only the registered app session may call this: it is a report of
/// UI state, not a way to set it. A report from any other session is
/// rejected, so no CLI can steer the chooser through this path.
ReportSelectedProduct {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    product_id: Option<String>,
},
#[rpc(reply = CriticalPriorityRequested, contract = ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
/// Coordinator proposal only; confirmation requires the pinned app process.
/// Exactly one of `ask` (the human's words) and `reason` (the breakage the
/// coordinator suggests critical for) is set.
RequestCriticalPriority {
    ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ask: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
},
#[rpc(reply = [ExecutionRequested, ExecutionCreated, ExecutionResult], contract = ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
RequestExecution {
    #[serde(flatten)]
    input: RequestExecutionInput,
},
#[rpc(reply = [], contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// App → engine: the Agents view is showing a live local worker it has
/// no viewer (terminal pane) for, and asks the engine to send
/// `AttachWorkerPane` for that run again. Sent when the view (or the
/// page holding the worker) becomes visible, never on a timer — the
/// engine's own bounded retry covers a failed attach while the user is
/// not looking. Idempotent: an attach for a run the app already hosts
/// succeeds without creating a second viewer. Fire-and-forget; the
/// outcome arrives as `AttachWorkerPane` (or as
/// `LiveWorkerState::viewer_attach_error` on the live-state topic).
RequestWorkerPaneAttach {
    run_id: String,
},
#[rpc(reply = ResearchWorkspaceResult, contract = ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// Interactive coordinator and user research workspace lease/release
/// (`bossctl workspace lease` / `bossctl workspace release`). The
/// operation sits flat beside `type` under `op`; see
/// [`crate::ResearchWorkspaceOperation`]. Refused to `Worker`,
/// `Progression`, and `BackgroundCoordinator`. Replies with
/// [`FrontendEvent::ResearchWorkspaceResult`].
ResearchWorkspace {
    #[serde(flatten)]
    operation: crate::ResearchWorkspaceOperation,
},
#[rpc(reply = CriticalPriorityResolved, contract = { ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny) }, background = false)]
/// Consume an unexpired request after an app confirmation or denial.
ResolveCriticalPriorityRequest {
    id: String,
    confirm: bool,
},
#[rpc(reply = ExecutionLabelsResolved, contract = bulk_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// App → engine, read-only: resolve the human label (work item short id
/// and title, PR, and what the run was for) of each listed execution
/// from the durable execution → work item → PR binding. The Agents view
/// sends the ids of runs the engine has released, whose live-worker
/// state is gone, so a finished pane keeps naming its work item. Replies
/// with [`FrontendEvent::ExecutionLabelsResolved`] carrying one label per
/// requested id (a deleted work item or unknown execution is a label
/// with that status, never an error). No DB writes; no topic events.
ResolveExecutionLabels {
    execution_ids: Vec<String>,
},
#[rpc(reply = GatekeeperEvent, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
ResolveGatekeeperEvent {
    event_id: String,
    outcome: crate::GatekeeperOutcome,
    resolution: crate::GatekeeperResolution,
},
// Resolving a project's own design document has the same read-only authority as
// GetProductDesignDoc/ListProductDesignDocs.
#[rpc(reply = ProjectDesignDocResolved, contract = bulk_unreplayable(WorkerAccess::Allow, ProgressionAccess::Allow), background = false)]
/// Read-only: resolve a project's design-doc pointer into the
/// structured [`ResolveProjectDesignDocOutput`] the UI consumes.
/// Engine-side this is `WorkDb::resolve_project_design_doc`
/// composed with a cheap check against the engine's in-flight
/// execution list to populate
/// [`ProjectDesignDocState::Resolved::workspace_path`].
/// No DB writes; no topic events.
ResolveProjectDesignDoc { project_id: String },
// Restoring candidates and work items is a taxonomy change.
#[rpc(reply = CandidateUpdated, contract = ordered_unreplayable_human_only(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
/// Reopen a rejected or lapsed candidate for review.
RestoreCandidate { id: String },
#[rpc(reply = WorkItemRestored, contract = ordered_replayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
/// Inverse of [`Self::DeleteWorkItem`]: clear the `deleted_at`
/// tombstone on a soft-deleted task, making it visible again. The
/// `id` accepts a canonical `task_…` id or a friendly short id
/// (`T<n>`); the engine resolves the friendly form against
/// soft-deleted rows too, so a tombstoned task is still findable.
/// Idempotent — restoring an already-live row succeeds as a no-op.
/// Replies with [`FrontendEvent::WorkItemRestored`] on success.
RestoreWorkItem {
    id: String,
},
// Runtime setters control dispatch, panes, hosts and engine config;
// read access to model rows grants no authority over their execution.
#[rpc(reply = PaneRetired, contract = ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// Boss-only break-glass RPC: instruct the app to tear down
/// whatever pane is hosted in `slot_id` and free the slot in the
/// app's own bookkeeping — WITHOUT resolving through a run id.
/// Exists for "husk" panes: a pane the app still hosts but the
/// engine has no live-tracked run for (crash, terminal-fail path
/// bug, spawn-ack timeout). `bossctl agents retire-pane` resolves a
/// crew name or run id to `slot_id` client-side (durable-state
/// resolution, same as every other `agents` verb); the wire request
/// itself stays slot-keyed since that is what actually identifies a
/// pane to the app.
///
/// Refuses with `WorkError` when the engine's own
/// `LiveWorkerStateRegistry` still shows a live (non-terminal) run
/// in `slot_id`, or shows a terminal entry contradicted by real
/// recent hook/tool activity — either way that pane is not safe to
/// tear down blind, and the caller must use `agents stop` instead.
/// When the registry has no entry at all but durable state
/// corroborates a still-running process for an inferred-terminal
/// execution (the shape a worker the engine lost track of takes),
/// this no longer refuses: it performs the same durable-state
/// teardown `agents stop` uses, then completes the retirement.
/// Idempotent otherwise: a slot the app doesn't recognise (already
/// released, never allocated) still replies `PaneRetired`.
RetirePane {
    slot_id: u8,
},
#[rpc(reply = CiJobRetried, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// `bossctl ci retry`. Replies with [`crate::CiJobRetryReceipt`].
RetryCiJob {
    pr: String,
    #[serde(default)]
    job: String,
    reason: String,
},
#[rpc(reply = CiRemediationRetryDone, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// User-facing reset for an `in_review` PR that has been blocked
/// by the CI auto-fix flow. Accepts either a work-item id or a
/// `ci_remediations` attempt id (the engine resolves an attempt id
/// to its parent's `work_item_id`). Resets `tasks.ci_attempts_used`
/// to 0 and, when the parent is `blocked: ci_failure_exhausted`,
/// flips it back to `in_review` so the next merge-poller sweep
/// re-fires the auto-fix path.
RetryCiRemediation {
    /// Either a `ci_remediations` attempt id (`cir_…`) or a
    /// work-item id. The engine handles both shapes.
    selector: String,
},
#[rpc(reply = ConflictResolutionRetried, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Reset a terminal-failure attempt back to `pending` so the
/// dispatcher re-spawns a worker. Valid for rows whose status
/// is `failed` or `abandoned`; calling on a non-terminal row
/// (`pending` / `running`) is rejected. The parent work item is
/// re-flipped to `blocked: merge_conflict` and the new
/// `blocked_attempt_id` points at the reset row.
///
/// Also valid for a `deferred` row, where it means "resolve this
/// conflict now": the deferral ends as `human_request`, the parent
/// stays in review, and the conflict watcher starts the resolution on
/// its next pass. The reply carries the ended deferral row.
RetryConflictResolution {
    attempt_id: String,
},
#[rpc(reply = ReviewGuideRetryQueued, contract = ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// Retry generation from an already selected comparison. Unlike
/// `GenerateReviewGuide`, this explicitly replaces a live attempt.
/// Replaying an idempotency token returns its original attempt. Replies
/// with `ReviewGuideRetryQueued`, or `WorkError` if no comparison exists.
RetryReviewGuide {
    root_task_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    idempotency_token: Option<String>,
},
#[rpc(reply = [WorkItemRevealAmbiguous, WorkItemRevealed], contract = ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// Scroll the macOS kanban to a work item and highlight its card. Repeated
/// calls re-pulse without overlapping animations. Accepts canonical ids,
/// product-qualified short ids, or bare short ids. Bare ids must be unique
/// across products or resolved by the conversation; viewed product and
/// item status never break ties. Replies with [`FrontendEvent::WorkItemRevealed`],
/// [`FrontendEvent::WorkItemRevealAmbiguous`] for remaining cross-product ties,
/// or [`FrontendEvent::WorkError`] for missing/deleted items, an unavailable
/// app, or an unknown id format.
RevealWorkItem {
    id: String,
},
#[rpc(reply = DecisionUpdated, contract = ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Mark an active decision as `revoked` (no longer in force, no
/// successor). Idempotent when already revoked. Replies with
/// [`FrontendEvent::DecisionUpdated`].
RevokeDecision {
    id: String,
},
#[rpc(reply = AutomationRunEnqueued, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Enqueue an out-of-schedule triage fire for an automation.
/// `force = true` bypasses the open-task cap. Replies with
/// [`FrontendEvent::AutomationRunEnqueued`] when the fire was accepted,
/// or [`FrontendEvent::WorkError`] if the cap gate blocks it (and
/// `force` was not set).
RunAutomation {
    automation_id: String,
    force: bool,
},
#[rpc(reply = WorkerInputSent, contract = ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// Boss-tier RPC: write `text` into the worker pane hosting
/// `run_id` as if the user typed it. Resolves `run_id → slot_id`
/// via the worker registry and delivers through tmux `send-keys`.
/// Used by `bossctl agents send`. Returns `WorkError` if the run
/// is unknown, has no tmux-hosted pane, or the write is refused.
SendInputToWorker {
    run_id: String,
    text: String,
},
#[rpc(reply = AutomationStateResult, contract = ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Pause or resume automation-originated activity. When `paused = true`
/// the engine holds NEW automation activity: the automation scheduler
/// (and `bossctl` / `boss automation run`'s manual fire) stop starting
/// triage passes, and `drain_ready_queue` stops claiming executions
/// bound for the automation pool (both fresh triage executions and
/// tasks a triage worker produces) until a subsequent
/// `SetAutomationPaused { paused: false, .. }` call. Already-running
/// automation workers are NOT interrupted — they complete normally,
/// including recording whatever task their triage decision produces.
/// The flag is persisted to `state.db` so it survives an engine
/// restart. Idempotent: pausing while already paused (or resuming
/// while already running) is a no-op.
///
/// `reason` is **required** when `paused = true` — the engine rejects
/// a missing or empty reason with [`FrontendEvent::WorkError`] rather
/// than falling back to a default, so automation can never be paused
/// anonymously. Ignored when `paused = false`; resuming always clears
/// any previously-stored reason. `bossctl automation pause` also
/// requires `--reason` client-side (clap rejects the invocation
/// outright when it is omitted) — no default is synthesized at
/// either layer.
///
/// Independent of [`FrontendRequest::SetDispatchPaused`]: a dispatch
/// pause already holds automation-pool *spawns* (automation rows are
/// not exempt from it, same as main-pool rows) but does not stop the
/// automation scheduler from creating new triage executions — they
/// just queue `ready` until dispatch resumes. This flag additionally
/// stops those triage passes from starting in the first place, which
/// matters when the goal is curbing runaway automation-produced work
/// items rather than just throttling dispatch. Toggling one flag never
/// changes the other. Replies with [`FrontendEvent::AutomationStateResult`].
SetAutomationPaused {
    paused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
},
#[rpc(reply = DriverTrafficSplitResult, contract = ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny)
            .with_coordinator(CoordinatorAccess::InteractiveConditional), background = false)]
/// Set the largest number of concurrent Bedrock workers the
/// adaptive limit may reach. Not the live limit, which still starts
/// at 1 and has to earn each step. The engine refuses values outside
/// `1..=upper_bound` of [`crate::BedrockMaxWorkersSetting`] and
/// replies with [`crate::FrontendEvent::DriverTrafficSplitResult`].
SetBedrockMaxWorkers { max_workers: u32 },
#[rpc(reply = DriverTrafficSplitResult, contract = {
            ordered_replayable_human_only(WorkerAccess::Runtime, ProgressionAccess::Deny)
        }, background = false)]
/// Set the monthly Bedrock dollar limit in whole US dollars (`0` blocks
/// all new Bedrock launches; there is no unlimited value). Replies with
/// [`FrontendEvent::DriverTrafficSplitResult`] including the live
/// `bedrock_budget` snapshot.
SetBedrockMonthlyBudget {
    limit_usd: u32,
},
#[rpc(reply = CiBudgetUpdated, contract = ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Set (or clear) a work item's per-PR `tasks.ci_attempt_budget`
/// override. Pass `Some(n)` (clamped server-side to `0..=10`) or
/// `None` (clear → product default applies). Backs
/// `boss engine ci budget set`.
SetCiBudget {
    work_item_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    budget: Option<i64>,
},
#[rpc(reply = CodexSolPercentage, contract = ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny)
            .with_coordinator(CoordinatorAccess::InteractiveConditional), background = false)]
/// Human engine setting, independent of the six-way driver allocation.
SetCodexSolPercentage {
    percentage: u8,
},
#[rpc(reply = [CoordinatorHandoffConflict, CoordinatorHandoffSet], contract = ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Replace the coordinator session handoff with `body`. Written by the
/// coordinator session itself (`boss handoff write`), never
/// synthesized by the engine. The engine stamps the write with the
/// current time and the writing session's spawn token, which is what
/// lets the next session judge staleness. Rejected with
/// [`FrontendEvent::WorkError`] when `body` is blank or exceeds the
/// engine's size cap — a handoff is a brief, not a transcript. Replies
/// with [`FrontendEvent::CoordinatorHandoffSet`].
/// Requires coordinator peer ancestry and the private session authorization;
/// an omitted credential from an older client fails closed.
SetCoordinatorHandoff {
    #[serde(default)]
    body: String,
    /// Session credential from the private start brief, never an environment variable.
    #[serde(default)]
    authorization: String,
    /// Optional compare-and-swap token matching the last `write_id`
    /// seen by the caller. When omitted and `coordinator_handoff_cas`
    /// is enabled, the engine checks the latest `write_id` delivered
    /// to the calling spawn token. If that spawn has never observed a
    /// write, the engine compares against the empty/missing sentinel
    /// rather than writing unconditionally.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expected_write_id: Option<String>,
    /// Optional structured shared-facts mutation (`fact add|update|remove`
    /// or `retire-legacy`). When absent, performs a legacy/reset write
    /// (routed to per-instance reset notes while
    /// `coordinator_structured_handoff` is enabled).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mutation: Option<crate::types::CoordinatorHandoffMutation>,
},
#[rpc(reply = WorkItemUpdated, contract = ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Tick or untick one task-list item (`- [ ]`) in a task's description.
/// The engine changes only the character between that item's brackets. It
/// is not an edit of the brief: a running worker is not told to re-read.
/// If the description no longer matches `seen_description` and the item
/// cannot be identified with certainty, replies with
/// [`FrontendEvent::WorkError`] and changes nothing.
SetDescriptionChecklistItem {
    id: String,
    /// 1-based line of the item's brackets within `seen_description`.
    line: u32,
    /// The state wanted, not a toggle, so a repeat is harmless.
    checked: bool,
    /// The whole description the caller was showing.
    seen_description: String,
},
#[rpc(reply = DispatchConcurrencyResult, contract = ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// Set the interactive-pool concurrency cap that `drain_ready_queue`
/// enforces separately from the underlying 32-slot interactive pool
/// (legacy slots 1–16 and 45–60; see `MAX_CONCURRENT_INTERACTIVE_WORKERS`).
/// `limit` must be at least 1 — `0` is rejected with
/// [`FrontendEvent::WorkError`], since it would wedge all mainline
/// dispatch with no error surface; values above `MAX_WORKER_POOL_SIZE`
/// (there are no backing slots or panes above that) are clamped down to
/// it. Persisted to `state.db` so it survives an engine restart.
/// Raising the cap kicks the scheduler so newly-available capacity is
/// used immediately rather than sitting idle until the next
/// naturally-triggered drain pass; lowering it takes effect on the very
/// next drain pass, since the cap check is re-read live on every pass.
/// Spilled automation counts toward this cap exactly like mainline work
/// (see `claim_worker_spill`); the review pool is NOT gated by it and
/// keeps dispatching from its own pool regardless. Replies with
/// [`FrontendEvent::DispatchConcurrencyResult`] or
/// [`FrontendEvent::WorkError`] when `limit == 0`.
SetDispatchConcurrency {
    limit: usize,
},
#[rpc(reply = DispatchStateResult, contract = ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// Pause or resume global dispatch. When `paused = true` the engine
/// stops dispatching new executions from every source (auto-dispatch,
/// reconciliation, dependency-gate-clear, manual start) until a
/// subsequent `SetDispatchPaused { paused: false, .. }` call.
/// Already-running executions are NOT interrupted — they complete
/// normally. The flag is persisted to `state.db` so it survives an
/// engine restart. Idempotent: pausing while already paused (or
/// resuming while already running) is a no-op.
///
/// `reason` is **required** when `paused = true` — the engine rejects
/// a missing or empty reason with [`FrontendEvent::WorkError`] rather
/// than falling back to a default, so dispatch can never be paused
/// anonymously (this is what
/// [`crate::PauseReason`] enforces at the engine layer). Ignored when
/// `paused = false`; resuming always clears any previously-stored
/// reason, so a later pause never inherits a stale one. `bossctl
/// dispatch pause` also requires `--reason` client-side (clap rejects
/// the invocation outright when it is omitted) — no default is
/// synthesized at either layer. Programmatic pausers (e.g. the
/// spawn-capability circuit breaker) always supply their own specific
/// reason.
///
/// Independent of [`FrontendRequest::SetAutomationPaused`]: this pause
/// already holds automation-pool executions from claiming a slot (they
/// are not exempt, same as main-pool rows) but does NOT stop the
/// automation scheduler from creating new triage executions or a
/// running triage worker from recording a produced task — those keep
/// queueing and drain once dispatch resumes. Pausing dispatch never
/// sets or implies the automation-pause flag, and vice versa. Replies
/// with [`FrontendEvent::DispatchStateResult`].
///
/// `scope` chooses what the pause holds (see [`DispatchPauseScope`]).
/// Absent means the default, [`DispatchPauseScope::NewWork`]: new work is
/// held and PR-review / review-guide executions stay exempt.
/// [`DispatchPauseScope::AllSpawns`] holds every pool, reviews included —
/// for when the spawn path itself is suspect. Ignored when
/// `paused = false`.
SetDispatchPaused {
    paused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scope: Option<DispatchPauseScope>,
},
#[rpc(reply = DriverTrafficSplitResult, contract = {
            ordered_replayable_human_only(WorkerAccess::Runtime, ProgressionAccess::Deny)
        }, background = false)]
/// Override driver pacing. Replies with [`crate::FrontendEvent::DriverTrafficSplitResult`].
SetDriverPacingOverride {
    driver: String,
    #[serde(default)]
    override_mode: crate::types::DriverPacingOverride,
},
#[rpc(reply = DriverTrafficSplitResult, contract = ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny)
            .with_coordinator(CoordinatorAccess::InteractiveConditional), background = false)]
/// Set one driver's traffic level (Off / A little / Normal / A lot).
/// The engine converts the full set of levels into percentages,
/// persists both, and replies with
/// [`FrontendEvent::DriverTrafficSplitResult`]. Changing one
/// driver's level never changes another driver's level. The last
/// driver that is on cannot be set to Off. Setting exact
/// percentages through [`Self::SetDriverTrafficSplit`] returns to
/// a custom split.
SetDriverTrafficLevel {
    driver: String,
    level: DriverTrafficLevel,
},
#[rpc(reply = DriverTrafficSplitResult, contract = ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny)
            .with_coordinator(CoordinatorAccess::InteractiveConditional), background = false)]
/// Set the driver traffic split: how eligible `standard`-reasoning
/// implementation work (`task_implementation`, `chore_implementation`,
/// `revision_implementation`) is allocated across six shares for the
/// `grok`, `claude`, `codex`, `agy`, `agy-3p`, and `kiro` slugs.
///
/// The six shares must sum to exactly 100. A split that does not is
/// **rejected** with [`FrontendEvent::WorkError`] — never clamped,
/// redistributed, or normalised into something valid-looking. Up to five
/// shares may be `0`, and a share of `0` sends that driver
/// literally nothing — 0% is off for allocated work. Explicit per-item
/// or product pins still route to a driver at 0%.
///
/// Persisted to `state.db` as a single value, so an edit is one atomic
/// write no concurrent dispatch can observe half-applied, and it
/// survives an engine restart. Applies to executions created from this
/// point on only — an execution already dispatched keeps whatever
/// driver it was recorded with at creation time; nothing live is
/// reassigned. Assignment within the eligible slice is a deterministic
/// hash of the work item's own id against the split's boundaries, not a
/// per-attempt coin flip, so the same row under the same split always
/// lands on the same driver. Changing the split moves the boundaries
/// and therefore reallocates some not-yet-dispatched rows, which is
/// intended. An explicit `--driver` on a row, or a product's
/// `default_driver`, always wins over the split.
/// Replies with [`FrontendEvent::DriverTrafficSplitResult`].
SetDriverTrafficSplit {
    split: DriverTrafficSplit,
},
#[rpc(reply = FeatureFlagsList, contract = ordered_replayable_human_only(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// Set an experiment's existing flag pair atomically. Replies with
/// `FeatureFlagsList`, including effective lane/prerequisite status.
SetExperimentState {
    name: String,
    state: String,
},
#[rpc(reply = FeatureFlagSet, contract = ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny)
            .with_coordinator(CoordinatorAccess::InteractiveConditional), background = false)]
/// Toggle one feature flag on or off. The engine updates the
/// in-memory map and rewrites the on-disk file atomically; the
/// new value is visible to consumer-side `is_enabled` calls the
/// moment this request returns. The reply
/// ([`FrontendEvent::FeatureFlagSet`]) confirms the persisted
/// state and is the round-trip "the engine has reloaded" signal
/// the debug pane uses to render the toggle as committed.
/// `source` names the surface making the change (default: the app).
SetFeatureFlag {
    name: String,
    enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<String>,
},
#[rpc(reply = HostUpdated, contract = ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// Enable or disable a registered host. Disabled hosts receive no
/// new work dispatches. Replies with [`FrontendEvent::HostUpdated`]
/// on success or [`FrontendEvent::Error`] when the id is unknown.
SetHostEnabled {
    id: String,
    enabled: bool,
},
#[rpc(reply = LiveStatusEnabledSet, contract = ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// Per-slot toggle for the live-status summarizer. When
/// `enabled = false`, the engine stops calling the summarizer for
/// `slot_id` and clears any existing `live_status`; the UI falls
/// back to the static pane_summary. Persisted in the engine
/// metadata table so the choice survives engine restarts.
/// Idempotent — toggling to the current state is a benign no-op.
SetLiveStatusEnabled {
    slot_id: u8,
    enabled: bool,
},
#[rpc(reply = OffsiteBackupSettings, contract = ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// Replace the `[backup.offsite]` off-machine backup configuration.
/// The engine validates (an enabled config needs an absolute
/// `destination`; retention cannot be 0/0), persists to
/// `settings.toml` atomically, and replies with
/// [`FrontendEvent::OffsiteBackupSettings`] carrying the saved
/// values. The engine reads this section at startup, so a change
/// takes effect on the next engine restart.
SetOffsiteBackup {
    enabled: bool,
    #[serde(default)]
    destination: Option<String>,
    keep_hourly: u32,
    keep_daily: u32,
},
#[rpc(reply = DriverTrafficSplitResult, contract = ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny)
            .with_coordinator(CoordinatorAccess::InteractiveConditional), background = false)]
/// Set the largest number of concurrent OpenRouter workers
/// (default 1). Unpinned work over the maximum overflows onto
/// remaining eligible drivers; pinned work waits. Lowering it stops
/// no running worker. The engine refuses values outside
/// `1..=upper_bound` of [`crate::OpenRouterMaxWorkersSetting`] and
/// replies with [`crate::FrontendEvent::DriverTrafficSplitResult`].
SetOpenRouterMaxWorkers { max_workers: u32 },
#[rpc(reply = DriverTrafficSplitResult, contract = {
            ordered_replayable_human_only(WorkerAccess::Runtime, ProgressionAccess::Deny)
        }, background = false)]
SetOpenRouterWeeklyBudget {
    limit_usd: u32,
},
#[rpc(reply = WorkItemUpdated, contract = ordered_replayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
/// Set (or clear) a product's `default_driver`. `driver` is a
/// driver slug stored verbatim; `None` clears the column (the
/// engine resolves `NULL` to `"claude"`). The engine does NOT
/// validate the slug — driver registration is engine-side.
/// Returns the updated product wrapped in `WorkItemUpdated`.
SetProductDefaultDriver {
    product_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    driver: Option<String>,
},
#[rpc(reply = WorkItemUpdated, contract = ordered_replayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
/// Set (or clear) a product's `default_model` per the
/// effort-and-model-estimation design (PR #370). `model` is a
/// claude model slug stored verbatim; `None` clears the column.
/// The engine does NOT validate the slug — claude is the source
/// of truth on what `--model` accepts (design §Q3). Returns the
/// updated product wrapped in `WorkItemUpdated`.
SetProductDefaultModel {
    product_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
},
#[rpc(reply = WorkItemUpdated, contract = ordered_replayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
/// Set (or clear) a product's editorial rules. `rules = None` in
/// the input clears the stored blob; the product reverts to the
/// engine defaults (strip known Boss identifiers, no template
/// enforcement). Returns [`FrontendEvent::WorkItemUpdated`] carrying
/// the updated product row, or [`FrontendEvent::WorkError`] if the
/// product is not found.
SetProductEditorialRules {
    #[serde(flatten)]
    input: SetProductEditorialRulesInput,
},
#[rpc(reply = WorkItemUpdated, contract = ordered_replayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
/// Bind (or unbind) an external tracker on a product. When `unset`
/// is `true`, both `external_tracker_kind` and
/// `external_tracker_config` are cleared. Otherwise both `kind` and
/// `config` must be present; the engine passes `config` through the
/// tracker impl's `validate_config` before persisting. Replies with
/// [`FrontendEvent::WorkItemUpdated`] carrying the updated product
/// row, or [`FrontendEvent::WorkError`] on validation failure.
SetProductExternalTracker {
    #[serde(flatten)]
    input: SetProductExternalTrackerInput,
},
#[rpc(reply = WorkItemUpdated, contract = ordered_replayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
/// Set (or clear) a product's `merge_mechanism` (per the Trunk
/// merge-queue integration design's "Per-product merge mechanism"
/// setting). `mechanism` is the raw setting string (`"direct"` /
/// `"trunk_queue"`); `None` clears the column, which resolves to
/// `direct`. The engine validates the value against
/// `MergeMechanism::parse` and rejects unknown values. Returns the
/// updated product wrapped in `WorkItemUpdated`.
SetProductMergeMechanism {
    product_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mechanism: Option<String>,
},
// Design workers record where they wrote the project deliverable, explicitly
// permitted by the design's worker-tier verb policy.
#[rpc(reply = WorkItemUpdated, contract = ordered_replayable(WorkerAccess::Allow, ProgressionAccess::Deny), background = false)]
/// Set (or clear) a project's design-doc pointer. Persists the
/// three `projects.design_doc_*` columns per
/// [`SetProjectDesignDocInput`]'s semantics and replies with the
/// updated `Project` row wrapped in a `WorkItemUpdated` event —
/// same shape `UpdateWorkItem` returns for any other property
/// edit, so existing kanban subscribers refresh without special
/// casing. Publishes a `work_invalidated` topic event on the
/// project's product so other connected clients see the change.
SetProjectDesignDoc {
    #[serde(flatten)]
    input: SetProjectDesignDocInput,
},
#[rpc(reply = ReviewDriversResult, contract = ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// Persist two distinct registered review-capable drivers for newly dispatched pre-merge batches. Batches
/// already collecting keep their persisted members. Replies with [`FrontendEvent::ReviewDriversResult`].
SetReviewDrivers {
    drivers: ReviewDrivers,
},
#[rpc(reply = SettingSet, contract = ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// Set one per-installation setting: `enabled` for booleans, `value` for strings, `int_value` for integers.
/// `settings.toml` is written atomically before the [`FrontendEvent::SettingSet`] reply confirms the
/// persisted value.
SetSetting {
    key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    int_value: Option<i64>,
},
// Workers record their task's deliverable document.
#[rpc(reply = WorkItemUpdated, contract = ordered_replayable(WorkerAccess::Allow, ProgressionAccess::Deny), background = false)]
/// Set (or clear) a task's per-task doc pointer. Independent of
/// `kind` — any leaf work item may carry one. Persists the three
/// `tasks.doc_*` columns per [`SetTaskDocPointerInput`]'s semantics
/// and replies with the updated `Task` row wrapped in a
/// `WorkItemUpdated` event — same shape `UpdateWorkItem` returns.
/// Publishes a `work_invalidated` topic event on the task's product
/// so other connected clients see the change (and `get_work_tree`
/// re-resolves `doc_link_state`).
SetTaskDocPointer {
    #[serde(flatten)]
    input: SetTaskDocPointerInput,
},
#[rpc(reply = [ShutdownAccepted, ShutdownRejected], contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Token-authenticated shutdown. The engine writes a random token
/// to `~/Library/Application Support/Boss/engine-control.token`
/// (mode 0600) at startup; callers that want to ask the engine to
/// exit cleanly read the token file and send it here. The engine
/// validates the token verbatim and, on match, replies with
/// [`FrontendEvent::ShutdownAccepted`] then triggers the same
/// graceful-shutdown path SIGTERM takes. A mismatch replies with
/// [`FrontendEvent::ShutdownRejected`] and records an audit entry.
///
/// Replaces SIGTERM as the everyday "restart engine" gesture — see
/// issue #705. The macOS app, `boss engine stop`, and bossctl all
/// take this route; SIGTERM remains the OS-shutdown fallback.
Shutdown {
    token: String,
},
#[rpc(reply = [], contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// App reports that it can once again host worker panes — sent after
/// `GhosttyRuntime` observes `NSWorkspace.didWakeNotification` /
/// `screensDidWakeNotification` and confirms an active display is
/// present. Without this, a sleep/wake cycle that briefly stranded a
/// viewer attach (`ghostty_surface_new` returning NULL for the #800
/// no-active-display condition) only gets redispatched on the next
/// periodic sweep/heartbeat tick, which can lag the wake by up to a
/// minute. The engine reacts by kicking the scheduler immediately so
/// any work stranded by the sleep is redispatched as soon as the app
/// can host it again. Fire-and-forget; no response expected.
SpawnCapabilityRestored,
#[rpc(reply = ProjectPostmortemResult, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Start a complete project's postmortem, or return the existing one.
/// Refuses while open tasks or planning remain.
StartProjectPostmortem {
    project_id: String,
},
#[rpc(reply = RunStopped, contract = ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// Boss-tier RPC: tear down (token-verified) the tmux session hosting
/// `run_id`, detach the app viewer, and release the cube workspace
/// its execution still holds.
/// Used by `bossctl agents stop`. Idempotent — duplicate requests
/// (or one racing with completion-detection) collapse to a no-op
/// on the second pass.
StopRun {
    run_id: String,
},
// Evidence is a sanctioned write, not a taxonomy edit needing judgment.
// The handler confines the resolved path to the peer's own workspace
// and attributes the attachment to that execution, like proposals.
#[rpc(reply = AttachmentStored, contract = ordered_replayable(WorkerAccess::Allow, ProgressionAccess::Deny), background = false)]
/// Worker → engine: store one image for the worker's own verification and
/// local inspection,
/// synchronously validated and copied into the engine's blob store
/// before the reply.
///
/// **The worker submits a path, not bytes.** The engine opens the file
/// itself, which keeps a multi-megabyte PNG off the socket and makes the
/// stored bytes the ones actually on disk rather than a re-encoding. That
/// only works because worker and engine share a machine — the same
/// local-peer constraint the proposal API already carries, and the same
/// [`ProposalErrorCode::NoLocalPeer`] refusal for a caller that does not.
///
/// Because the engine reads a path the *worker* chose, the path is
/// confined: it must resolve inside the attributed execution's cube
/// workspace or under a system temp dir, and the bytes must be a real PNG
/// or JPEG by magic number. A worker cannot use this verb to pull an
/// arbitrary file into an HTTP-served store.
///
/// Validated against the caps in `boss_protocol::types::attachment`
/// (size, pixel dimensions, per-execution and per-work-item counts).
/// Every violation is a **loud** typed refusal — nothing is downscaled,
/// truncated, or silently dropped.
///
/// Idempotent on `(execution_id, content_digest, caption)`:
/// resubmitting the same image with the same caption inside one
/// run returns the existing row with `already_stored: true` rather
/// than duplicating it, so a retried command is safe. Submitting
/// the same image with a different caption creates its own row
/// sharing the single stored blob.
///
/// Replies with [`FrontendEvent::AttachmentStored`] or
/// [`FrontendEvent::ProposalRejected`].
SubmitAttachment {
    run_id: String,
    /// Path to the image, as the worker sees it. Absolute, or relative to
    /// the engine's cwd — which is almost never what a worker means, so
    /// the CLI absolutises it against the worker's cwd before sending.
    path: String,
    /// One line on what the image shows. Optional but strongly
    /// encouraged: it is the caption the gallery renders, and "what am I
    /// looking at" is the local inspector's first question.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    caption: Option<String>,
},
// The mediated write API re-derives the caller's execution from the
// socket peer, so a payload cannot target another execution's work.
#[rpc(reply = [ProposalRejected, ProposalSubmitted], contract = ordered_replayable(WorkerAccess::Allow, ProgressionAccess::Allow), background = false)]
/// Worker → engine: submit one typed proposal, synchronously validated
/// and persisted before the reply.
///
/// This is the mediated replacement for the marker/fenced-block seams.
/// Its defining property is that a malformed submission comes back as a
/// typed, field-level [`FrontendEvent::ProposalRejected`] *while the
/// worker is still running*, so it can fix and retry — rather than
/// failing a transcript scrape at Stop, when nothing can be done about it.
///
/// **Attribution is verified identity.** The engine derives which
/// execution is proposing from the socket peer's pid (walked up to a
/// registered worker run), never from a field on this request.
/// `run_id` — the caller's own `BOSS_RUN_ID`, i.e. `work_executions.id` —
/// is a **cross-check, not a credential**: the engine rejects when it
/// disagrees with the peer-resolved run, which catches a misconfigured
/// env or a command copy-pasted between worker panes. A connection with
/// no local peer pid (a remote SSH worker) is rejected outright in v1.
///
/// **Idempotent** on `(execution_id, idempotency_key)`: a resubmission
/// returns the existing row with `already_submitted: true` rather than
/// erroring or duplicating, so a retried command and a resumed run are
/// both safe. Omit `idempotency_key` and the engine derives one from the
/// execution id, kind, and a content hash of the canonicalised payload.
///
/// Rate-capped per execution (32 total, 8 per kind) — runaway-loop
/// protection, not scarcity. Replies with
/// [`FrontendEvent::ProposalSubmitted`] or
/// [`FrontendEvent::ProposalRejected`].
SubmitProposal {
    run_id: String,
    kind: ProposalKind,
    /// The kind-matched payload object (see the per-kind payload structs
    /// in `boss_protocol::types::proposal`). Carried as raw JSON rather
    /// than a typed enum so validation happens in the engine, where a
    /// missing/misspelled/mistyped key becomes a per-field complaint
    /// instead of one positional serde error at the wire boundary.
    payload: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    idempotency_key: Option<String>,
},
#[rpc(reply = Subscribed, contract = ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
Subscribe {
    topics: Vec<String>,
},
#[rpc(reply = DecisionUpdated, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Mark an active decision as `superseded` by a successor decision.
/// Both ids must be on the same product; the successor must be
/// `active`. Replies with [`FrontendEvent::DecisionUpdated`] carrying
/// the superseded (predecessor) row.
SupersedeDecision {
    id: String,
    successor_id: String,
},
#[rpc(reply = ExternalTrackerSyncStarted, contract = { ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny) }, background = false)]
/// Trigger an immediate reconcile pass for a single product's external
/// tracker binding. Runs the same per-product logic as the periodic
/// loop but synchronously in response to an explicit request. Useful
/// for `boss product sync-external-tracker <selector>`. Replies with
/// [`FrontendEvent::ExternalTrackerSyncStarted`] when the pass starts,
/// or [`FrontendEvent::WorkError`] if the product has no binding.
SyncProductExternalTracker {
    product_id: String,
},
// Runtime reads stay isolated (design §"Non-goals"). Transcripts are especially
// sensitive: they could expose another worker's session.
#[rpc(reply = RunTranscriptTail, contract = bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// Tail the most recent transcript chunk for `run_id` (`exec_*` or `run_*` id; `bossctl agents transcript`
/// passes the execution id, programmatic callers may pass the `work_runs` id). Resolves the transcript path via
/// the dispatcher's in-memory cache, falling back to either DB namespace, and returns trailing `lines` raw JSONL.
///
/// Error shapes (all `WorkError`, distinguishable by message prefix so callers can branch):
/// - `transcript not yet available for run <id>: …` — known and live, but no hook has carried a `transcript_path`
///   yet; transient, retry in a few seconds (distinguishes a buffering live worker from an unknown id).
/// - `run <id> has no transcript path recorded` — known and terminal, never persisted a transcript path.
/// - `unknown run: <id>` — no live entry and no DB row matches.
TailRunTranscript { run_id: String, lines: usize },
#[rpc(reply = GatekeeperEvent, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Background coordinator only: accept (optionally with edits), reject with a recorded reason, or forward as a
/// human card one pending member (`atn_…` or `prp_…`) of an evaluating `followup_proposals` gatekeeper event.
/// Replies with [`FrontendEvent::GatekeeperEvent`].
TriageFollowupProposal {
    event_id: String,
    member_id: String,
    action: crate::GatekeeperFollowupAction,
},
#[rpc(reply = PrReviewTriggered, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Re-fire the automated review pipeline for a PR on demand (`bossctl review start --pr <n>`). Enqueues a fresh
/// `pr_review` execution against the work item bound to `pr_number` (the same path `pr_review_recovery` uses),
/// useful for post-hoc review after a dead reviewer or deliberate re-review after new commits. `repo`
/// disambiguates when the same PR number exists in multiple repos (mirrors `FindWorkItemsByPr`). Replies with
/// [`FrontendEvent::PrReviewTriggered`], or `WorkError` if unbound/ambiguous, no open PR, terminal, or live.
TriggerPrReview {
    pr_number: i64,
    #[serde(default)]
    repo: Option<String>,
},
#[rpc(reply = TrunkStatus, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Store the Trunk org API token provisioned by `boss engine trunk set-token` (read from stdin/prompt, never
/// argv). Persisted to the OS keychain; never logged or written to the DB/repo. Replies with
/// [`FrontendEvent::TrunkStatus`].
TrunkSetToken {
    token: String,
},
#[rpc(reply = TrunkStatus, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = true)]
/// Report whether a Trunk org API token is configured (env override or keychain). Once a `trunk_queue`-mechanism
/// product exists, also carries a live `getQueue` smoke-check result in `queue_check`. Replies with
/// [`FrontendEvent::TrunkStatus`].
TrunkStatus,
#[rpc(reply = WorkItemUpdated, contract = ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny), background = false)]
/// Remove the external-tracker binding from a work item. Clears the
/// `external_ref_*` columns without touching other fields. Replies with
/// [`FrontendEvent::WorkItemUpdated`] carrying the updated row, or
/// [`FrontendEvent::WorkError`] if the work item is not found.
UnlinkWorkItemExternalRef {
    work_item_id: String,
},
#[rpc(reply = UnpopulateProjectResult, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Undo an auto-populate batch (design §"Undo / rollback"):
/// soft-deletes every task tagged with `run_id`'s `planner_runs.id`
/// that has no execution yet (i.e. was never released and
/// dispatched), and deletes the `planner_runs` row itself — clearing
/// the per-project idempotency gate so a corrected re-plan can run.
/// Tasks that already have an execution are preserved and included
/// in the response for explicit follow-up.
/// Replies with [`FrontendEvent::UnpopulateProjectResult`].
UnpopulateProject {
    project_id: String,
    /// The `planner_runs.id` (`run_…`) to undo.
    run_id: String,
},
#[rpc(reply = FeatureFlagSet, contract = ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny)
            .with_coordinator(CoordinatorAccess::InteractiveConditional), background = false)]
/// Remove the explicit override for one feature flag so it reads its
/// registry default again. The engine updates the in-memory map and
/// rewrites the on-disk file atomically; when the flag has no override
/// the request is a no-op without rewriting the file. Replies with
/// [`FrontendEvent::FeatureFlagSet`] carrying the effective value now
/// in force. `source` names the surface making the change (default:
/// the app).
UnsetFeatureFlag {
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<String>,
},
#[rpc(reply = Unsubscribed, contract = ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
Unsubscribe {
    topics: Vec<String>,
},
#[rpc(reply = AutomationUpdated, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Apply an `AutomationPatch` to an automation. `None` fields are left unchanged. Replies with [`FrontendEvent::AutomationUpdated`].
UpdateAutomation {
    id: String,
    patch: AutomationPatch,
},
#[rpc(reply = DispatchFocusResult, contract = ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny), background = false)]
/// Persist the dispatch focus set and immediately reschedule eligible work.
/// Non-empty sets enable focus mode; `Clear` takes no targets.
/// Targets accept project/product ids, short ids, or product slugs; any
/// unresolved target rejects the entire request without changes.
/// Replies with [`FrontendEvent::DispatchFocusResult`] or [`FrontendEvent::WorkError`].
UpdateDispatchFocus {
    action: DispatchFocusAction,
    #[serde(default)]
    targets: Vec<String>,
},
#[rpc(reply = IdeaUpdated, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Apply an `IdeaPatch` to an idea. `None` fields are left unchanged. Replies with [`FrontendEvent::IdeaUpdated`].
UpdateIdea { id: String, patch: IdeaPatch },
// Payload-dependent: the redirect names the propose verb that matches
// the field the worker was trying to set.
#[rpc(reply = WorkItemUpdated, contract = RequestContract::new(
            ReplayContract::Never,
            AdmissionLane::Ordered,
            update_work_item_worker_access(patch),
            ProgressionAccess::Deny,
            CoordinatorAccess::Allow,
        ), background = false, bind = patch)]
UpdateWorkItem {
    id: String,
    /// Boxed so `FrontendRequest` stays within clippy's
    /// `large_enum_variant` budget; serde output is identical.
    patch: Box<WorkItemPatch>,
},
#[rpc(reply = CoordinatorResetRequestStatus, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// Verify a pending inbox message for its expected purpose and current
/// coordinator generation. Reset ids expire when the reset ends; authorization
/// ids expire at turn end, after the coalesce bound, on delivery failure, confirmation timeout, or session replacement.
/// Replies with [`FrontendEvent::CoordinatorResetRequestStatus`].
VerifyCoordinatorResetRequest {
    request_id: String,
    /// False for reset requests, true for credential deliveries.
    #[serde(default)]
    authorization: bool,
},
#[rpc(reply = WorkerConversation, contract = bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
/// A page of a worker run's conversation, newest first page when `before_seq` is absent. For live
/// updates, subscribe to [`worker_conversation_topic`](crate::worker_conversation_topic) first. App only.
/// Replies with [`FrontendEvent::WorkerConversation`].
WorkerConversation {
    run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    before_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    limit: Option<u32>,
},
#[rpc(reply = WorkerPoolSummaryResult, contract = live_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// Read-only worker-pool claim snapshot. See [`FrontendEvent::WorkerPoolSummaryResult`].
WorkerPoolSummary,
#[rpc(reply = WorkspacePoolSummaryResult, contract = live_read(WorkerAccess::Runtime, ProgressionAccess::Deny), background = true)]
/// Read-only cube workspace-pool snapshot. See [`FrontendEvent::WorkspacePoolSummaryResult`].
WorkspacePoolSummary,
#[rpc(reply = GatekeeperNotesWritten, contract = ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny), background = false)]
WriteGatekeeperNotes {
    #[serde(flatten)]
    input: crate::WriteGatekeeperNotesInput,
},
        }
        { $($replies)* }
        }
    };
}
pub(super) use rpc_request_list_tail;
