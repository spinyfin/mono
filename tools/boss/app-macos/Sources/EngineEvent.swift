import Foundation

/// How much of a product's board one `work_invalidated` push can have
/// changed. Mirrors `boss_protocol::InvalidationClass`; the engine chooses it
/// where it publishes.
enum InvalidationClass: Equatable, Sendable {
    /// A card may have been added, removed, moved or re-wired, or the writer
    /// does not say otherwise: re-read the whole board. This is also what a
    /// push without a class (an older engine) and an unknown class mean.
    case structural
    /// Only runtime fields of the named cards changed (dispatch wait, PR poll
    /// state, merge-queue position, doc pointer): the named cards can be
    /// re-read alone.
    case runtime

    init(wire: String?) {
        self = wire == "runtime" ? .runtime : .structural
    }
}

/// One product's row sharing a short id, offered as a chat picker action.
struct WorkItemRevealChoice: Identifiable, Equatable, Sendable {
    let id: String
    let name: String
    let productName: String
    let status: String
}

/// One card of a `work_runtime_patch` reply, with the runtime the board tree
/// would have carried for it.
struct WorkRuntimePatchCard {
    let item: WorkItemPayload
    let runtime: WorkTaskRuntime
}

/// Indirect so the enum is pointer-sized. Unoptimized builds give each
/// `.case(...)` construction in the engine client's decoders its own stack slot,
/// so inline report payloads add up to frames too large for the decode thread.
indirect enum EngineEvent {
    case doneHistoryPage(WorkDoneHistoryPage, requestID: String?)
    case workRepositoryURLs(productID: String, urls: [String])
    case criticalPriorityRequests([CriticalPriorityRequest])
    case criticalPriorityResolved(String)
    case operatorDecisionSnapshot(questions: [DecisionNotification])
    case prDiffResult(diff: PRDiffSnapshot, requestID: String?)
    case prFileContentsResult(contents: PRFileContents, requestID: String?)
    case connected
    case disconnected
    /// The engine had to drop pending invalidations for this session's
    /// outbound queue while riding out a publish burst (e.g. a
    /// merge-poller sweep across many products/executions) instead of
    /// disconnecting. The socket is still up — refetch what a dropped push
    /// could have covered (coalesced and backed off, see
    /// `ChatViewModel+ResyncRefetch.swift`), silently, with no
    /// connection-lost UI.
    case resyncRequired
    /// A read-only text snapshot (or the reason there is none) of a remote
    /// worker's pane, pushed on `pane_capture.<run_id>` while subscribed.
    case workerPaneCapture(RemotePaneCapture)
    /// The conversation feed of a run whose pane shows one, and the replies to
    /// messaging or interrupting it.
    case workerConversation(WorkerConversationEvent)
    /// A coordinator-chat push published on `coordinator.chat`: completed item,
    /// streaming delta, or connection-state change (including a failed start).
    case coordinatorChatTopicEvent(CoordinatorChatTopicEvent)
    /// Reply to `FrontendRequest::CoordinatorChat` (`coordinator_chat_result`).
    case coordinatorChatResult(outcome: CoordinatorChatOutcome, requestId: String?)
    /// Reply to `FrontendRequest::RevealWorkItem` (`work_item_revealed`).
    case workItemRevealed(id: String, requestId: String?)
    /// Reply to `FrontendRequest::RevealWorkItem` when a short id still matches
    /// more than one product (`work_item_reveal_ambiguous`).
    case workItemRevealAmbiguous(selector: String, message: String, candidates: [WorkItemRevealChoice], requestId: String?)
    case workInvalidated(topic: String, productId: String?, itemIds: [String], invalidationClass: InvalidationClass = .structural, reason: String? = nil)
    /// Reply to `get_work_runtime_patch`: the named cards, and the rest of
    /// each one's revision chain, re-read without a board assembly. `absent`
    /// lists requested ids that are no longer live cards of the product.
    /// `isComplete` is false when a card in the reply could not be decoded:
    /// the consumer must not trust such a patch.
    case workRuntimePatch(productId: String, cards: [WorkRuntimePatchCard], absent: [String], isComplete: Bool, requestId: String? = nil, revision: UInt64? = nil)
    case appSessionRegistered
    case engineRequest(requestId: String, request: EngineRequestKind)
    case productsList(products: [WorkProduct])
    case projectsList(productId: String, projects: [WorkProject])
    case workTree(product: WorkProduct, projects: [WorkProject], tasks: [WorkTask], chores: [WorkTask], taskRuntimes: [WorkTaskRuntime], dependencies: [WorkItemDependency], ideas: [WorkIdea], attentionItems: [WorkAttentionItem] = [], attentionGroups: [AttentionGroup] = [], attentionMembers: [Attention] = [], plannerRuns: [PlannerRunSummary] = [], requestId: String? = nil, revision: UInt64? = nil, doneMetadata: WorkDoneMetadata = WorkDoneMetadata())
    /// The engine is running a full (cold) board build for `productId`
    /// (`board_population_progress`). `phase` is `started`, `stage` or
    /// `done`; `stage` names the current stage on `stage` events. Never a
    /// reply and never board state: it only describes the wait.
    case boardPopulationProgress(productId: String, phase: String, stage: String?, elapsedMs: Int, items: Int?, bytes: Int?)
    case workItemCreated(item: WorkItemPayload)
    /// Batch counterpart of `workItemCreated`, pushed on a product's work
    /// topic by background jobs that create many rows at once with no
    /// originating session to reply to directly (e.g. the auto-populate
    /// Populator staging a design's task breakdown — design
    /// auto-populate-project-tasks-on-design-pr-merge.md §"Surfacing").
    /// Unlike `workItemCreated`, applying this must not steal the
    /// user's current selection/filters — it's a passive data refresh.
    case workItemsCreated(items: [WorkItemPayload])
    case workItemUpdated(item: WorkItemPayload, revision: UInt64? = nil)
    case projectTasksReordered(projectId: String, taskIds: [String], requestId: String? = nil)
    case workItemDeleted(id: String)
    case prReviewTriggered(workItemId: String, prUrl: String, alreadyActive: Bool, requestId: String?)
    case boardReadFailed(requestId: String?)
    case workError(message: String, requestId: String?)
    /// The engine refused or reverted a board gesture. `code` is the
    /// machine-readable reason (`bound_pr`, `update_rejected`, …), `message`
    /// is final user-facing text, and `suggestedAction` (`add_revision`) is
    /// an optional next step. The app displays this next to the dragged card.
    case workItemRefused(id: String, code: String, message: String, suggestedAction: String?, requestId: String? = nil)
    /// A `work_item_updated` reply whose payload failed to decode. Carries
    /// the envelope request id so a pending request waiting on that reply
    /// (e.g. a project archive) can settle instead of waiting forever.
    case workItemUpdateDecodeFailed(message: String, requestId: String?)
    /// A `create_revision` the engine refused, attributed by the client to the
    /// parent card the revision was filed against.
    case revisionRefused(message: String, parentTaskID: String)
    /// A `dispatch_admission_evaluated` reply that failed to decode. `taskID`
    /// is the card whose admission check it answered, when the client knows.
    case dispatchAdmissionDecodeFailed(message: String, taskID: String?)
    /// Typed refusal of an `answer_operator_question` request (`not_found`,
    /// `conflict`, `validation_failed`). `message` is user-readable;
    /// `requestId` is the envelope id of the answer request it refuses.
    case operatorQuestionError(message: String, requestId: String?)
    case error(message: String, requestId: String? = nil)
    /// Socket-level failure (connect/send/receive). Never drives a modal:
    /// the debounced connection-lost banner is the user-facing signal.
    case transportError(message: String)
    /// A request was issued while the socket was down. Mutations are held
    /// for explicit Retry, never automatically replayed. `requestKind` is
    /// the wire `type`.
    case notConnected(requestKind: String)
    case actionNotSaved(requestKind: String)
    /// A retried batch was acknowledged (nil) or its delivery is uncertain.
    case retriedActionsStatus(message: String?)
    /// Snapshot of every allocated worker slot's live runtime state.
    /// Delivered both as a one-shot reply to
    /// `list_worker_live_states` and as a topic push on
    /// `worker.live_states` whenever any slot changes.
    case workerLiveStatesList(
        states: [WorkerLiveState],
        doingSections: [String: DoingSection] = [:],
        queuedDispatch: [String: QueuedDispatch] = [:],
        requestID: String? = nil
    )
    /// Engine reply to a `ResolveProjectDesignDoc` RPC. Carries the
    /// per-project `ProjectDesignDocState` the kanban consumes to
    /// pick the right icon affordance and open dispatch.
    case projectDesignDocResolved(output: ResolveProjectDesignDocOutput)
    /// Engine reply to `ResolveExecutionLabels`: one label per requested
    /// execution id, in request order. Names the work item (and PR) of a run
    /// the engine has already released.
    case executionLabelsResolved(labels: [ExecutionWorkLabel])
    /// Engine-owned live supplement returned by GetReviewGuideSummary.
    /// `seriesId` is the summary's series id; the app caches findings by
    /// that id so a late reply for another series cannot hide or replace
    /// the on-screen series' status line.
    case reviewGuideFindings(rootTaskId: String, seriesId: String, findings: ReviewGuideFindings?)
    /// Engine reply to `GetReviewGuideContent`. `content` is `nil` when the
    /// version id is unknown (e.g. a stale open racing a history change).
    /// `versionId` is echoed from the request — the response-identity guard.
    case reviewGuideContent(versionId: String, content: ReviewGuideVersionContent?, requestId: String? = nil)
    /// Engine reply to `RetryReviewGuide`. `alreadyRequested` is true when
    /// the idempotency token matched an existing attempt rather than
    /// creating a new one.
    case reviewGuideRetryQueued(rootTaskId: String, attempt: ReviewGuideAttempt, alreadyRequested: Bool, requestId: String? = nil)
    /// Engine refusal of `GenerateReviewGuide` for an ineligible work item.
    /// The card should already be hidden from `reviewGuideEligible`; this
    /// is the structured error for a request that raced that projection.
    case reviewGuideGenerationRefused(rootTaskId: String, reason: String, message: String, requestId: String? = nil)
    /// Engine reply to `EvaluateDispatchAdmission` — whether a work item
    /// would dispatch right now, the current dispatch-pause snapshot, and
    /// every non-overridable blocker. Drives the drag-to-Doing pause
    /// confirmation; see
    /// `docs/designs/operator-forced-dispatch-while-dispatch-is-paused.md`.
    case dispatchAdmissionEvaluated(admission: DispatchAdmission)
    /// Engine reply to `ListProductDesignDocs` — the markdown listing
    /// at HEAD of the product's repo, or the classified reason there
    /// isn't one. Consumed by the Designs tab.
    case productDesignDocsList(productID: String, state: DesignDocTreeState)
    /// Engine reply to `GetProductDesignDoc` — one document's body, or
    /// the reason it could not be read. The `(repo, path, ref)` triple
    /// is echoed so the reader pane can drop a late reply that arrived
    /// after the user moved to a different document.
    case productDesignDocContent(ref: DesignDocRef, content: DesignDocContent)
    /// Response to `list_conflict_resolutions` — the filtered set of
    /// rows for the Engine tab. Phase 5 #13/#14 of the merge-conflict
    /// design.
    case conflictResolutionsList(attempts: [WorkConflictResolution])
    /// Response to `list_ci_remediations` — the filtered set of
    /// `ci_remediations` rows for the Engine tab. Phase 11 #37 of
    /// the merge-conflict design (CI extensions).
    case ciRemediationsList(attempts: [WorkCiRemediation])
    /// Response to `list_engine_attempts`. This is the authoritative, merged
    /// Activity list; source-specific details are loaded only after selection.
    /// `requestId` is the envelope id of the originating request so a late
    /// `limit = 0` poll can be dropped instead of overwriting a newer snapshot.
    /// The engine always echoes a request id; a nil id is ignored.
    case engineAttemptsList(
        attempts: [EngineAttemptListEntry],
        backgroundWork: [BackgroundWorkItem],
        requestId: String?
    )
    /// Full conflict-resolution record loaded for a selected Activity row.
    case conflictResolution(attempt: WorkConflictResolution)
    /// Full CI-remediation record loaded for a selected Activity row.
    case ciRemediation(attempt: WorkCiRemediation)
    /// Activity-feed push: a fresh conflict-resolution attempt was
    /// created (or a `retry` reset an existing one) and a worker is
    /// about to take over. The Engine tab refreshes; the badge state
    /// is unaffected (only `succeeded` counts as a "cleared" event).
    case conflictResolutionStarted(productID: String, workItemID: String, attemptID: String, prURL: String, attempt: EngineAttemptListEntry? = nil)
    /// Activity-feed push: an attempt finished successfully. Drives the
    /// "🔧 conflict cleared" PR-card badge (Phase 5 #15) and refreshes
    /// the Engine tab.
    case conflictResolutionSucceeded(productID: String, workItemID: String, attemptID: String, prURL: String, attempt: EngineAttemptListEntry? = nil)
    /// Activity-feed push: an attempt failed terminally.
    case conflictResolutionFailed(productID: String, workItemID: String, attemptID: String, prURL: String, failureReason: String, attempt: EngineAttemptListEntry? = nil)
    /// Activity-feed push: an attempt was abandoned on purpose.
    case conflictResolutionAbandoned(productID: String, workItemID: String, attemptID: String, prURL: String, failureReason: String, attempt: EngineAttemptListEntry? = nil)
    /// Activity-feed push: a fresh CI-remediation attempt was created
    /// for an in-review PR. `attemptKind` is `"fix"` or `"retrigger"`
    /// per the engine's pre-spawn triage. Mirrors
    /// `conflictResolutionStarted` (merge-conflict-handling-in-review
    /// Phase 10 #34).
    case ciRemediationStarted(productID: String, workItemID: String, attemptID: String, prURL: String, attemptKind: String, attempt: EngineAttemptListEntry? = nil)
    /// Activity-feed push: the engine observed the parent PR back at
    /// CI clean and retired the remediation attempt. The parent has
    /// been flipped from `blocked: ci_failure` back to `in_review`.
    case ciRemediationSucceeded(productID: String, workItemID: String, attemptID: String, prURL: String, attempt: EngineAttemptListEntry? = nil)
    /// Activity-feed push: the engine cleared `blocked: ci_failure` on a
    /// task but found no active remediation attempt to retire — the prior
    /// attempt was already terminal (failed/abandoned). Distinct from
    /// `ciRemediationSucceeded`: the `ci failing` badge should be cleared
    /// but the `ci auto-fixed` badge must NOT be set.
    case ciFailureCleared(productID: String, workItemID: String, prURL: String, attempt: EngineAttemptListEntry? = nil)
    /// Activity-feed push: a CI-remediation attempt terminated in
    /// `failed`. Fired when the worker calls
    /// `boss engine ci mark-failed` or when the completion-path
    /// catch-all (`no_push_no_classification`) fires.
    case ciRemediationFailed(productID: String, workItemID: String, attemptID: String, prURL: String, failureReason: String, attempt: EngineAttemptListEntry? = nil)
    /// Activity-feed push: a CI-remediation attempt was abandoned on
    /// purpose (parent PR closed externally, manual move, etc.).
    case ciRemediationAbandoned(productID: String, workItemID: String, attemptID: String, prURL: String, failureReason: String, attempt: EngineAttemptListEntry? = nil)
    /// Activity-feed push: the engine has given up auto-fixing this
    /// PR's CI. The parent is now `blocked: ci_failure_exhausted` and
    /// the user is the next actor (typically via
    /// `boss engine ci retry <work-item-id>`).
    case ciRemediationExhausted(productID: String, workItemID: String, prURL: String, attemptsUsed: Int, budget: Int)
    /// Response to `list_feature_flags` — a snapshot of every
    /// registered engine feature flag and its current value, plus the
    /// live experiment listing (including lane holds). Drives the
    /// Feature Flags debug pane.
    case featureFlagsList(flags: [FeatureFlag], experiments: [ExperimentListEntry])
    case featureFlagCleanup(FlagCleanupPreview, requestId: String?)
    /// Echoed result of a `set_feature_flag` toggle: the engine has
    /// persisted the new value and consumer-side `is_enabled` checks
    /// will see it immediately. The debug pane uses this as the
    /// "reload confirmed" signal to render the toggle as committed.
    case featureFlagSet(name: String, enabled: Bool)
    /// Response to `get_engine_health` — a snapshot of the engine's
    /// user-visible configuration health (currently
    /// `ANTHROPIC_API_KEY` presence). Empty `issues` means healthy;
    /// any element drives the top-of-window banner and the Settings
    /// pane warning. Introduced after #699 where a missing API key
    /// silently broke summarization with no UI affordance.
    case engineHealthResult(
        apiKeyPresent: Bool,
        issues: [EngineHealthIssue],
        conditions: [EngineCondition] = [],
        conditionsEnabled: Bool = false
    )
    /// Response to `get_driver_traffic_split` / `set_driver_traffic_split`
    /// — `split` is the stored configured allocation (shares always sum
    /// to 100). `routing` is additive: older engines omit it, in which
    /// case it is empty. Effective shares are that split after quota
    /// holds, using the same allocation math.
    case driverTrafficSplitResult(
        split: DriverTrafficSplit,
        routing: DriverEffectiveRouting,
        levels: DriverTrafficLevelsStatus = .empty,
        requestId: String? = nil
    )
    case codexSolPercentage(percentage: Int)
    /// Response to `get_review_drivers` / `set_review_drivers` and live
    /// broadcasts on `review.drivers`. `current` is the persisted pair;
    /// `eligible` is the engine's sorted list of review-capable driver slugs.
    case reviewDriversResult(current: ReviewDrivers, eligible: [String])
    /// Response to `get_driver_quota_usage` — one entry per implemented
    /// driver, each either the provider's own reported figure or an explicit
    /// typed failure. Never a blank that could read as headroom.
    case driverQuotaUsageResult(snapshot: DriverQuotaSnapshot)
    /// Reply to `trunk_set_token` / `trunk_status` — whether a Trunk org
    /// API token is configured (env override or Keychain), and where it
    /// came from. Drives the Settings pane's Trunk token control and the
    /// per-product merge-mechanism token-required warning. `queueCheck` is
    /// the live `getQueue` smoke-check outcome (`nil` when no token is
    /// configured, or when there is no `trunk_queue`-mechanism product yet
    /// to probe); `note` explains which when `queueCheck` is `nil`.
    case trunkStatus(configured: Bool, source: String?, queueCheck: TrunkQueueCheck?, note: String?)
    /// Engine's live pool-size configuration, pushed immediately after
    /// `app_session_registered` so `WorkersWorkspaceModel` can configure
    /// its slot ranges before any `AttachWorkerPane` request arrives.
    /// This is the single source of truth: the engine's runtime config
    /// drives the app's capacity check so they can never drift out of sync.
    /// `coordinatorModel` is the engine's requested model for coordinator
    /// creation. A live coordinator with a different model or effort is
    /// preserved until its destructive replacement is explicitly confirmed.
    case enginePoolConfig(
        workerSlots: Int,
        automationSlots: Int,
        reviewSlots: Int,
        coordinatorModel: String,
        coordinatorEffort: String? = nil,
        coordinators: CoordinatorsConfigSnapshot? = nil
    )
    /// Response to `get_settings` — snapshot of every per-installation
    /// setting and its current value. Drives the Settings window.
    case settingsList(
        settings: [EngineSetting],
        stringSettings: [EngineStringSetting] = [],
        intSettings: [EngineIntSetting] = [],
        coordinators: CoordinatorsConfigSnapshot? = nil
    )
    /// Echoed result of a `set_setting` toggle, selection, or integer change:
    /// the engine has persisted the new value. The Settings window uses this
    /// as the "saved" signal.
    case settingSet(
        key: String,
        enabled: Bool,
        value: String? = nil,
        intValue: Int64? = nil,
        coordinators: CoordinatorsConfigSnapshot? = nil,
        requestId: String? = nil
    )
    /// Response to `get_offsite_backup` and `set_offsite_backup` — the
    /// persisted `[backup.offsite]` configuration.
    case offsiteBackupSettings(OffsiteBackupSettings, requestId: String? = nil)
    /// Response to `list_hosts` — all registered hosts with capabilities.
    case hostsList(hosts: [EngineHost])
    /// Response to `add_host` or `get_host` — one host with capabilities.
    case hostResult(host: EngineHost)
    /// Response to `set_host_enabled`, `add_host_tag`, or `remove_host_tag`.
    case hostUpdated(host: EngineHost)
    /// Response to `remove_host` — the named host was deleted.
    case hostRemoved(id: String)
    /// Response to `metrics_list_live` — bulk snapshot of every
    /// registered engine counter and gauge, sorted by name. Drives the
    /// Metrics debug pane's initial load and its polling timer.
    case metricsListLiveResult(entries: [EngineMetric])
    /// Reply to `get_token_usage_rows`. `requestId` is the envelope id so
    /// a stale generation can be dropped after a toolbar change.
    case tokenUsageRows(report: TokenUsageRowsReport, requestId: String?)
    /// Reply to `get_token_usage_series`; same request-id rule as the rows reply.
    case tokenUsageSeries(report: TokenUsageSeriesReport, requestId: String?)
    /// Reply to `get_token_usage_stage_breakdown`; same request-id rule as the rows reply.
    case tokenUsageStageBreakdown(report: TokenUsageStageBreakdownReport, requestId: String?)
    /// Reply to `get_experiment_outcomes`; same request-id rule as the rows reply.
    case experimentOutcomesReport(report: ExperimentOutcomesReport, requestId: String?)
    /// Reply to `get_review_yield_report`; same request-id rule as the rows reply.
    case reviewYieldReport(report: ReviewYieldReport, requestId: String?)
    /// Reply to `get_finding_disposition_report`; same request-id rule as the rows reply.
    case findingDispositionReport(report: FindingDispositionReport, requestId: String?)
    /// Reply to `get_sol_comparison_report`; same request-id rule as the rows reply.
    case solComparisonReport(report: SolComparisonReport, requestId: String?)
    /// Reply to `get_top_cost_consumers`; same request-id rule as the rows reply.
    case topCostConsumers(report: TopCostReport, requestId: String?)
    /// Reply to `get_work_item_cost_report`; same request-id rule as the rows reply.
    case workItemCostReport(report: TaskCostReport, requestId: String?)
    /// Reply to `list_route_decisions`.
    case routeDecisions(decisions: [RouteDecision], requestId: String?)
    /// Reply to `get_router_state`.
    case routerState(report: RouterStateReport, requestId: String?)
    /// Reply to `get_execution_route_decisions`.
    case executionRouteDecisions(executionId: String, decisions: [RouteDecision], requestId: String?)
    case workItemHistory(history: WorkItemHistory, requestId: String?)
    /// Reply to `get_activity_feed`: one newest-first page.
    case activityFeed(page: ActivityFeedPage, requestId: String?)
    /// Response to `list_attention_items_for_work_item` — open and
    /// resolved attention items for a given product/work-item id.
    case attentionItemsForWorkItemList(workItemID: String, items: [WorkAttentionItem])
    /// Live push: a worker filed a new attention item (e.g. a
    /// `[deferred-scope]` marker). Consumers filter on `item.kind`.
    case attentionItemCreated(item: WorkAttentionItem)
    /// Response to `accept_deferred_scope_attention`, also pushed live on
    /// the owning product's work-tree topic.
    case attentionItemUpdated(item: WorkAttentionItem)
    /// Response to `create_task_from_deferred_scope_attention`, also
    /// pushed live on the owning product's work-tree topic. `task` is the
    /// followup filed from the deferred-scope marker.
    case attentionItemConverted(item: WorkAttentionItem, task: WorkTask)
    /// Response to `list_deferred_scope_attentions` — every open
    /// `deferred_scope` item across a product, paired with the id of the
    /// work item whose execution recorded it. Backs the kanban
    /// review-lane card affordance.
    case deferredScopeAttentionsList(productID: String, items: [DeferredScopeAttention])
    /// Response to `list_planner_runs` — every `planner_runs` audit row
    /// for the project, newest first. Drives the Planner review/release/
    /// undo surface (design auto-populate-project-tasks-on-design-pr-merge.md
    /// task 10).
    case plannerRunsList(projectID: String, runs: [PlannerRun])
    /// Response to `release_project` — the engine flipped `autostart =
    /// true` on every task in `runID`'s staged batch; dispatch begins on
    /// the next reconcile pass.
    case releaseProjectResult(projectID: String, runID: String, released: Int)
    /// Response to `unpopulate_project` — `deleted` carries the ids of
    /// tasks soft-deleted; `preserved` carries tasks that already had an
    /// execution (released and dispatched) and were left alone.
    case unpopulateProjectResult(
        projectID: String,
        runID: String,
        deleted: [String],
        preserved: [UnpopulatePreservedTask]
    )
    /// Response to `open_review_terminal` — the engine has leased a
    /// workspace, fetched the PR branch, and created a new jj commit
    /// atop `<branch>@origin`. The app should open a Ghostty terminal
    /// window rooted at `workspacePath`.
    case reviewTerminalReady(workItemID: String, workspacePath: String, leaseID: String, requestID: String?)
    case reviewTerminalProgress(workItemID: String, step: String, status: String, elapsedMS: UInt64, error: String?, requestID: String?)
    /// Response to `open_live_workspace_terminal` — the work item's live
    /// execution already holds a leased cube workspace at `workspacePath`.
    /// The app should open a Ghostty terminal window rooted there; there
    /// is no lease to release when the window closes.
    case liveWorkspaceTerminalReady(workItemID: String, workspacePath: String, requestID: String?)
    /// No merge initiated; these open revisions must be acknowledged before merging.
    case mergeConfirmationRequired(workItemID: String, requestID: String?, revisions: [OpenMergeRevision])
    /// Response to the merge request: a neutral acknowledgement of the current
    /// merge status, not necessarily a new submission. Values from the engine's
    /// MergeAction::as_str are: "merge_requested" (GitHub accepted the request),
    /// "trunk_enqueued" (submitted to Trunk), "trunk_already_enqueued" (already
    /// live in Trunk; no resubmission), "resolving_conflicts" (conflict resolution
    /// requested), "merge_request_recorded" (a standing request is retained,
    /// including a failed or conflict-superseded intent), "already_merged",
    /// "rebasing_onto_base", "rebase_waiting_for_checks", and "merge_in_progress".
    /// The last three report preparation already underway or waiting on checks.
    case mergeWhenReadyAccepted(workItemID: String, requestID: String?, prURL: String, action: String)
    /// GitHub OAuth auth-state push (OAuth device-flow design §4).
    /// Delivered both as the immediate reply to a `git_hub_auth_*`
    /// request and proactively on the `github.auth` topic as the
    /// engine's device-flow poll loop advances. The DTO is display-safe;
    /// the token and private device code never appear in it.
    case gitHubAuthState(state: GitHubAuthState)
    /// Response to `list_executions` — all historical execution rows for
    /// one task, newest-first. Drives the transcript viewer's left pane.
    case executionsList(taskId: String, executions: [ExecutionVM])
    /// Response to `list_attachments_for_work_item` — every screenshot for
    /// one task (and, when the request asked for the chain, every revision
    /// task in it too), newest first. Drives the screenshot viewer.
    case attachmentsList(taskId: String, attachments: [AttachmentVM])
    /// Reply to `execution_transcript` — the rendered, lazily-displayable
    /// segments for one execution plus live/complete flags. Drives the
    /// transcript viewer's right pane (transcript-viewer.md task 4).
    case executionTranscriptResult(
        executionId: String,
        runId: String? = nil,
        segments: [TranscriptSegmentVM],
        isLive: Bool,
        complete: Bool
    )
    /// Reply to `execution_transcript` when the transcript file is absent
    /// (rotated, GC'd, or never recorded). `reason` is human-readable and
    /// surfaced as a "transcript unavailable" state, never an error.
    case executionTranscriptUnavailable(executionId: String, runId: String? = nil, reason: String)
    // MARK: Automation events
    /// Response to `list_automations` — all automations for a product.
    /// `openTaskCounts` maps automation id → open-task count, batched inline.
    case automationsList(productID: String, automations: [AppAutomation], openTaskCounts: [String: Int], lastRuns: [String: AppAutomationRun] = [:])
    /// Response to `create_automation` — the newly created automation.
    case automationCreated(automation: AppAutomation, openTaskCount: Int? = nil, lastRun: AppAutomationRun? = nil)
    /// Response to `get_automation` — a single automation row.
    case automationResult(automation: AppAutomation, openTaskCount: Int? = nil, lastRun: AppAutomationRun? = nil)
    /// Response to `update_automation`, `enable_automation`, or `disable_automation`.
    case automationUpdated(automation: AppAutomation, openTaskCount: Int? = nil, lastRun: AppAutomationRun? = nil)
    /// Response to `delete_automation` — the id of the deleted row.
    case automationDeleted(automationID: String)
    /// Response to `list_automation_runs` — the run history for one automation.
    case automationRunsList(automationID: String, runs: [AppAutomationRun])
    // MARK: Idea events
    /// Response to `create_idea`.
    case ideaCreated(idea: WorkIdea)
    /// Response to `update_idea`.
    case ideaUpdated(idea: WorkIdea)
    // MARK: Editorial controls events
    /// Response to `list_editorial_actions` — audit rows for a product,
    /// ordered freshest-first.
    case editorialActionsList(productID: String, actions: [EditorialAction])
    // MARK: Attention events (attentions.md — Notifications toolbar + window)
    /// Reply to `list_attention_groups` — the groups for a product plus
    /// every group's member rows (flattened; bucketed client-side by
    /// `Attention.groupID`).
    case attentionGroupsList(productID: String, groups: [AttentionGroup], members: [Attention])
    /// Reply to `get_attention_group` — one group plus its members.
    case attentionGroupResult(group: AttentionGroup, members: [Attention])
    /// Reply to `create_attention`; also pushed live on the owning
    /// product's work-tree topic when the engine creates an attention.
    case attentionCreated(attention: Attention, group: AttentionGroup)
    /// Pushed (and returned) whenever a group's state or a member's
    /// answer-state changes — e.g. after `answer_attention` /
    /// `dismiss_attention`. Carries the group's refreshed members.
    /// `requestId` is the envelope id of *this* client's matching reply;
    /// a broadcast from another session leaves it `nil`.
    case attentionGroupUpdated(group: AttentionGroup, members: [Attention], requestId: String? = nil)
    /// Pushed after `action_attention_group` succeeds: the now-`actioned`
    /// group, its terminal members, and the produced-artifact ref.
    /// `requestId` is the envelope id of *this* client's matching reply;
    /// a broadcast from another session leaves it `nil`.
    case attentionGroupActioned(group: AttentionGroup, members: [Attention], requestId: String? = nil)
    /// Reply to `list_attention_merges` — the `attention_merges` provenance
    /// rows folded into one canonical `Attention`, chronological.
    case attentionMergesList(attentionID: String, merges: [AttentionMerge])
    // MARK: Editorial controls events
    /// Response to `evaluate_editorial_rules` — the outcome of running the
    /// product's rules against the supplied body + optional title.
    /// `decision` is `"allow"`, `"rewrite"`, or `"deny"`.
    /// `findings` lists human-readable descriptions of every triggered rule.
    /// `rewrittenBody` is present when `decision == "rewrite"`.
    case editorialRulesEvaluated(
        productID: String,
        decision: String,
        findings: [String],
        rewrittenBody: String?
    )
    // MARK: Comments in the markdown viewer (P529 Phase 2)
    /// Reply to `comments_create` / `comments_dismiss` / `comments_set_status`
    /// / `comments_update_anchor` — the single-comment `comment_result` echo of
    /// the persisted `WorkComment` row.
    case commentResult(comment: WorkComment, requestId: String?)
    /// Reply to `comments_list` — each comment with its thread entries and the
    /// answer-agent-running flag, for the artifact.
    case commentsList(artifactKind: String, artifactId: String, comments: [CommentWithThread])
    /// Reply to `comments_resolve` (wire type `comments_resolved`) — each active
    /// comment paired with its anchor [`CommentResolution`] against the supplied
    /// plain-text projection.
    case commentsResolved(artifactKind: String, artifactId: String, comments: [ResolvedComment])
    /// Reply to `comments_banner_state` — a read-only `[Revise]`-banner summary
    /// for the artifact.
    case commentsBannerState(artifactKind: String, artifactId: String, state: CommentsBannerState)
    /// Reply to `comments_revise_doc`. Correlated to its issuing request by
    /// the envelope `requestId` so errors, reconnects, and discards never
    /// shift replies onto another artifact's layer.
    case commentsReviseDocResult(outcome: ReviseDocOutcome, requestId: String? = nil)
    // MARK: Background coordinator gatekeeper digest
    /// Reply to `get_gatekeeper_digest`: recent gatekeeper events with their
    /// recorded actions plus the rolling background-coordinator notes.
    case gatekeeperDigest(digest: GatekeeperDigest, requestId: String? = nil)
    /// Reply to `get_gatekeeper_event`: one event with its recorded actions.
    case gatekeeperEvent(detail: GatekeeperEventDetail, requestId: String? = nil)
    /// Typed refusal for a gatekeeper request (`gatekeeper_rejected`).
    case gatekeeperRejected(eventId: String?, reason: String, message: String, requestId: String? = nil)
}
