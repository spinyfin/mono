//! Reply half of [`super`] `define_rpcs!` declarations.
//! Kept in its own file so `rpc` stays under the repo file-size limit.

macro_rules! rpc_reply_list {
    () => {
        $crate::rpc::request_list::rpc_request_list! {
        /// Response to [`FrontendRequest::GetActivityFeed`].
            #[worker(passthrough)]
            ActivityFeed { feed: Box<crate::ActivityFeed> },

        /// Reply to [`FrontendRequest::ListAnswerAgentRuns`]: every
        /// `answer_agent_runs` row for `comment_id`, oldest first.
        #[worker(passthrough)]
        AnswerAgentRunsList { comment_id: String, answer_agent_runs: Vec<AnswerAgentRun> },

        /// Response to [`FrontendRequest::ListAttachments`] (worker-tier) and
        /// [`FrontendRequest::ListAttachmentsForWorkItem`] (app-tier): every
        /// attachment filed against `work_item_id` across all its executions,
        /// newest first, including reclaimed tombstones (so a stale local
        /// gallery link has an explanation rather than a mystery).
        /// `evidence_base_url` carries the same meaning as on
        /// [`FrontendEvent::AttachmentStored`], but is only ever populated on the
        /// worker-tier reply — the app tier reads attachment bytes directly off
        /// disk and always sends `None` here, deliberately never minting a
        /// loopback URL for the app to follow.
        #[worker(passthrough)]
        AttachmentsList {
            work_item_id: String,
            attachments: Vec<WorkAttachment>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            evidence_base_url: Option<String>,
        },

        /// Reply for [`FrontendRequest::GetAttentionGroup`]. `members` are
        /// the group's rows in display order.
        #[worker(passthrough)]
        AttentionGroupResult {
            group: AttentionGroup,
            #[serde(default)]
            members: Vec<Attention>,
        },

        /// Reply for [`FrontendRequest::ListAttentionGroups`]. `members`
        /// carries the member rows for every group in `groups`, flattened
        /// across groups (the client buckets them by `Attention::group_id`)
        /// so the Notifications window can render inline answer controls
        /// without a follow-up round-trip per group.
        #[worker(passthrough)]
        AttentionGroupsList {
            product_id: String,
            groups: Vec<AttentionGroup>,
            #[serde(default)]
            members: Vec<Attention>,
        },

        #[worker(passthrough)]
        AttentionItemResult { item: WorkAttentionItem },

        #[worker(passthrough)]
        AttentionItemsForWorkItemList { work_item_id: String, items: Vec<WorkAttentionItem> },

        #[worker(passthrough)]
        AttentionItemsList { execution_id: String, items: Vec<WorkAttentionItem> },

        /// Reply to [`FrontendRequest::ListAttentionMerges`]. `merges` are the
        /// `attention_merges` rows recorded against `attention_id`, chronological.
        #[worker(passthrough)]
        AttentionMergesList { attention_id: String, merges: Vec<AttentionMerge> },

        /// Response to [`FrontendRequest::GetAttentionReport`].
        #[worker(passthrough)]
        AttentionReport { report: crate::AttentionReport },

        /// Response to [`FrontendRequest::CreateAutomation`].
        #[worker(passthrough)]
        AutomationCreated {
            automation: Automation,
            /// Current open-task count for the automation, so the app need not follow up with `get_automation_open_task_count`.
            /// Absent on old engines; the app then keeps what it already has.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            open_task_count: Option<i64>,
            /// Newest `automation_runs` row (uncollapsed, so `repeat_count` is
            /// `1`). Lets the app update a row's last-run summary in place
            /// instead of asking for the whole run history after every push.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            last_run: Option<AutomationRun>,
        },

        /// Response to [`FrontendRequest::ListAutomationDedupSuppressions`].
        #[worker(passthrough)]
        AutomationDedupSuppressionsList { automation_id: String, suppressions: Vec<AutomationDedupSuppression> },

        /// Response to [`FrontendRequest::DeleteAutomation`].
        #[worker(passthrough)]
        AutomationDeleted { automation_id: String },

        /// Response to [`FrontendRequest::GetAutomationOpenTaskCount`].
        #[worker(passthrough)]
        AutomationOpenTaskCount { automation_id: String, count: i64 },

        /// Response to [`FrontendRequest::GetAutomation`].
        #[worker(passthrough)]
        AutomationResult {
            automation: Automation,
            /// Current open-task count for the automation, so the app need not follow up with `get_automation_open_task_count`.
            /// Absent on old engines; the app then keeps what it already has.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            open_task_count: Option<i64>,
            /// Newest `automation_runs` row (uncollapsed, so `repeat_count` is
            /// `1`). Lets the app update a row's last-run summary in place
            /// instead of asking for the whole run history after every push.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            last_run: Option<AutomationRun>,
        },

        /// Response to [`FrontendRequest::RunAutomation`] when the fire was
        /// accepted and enqueued.
        #[worker(passthrough)]
        AutomationRunEnqueued { automation_id: String },

        /// Response to [`FrontendRequest::ListAutomationRuns`].
        #[worker(passthrough)]
        AutomationRunsList { automation_id: String, runs: Vec<AutomationRun> },

        /// Response to [`FrontendRequest::ListAutomations`].
        #[worker(passthrough)]
        AutomationsList {
            product_id: String,
            automations: Vec<Automation>,
            /// Open-task count keyed by automation id, batched in the same
            /// round-trip via a correlated subquery. Absent (empty map) on old
            /// engines that do not populate this field.
            #[serde(default)]
            open_task_counts: std::collections::HashMap<String, i64>,
            /// Newest `automation_runs` row keyed by automation id, for the
            /// automations that have fired. Batched here so the sidebar can show
            /// each row's last-run summary without the app fetching the whole run
            /// history of every automation, hidden or not. Absent (empty map) on
            /// old engines.
            #[serde(default)]
            last_runs: std::collections::HashMap<String, AutomationRun>,
        },

        /// Response to [`FrontendRequest::SetAutomationPaused`] and
        /// [`FrontendRequest::GetAutomationState`]. Carries the current
        /// automation-pause state and, when paused, the epoch-seconds
        /// timestamp at which it was set. Independent of
        /// [`FrontendEvent::DispatchStateResult`] — see
        /// [`FrontendRequest::SetAutomationPaused`] for the scope.
        #[worker(passthrough)]
        AutomationStateResult {
            paused: bool,
            /// Epoch seconds when automation was paused. `None` when `paused = false`.
            #[serde(skip_serializing_if = "Option::is_none")]
            paused_since_epoch_s: Option<u64>,
            /// Why automation is paused. `None` when `paused = false` —
            /// resuming always clears the stored reason. Always `Some` while
            /// paused; see [`FrontendRequest::SetAutomationPaused`] for why the
            /// engine cannot enter a paused state without one.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            reason: Option<String>,
        },

        /// Response to [`FrontendRequest::ListAutomationTasks`].
        #[worker(passthrough)]
        AutomationTasksList { automation_id: String, tasks: Vec<Task> },

        /// Response to [`FrontendRequest::UpdateAutomation`],
        /// [`FrontendRequest::EnableAutomation`], or
        /// [`FrontendRequest::DisableAutomation`].
        #[worker(passthrough)]
        AutomationUpdated {
            automation: Automation,
            /// Current open-task count for the automation, so the app need not follow up with `get_automation_open_task_count`.
            /// Absent on old engines; the app then keeps what it already has.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            open_task_count: Option<i64>,
            /// Newest `automation_runs` row (uncollapsed, so `repeat_count` is
            /// `1`). Lets the app update a row's last-run summary in place
            /// instead of asking for the whole run history after every push.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            last_run: Option<AutomationRun>,
        },

        #[worker(passthrough)]
        CandidatesList { product_id: String, candidates: Vec<crate::CandidateDetails> },

        #[worker(passthrough)]
        CandidateUpdated { candidate: crate::CandidateDetails },

        /// Durable capture-job view. Host identity and credentials are omitted.
        #[worker(transform = capture_job)]
        CaptureJob { job: crate::CaptureJobView },

        /// One bounded result-download chunk.
        #[worker(passthrough)]
        CaptureResultChunk { chunk: crate::CaptureResultChunk },

        #[worker(passthrough)]
        ChoresList { product_id: String, chores: Vec<Task> },

        /// Response to [`FrontendRequest::GetCiBudget`].
        #[worker(passthrough)]
        CiBudget { budget: CiBudgetSnapshot },

        #[worker(passthrough)]
        CiJobLog { log: crate::CiJobLogExcerpt },

        /// Response to [`FrontendRequest::GetCiRemediation`]: a single
        /// `ci_remediations` row by id.
        #[worker(passthrough)]
        CiRemediation { attempt: crate::CiRemediation },

        /// Response to [`FrontendRequest::ListCiRemediations`]: the
        /// filtered set of `ci_remediations` rows, ordered freshest-first.
        #[worker(passthrough)]
        CiRemediationsList { attempts: Vec<crate::CiRemediation> },

        #[worker(passthrough)]
        CodexSolPercentage { percentage: u8 },

        /// Reply to `comments_create` / `comments_dismiss` /
        /// `comments_set_status` / `comments_update_anchor` / `comments_post_answer`.
        #[worker(passthrough)]
        CommentResult { comment: WorkComment },

        /// Reply to `comments_banner_state`.
        #[worker(passthrough)]
        CommentsBannerState {
            artifact_kind: String,
            artifact_id: String,
            #[serde(flatten)]
            state: crate::CommentsBannerState,
        },

        /// Reply to [`FrontendRequest::CommentsGet`]: one comment with its
        /// thread entries and full answer-agent-run history (the shape
        /// `boss comment show` / `bossctl comments show` print).
        #[worker(passthrough)]
        CommentsGetResult {
            comment: WorkComment,
            thread_entries: Vec<CommentThreadEntry>,
            answer_agent_runs: Vec<AnswerAgentRun>,
        },

        /// Reply to `comments_list`. Each comment carries its thread entries and
        /// whether an answer-agent run is currently in flight for it — design
        /// `comment-triggered-document-revisions.md` §"UI / thread behavior".
        #[worker(passthrough)]
        CommentsList { artifact_kind: String, artifact_id: String, comments: Vec<CommentWithThread> },

        /// Reply to `comments_resolve`: each active comment paired with its
        /// resolution against the supplied plain text.
        #[worker(passthrough)]
        CommentsResolved {
            artifact_kind: String,
            artifact_id: String,
            comments: Vec<ResolvedComment>,
        },

        /// Reply to `CommentsReviseDoc`.
        #[worker(passthrough)]
        CommentsReviseDocResult { outcome: ReviseDocOutcome },

        /// Response to [`FrontendRequest::GetConditions`]: live engine-known
        /// operational conditions and whether `current_conditions_feed` is enabled.
        #[worker(passthrough)]
        ConditionsResult { enabled: bool, conditions: Vec<crate::health_wire::EngineCondition> },

        /// Response to [`FrontendRequest::GetConflictHotspots`].
        #[worker(passthrough)]
        ConflictHotspots { report: ConflictHotspotReport },

        /// Response to [`FrontendRequest::GetConflictResolution`]: a single
        /// row by id.
        #[worker(passthrough)]
        ConflictResolution { attempt: crate::ConflictResolution },

        /// Response to [`FrontendRequest::ListConflictResolutions`]: the
        /// filtered set of rows, ordered freshest-first.
        #[worker(passthrough)]
        ConflictResolutionsList { attempts: Vec<crate::ConflictResolution> },

        /// Reply for [`FrontendRequest::GetConflictRules`]: the per-path conflict
        /// rules the engine is configured with (empty when none are configured),
        /// and whether the resolver should repair a divergent jj change before it
        /// resolves (the `conflict_divergence_repair` kill switch; an engine that
        /// predates the field leaves it at its default, on).
        #[worker(passthrough)]
        ConflictRulesResult {
            rules: ConflictRulesView,
            #[serde(default = "crate::types::default_true")]
            repair_divergence: bool,
        },

        /// Reply for [`FrontendRequest::GetCoordinatorConversation`]: a redacted,
        /// fenced page of recent interactive coordinator conversation entries.
        #[worker(passthrough)]
        CoordinatorConversationResult { page: crate::CoordinatorConversationPage },

        /// Reply for [`FrontendRequest::ListCoordinatorGuidance`]: one entry
        /// per product asked about, each carrying the explicit state of its
        /// `BOSS_COORDINATOR.md` and the commit sha it was resolved at.
        #[worker(passthrough)]
        CoordinatorGuidanceList { guidance: Vec<CoordinatorGuidanceView> },

        /// Reply for [`FrontendRequest::VerifyCoordinatorResetRequest`].
        #[worker(passthrough)]
        CoordinatorResetRequestStatus { pending: bool },

        /// Reply for [`FrontendRequest::CoordinatorThreads`].
        #[worker(passthrough)]
        CoordinatorThreadsResult { outcome: CoordinatorThreadsOutcome },

        /// Response to [`FrontendRequest::GetCostWindowReport`].
        #[worker(passthrough)]
        CostWindowReport { report: crate::WindowCostReport },

        #[worker(passthrough)]
        CriticalPriorityRequested { id: String },

        #[worker(passthrough)]
        CriticalPriorityRequests { requests: Vec<serde_json::Value> },

        #[worker(passthrough)]
        CriticalPriorityResolved { id: String },

        /// Response to [`FrontendRequest::CreateDecision`].
        #[worker(passthrough)]
        DecisionCreated { decision: Decision },

        /// Response to [`FrontendRequest::GetDecision`].
        #[worker(passthrough)]
        DecisionResult { decision: Decision },

        /// Response to [`FrontendRequest::ListDecisions`].
        #[worker(passthrough)]
        DecisionsList { product_id: String, decisions: Vec<Decision> },

        /// Response to [`FrontendRequest::RevokeDecision`] or
        /// [`FrontendRequest::SupersedeDecision`].
        #[worker(passthrough)]
        DecisionUpdated { decision: Decision },

        #[worker(passthrough)]
        DeferredScopeAttentionsList { product_id: String, items: Vec<DeferredScopeAttention> },

        /// Engine confirms a dependency edge has been added. Returns the
        /// row that was inserted (or the existing row if the call was an
        /// idempotent re-add).
        #[worker(passthrough)]
        DependencyAdded { edge: WorkItemDependency },

        /// Resolved edge listing — same shape as
        /// [`FrontendEvent::DependencyList`] but each side carries the peer's
        /// status and name already joined in.
        #[worker(passthrough)]
        DependencyDetail { detail: WorkItemDependencyDetail },

        /// Edge listing for a single work item, with prerequisites and
        /// dependents in two parallel lists.
        #[worker(passthrough)]
        DependencyList { view: WorkItemDependencyView },

        /// Engine confirms a dependency edge has been removed (or that no
        /// matching edge existed to begin with — also a success).
        #[worker(passthrough)]
        DependencyRemoved {
            dependent_id: String,
            prerequisite_id: String,
            relation: String,
            removed: bool,
        },

        /// Response to [`FrontendRequest::SetDispatchConcurrency`] and
        /// [`FrontendRequest::GetDispatchConcurrency`]. `limit` is the current
        /// effective interactive-pool concurrency cap; `max` is the hard
        /// ceiling (`MAX_WORKER_POOL_SIZE`) any requested value clamps to.
        /// `clamped_from` is `Some(requested)` when the most recent `Set` call
        /// asked for more than `max` and got rounded down; always `None` on a
        /// `Get` or an unclamped `Set`.
        #[worker(passthrough)]
        DispatchConcurrencyResult {
            limit: usize,
            max: usize,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            clamped_from: Option<usize>,
        },

        /// Response to [`FrontendRequest::GetDispatchFocus`] and
        /// [`FrontendRequest::UpdateDispatchFocus`]: the focus set as it stands
        /// after the request, and how many ready executions it is holding.
        #[worker(passthrough)]
        DispatchFocusResult { focus: DispatchFocusState },

        /// Response to [`FrontendRequest::SetDispatchPaused`] and
        /// [`FrontendRequest::GetDispatchState`]. Carries the current pause state
        /// and, when paused, the epoch-seconds timestamp at which it was set.
        #[worker(passthrough)]
        DispatchStateResult {
            paused: bool,
            /// Epoch seconds when dispatch was paused. `None` when `paused = false`.
            #[serde(skip_serializing_if = "Option::is_none")]
            paused_since_epoch_s: Option<u64>,
            /// Whether the pause exempts `pr_review` executions (operator pause); `false` for a breaker pause.
            #[serde(default)]
            reviews_exempt: bool,
            /// Why dispatch is paused. `None` when `paused = false` — resuming
            /// always clears the stored reason. Always `Some` while paused;
            /// see [`FrontendRequest::SetDispatchPaused`] for why the engine
            /// cannot enter a paused state without one.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            reason: Option<String>,
            /// What the pause holds. `None` when `paused = false`. Always
            /// consistent with `reviews_exempt` (`NewWork` iff exempt); carried
            /// separately so a client names the scope instead of inferring it
            /// from a boolean.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            scope: Option<DispatchPauseScope>,
            /// Who paused: `"operator"` or `"breaker"`. `None` when
            /// `paused = false`. Separate from `scope` so an operator all-spawns
            /// hold is not mistaken for the circuit breaker's pause.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            origin: Option<String>,
        },

        #[worker(passthrough)]
        DoneHistoryPage { page: crate::DoneHistoryPage },

        /// Response to [`FrontendRequest::GetDriverQuotaUsage`]. Carries one
        /// entry per implemented driver — each either a provider-reported
        /// figure or a typed failure, never a blank that reads as headroom.
        #[worker(passthrough)]
        DriverQuotaUsageResult { snapshot: DriverQuotaSnapshot },

        /// Response to [`FrontendRequest::SetDriverTrafficSplit`],
        /// [`FrontendRequest::GetDriverTrafficSplit`],
        /// [`FrontendRequest::SetDriverTrafficLevel`], and
        /// [`FrontendRequest::PreviewDriverTrafficLevel`], and published on
        /// `TOPIC_DRIVER_TRAFFIC_SPLIT` to subscribed sessions whenever the
        /// configured split or quota availability changes (a set that changes
        /// nothing publishes nothing). `split` is the stored configured split; its six shares sum to
        /// exactly 100 and a 0% share is off. Flattened [`DriverEffectiveRouting`]
        /// and [`DriverTrafficLevelsStatus`] fields are additive: older payloads omit them.
        /// A preview reply sets `preview` and must not be treated as confirmed.
        #[worker(passthrough)]
        DriverTrafficSplitResult {
            split: DriverTrafficSplit,
            #[serde(flatten, default)]
            routing: DriverEffectiveRouting,
            #[serde(flatten, default)]
            levels: DriverTrafficLevelsStatus,
        },

        /// Response to [`FrontendRequest::ListEditorialActions`]: the audit
        /// rows for the product, ordered freshest-first.
        #[worker(passthrough)]
        EditorialActionsList { product_id: String, actions: Vec<EditorialAction> },

        /// Response to [`FrontendRequest::EvaluateEditorialRules`]: the
        /// outcome of running the product's rules against the supplied body.
        /// `decision` is `"allow"`, `"rewrite"`, or `"deny"`. `findings`
        /// lists human-readable descriptions of every triggered rule.
        /// `rewritten_body` is present (and differs from the input) when
        /// `decision == "rewrite"`.
        #[worker(passthrough)]
        EditorialRulesEvaluated {
            product_id: String,
            decision: String,
            findings: Vec<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            rewritten_body: Option<String>,
        },

        /// Response to [`FrontendRequest::AuditProductEffort`]. Carries
        /// the per-marker under-classification analysis for one
        /// product. Read-only snapshot; the engine recomputes from
        /// scratch each call.
        #[worker(passthrough)]
        EffortAuditReport { report: crate::EffortAuditReport },

        /// Response to [`FrontendRequest::RecordEffortEscalation`].
        /// Carries the inserted row with engine-assigned `id` and
        /// `created_at`.
        #[worker(passthrough)]
        EffortEscalationRecorded { event: crate::EffortEscalation },

        /// Response to [`FrontendRequest::ListEngineAttempts`]: the
        /// projected and merged row set, ordered freshest-first across the
        /// three attempt subsystems.
        ///
        /// `background_work` is empty unless the request set
        /// `include_background_work` — additive and backward-compatible,
        /// so existing callers keep reading identically. When populated it
        /// is ordered independently of `attempts`: known starts oldest
        /// first, then items without a start ordered by `source_id`. There
        /// is no separate `visible_count` field: `background_work.len()` is
        /// the badge count by construction, so the app reads the array
        /// length verbatim rather than a second field that could desync.
        /// See
        /// `background-task-visibility-toolbar-affordance-for-engine-background-work.md`.
        #[worker(passthrough)]
        EngineAttemptsList {
            attempts: Vec<EngineAttemptListEntry>,
            #[serde(default)]
            background_work: Vec<BackgroundWorkItem>,
        },

        /// Reply for [`FrontendRequest::GetExecutionLaunchPrompt`]. `prompt` is
        /// present only when `state` is `recorded`.
        #[worker(passthrough)]
        ExecutionLaunchPrompt {
            execution_id: String,
            state: LaunchPromptState,
            launch: Option<LaunchPromptSummary>,
            prompt: Option<String>,
        },

        #[worker(passthrough)]
        ExecutionQueryResult { result: crate::ExecutionQueryResult },

        #[worker(transform = execution_result)]
        ExecutionResult { execution: WorkExecution },

        #[worker(transform = executions_list)]
        ExecutionsList { work_item_id: Option<String>, executions: Vec<WorkExecution> },

        /// Rendered transcript for an execution. Segments are ordered by
        /// `seq` (conversation order). `is_live` is true when the execution
        /// is still running; `complete` is the inverse. The app renders
        /// segments lazily — one segment at a time — to avoid building a
        /// full MarkdownUI AST for the entire document.
        #[worker(passthrough)]
        ExecutionTranscriptResult {
            execution_id: String,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            run_id: Option<String>,
            segments: Vec<TranscriptSegment>,
            /// True when the execution status is still running / waiting_human.
            is_live: bool,
            /// True when the execution has a terminal status (complement of `is_live`).
            complete: bool,
        },

        /// The transcript file for an execution is unavailable — the
        /// worker may never have started a Claude Code session, the JSONL
        /// was rotated or GC'd, or no `transcript_path` row was ever
        /// recorded. `reason` is a human-readable explanation.
        #[worker(passthrough)]
        ExecutionTranscriptUnavailable {
            execution_id: String,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            run_id: Option<String>,
            reason: String,
        },

        /// Response to [`FrontendRequest::GetExperimentOutcomes`].
        #[worker(passthrough)]
        ExperimentOutcomesReport { report: crate::ExperimentOutcomesReport },

        /// Response to [`FrontendRequest::SyncProductExternalTracker`].
        /// Emitted when the engine begins the on-demand reconcile pass
        /// for the named product. The pass runs synchronously; this event
        /// is the "pass started" confirmation rather than a streaming
        /// progress push.
        #[worker(passthrough)]
        ExternalTrackerSyncStarted { product_id: String },

        /// Response to [`FrontendRequest::ListFeatureFlags`]: a snapshot
        /// of every registered engine feature flag plus its current
        /// effective value, and the live experiment-state listing computed
        /// from the engine's registry. Order is registry order so the debug
        /// pane renders flags in a stable, predictable sequence.
        #[worker(passthrough)]
        FeatureFlagsList {
            flags: Vec<FeatureFlagSnapshot>,
            #[serde(default)]
            experiments: Vec<ExperimentListEntry>,
        },

        /// Response to [`FrontendRequest::GetFindingDispositionReport`].
        #[worker(passthrough)]
        FindingDispositionReport { report: crate::FindingDispositionReport },

        #[worker(passthrough)]
        GatekeeperDigest { digest: crate::GatekeeperDigest },

        #[worker(passthrough)]
        GatekeeperEvent { detail: crate::GatekeeperEventDetail },

        #[worker(passthrough)]
        GatekeeperNotesWritten,

        /// Response to [`FrontendRequest::GetGatekeeperPrFile`].
        #[worker(passthrough)]
        GatekeeperPrFilePage { page: crate::GatekeeperPrFilePage },

        /// Pushed whenever the GitHub OAuth auth state changes — in
        /// response to [`FrontendRequest::GitHubAuthStatus`] and
        /// proactively as the device-flow poll loop advances. The UI
        /// renders whatever state the engine pushes without polling.
        #[worker(passthrough)]
        GitHubAuthState { state: GitHubAuthStateDto },

        /// Response to [`FrontendRequest::GetHost`] or
        /// [`FrontendRequest::AddHost`]: one host with all capabilities.
        #[worker(passthrough)]
        HostResult { host: HostSnapshot },

        /// Response to [`FrontendRequest::ListHosts`]: every registered
        /// host (including `local`) with its capabilities.
        #[worker(passthrough)]
        HostsList { hosts: Vec<HostSnapshot> },

        /// Response to [`FrontendRequest::CreateIdea`].
        #[worker(passthrough)]
        IdeaCreated { idea: Idea },

        /// Response to [`FrontendRequest::DeleteIdea`].
        #[worker(passthrough)]
        IdeaDeleted { idea_id: String },

        /// Response to [`FrontendRequest::GraduateIdea`]. Exactly one of
        /// `chore` / `project` is `Some`, matching the request's `target`.
        /// Boxed: an inline `Task` / `Project` here would make this variant far
        /// larger than its siblings (clippy::large_enum_variant) — serializes
        /// identically. See [`FrontendEvent::AttentionItemConverted`] for the
        /// same pattern.
        #[worker(passthrough)]
        IdeaGraduated {
            idea: Idea,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            chore: Option<Box<Task>>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            project: Option<Box<Project>>,
        },

        /// Response to [`FrontendRequest::GetIdea`].
        #[worker(passthrough)]
        IdeaResult { idea: Idea },

        /// Response to [`FrontendRequest::ListIdeas`].
        #[worker(passthrough)]
        IdeasList { product_id: String, ideas: Vec<Idea> },

        /// Response to [`FrontendRequest::UpdateIdea`].
        #[worker(passthrough)]
        IdeaUpdated { idea: Idea },

        /// One-shot diagnostic snapshot of the live-status pipeline, in
        /// response to [`FrontendRequest::DebugLiveStatusPipeline`]. The
        /// full shape is documented on [`crate::LiveStatusDebugReport`].
        #[worker(passthrough)]
        LiveStatusDebugReportEvent { report: crate::LiveStatusDebugReport },

        /// Snapshot of which slots currently have the live-status
        /// summarizer disabled. The UI uses this to render the toggle
        /// state on the Agents-tab worker row.
        #[worker(passthrough)]
        LiveStatusDisabledSlotsList { slot_ids: Vec<u8> },

        /// Response to [`FrontendRequest::SetLiveStatusEnabled`]. Carries
        /// the resulting enabled flag for the slot so the caller can
        /// distinguish "applied" from "already in that state" if it
        /// wants.
        #[worker(passthrough)]
        LiveStatusEnabledSet { slot_id: u8, enabled: bool },

        /// Response to [`FrontendRequest::GetMergeClickHistory`].
        #[worker(passthrough)]
        MergeClickHistory { report: crate::MergeClickHistoryReport },

        /// Response to [`FrontendRequest::GetNonBlockingReviewFindings`]:
        /// structured selectable findings, per-finding routing state, destination
        /// summaries, and whether the runtime kill switch allows routing mutations.
        #[worker(passthrough)]
        NonBlockingReviewFindingsResult {
            work_item_id: String,
            chain_root_id: String,
            verdict_id: String,
            head_sha: String,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pr_url: Option<String>,
            routing_enabled: bool,
            total_count: u32,
            routed_count: u32,
            remaining_count: u32,
            findings: Vec<SelectableReviewFinding>,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            destinations: Vec<NonBlockingFindingDestination>,
        },

        /// Response to [`FrontendRequest::FixNonBlockingReviewFindings`] or
        /// [`FrontendRequest::FollowUpNonBlockingReviewFindings`]: newly routed and
        /// already-routed finding IDs, created/existing destination items, and the
        /// refreshed verdict-level routing summary.
        #[worker(passthrough)]
        NonBlockingReviewFindingsRouted {
            work_item_id: String,
            chain_root_id: String,
            verdict_id: String,
            head_sha: String,
            action: NonBlockingFindingRouteAction,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            routed_finding_ids: Vec<String>,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            already_routed_finding_ids: Vec<String>,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            destinations: Vec<NonBlockingFindingDestination>,
            summary: NonBlockingReviewRoutingSummary,
        },

        /// Typed refusal for non-blocking review finding reads/mutations (disabled
        /// runtime switch, stale head, foreign verdict, invalid selection,
        /// conflicting reroute, closed/merged PR).
        #[worker(passthrough)]
        NonBlockingReviewFindingsRoutingRejected {
            work_item_id: String,
            verdict_id: String,
            reason: NonBlockingReviewRoutingRejectionReason,
            message: String,
        },

        /// Response to [`FrontendRequest::GetOffsiteBackup`] and
        /// [`FrontendRequest::SetOffsiteBackup`]: the persisted off-machine
        /// backup configuration.
        #[worker(passthrough)]
        OffsiteBackupSettings {
            #[serde(flatten)]
            settings: crate::OffsiteBackupSettings,
        },

        #[worker(passthrough)]
        OperatorQuestionsList { questions: Vec<crate::OperatorQuestionRecord> },

        /// Response to [`FrontendRequest::ListPlannerRuns`]: every
        /// `planner_runs` audit row for the project, newest first, plus the latest
        /// stored project plan and its editorial review state when present.
        #[worker(passthrough)]
        PlannerRunsList {
            project_id: String,
            runs: Vec<crate::PlannerRun>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            project_plan: Option<crate::ProjectPlanRecord>,
        },

        /// Reply for [`FrontendRequest::GetPrBody`]: the caller's own PR's body
        /// as Boss snapshotted it at the start of this execution's run.
        #[worker(passthrough)]
        PrBodyResult { body: PrBodyView },

        /// Reply for [`FrontendRequest::GetPrDiff`]: read-only cached PR diff
        /// snapshot fetched on demand from GitHub.
        #[worker(passthrough)]
        PrDiffResult { diff: crate::PrDiffView },

        /// Operator recovery completed; this response is never broadcast to workers.
        #[worker(passthrough)]
        PredecessorCleared { message: String },

        /// Requested old/new file contents at an immutable PR snapshot.
        #[worker(passthrough)]
        PrFileContentsResult { contents: crate::PrFileContents },

        /// Response to [`FrontendRequest::GetProductDesignDoc`]: one
        /// document's body, or the reason it could not be read. The
        /// `(repo, path, ref)` triple is echoed so the reader pane can
        /// confirm the reply matches the document it is currently showing
        /// and drop a late reply for a previous selection.
        #[worker(passthrough)]
        ProductDesignDocContent {
            repo_remote_url: String,
            path: String,
            git_ref: String,
            content: DesignDocContent,
        },

        /// Response to [`FrontendRequest::ListProductDesignDocs`]: the
        /// markdown listing at HEAD of the product's repo, or the
        /// classified reason there isn't one. `product_id` is echoed so a
        /// client that switched products mid-flight can discard a reply
        /// for the product it is no longer showing.
        #[worker(passthrough)]
        ProductDesignDocsList { product_id: String, state: DesignDocTreeState },

        #[worker(passthrough)]
        ProductsList { products: Vec<Product> },

        /// Response to [`FrontendRequest::ResolveProjectDesignDoc`]: the
        /// resolved pointer state for a single project. Carried inline
        /// (not flattened) so the kanban can deserialise straight into a
        /// `ResolveProjectDesignDocOutput` without going through the
        /// envelope.
        #[worker(passthrough)]
        ProjectDesignDocResolved { output: ResolveProjectDesignDocOutput },

        /// Response to [`FrontendRequest::StartProjectPostmortem`].
        #[worker(passthrough)]
        ProjectPostmortemResult { task: Task, created: bool },

        #[worker(passthrough)]
        ProjectsList { product_id: String, projects: Vec<Project> },

        #[worker(passthrough)]
        ProjectTasksReordered { project_id: String, task_ids: Vec<String> },

        /// Response to [`FrontendRequest::ListProposals`]: every proposal filed
        /// against `work_item_id` across all its executions, newest first, with
        /// dispositions attached. `work_item_id` echoes the scope the engine
        /// derived from the caller's attributed execution.
        #[worker(passthrough)]
        ProposalsList { work_item_id: String, proposals: Vec<WorkerProposal> },

        /// Reply for [`FrontendRequest::TriggerPrReview`]. Carries the
        /// freshly-enqueued (or reused, if one was already queued) `pr_review`
        /// execution, the work item it targets, and the PR URL under review.
        ///
        /// `execution` is always populated (one arbitrary leaf from the admitted
        /// batch, for backward compatibility with the single-reviewer wire shape).
        /// When batch admission ran, `batch_id` and `batch_generation` carry the
        /// admitted batch's identity, `batch_execution_ids` carries every member
        /// execution (not just the one leaf `execution` holds), and
        /// `already_active` is `true` when an active batch already covered this
        /// head and nothing new was started. All four remain absent/empty only for
        /// historical payloads created before batch admission was unconditional.
        #[worker(transform = pr_review_triggered)]
        PrReviewTriggered {
            execution: WorkExecution,
            work_item_id: String,
            pr_url: String,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            batch_id: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            batch_generation: Option<i64>,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            batch_execution_ids: Vec<String>,
            #[serde(default)]
            already_active: bool,
        },

        /// Response to [`FrontendRequest::GetQuotaCalibration`]. Every weight in
        /// it is an engine estimate, never a provider figure.
        #[worker(passthrough)]
        QuotaCalibrationResult { report: crate::QuotaCalibrationReport },

        /// Response to [`FrontendRequest::ResearchWorkspace`].
        #[worker(passthrough)]
        ResearchWorkspaceResult { outcome: crate::ResearchWorkspaceOutcome },

        /// Response to [`FrontendRequest::SetReviewDrivers`] and
        /// [`FrontendRequest::GetReviewDrivers`], and published on
        /// `TOPIC_REVIEW_DRIVERS` to subscribed sessions after a successful set.
        /// `current` is the stored pair; `eligible` is the sorted list of
        /// review-capable drivers that may occupy a slot.
        #[worker(passthrough)]
        ReviewDriversResult { current: ReviewDrivers, eligible: Vec<String> },

        /// Response to [`FrontendRequest::GetReviewGuideContent`]. `content` is
        /// `None` when `version_id` does not resolve to a stored version.
        /// `version_id` is echoed from the request (even on a `None` result) so
        /// the client can drop a reply for a version it has since navigated
        /// away from — its own response-identity guard — rather than
        /// misapplying a stale "not found" to whatever it is showing now.
        #[worker(passthrough)]
        ReviewGuideContent { version_id: String, content: Option<ReviewGuideVersion> },

        /// Response to [`FrontendRequest::GetReviewGuideSummary`]. `None` when
        /// no comparison has been captured for this root task yet — distinct
        /// from an unknown/deleted root task, which replies `WorkError`.
        #[worker(passthrough)]
        ReviewGuideSummary { summary: Option<crate::ReviewGuideSummary> },

        /// Response to [`FrontendRequest::GetReviewYieldReport`].
        #[worker(passthrough)]
        ReviewYieldReport { report: crate::ReviewYieldReport },

        #[worker(passthrough)]
        RevisionsList { product_id: String, revisions: Vec<Task> },

        /// Response to [`FrontendRequest::GetRunHistory`].
        #[worker(passthrough)]
        RunHistory { report: crate::RunsListReport },

        #[worker(transform = run_result)]
        RunResult { run: WorkRun },

        #[worker(transform = runs_list)]
        RunsList { execution_id: String, runs: Vec<WorkRun> },

        /// Trailing transcript chunk for a run. `lines` are the raw JSONL
        /// lines the engine read off the recorded transcript path
        /// (newest-last), verbatim in the producing driver's own dialect —
        /// callers that render text/markdown must normalize them through
        /// `driver` first (see `boss_engine::driver_transcript`) rather than
        /// assuming the Claude/Codex schema every raw line matches. `truncated`
        /// is set when the file had more lines than were returned. `driver` is
        /// the slug that governed the run (e.g. `"claude"`, `"codex"`,
        /// `"grok"`), or `None` when it could not be resolved.
        #[worker(passthrough)]
        RunTranscriptTail {
            run_id: String,
            transcript_path: String,
            lines: Vec<String>,
            truncated: bool,
            driver: Option<String>,
        },

        /// Acknowledgement of [`FrontendRequest::ReportSelectedProduct`].
        /// `accepted` is `false` when the reporting session is not the
        /// registered app session, in which case the engine kept whatever
        /// selection it already had. The app ignores this event; it exists
        /// so the report is not silently swallowed and so tests can assert
        /// the rejection.
        #[worker(passthrough)]
        SelectedProductReported { accepted: bool },

        /// Response to [`FrontendRequest::GetSelectedProduct`]: what the
        /// engine knows about the Boss UI's product chooser, including the
        /// specific reason when it knows nothing. Flattened, so the JSON is
        /// `{"type":"selected_product_result","status":"selected",…}` —
        /// `status` is the field a caller branches on, never an inferred
        /// default.
        #[worker(passthrough)]
        SelectedProductResult {
            #[serde(flatten)]
            state: SelectedProductState,
        },

        /// Response to [`FrontendRequest::GetSettings`]: a snapshot of every
        /// registered per-installation setting and its current value.
        #[worker(passthrough)]
        SettingsList {
            settings: Vec<SettingSnapshot>,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            string_settings: Vec<StringSettingSnapshot>,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            int_settings: Vec<IntSettingSnapshot>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            coordinators: Option<CoordinatorsConfigSnapshot>,
        },

        #[worker(passthrough)]
        SolComparisonReport { report: crate::SolComparisonReport },

        /// Response to [`FrontendRequest::GetStuckReport`].
        #[worker(passthrough)]
        StuckReport { report: crate::StuckReport },

        /// Reply for [`FrontendRequest::ListTaskFieldAudit`].
        #[worker(passthrough)]
        TaskFieldAuditList { work_item_id: String, rows: Vec<crate::TaskFieldAuditRow> },

        /// Reply for [`FrontendRequest::GetTaskRuntime`]. Carries the
        /// engine's view of the currently dispatched (or most-recent)
        /// execution and run for one work item. Fields are `None` when no
        /// execution exists yet.
        #[worker(passthrough)]
        TaskRuntimeResult { runtime: TaskRuntime },

        #[worker(passthrough)]
        TasksList { product_id: String, project_id: Option<String>, tasks: Vec<Task> },

        /// Response to [`FrontendRequest::GetTokenUsageRows`].
        #[worker(passthrough)]
        TokenUsageRows { report: crate::TokenUsageRowsReport },

        /// Response to [`FrontendRequest::GetTokenUsageSeries`].
        #[worker(passthrough)]
        TokenUsageSeries { report: crate::TokenUsageSeriesReport },

        /// Response to [`FrontendRequest::GetTokenUsageStageBreakdown`].
        #[worker(passthrough)]
        TokenUsageStageBreakdown { report: crate::TokenUsageStageBreakdownReport },

        /// Response to [`FrontendRequest::GetTopCostConsumers`].
        #[worker(passthrough)]
        TopCostConsumers { report: crate::TopCostReport },

        /// Reply to [`FrontendRequest::TrunkSetToken`] / [`FrontendRequest::TrunkStatus`].
        /// `source` is `"env"` / `"keychain"` when `configured` is `true`, `None`
        /// otherwise. `queue_check` is the live `getQueue` smoke-check outcome —
        /// `None` when no token is configured, or when there is no
        /// `trunk_queue`-mechanism product yet to probe against (`note` explains
        /// which).
        #[worker(passthrough)]
        TrunkStatus {
            configured: bool,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            source: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            queue_check: Option<TrunkQueueCheckDto>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            note: Option<String>,
        },

        /// Reply for [`FrontendRequest::GetWorkerContext`]: the sanitized
        /// one-call bundle for the caller's own work item, resolved from its
        /// attributed execution. Boxed: an inline `WorkerContextBundle` here
        /// would make this variant far larger than its siblings
        /// (clippy::large_enum_variant) — serializes identically.
        #[worker(passthrough)]
        WorkerContextResult { bundle: Box<WorkerContextBundle> },

        /// Reply for [`FrontendRequest::WorkerConversation`].
        #[worker(passthrough)]
        WorkerConversation { run_id: String, view: Box<WorkerConversationView> },

        /// Response to [`FrontendRequest::GetWorkItemCostReport`].
        #[worker(passthrough)]
        WorkItemCostReport { report: crate::TaskCostReport },

        #[worker(passthrough)]
        WorkItemCreated { item: WorkItem },

        /// Response to [`FrontendRequest::GetWorkItemHistory`].
        #[worker(passthrough)]
        WorkItemHistory { history: Box<crate::WorkItemHistory> },

        #[worker(passthrough)]
        WorkItemResult { item: WorkItem },

        /// Reply for [`FrontendRequest::FindWorkItemsByPr`]. `matches` carries
        /// one entry per work item whose `pr_url` resolves to `pr_number`
        /// (across all kinds and products); each entry bundles the revisions
        /// in that PR's chain. An empty `matches` means no work item is bound
        /// to the PR; more than one entry means the PR number is ambiguous
        /// across repos.
        #[worker(passthrough)]
        WorkItemsByPrResult { pr_number: i64, matches: Vec<PrWorkItemMatch> },

        #[worker(passthrough)]
        WorkItemUpdated { item: WorkItem },

        #[worker(passthrough)]
        WorkRepositoryUrls { product_id: String, urls: Vec<String> },

        /// Reply for [`FrontendRequest::GetWorkRuntimePatch`]: the named cards
        /// (and their revision-chain relatives) re-read without a board
        /// assembly. `absent` lists requested ids that are not live cards of
        /// `product_id`; a consumer treats any as a structural change.
        #[worker(passthrough)]
        WorkRuntimePatch {
            product_id: String,
            items: Vec<WorkRuntimePatchItem>,
            #[serde(default)]
            absent: Vec<String>,
        },

        #[worker(transform = work_tree)]
        WorkTree {
            product: Product,
            projects: Vec<Project>,
            tasks: Vec<Task>,
            chores: Vec<Task>,
            #[serde(default)]
            task_runtimes: Vec<TaskRuntime>,
            #[serde(default)]
            dependencies: Vec<WorkItemDependency>,
            #[serde(default)]
            ideas: Vec<Idea>,
            #[serde(default)]
            attention_items: Vec<WorkAttentionItem>,
            #[serde(default)]
            attention_groups: Vec<AttentionGroup>,
            #[serde(default)]
            attention_members: Vec<Attention>,
            #[serde(default)]
            planner_runs: Vec<crate::PlannerRunSummary>,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            done_sections: Vec<crate::DoneSectionSummary>,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            dependency_refs: Vec<crate::WorkItemReference>,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            external_dependency_refs: Vec<crate::ExternalDependencyRef>,
        },

        /// Ordered board update, independent of global topic revisions.
        #[worker(transform = work_tree_update)]
        WorkTreeUpdate { update: crate::work_tree_delta::WorkTreeUpdate },
                }
    };
}
pub(super) use rpc_reply_list;
