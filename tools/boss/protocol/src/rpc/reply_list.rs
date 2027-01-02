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
        /// Engine confirms the calling session is now the registered app
        /// session, and any prior registration was invalidated.
        #[worker(passthrough)]
        AppSessionRegistered,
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
        /// Success reply to [`FrontendRequest::SubmitAttachment`]: the bytes are
        /// in the engine's content-addressed store and the row is durable.
        ///
        /// `already_stored` distinguishes "this call ingested the image" from "an
        /// identical image with the same caption was already stored for this
        /// execution and this call was a no-op". Both are successes — replay
        /// safety is the point.
        ///
        /// `evidence_base_url` is the origin the evidence HTTP surface is served
        /// on (`http://127.0.0.1:<port>`). `None` means the surface is disabled
        /// or failed to bind, which is exactly when a caller must **not** invent
        /// a URL — the image is stored and inspectable via `bossctl attachments`,
        /// but there is no local gallery link to follow until the surface binds.
        #[worker(passthrough)]
        AttachmentStored {
            attachment: WorkAttachment,
            already_stored: bool,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            evidence_base_url: Option<String>,
        },
        /// Reply for [`FrontendRequest::CreateAttention`]. Also pushed as a
        /// live-update event on the owning product's work-tree topic so the
        /// Notifications window and doc viewer update without polling.
        #[worker(passthrough)]
        AttentionCreated {
            attention: Attention,
            group: AttentionGroup,
        },
        /// Pushed after [`FrontendRequest::ActionAttentionGroup`] succeeds.
        /// Carries the group in its terminal `actioned` state plus the
        /// produced artifact reference so the UI can render a jump link.
        /// `members` are the group's now-terminal rows.
        #[worker(passthrough)]
        AttentionGroupActioned {
            group: AttentionGroup,
            #[serde(default)]
            members: Vec<Attention>,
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
        /// Pushed whenever a group's state or a member's answer_state
        /// changes (e.g. after [`FrontendRequest::AnswerAttention`] or
        /// [`FrontendRequest::DismissAttention`]). `members` carries the
        /// group's refreshed rows so the UI reflects the new answer states.
        #[worker(passthrough)]
        AttentionGroupUpdated {
            group: AttentionGroup,
            #[serde(default)]
            members: Vec<Attention>,
        },
        /// `task` is the followup filed from the source `deferred_scope` item.
        /// Boxed: an inline `Task` here would make this variant far larger than
        /// its siblings (clippy::large_enum_variant) — serializes identically.
        #[worker(passthrough)]
        AttentionItemConverted { item: WorkAttentionItem, task: Box<Task> },
        #[worker(passthrough)]
        AttentionItemCreated { item: WorkAttentionItem },
        #[worker(passthrough)]
        AttentionItemResult { item: WorkAttentionItem },
        #[worker(passthrough)]
        AttentionItemsForWorkItemList { work_item_id: String, items: Vec<WorkAttentionItem> },
        #[worker(passthrough)]
        AttentionItemsList { execution_id: String, items: Vec<WorkAttentionItem> },
        #[worker(passthrough)]
        AttentionItemUpdated { item: WorkAttentionItem },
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
        /// Local-fallback authorization. Never includes fleet secrets.
        #[worker(passthrough)]
        CaptureLocalFallbackAuthorized {
            authorization: crate::CaptureLocalFallbackAuthorization,
        },
        /// One bounded result-download chunk.
        #[worker(passthrough)]
        CaptureResultChunk { chunk: crate::CaptureResultChunk },
        /// Acknowledgement of one accepted source-upload chunk.
        #[worker(passthrough)]
        CaptureSourceChunkAccepted { ack: crate::CaptureSourceChunkAck },
        #[worker(passthrough)]
        ChoresList { product_id: String, chores: Vec<Task> },
        /// Response to [`FrontendRequest::GetCiBudget`].
        #[worker(passthrough)]
        CiBudget { budget: CiBudgetSnapshot },
        /// Response to [`FrontendRequest::SetCiBudget`]: the post-update
        /// snapshot of the work item's CI budget.
        #[worker(passthrough)]
        CiBudgetUpdated { budget: CiBudgetSnapshot },
        /// Response to [`FrontendRequest::GrantCiFixAttempt`]: the granted
        /// attempt, the spawned revision id, and the parent's CI budget after
        /// the extra attempt was charged.
        #[worker(passthrough)]
        CiFixAttemptGranted {
            work_item_id: String,
            attempt: crate::CiRemediation,
            revision_task_id: String,
            budget: CiBudgetSnapshot,
        },
        #[worker(passthrough)]
        CiJobLog { log: crate::CiJobLogExcerpt },
        #[worker(passthrough)]
        CiJobRetried { receipt: crate::CiJobRetryReceipt },
        /// Response to [`FrontendRequest::GetCiRemediation`]: a single
        /// `ci_remediations` row by id.
        #[worker(passthrough)]
        CiRemediation { attempt: crate::CiRemediation },
        /// Response to [`FrontendRequest::ClassifyCiRemediation`]: the
        /// `ci_remediations` row after the `triage_class` column has been
        /// stamped.
        #[worker(passthrough)]
        CiRemediationClassified { attempt: crate::CiRemediation },
        /// Response to [`FrontendRequest::AbandonCiRemediation`]: the row
        /// after the flip to `abandoned`.
        #[worker(passthrough)]
        CiRemediationMarkedAbandoned { attempt: crate::CiRemediation },
        /// Response to [`FrontendRequest::MarkCiRemediationFailed`]: the
        /// row after the flip to `failed`.
        #[worker(passthrough)]
        CiRemediationMarkedFailed { attempt: crate::CiRemediation },
        /// REJECTED response to [`FrontendRequest::MarkCiRemediationNoop`]:
        /// the engine re-probed live CI and did NOT find it green on the
        /// PR's current head SHA (`live_sha`). `status` is a human-readable
        /// description of what the probe actually saw (failing checks,
        /// still-pending, PR closed). The attempt row is untouched and
        /// stays actionable — the worker has not escaped the failure. The
        /// CLI surfaces this as a non-zero exit so the receipt is an
        /// honest pass/fail.
        #[worker(passthrough)]
        CiRemediationNoopRejected {
            attempt_id: String,
            work_item_id: String,
            pr_url: String,
            status: String,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            live_sha: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            observed_sha: Option<String>,
        },
        /// HONORED response to [`FrontendRequest::MarkCiRemediationNoop`]:
        /// the engine independently re-probed live CI and verified every
        /// required check passing on `validated_sha` (the PR's current
        /// head SHA at probe time). The attempt has been flipped to
        /// `succeeded` and the parent unblocked out of the remediation
        /// loop. `observed_sha` echoes what the worker reported, so the
        /// CLI can note when the head advanced and the engine re-validated
        /// against the new SHA.
        #[worker(passthrough)]
        CiRemediationNoopValidated {
            attempt: crate::CiRemediation,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            validated_sha: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            observed_sha: Option<String>,
        },
        /// Response to [`FrontendRequest::MarkCiRemediationRetriggered`]:
        /// the row after the engine logged the retrigger. `new_id` echoes
        /// the provider id the worker passed in for the CLI's "marker
        /// recorded" line.
        #[worker(passthrough)]
        CiRemediationRetriggered { attempt: crate::CiRemediation, new_id: String },
        /// Response to [`FrontendRequest::RetryCiRemediation`]: the parent
        /// work item's CI budget after the retry path ran. Echoes the
        /// `work_item_id` the engine resolved (so a caller that passed an
        /// attempt id can confirm the parent). `was_exhausted` indicates
        /// whether the parent was in `blocked: ci_failure_exhausted` at
        /// the time of the call (and is now back at `in_review`); `false`
        /// means the parent wasn't exhausted and the retry was a counter
        /// reset only.
        #[worker(passthrough)]
        CiRemediationRetryDone {
            work_item_id: String,
            budget: CiBudgetSnapshot,
            was_exhausted: bool,
        },
        /// Response to [`FrontendRequest::ListCiRemediations`]: the
        /// filtered set of `ci_remediations` rows, ordered freshest-first.
        #[worker(passthrough)]
        CiRemediationsList { attempts: Vec<crate::CiRemediation> },
        /// HONORED response to
        /// [`FrontendRequest::MarkCiRemediationSucceededViaRebase`]: the
        /// engine independently re-probed live CI and verified every
        /// required check passing on the PR's current head SHA before
        /// flipping the row. `budget_refunded` reports whether the engine
        /// decremented `tasks.ci_attempts_used` — `false` when the attempt
        /// was a `retrigger` (which didn't consume budget to begin with) or
        /// when the row was already terminal (idempotent echo).
        #[worker(passthrough)]
        CiRemediationSucceededViaRebase {
            attempt: crate::CiRemediation,
            budget_refunded: bool,
        },
        /// REJECTED response to
        /// [`FrontendRequest::MarkCiRemediationSucceededViaRebase`]: the
        /// engine re-probed live CI and did NOT find it green on the PR's
        /// current head SHA (`live_sha`). `status` is a human-readable
        /// description of what the probe actually saw (failing checks,
        /// still-pending, PR closed). The attempt row is untouched and
        /// stays actionable — no budget refund, no `CiRemediationSucceeded`
        /// event. The CLI surfaces this as a non-zero exit so the receipt is
        /// an honest pass/fail (a worker calling this verb
        /// before CI has settled must get a rejection, not a recorded lie).
        #[worker(passthrough)]
        CiRemediationSucceededViaRebaseRejected {
            attempt_id: String,
            work_item_id: String,
            pr_url: String,
            status: String,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            live_sha: Option<String>,
        },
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
        /// operational conditions. `enabled` says whether the engine serves the feed.
        #[worker(passthrough)]
        ConditionsResult { enabled: bool, conditions: Vec<crate::health_wire::EngineCondition> },
        /// Response to [`FrontendRequest::GetConflictHotspots`].
        #[worker(passthrough)]
        ConflictHotspots { report: ConflictHotspotReport },
        /// Response to [`FrontendRequest::GetConflictResolution`]: a single
        /// row by id.
        #[worker(passthrough)]
        ConflictResolution { attempt: crate::ConflictResolution },
        /// Response to [`FrontendRequest::AbandonConflictResolution`]: the
        /// row after the flip to `abandoned`.
        #[worker(passthrough)]
        ConflictResolutionMarkedAbandoned { attempt: crate::ConflictResolution },
        /// Response to
        /// [`FrontendRequest::MarkConflictResolutionFailed`]: the
        /// post-update `conflict_resolutions` row. Carries the full row
        /// so the CLI can pretty-print "attempt foo flipped to failed,
        /// reason bar" without a follow-up `get`.
        #[worker(passthrough)]
        ConflictResolutionMarkedFailed { attempt: crate::ConflictResolution },
        /// Response to [`FrontendRequest::RetryConflictResolution`]: the
        /// row after the reset to `pending`. The engine has already
        /// re-flipped the parent work item back to `blocked:
        /// merge_conflict` so the dispatcher can pick up the new attempt.
        #[worker(passthrough)]
        ConflictResolutionRetried { attempt: crate::ConflictResolution },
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
        /// Reply for [`FrontendRequest::CoordinatorChat`].
        #[worker(passthrough)]
        CoordinatorChatResult { outcome: CoordinatorChatOutcome },
        /// Reply for [`FrontendRequest::GetCoordinatorConversation`]: a redacted,
        /// fenced page of recent interactive coordinator conversation entries.
        #[worker(passthrough)]
        CoordinatorConversationResult { page: crate::CoordinatorConversationPage },
        /// Reply for [`FrontendRequest::ListCoordinatorGuidance`]: one entry
        /// per product asked about, each carrying the explicit state of its
        /// `BOSS_COORDINATOR.md` and the commit sha it was resolved at.
        #[worker(passthrough)]
        CoordinatorGuidanceList { guidance: Vec<CoordinatorGuidanceView> },
        /// Reply for [`FrontendRequest::SetCoordinatorHandoff`] when
        /// `coordinator_handoff_cas` is enabled and the caller's expected write id
        /// no longer matches the stored handoff.
        #[worker(passthrough)]
        CoordinatorHandoffConflict {
            current_write_id: String,
            current_body: String,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            detail: Option<crate::types::CoordinatorHandoffConflictDetail>,
        },
        /// Reply for [`FrontendRequest::GetCoordinatorHandoff`]. `handoff` is
        /// `None` only when no coordinator session has ever written one; a
        /// stored-but-undecodable handoff is reported as `WorkError` instead.
        /// `authorization_delivery` is present only for a caller with
        /// coordinator ancestry who explicitly asks the engine to redeliver
        /// the handoff write credential to the main session's inbox; it
        /// reports whether that redelivery was accepted or which step failed.
        #[worker(passthrough)]
        CoordinatorHandoffResult {
            handoff: Option<CoordinatorHandoffView>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            authorization_delivery: Option<CoordinatorHandoffAuthorizationDelivery>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            structured: Option<crate::types::StructuredHandoffView>,
        },
        /// Reply for [`FrontendRequest::SetCoordinatorHandoff`]: the handoff
        /// as persisted, stamped with the write time and writer session.
        #[worker(passthrough)]
        CoordinatorHandoffSet {
            handoff: CoordinatorHandoffView,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            mutation_result: Option<crate::types::CoordinatorHandoffMutationResult>,
        },
        /// Response to [`FrontendRequest::RecreateCoordinator`] once the
        /// replacement coordinator session exists. Carries the request's id so
        /// the app can settle its in-flight/retry ledger; the attachment itself
        /// is a separate engine->app request.
        #[worker(passthrough)]
        CoordinatorRecreated,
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
        /// Reply for [`FrontendRequest::EvaluateDispatchAdmission`].
        #[worker(passthrough)]
        DispatchAdmissionEvaluated { admission: DispatchAdmission },
        /// Response to [`FrontendRequest::SetDispatchConcurrency`] and
        /// [`FrontendRequest::GetDispatchConcurrency`]. `limit` is the current
        /// effective interactive-pool concurrency cap; `max` is the largest
        /// value this engine's main pool can hold. `clamped_from` is
        /// `Some(requested)` when the most recent `Set` call asked for more
        /// than a pool configured below the ceiling holds and got rounded
        /// down; always `None` on a `Get` or an unclamped `Set`. A request
        /// above `MAX_WORKER_POOL_SIZE` is refused, not rounded.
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
        /// Engine acknowledges an open-document request — the macOS app
        /// has opened (or focused an already-open window for) the
        /// document renderer for `path`. Response to
        /// [`FrontendRequest::OpenDocument`].
        #[worker(passthrough)]
        DocumentOpened { path: String },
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
        /// Response to [`FrontendRequest::GetEngineHealth`]: the engine's
        /// current user-visible configuration health. Empty `issues` means
        /// the engine is healthy; a non-empty list is the UI's signal to
        /// render the banner / settings-pane warning.
        #[worker(passthrough)]
        EngineHealthResult { report: EngineHealthReport },
        /// Engine's live pool-size configuration, pushed to the macOS app
        /// immediately after [`FrontendEvent::AppSessionRegistered`] so the
        /// app's `WorkersWorkspaceModel` knows the exact slot ranges to
        /// accept for `AttachWorkerPane` requests. The engine is the source
        /// of truth; the app must configure itself from this on every
        /// connection rather than relying on independently-maintained
        /// hardcoded counts that drift when pool sizes change.
        #[worker(passthrough)]
        EnginePoolConfig {
            worker_slots: u8,
            automation_slots: u8,
            review_slots: u8,
            /// `--model` slug for the Boss coordinator session. Sourced from the
            /// engine's effective interactive coordinator model (`BOSS_COORDINATOR_MODEL`
            /// override, else `coordinator.model` setting, default `"opus"`) —
            /// independent of the worker effort→model table.
            coordinator_model: String,
            /// Desired interactive coordinator reasoning effort level.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            coordinator_effort: Option<String>,
            /// Desired vs running configuration for interactive and background coordinators.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            coordinators: Option<CoordinatorsConfigSnapshot>,
        },
        /// Response to [`FrontendRequest::GetEngineVersion`]: identifies
        /// the running engine binary. `binary_fingerprint` is the most
        /// reliable signal — it is a truncated SHA-256 of the engine
        /// binary's on-disk bytes (same algorithm as
        /// `boss_engine::build_info::binary_fingerprint`). The macOS app
        /// computes the same hash for its bundled engine file and compares;
        /// a mismatch means the running engine pre-dates the current app
        /// bundle and should be replaced. `version` is the stamped Boss
        /// version (`1.0.N` on a release tag, `1.0.N-dev-<sha>` otherwise,
        /// or `"unknown"` if unstamped). `git_sha` and `build_time` are
        /// included for human-readable logging; they may be "unknown"
        /// in Cargo (non-Bazel) builds.
        #[worker(passthrough)]
        EngineVersionResult {
            version: String,
            git_sha: String,
            build_time: String,
            binary_fingerprint: String,
        },
        /// Engine confirms an execution has been cancelled. The cancelled
        /// row's status is now `cancelled`; resource teardown (pane
        /// release, cube workspace release) is asynchronous.
        #[worker(transform = execution_cancelled)]
        ExecutionCancelled { execution: WorkExecution },
        #[worker(transform = execution_created)]
        ExecutionCreated { execution: WorkExecution },
        /// Response to [`FrontendRequest::ResolveExecutionLabels`]: one
        /// [`crate::ExecutionWorkLabel`] per requested execution id, in request
        /// order.
        #[worker(passthrough)]
        ExecutionLabelsResolved { labels: Vec<crate::ExecutionWorkLabel> },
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
        #[worker(transform = execution_requested)]
        ExecutionRequested { execution: WorkExecution },
        #[worker(transform = execution_result)]
        ExecutionResult { execution: WorkExecution },
        /// Stored routing decisions for one execution.
        #[worker(passthrough)]
        ExecutionRouteDecisions { execution_id: String, decisions: Vec<crate::RouteDecision> },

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
        /// Cleanup preview or the existing/new chore to reveal. No runtime secrets.
        #[worker(passthrough)]
        FeatureFlagCleanup {
            name: String,
            current_state: String,
            suggested_enabled: Option<bool>,
            task_id: Option<String>,
            product_id: String,
        },
        /// Response to [`FrontendRequest::SetFeatureFlag`]: the engine has
        /// updated and persisted the named flag to `enabled`. Receiving
        /// this event is the debug pane's "reload confirmed" signal — the
        /// new value is in effect immediately for all subsequent
        /// consumer-side checks.
        #[worker(passthrough)]
        FeatureFlagSet { name: String, enabled: bool },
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
        /// Reply to [`FrontendRequest::ListHostedPaneStatuses`]. Empty when
        /// the app hosts no panes at all.
        #[worker(passthrough)]
        HostedPaneStatusList { panes: Vec<HostedPaneStatus> },
        /// Response to [`FrontendRequest::RemoveHost`]: the host has been
        /// deleted. `id` is the id that was removed.
        #[worker(passthrough)]
        HostRemoved { id: String },
        /// Response to [`FrontendRequest::GetHost`] or
        /// [`FrontendRequest::AddHost`]: one host with all capabilities.
        #[worker(passthrough)]
        HostResult { host: HostSnapshot },
        /// Response to [`FrontendRequest::ListHosts`]: every registered
        /// host (including `local`) with its capabilities.
        #[worker(passthrough)]
        HostsList { hosts: Vec<HostSnapshot> },
        /// Response to [`FrontendRequest::SetHostEnabled`],
        /// [`FrontendRequest::AddHostTag`], or
        /// [`FrontendRequest::RemoveHostTag`]: the updated host snapshot.
        #[worker(passthrough)]
        HostUpdated { host: HostSnapshot },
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
        /// Response to [`FrontendRequest::OpenLiveWorkspaceTerminal`]: the
        /// work item has a live execution with an already-leased cube
        /// workspace at `workspace_path`. The app should open a Ghostty
        /// terminal window rooted there. There is no matching "release"
        /// request — the lease belongs to the running worker, not to this
        /// terminal window, so it is left untouched when the window closes.
        #[worker(passthrough)]
        LiveWorkspaceTerminalReady {
            work_item_id: String,
            workspace_path: String,
        },
        /// Response to [`FrontendRequest::GetMergeClickHistory`].
        #[worker(passthrough)]
        MergeClickHistory { report: crate::MergeClickHistoryReport },
        /// No merge was initiated. Resend with these revisions only after
        /// explicit confirmation that merging should proceed while fixes are
        /// outstanding.
        #[worker(passthrough)]
        MergeConfirmationRequired {
            work_item_id: String,
            revisions: Vec<crate::OpenMergeRevision>,
        },
        /// Response to the merge request: a neutral acknowledgement of the current
        /// merge status, not necessarily a new submission. Values from the engine's
        /// MergeAction::as_str are: "merge_requested" (GitHub accepted the request),
        /// "trunk_enqueued" (submitted to Trunk), "trunk_already_enqueued" (already
        /// live in Trunk; no resubmission), "resolving_conflicts" (conflict resolution
        /// requested), "merge_request_recorded" (a standing request is retained,
        /// including a failed or conflict-superseded intent), "already_merged",
        /// "rebasing_onto_base", "rebase_waiting_for_checks", and "merge_in_progress".
        /// The last three report preparation already underway or waiting on checks.
        #[worker(passthrough)]
        MergeWhenReadyAccepted {
            work_item_id: String,
            pr_url: String,
            action: String,
        },
        /// Response to [`FrontendRequest::MetricsListLive`]: every
        /// registered counter and gauge as a flat list, sorted by name.
        /// Stale entries (rehydrated from `state.db` but no matching
        /// handle in the current binary) are included so the debug pane
        /// can surface historical values. Counters and gauges are
        /// interleaved in name order — the `kind` field distinguishes them.
        #[worker(passthrough)]
        MetricsListLiveResult { entries: Vec<MetricLiveEntry> },
        /// Response to [`FrontendRequest::MetricsReset`]. Reports how
        /// many counters and gauges were zeroed so the caller can print a
        /// meaningful confirmation. `name = None` means "all" was
        /// requested.
        #[worker(passthrough)]
        MetricsResetDone {
            name: Option<String>,
            counters_reset: u64,
            gauges_reset: u64,
        },
        /// Response to [`FrontendRequest::MetricsShowLive`]: the
        /// in-memory snapshot for `name`. `entry` is `None` when no
        /// counter or gauge with that name is registered in the current
        /// engine binary.
        #[worker(passthrough)]
        MetricsShowLiveResult { entry: Option<MetricLiveEntry> },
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
        /// Engine acknowledges a [`FrontendRequest::RetirePane`] — the
        /// husk pane in `slot_id` has been instructed to tear down (or the
        /// app reported the slot as already unknown/idle) and any
        /// lingering engine-side bookkeeping for the slot has been
        /// cleared.
        #[worker(passthrough)]
        PaneRetired { slot_id: u8 },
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
        /// Response to [`FrontendRequest::PlanProject`]. `outcome` is one of
        /// the `PLANNER_OUTCOME_*` tags (e.g. `"staged"`, `"no_breakdown"`,
        /// `"rejected_cycle"`, `"rejected_invalid_breakdown"`) for a real run, or a `"preview_"`-prefixed
        /// variant for a `dry_run` preview (see the CLI's rendering of this
        /// event). `message` is a human-readable summary. `proposal` carries
        /// the full task-graph proposal only when the plan produced a valid
        /// one — a real `staged` apply or a successful dry-run preview.
        #[worker(passthrough)]
        PlanProjectResult {
            project_id: String,
            outcome: String,
            message: String,
            #[serde(default)]
            created: usize,
            #[serde(default)]
            edges: usize,
            #[serde(default)]
            skipped: usize,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            run_id: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            proposal: Option<crate::PlannerOutput>,
        },
        /// Reply for [`FrontendRequest::GetPrBody`]: the caller's own PR's body
        /// as Boss snapshotted it at the start of this execution's run.
        #[worker(passthrough)]
        PrBodyResult { body: PrBodyView },
        /// Reply for [`FrontendRequest::GetPrChecks`]: the caller's own PR's
        /// CI observation from the shared merge poller.
        #[worker(passthrough)]
        PrChecksResult { checks: PrChecksView },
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
        /// Engine **finished** delivering an interrupting probe and is reporting
        /// what actually happened, answering a
        /// [`crate::FrontendRequest::ProbeRun`] with `interrupt: true`.
        ///
        /// This is the honest counterpart to [`Self::ProbeQueued`]. `ProbeQueued`
        /// reports an intention — a boundary the engine expects to use — and the
        /// caller has to poll to learn whether it worked. This reports the
        /// settled [`ProbeDeliveryState`], because the interrupting path runs
        /// synchronously inside the RPC: it cuts the worker's turn short,
        /// confirms the turn ended, writes the text, and waits for confirmation
        /// before answering. A caller receiving this needs no follow-up
        /// `ProbeStatus` query for the delivery verdict.
        ///
        /// `state` is authoritative, including when it is a failure:
        /// [`ProbeDeliveryState::InterruptFailed`] means the turn would not end
        /// and **nothing was typed into the pane**. `interrupt` says what was
        /// done about the in-flight turn to get there, and `interrupt_attempts`
        /// how many of the driver's declared attempts were spent — `0` when no
        /// gesture was sent at all.
        #[worker(passthrough)]
        ProbeDelivered {
            run_id: String,
            probe_id: String,
            /// Echoes the `urgent` flag from the originating `ProbeRun` request.
            #[serde(default)]
            urgent: bool,
            /// The delivery state the engine actually recorded, not an
            /// expectation. `consumed`/`buffered` mean the worker has the text;
            /// `unconfirmed` means it was written but not proven; the
            /// undeliverable states mean it was not.
            state: ProbeDeliveryState,
            /// What the engine did about the worker's in-flight turn.
            interrupt: ProbeInterruptOutcome,
            /// How many interrupt attempts were spent. `0` when the worker was
            /// already parked, when it reached a boundary on its own first, or
            /// when its driver declares no interrupt mechanism.
            #[serde(default)]
            interrupt_attempts: u8,
            /// Operator-facing note about how the probe reached `state` — the
            /// same text `bossctl probe-status` would show. `None` when the state
            /// speaks for itself.
            #[serde(default)]
            detail: Option<String>,
        },
        /// Engine **accepted** a probe for the given run, having first checked
        /// that it can actually be delivered. The engine-minted `probe_id` lets
        /// callers correlate the probe with the eventual
        /// [`FrontendEvent::ProbeReplied`] push (on the [`probe_topic`] for
        /// `run_id`) and query progress via [`FrontendRequest::ProbeStatus`].
        ///
        /// An undeliverable probe produces [`FrontendEvent::ProbeRefused`]
        /// instead, so receiving this event means the engine has named a specific
        /// delivery boundary rather than merely having stored the text. Naming a
        /// boundary is not the same as guaranteeing one arrives: check
        /// [`ProbeDeliveryExpectation::is_best_effort`] on `expected_delivery`
        /// and surface the caveat, because a caller told only "accepted" for a
        /// best-effort probe will assume the text landed.
        #[worker(passthrough)]
        ProbeQueued {
            run_id: String,
            probe_id: String,
            /// Echoes the `urgent` flag from the originating `ProbeRun`
            /// request. When `true`, the probe was pushed to the front of the
            /// run's queue. It does not select a delivery boundary — see
            /// `expected_delivery` for that.
            #[serde(default)]
            urgent: bool,
            /// Which boundary the engine expects to deliver at, evaluated against
            /// the worker's live activity and its driver at accept time. `None`
            /// only when decoding a payload from an engine predating this field —
            /// a live engine always states an expectation, since accepting
            /// without one is what made the old reporting dishonest.
            #[serde(default)]
            expected_delivery: Option<ProbeDeliveryExpectation>,
        },
        /// Engine **refused** a probe: it evaluated delivery and concluded the
        /// text would never reach the worker, so nothing was queued and no
        /// `probe_id` was minted. `reason` is operator-facing and names the
        /// blocking condition (no live pane, a terminal worker, …). A probe that
        /// merely has to wait — a driver that takes no mid-turn input, a worker
        /// still spawning — is accepted with the matching
        /// [`ProbeDeliveryExpectation`], not refused: there is a live worker and
        /// a boundary to aim at.
        ///
        /// Refusing the waiting case instead would remove the surface without
        /// fixing the capability, which is why it is reported through
        /// [`ProbeDeliveryExpectation::is_best_effort`] rather than as a failure.
        ///
        /// Clients must treat this as a failure — a non-zero exit for a CLI. An
        /// accepted-but-undeliverable probe is indistinguishable from one about
        /// to arrive, so a refusal must be reported as a refusal.
        #[worker(passthrough)]
        ProbeRefused { run_id: String, reason: String },
        /// Current delivery state of the probe named by `probe_id`, answering
        /// [`FrontendRequest::ProbeStatus`].
        #[worker(passthrough)]
        ProbeStatusResult {
            run_id: String,
            probe_id: String,
            state: ProbeDeliveryState,
            /// Echoes whether the probe was queued as urgent.
            #[serde(default)]
            urgent: bool,
            /// Optional operator-facing note about how the probe reached `state`
            /// — e.g. why a write came back unconfirmed. `None` when the state
            /// speaks for itself.
            #[serde(default)]
            detail: Option<String>,
            /// Structured form of the interrupting-delivery evidence: whether the
            /// text was submitted into the pane. `None` for probes that did not
            /// go through the interrupting path.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            submitted: Option<bool>,
            /// Whether the worker was seen resuming on the submitted text. `None`
            /// when nothing was submitted.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            resumed: Option<ProbeResumeEvidence>,
        },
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
        /// Failure reply to any mediated worker submission —
        /// [`FrontendRequest::SubmitProposal`],
        /// [`FrontendRequest::ListProposals`],
        /// [`FrontendRequest::SubmitAttachment`], or
        /// [`FrontendRequest::ListAttachments`]. Sent instead of the generic
        /// [`FrontendEvent::WorkError`] so the caller can branch on
        /// `error.code` and, for a validation failure, point at the offending
        /// fields by name rather than re-printing prose.
        ///
        /// Shared across proposals and attachments deliberately: the refusal
        /// vocabulary is the same one (the attribution codes are literally
        /// identical, since both verbs resolve the caller from the socket peer),
        /// and a worker that has learned to read one has learned to read both.
        #[worker(passthrough)]
        ProposalRejected { error: ProposalSubmissionError },
        /// Response to [`FrontendRequest::ListProposals`]: every proposal filed
        /// against `work_item_id` across all its executions, newest first, with
        /// dispositions attached. `work_item_id` echoes the scope the engine
        /// derived from the caller's attributed execution.
        #[worker(passthrough)]
        ProposalsList { work_item_id: String, proposals: Vec<WorkerProposal> },
        /// Success reply to [`FrontendRequest::SubmitProposal`]: the row is
        /// durable. `proposal` is the persisted `worker_proposals` row —
        /// engine-assigned `id` (`prp_…`), the canonicalised `payload_json`, and
        /// the `idempotency_key` that was used (the derived one when the caller
        /// omitted it, so a subsequent call can pass it back explicitly).
        ///
        /// `already_submitted` distinguishes "this call created the row" from
        /// "an identical submission already existed and this call was a no-op".
        /// It is a *successful* outcome either way — replay safety is the point —
        /// so a caller that treats it as an error is misreading the contract; the
        /// only sane use is to soften the message it prints.
        ///
        /// Every row lands in `state: proposed` today: the apply pipeline is a
        /// later task, so nothing observes these rows yet.
        #[worker(passthrough)]
        ProposalSubmitted {
            proposal: WorkerProposal,
            already_submitted: bool,
        },
        /// Response to [`FrontendRequest::KickPrReconcilers`]. `kicked`
        /// is `true` when the engine forwarded the signal to the merge
        /// poller; `false` when the kick was dropped because the engine
        /// has not yet started the poller (race at startup — treat as a
        /// no-op).
        #[worker(passthrough)]
        PrReconcilersKicked { kicked: bool },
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
        /// Reply for [`FrontendRequest::GetPrStatus`]: the caller's own PR's
        /// mergeability as Boss last observed it (or, with `refresh: true` and
        /// budget available, a fresh on-demand probe).
        #[worker(passthrough)]
        PrStatusResult { status: PrStatusView },
        /// Response to [`FrontendRequest::GetQuotaCalibration`]. Every weight in
        /// it is an engine estimate, never a provider figure.
        #[worker(passthrough)]
        QuotaCalibrationResult { report: crate::QuotaCalibrationReport },
        /// Response to [`FrontendRequest::ReleaseProject`].
        #[worker(passthrough)]
        ReleaseProjectResult {
            project_id: String,
            run_id: String,
            released: usize,
        },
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
        /// Response to [`FrontendRequest::GenerateReviewGuide`] when the work
        /// item is not eligible for a review guide. A permanent, structured
        /// refusal — clients should not retry it and should hide the affordance
        /// from `Task::review_guide_eligible`. Distinct from
        /// [`Self::WorkError`], which covers operational/transient failures.
        #[worker(passthrough)]
        ReviewGuideGenerationRefused {
            /// Echoed from the request so the caller can clear its in-flight
            /// guard for the card it asked about.
            root_task_id: String,
            reason: ReviewGuideIneligibleReason,
            /// Final user-facing text; the engine owns the wording.
            message: String,
        },
        /// Response to [`FrontendRequest::RetryReviewGuide`]. `already_requested`
        /// is `true` when the supplied idempotency token matched an existing
        /// attempt rather than creating a new one — mirrors
        /// [`Self::ProposalSubmitted`]'s `already_submitted`.
        #[worker(passthrough)]
        ReviewGuideRetryQueued {
            /// Echoed from the request so the client can clear its own
            /// per-task "retry in flight" guard without having to resolve a
            /// series id back to a root task id itself.
            root_task_id: String,
            attempt: ReviewGuideAttempt,
            already_requested: bool,
        },
        /// Response to [`FrontendRequest::GetReviewGuideSummary`]. `None` when
        /// no comparison has been captured for this root task yet — distinct
        /// from an unknown/deleted root task, which replies `WorkError`.
        #[worker(passthrough)]
        ReviewGuideSummary { summary: Option<crate::ReviewGuideSummary> },
        /// Response to [`FrontendRequest::OpenReviewTerminal`]: the engine
        /// has leased a workspace, fetched the PR branch, and created a new
        /// jj commit atop `<branch>@origin`. The app should open a Ghostty
        /// terminal window rooted at `workspace_path` and send
        /// [`FrontendRequest::ReleaseReviewTerminal`] with `lease_id` when
        /// the window closes to avoid leaking the lease.
        #[worker(passthrough)]
        ReviewTerminalReady {
            work_item_id: String,
            workspace_path: String,
            lease_id: String,
        },
        /// Response to [`FrontendRequest::GetReviewYieldReport`].
        #[worker(passthrough)]
        ReviewYieldReport { report: crate::ReviewYieldReport },
        #[worker(passthrough)]
        RevisionsList { product_id: String, revisions: Vec<Task> },
        /// Stored routing decision query results.
        #[worker(passthrough)]
        RouteDecisions { decisions: Vec<crate::RouteDecision> },
        /// Stored fleet and policy state.
        #[worker(passthrough)]
        RouterState { report: crate::RouterStateReport },
        #[worker(transform = run_created)]
        RunCreated { run: WorkRun },
        /// Engine acknowledges a [`FrontendRequest::HoldRun`] — the run is
        /// now exempt from the idle-park and auto-reap sweeps. `reason`
        /// echoes back whatever the caller supplied, if any.
        #[worker(passthrough)]
        RunHeld {
            run_id: String,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            reason: Option<String>,
        },

        /// Response to [`FrontendRequest::GetRunHistory`].
        #[worker(passthrough)]
        RunHistory { report: crate::RunsListReport },
        /// Engine acknowledges a [`FrontendRequest::ReleaseHoldRun`] — the
        /// idle-park/auto-reap sweeps' normal behavior is restored for the
        /// run.
        #[worker(passthrough)]
        RunHoldReleased { run_id: String },
        /// Engine confirms a manual orphan reap. The execution row is now
        /// in the terminal `orphaned` status; its cube workspace lease has
        /// intentionally been left intact so a fresh execution can resume
        /// against the same branch.
        #[worker(transform = run_reaped)]
        RunReaped { run_id: String, execution: WorkExecution },
        #[worker(transform = run_result)]
        RunResult { run: WorkRun },
        #[worker(transform = runs_list)]
        RunsList { execution_id: String, runs: Vec<WorkRun> },
        /// Engine acknowledges a stop request — the pane release has
        /// been kicked off and (if applicable) the cube workspace lease
        /// released. The reply does not wait for the tmux session
        /// teardown to finish; teardown is asynchronous.
        #[worker(passthrough)]
        RunStopped { run_id: String },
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
        /// Response to [`FrontendRequest::SetSetting`]: the engine has
        /// persisted the new value. The macOS Settings window uses this as
        /// the "saved" signal to commit the toggle or selection state.
        #[worker(passthrough)]
        SettingSet {
            key: String,
            #[serde(default)]
            enabled: bool,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            value: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            int_value: Option<i64>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            coordinators: Option<CoordinatorsConfigSnapshot>,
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
        /// Response to [`FrontendRequest::Shutdown`] when the supplied
        /// token matched the engine's. The engine sends this immediately
        /// before starting graceful shutdown so the caller has a
        /// well-defined "accepted, you should now wait for the socket to
        /// close" signal.
        #[worker(passthrough)]
        ShutdownAccepted,
        /// Response to [`FrontendRequest::Shutdown`] when the supplied
        /// token did not match. The engine logs an audit record and keeps
        /// running. `reason` is a short stable label
        /// (`token_mismatch`, `token_missing`) so callers can distinguish
        /// auth failures from unrelated socket errors without parsing a
        /// human string.
        #[worker(passthrough)]
        ShutdownRejected { reason: String },
        #[worker(passthrough)]
        SolComparisonReport { report: crate::SolComparisonReport },
        /// Response to [`FrontendRequest::GetStuckReport`].
        #[worker(passthrough)]
        StuckReport { report: crate::StuckReport },
        #[worker(passthrough)]
        Subscribed { topics: Vec<String>, current_revision: u64 },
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
        /// On-demand tmux evidence for the current live-worker snapshot. Kept
        /// separate from [`Self::WorkerLiveStatesList`] so hook broadcasts do not
        /// run external tmux probes.
        #[worker(passthrough)]
        TmuxWorkerStatusesList { statuses: Vec<TmuxWorkerStatus> },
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
        /// Response to [`FrontendRequest::UnpopulateProject`]. `deleted`
        /// carries the ids of tasks soft-deleted; `preserved` carries the
        /// tasks that already had an execution (released and dispatched)
        /// and were left alone.
        #[worker(passthrough)]
        UnpopulateProjectResult {
            project_id: String,
            run_id: String,
            deleted: Vec<String>,
            preserved: Vec<UnpopulatePreservedTask>,
        },
        #[worker(passthrough)]
        Unsubscribed { topics: Vec<String> },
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
        /// Engine acknowledges a `SendInputToWorker` request — the text
        /// has been written into the worker pane via the same surface a
        /// user-typed keystroke takes. Carries the resolved `slot_id` so
        /// the caller (e.g. `bossctl agents send`) can confirm which
        /// pane was targeted when the agent reference was a crew name
        /// or run id.
        #[worker(passthrough)]
        WorkerInputSent {
            run_id: String,
            slot_id: u8,
            /// Busy-worker nudge receipt, queryable with ProbeStatus.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            probe_id: Option<String>,
        },
        /// Snapshot of every allocated worker slot's live state. Used as
        /// both the response to [`FrontendRequest::ListWorkerLiveStates`]
        /// and the body of pushes on the `worker.live_states` topic. The
        /// list is authoritative and establishes the base for subsequent deltas.
        #[worker(passthrough)]
        WorkerLiveStatesList {
            #[serde(default)]
            sequence: u64,
            states: Vec<LiveWorkerState>,
            /// Board payload keyed by owning work-item id. Replaces the entire
            /// prior map; absent keys mean Queued, independent of dispatch status.
            /// Computed by the engine, including comparison-to-card attribution.
            #[serde(default)]
            doing_sections: std::collections::BTreeMap<String, crate::DoingSection>,
            /// Dispatch order for queued cards, keyed like `doing_sections`. Only
            /// cards with a pending execution appear; absent keys have no position.
            #[serde(default)]
            queued_dispatch: std::collections::BTreeMap<String, crate::QueuedDispatch>,
        },
        /// Engine acknowledges a focus request — the worker pane has
        /// been raised in the macOS app. Carries the resolved `slot_id`
        /// so the caller (e.g. `bossctl agents focus`) can confirm which
        /// slot was raised when the agent reference was a crew name or
        /// run id.
        #[worker(passthrough)]
        WorkerPaneFocused { run_id: String, slot_id: u8 },
        /// Engine acknowledges an interrupt request — an Esc keystroke
        /// has been delivered to the worker pane's pty. Carries the
        /// resolved `slot_id` so the caller can confirm which slot was
        /// interrupted when the agent reference was a crew name or run
        /// id.
        #[worker(passthrough)]
        WorkerPaneInterrupted { run_id: String, slot_id: u8 },
        /// Snapshot of every engine worker pool's (main, automation, review)
        /// own claimed-slot bookkeeping — capacity, idle count, and each
        /// held slot's `worker_id → execution_id` mapping — cross-referenced
        /// against `LiveWorkerStateRegistry` so a claim with no backing live
        /// worker is flagged. Read-only. This is the diagnostic surface for
        /// "pool reports N/M busy but `bossctl agents list` shows fewer live
        /// workers": before this existed, diagnosing a leaked claim required
        /// manually diffing `agents list` against `pool_capacity` from
        /// `dispatch.jsonl` rejections.
        #[worker(passthrough)]
        WorkerPoolSummaryResult { pools: Vec<WorkerPoolEntry> },
        /// Response to [`FrontendRequest::GetWorkItemCostReport`].
        #[worker(passthrough)]
        WorkItemCostReport { report: crate::TaskCostReport },
        #[worker(passthrough)]
        WorkItemCreated { item: WorkItem },
        #[worker(passthrough)]
        WorkItemDeleted { id: String },
        /// Response to [`FrontendRequest::GetWorkItemHistory`].
        #[worker(passthrough)]
        WorkItemHistory { history: Box<crate::WorkItemHistory> },
        /// Reply to [`FrontendRequest::RestoreWorkItem`]. Carries the
        /// now-live work item so the CLI can echo its friendly id / name.
        #[worker(passthrough)]
        WorkItemRestored { item: WorkItem },
        #[worker(passthrough)]
        WorkItemResult { item: WorkItem },
        /// Reply to [`FrontendRequest::RevealWorkItem`] when a short id still
        /// matches more than one row after chat resolution (globally unique or
        /// conversation product). `message` is user-facing; `candidates` are the
        /// picker actions (product + title, non-terminal first). CLI
        /// `resolve_work_item_ref` keeps the flag-oriented error.
        #[worker(passthrough)]
        WorkItemRevealAmbiguous {
            selector: String,
            message: String,
            candidates: Vec<crate::WorkItemRevealChoice>,
        },
        /// Engine acknowledges a reveal request — the macOS app has
        /// switched to the kanban, scrolled the target card into view, and
        /// started its transient highlight. Carries the resolved canonical
        /// `id` so `bossctl reveal` can confirm which item was highlighted.
        #[worker(passthrough)]
        WorkItemRevealed { id: String },
        /// Reply for [`FrontendRequest::FindWorkItemsByPr`]. `matches` carries
        /// one entry per work item whose `pr_url` resolves to `pr_number`
        /// (across all kinds and products); each entry bundles the revisions
        /// in that PR's chain. An empty `matches` means no work item is bound
        /// to the PR; more than one entry means the PR number is ambiguous
        /// across repos.
        #[worker(passthrough)]
        WorkItemsByPrResult { pr_number: i64, matches: Vec<PrWorkItemMatch> },
        /// Response to a batch create (`CreateManyTasks` /
        /// `CreateManyChores`). Carries every row inserted by the batch in
        /// the order the caller submitted them. Per-item subscribers can
        /// keep treating each entry as if it had arrived via a regular
        /// `WorkItemCreated` event — the engine also publishes the usual
        /// `work_invalidated` topic event covering the full id list, so
        /// kanban consumers reload once.
        #[worker(passthrough)]
        WorkItemsCreated { items: Vec<WorkItem> },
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
        /// Snapshot of the cube workspace pool. The engine proxies
        /// `cube --json workspace list`; each entry corresponds to one
        /// workspace cube knows about, annotated (when the engine has
        /// matching state) with the execution id currently leasing it.
        #[worker(passthrough)]
        WorkspacePoolSummaryResult { workspaces: Vec<WorkspacePoolEntry> },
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
