import Foundation

extension EngineClient {
    /// Returns the request id, so a failure reply can be matched to it.
    @discardableResult
    func sendListProducts() -> String? {
        sendLine(["type": "list_products"], queueIfDisconnected: true)
    }

    /// Ask the engine for the current live runtime snapshot of every
    /// allocated worker slot. Pair this with a subscription to the
    /// `worker.live_states` topic to keep up to date in real time.
    func sendListWorkerLiveStates() {
        sendLine(["type": "list_worker_live_states"], queueIfDisconnected: true)
    }

    /// Report which product the work board's chooser is now set to, so
    /// the engine — not app-local view state — is the system of record
    /// for the current selection. `productId` is nil when nothing is
    /// selected.
    ///
    /// This exists so `bossctl selected-product` has something to read.
    /// Short IDs (`T<n>`) are scoped per product, and until this report
    /// existed the engine had no idea which product was on screen, so a
    /// coordinator resolving a short ID had to guess — and a wrong guess
    /// resolves *successfully*, to the wrong work item.
    ///
    /// Fire-and-forget: the engine's `selected_product_reported` ack
    /// carries nothing the app acts on, and the app ignores it. Sent on
    /// every selection change and once per app-session registration, so
    /// a restarted engine relearns the selection rather than persisting
    /// it.
    func sendReportSelectedProduct(productId: String?) {
        var line: [String: Any] = ["type": "report_selected_product"]
        if let productId {
            line["product_id"] = productId
        }
        sendLine(line)
    }

    /// Report whether the coordinator chat composer currently has an unsent
    /// draft (`true`) or is empty (`false`). Fire-and-forget; the engine
    /// holds this in memory for the registered app session and treats an
    /// unreported state as not idle.
    func sendReportCoordinatorDraftState(hasDraft: Bool) {
        sendLine([
            "type": "report_coordinator_draft_state",
            "has_draft": hasDraft,
        ])
    }

    /// Ask the engine for the per-installation settings snapshot.
    /// Used by the Settings window on appear so the rendered state
    /// reflects what the engine has persisted.
    func sendGetSettings() {
        sendLine(["type": "get_settings"], queueIfDisconnected: true)
    }

    /// Ask the engine for the current driver traffic split — how eligible,
    /// `standard`-reasoning implementation work is allocated between the
    /// `grok`, `claude`, `codex`, `agy`, `agy-3p`, `kiro`, and `bedrock` drivers. Replies with
    /// `driver_traffic_split_result`.
    func sendGetDriverTrafficSplit() {
        sendLine(["type": "get_driver_traffic_split"], queueIfDisconnected: true)
    }

    func sendGetCodexSolPercentage() {
        sendLine(["type": "get_codex_sol_percentage"], queueIfDisconnected: true)
    }

    func sendSetBedrockMaxWorkers(_ maxWorkers: Int) {
        sendLine(["type": "set_bedrock_max_workers", "max_workers": maxWorkers])
    }

    func sendSetOpenRouterMaxWorkers(_ maxWorkers: Int) {
        sendLine(["type": "set_open_router_max_workers", "max_workers": maxWorkers])
    }

    func sendSetCodexSolPercentage(_ percentage: Int) {
        sendLine(["type": "set_codex_sol_percentage", "percentage": percentage])
    }

    /// Ask the engine for the configured pre-merge two-driver code-review pair
    /// and eligible review-capable drivers. Replies with `review_drivers_result`.
    func sendGetReviewDrivers() {
        sendLine(["type": "get_review_drivers"], queueIfDisconnected: true)
    }

    /// Persist two distinct eligible review-capable drivers for newly
    /// dispatched pre-merge batches. Running batches keep their persisted
    /// members. Replies with `review_drivers_result` and publishes on
    /// `review.drivers`. Returns the envelope request id, including when
    /// the write is retained for Retry while disconnected, so a later
    /// `work_error` can roll the Settings pair back.
    @discardableResult
    func sendSetReviewDrivers(_ pair: ReviewDrivers) -> String? {
        sendLine([
            "type": "set_review_drivers",
            "drivers": [
                "drivers": pair.drivers,
            ],
        ], returnRetainedRequestId: true)
    }

    /// Set the driver traffic split. The shares must sum to exactly
    /// 100; the engine rejects anything else with a `work_error` rather
    /// than repairing it, so callers must send a split built by
    /// `DriverTrafficSplit.adjusting(_:to:)`, which preserves that
    /// invariant by construction. 0% is off for allocated work. Shares are
    /// persisted to `state.db` and rechecked for queued launches. Running
    /// workers retain their saved routing. Replies with
    /// `driver_traffic_split_result`.
    func sendSetDriverTrafficSplit(_ split: DriverTrafficSplit) {
        sendLine([
            "type": "set_driver_traffic_split",
            "split": [
                "grok": split.grok,
                "claude": split.claude,
                "codex": split.codex,
                "agy": split.agy,
                "agy-3p": split.agy3p,
                "kiro": split.kiro,
                "bedrock": split.bedrock,
                // The engine reads a missing share as 0, so every write names it.
                "openrouter": split.openrouter,
            ],
        ])
    }

    /// Persist one driver's Off / A little / Normal / A lot level. The engine
    /// converts the full set into percentages. Replies with
    /// `driver_traffic_split_result`. Returns the envelope request id so a
    /// `work_error` (last driver on set to Off) can clear the in-flight set.
    @discardableResult
    func sendSetDriverTrafficLevel(driver: DriverSlug, level: DriverTrafficLevel) -> String? {
        sendLine([
            "type": "set_driver_traffic_level",
            "driver": driver.rawValue,
            "level": level.rawValue,
        ], returnRetainedRequestId: true)
    }

    /// Hover/focus preview of one driver's level. Side-effect-free; the engine
    /// does not persist. Replies with `driver_traffic_split_result` and
    /// `preview: true`. Returns the envelope request id so a late reply for a
    /// different hover can be ignored.
    @discardableResult
    func sendPreviewDriverTrafficLevel(driver: DriverSlug, level: DriverTrafficLevel) -> String? {
        sendLine([
            "type": "preview_driver_traffic_level",
            "driver": driver.rawValue,
            "level": level.rawValue,
        ], returnRetainedRequestId: true)
    }

    /// Set the monthly Bedrock dollar limit in whole US dollars (`0` blocks
    /// all new Bedrock launches; there is no unlimited value). Replies with
    /// `driver_traffic_split_result`.
    func sendSetBedrockMonthlyBudget(limitUsd: Int) {
        sendLine([
            "type": "set_bedrock_monthly_budget",
            "limit_usd": limitUsd,
        ])
    }

    /// Set the weekly OpenRouter dollar limit in whole US dollars (`0` blocks
    /// all new OpenRouter launches; there is no unlimited value). Replies with
    /// `driver_traffic_split_result`.
    func sendSetOpenRouterWeeklyBudget(limitUsd: Int) {
        sendLine([
            "type": "set_open_router_weekly_budget",
            "limit_usd": limitUsd,
        ])
    }

    /// Ask the engine for the per-driver provider quota snapshot — what
    /// each driver's own provider reports the maintainer has consumed of the
    /// current subscription window.
    ///
    /// Cheap by default: the engine serves its cache unless the cache has
    /// aged past its TTL, so opening Settings does not fan out a round of
    /// provider calls every time. Pass `refresh: true` only for an explicit
    /// refresh; the engine still enforces a floor between cycles
    /// and reports a declined refresh as `refresh_throttled` rather than as
    /// an error. Replies with `driver_quota_usage_result`.
    func sendGetDriverQuotaUsage(refresh: Bool = false, driver: String? = nil) {
        var request: [String: Any] = ["type": "get_driver_quota_usage", "refresh": refresh]
        if let driver { request["driver"] = driver }
        sendLine(request, queueIfDisconnected: true)
    }

    /// Ask the engine for its user-visible configuration health.
    /// Called once at session-start (after `connected`) so the
    /// top-of-window banner surfaces a missing `ANTHROPIC_API_KEY`
    /// before the user notices summaries never appear (#699). Cheap
    /// — the engine just reads `Option::is_some` on the agent-config
    /// key; no IO.
    func sendGetEngineHealth() {
        sendLine(["type": "get_engine_health"], queueIfDisconnected: true)
    }

    /// Ask the engine for its pool sizes and coordinator model. Replies with
    /// `engine_pool_config`, the same event it pushes at session
    /// registration; used on `resync_required` because that push is
    /// uncorrelated and can be evicted.
    func sendGetEnginePoolConfig() {
        sendLine(["type": "get_engine_pool_config"], queueIfDisconnected: true)
    }

    /// Pause or resume global dispatch — the same `SetDispatchPaused`
    /// RPC `bossctl dispatch resume` drives. Replies with
    /// `FrontendEvent::DispatchStateResult`; the caller re-polls
    /// engine health afterward to clear the paused banner.
    func sendSetDispatchPaused(paused: Bool) {
        sendLine(["type": "set_dispatch_paused", "paused": paused])
    }

    /// Pause or resume the automation scheduler — the same
    /// `SetAutomationPaused` RPC `bossctl automation pause` /
    /// `bossctl automation resume` drive. `reason` is required when
    /// `paused` is true (the engine rejects an empty/missing reason);
    /// omitted when resuming. The engine replies with
    /// `automation_state_result` and broadcasts a fresh health report.
    func sendSetAutomationPaused(paused: Bool, reason: String? = nil) {
        var line: [String: Any] = [
            "type": "set_automation_paused",
            "paused": paused,
        ]
        if let reason {
            line["reason"] = reason
        }
        sendLine(line)
    }

    /// Set one per-installation boolean setting. Engine persists to
    /// `settings.toml` and replies with `setting_set` once the
    /// in-memory store is updated.
    func sendSetSetting(key: String, enabled: Bool) {
        sendLine([
            "type": "set_setting",
            "key": key,
            "enabled": enabled,
        ])
    }

    /// Set one per-installation string/selection setting. Engine validates
    /// before mutating or persisting `settings.toml` and replies with
    /// `setting_set` on success or `work_error` (carrying the same request ID)
    /// on rejection.
    @discardableResult
    func sendSetStringSetting(key: String, value: String) -> String? {
        sendLine([
            "type": "set_setting",
            "key": key,
            "value": value,
        ])
    }

    /// Set one per-installation integer setting. Engine validates against
    /// `[min, max]` before mutating or persisting `settings.toml` and replies
    /// with `setting_set` on success or `work_error` (carrying the same
    /// request ID) on rejection.
    @discardableResult
    func sendSetIntSetting(key: String, value: Int64) -> String? {
        sendLine([
            "type": "set_setting",
            "key": key,
            "int_value": NSNumber(value: value),
        ])
    }

    /// Fetch the persisted off-machine backup configuration.
    @discardableResult
    func sendGetOffsiteBackup() -> String? {
        sendLine(["type": "get_offsite_backup"], queueIfDisconnected: true)
    }

    /// Replace the off-machine backup configuration. The engine validates,
    /// persists to `settings.toml`, and replies with
    /// `offsite_backup_settings`; each finished snapshot uses the current settings.
    func sendSetOffsiteBackup(_ settings: OffsiteBackupSettings) -> String? {
        var line: [String: Any] = [
            "type": "set_offsite_backup",
            "enabled": settings.enabled,
            "keep_hourly": settings.keepHourly,
            "keep_daily": settings.keepDaily,
        ]
        if let destination = settings.destination {
            line["destination"] = destination
        }
        return sendLine(line)
    }

    /// Fetch the full host registry (including `local`).
    func sendListHosts() {
        sendLine(["type": "list_hosts"], queueIfDisconnected: true)
    }

    /// Fetch one host by id.
    func sendGetHost(id: String) {
        sendLine(["type": "get_host", "id": id], queueIfDisconnected: true)
    }

    /// Register a new SSH remote host. The engine pushes the wrapper
    /// script and replies with `host_result` (enabled) or `host_result`
    /// with `enabled = false` and `last_error_text` set (push failed).
    func sendAddHost(id: String, sshTarget: String, poolSize: Int = 1, tags: [String] = []) {
        sendLine([
            "type": "add_host",
            "id": id,
            "ssh_target": sshTarget,
            "pool_size": poolSize,
            "tags": tags,
        ])
    }

    /// Enable or disable a registered host.
    func sendSetHostEnabled(id: String, enabled: Bool) {
        sendLine([
            "type": "set_host_enabled",
            "id": id,
            "enabled": enabled,
        ])
    }

    /// Deregister a remote host. Fails for the built-in `local` host.
    func sendRemoveHost(id: String) {
        sendLine(["type": "remove_host", "id": id])
    }

    /// Add a user-defined capability tag to a host.
    func sendAddHostTag(hostId: String, tag: String) {
        sendLine(["type": "add_host_tag", "host_id": hostId, "tag": tag])
    }

    /// Remove a user-defined capability tag from a host.
    func sendRemoveHostTag(hostId: String, tag: String) {
        sendLine(["type": "remove_host_tag", "host_id": hostId, "tag": tag])
    }

    /// Ask the engine for a live snapshot of every registered metric.
    /// Used by the Metrics debug pane on appear and on its 5-second
    /// polling timer so values refresh without a manual reload.
    func sendMetricsListLive() {
        sendLine(["type": "metrics_list_live"], queueIfDisconnected: true)
    }

    /// Run-grain token usage for a time window. The engine returns the
    /// task → execution → run tree with every figure already computed.
    /// Never queued while disconnected: the window re-requests with fresh
    /// timestamps on reconnect instead of piling up stale window scans.
    @discardableResult
    func sendGetTokenUsageRows(_ query: TokenUsageQuery) -> String? {
        let filters: [[String: Any]] = query.filters.map { filter in
            ["dimension": filter.dimension.rawValue, "values": filter.values]
        }
        var payload: [String: Any] = [
            "type": "get_token_usage_rows",
            "time_zone": TimeZone.current.identifier,
            "since_epoch_s": query.sinceEpochS,
            "until_epoch_s": query.untilEpochS,
            "filters": filters,
            "group_by": query.groupBy.map(\.rawValue),
            "roll_up_revisions": query.rollUpRevisions,
            "estimate_usd": query.estimateUsd,
        ]
        if let experiment = query.experiment, !experiment.isEmpty {
            payload["experiment"] = experiment
        }
        if let page = query.page {
            payload["page"] = page.wireValue
        }
        return sendLine(payload, queueIfDisconnected: false, reportIfDisconnected: false)
    }

    /// Bucketed token usage with engine-computed normalizers for the Token
    /// Usage window's Over time tab. Like the rows request it is never queued
    /// while disconnected.
    @discardableResult
    func sendGetTokenUsageSeries(_ query: TokenUsageSeriesQuery) -> String? {
        let filters: [[String: Any]] = query.filters.map { filter in
            ["dimension": filter.dimension.rawValue, "values": filter.values]
        }
        var payload: [String: Any] = [
            "type": "get_token_usage_series",
            "time_zone": TimeZone.current.identifier,
            "since_epoch_s": query.sinceEpochS,
            "until_epoch_s": query.untilEpochS,
            "filters": filters,
            "estimate_usd": query.estimateUsd,
        ]
        if let groupBy = query.groupBy {
            payload["group_by"] = groupBy.rawValue
        }
        if let experiment = query.experiment, !experiment.isEmpty {
            payload["experiment"] = experiment
        }
        return sendLine(payload, queueIfDisconnected: false, reportIfDisconnected: false)
    }

    /// Per-stage, per-driver token usage for the Token Usage window's By stage
    /// tab. Never queued while disconnected.
    @discardableResult
    func sendGetTokenUsageStageBreakdown(_ query: TokenUsageQuery) -> String? {
        let payload: [String: Any] = [
            "type": "get_token_usage_stage_breakdown",
            "since_epoch_s": query.sinceEpochS,
            "until_epoch_s": query.untilEpochS,
            "estimate_usd": query.estimateUsd,
        ]
        return sendLine(payload, queueIfDisconnected: false, reportIfDisconnected: false)
    }

    /// PR-family outcomes per experiment arm plus the listing of registered
    /// experiments and their flag states. Never queued while disconnected.
    @discardableResult
    func sendGetExperimentOutcomes(_ query: ExperimentOutcomesQuery) -> String? {
        var payload: [String: Any] = ["type": "get_experiment_outcomes"]
        if let experiment = query.experiment, !experiment.isEmpty {
            payload["experiment"] = experiment
        }
        if let sinceEpochS = query.sinceEpochS {
            payload["since_epoch_s"] = sinceEpochS
        }
        if let untilEpochS = query.untilEpochS {
            payload["until_epoch_s"] = untilEpochS
        }
        if query.reachedStage {
            payload["reached_stage"] = true
        }
        return sendLine(payload, queueIfDisconnected: false, reportIfDisconnected: false)
    }

    func sendGetReviewYield(since: Int64, until: Int64, experiment: String?) -> String? {
        var payload: [String: Any] = ["type": "get_review_yield_report", "since_epoch_s": since, "until_epoch_s": until]
        if let experiment { payload["experiment"] = experiment }
        return sendLine(payload, queueIfDisconnected: false, reportIfDisconnected: false)
    }

    func sendGetFindingRejections(since: Int64, until: Int64, product: String?) -> String? {
        var filter: [String: Any] = ["since_epoch_secs": since, "until_epoch_secs": until]
        if let product { filter["product_id"] = product }
        return sendLine(["type": "get_finding_disposition_report", "filter": filter], queueIfDisconnected: false, reportIfDisconnected: false)
    }

    /// Sol vs Astra PR-family comparison (`boss cost sol`). Never queued while
    /// disconnected.
    @discardableResult
    func sendGetSolComparisonReport(since: Int64? = nil, until: Int64? = nil) -> String? {
        var payload: [String: Any] = ["type": "get_sol_comparison_report"]
        if let since { payload["since_epoch_s"] = since }
        if let until { payload["until_epoch_s"] = until }
        return sendLine(payload, queueIfDisconnected: false, reportIfDisconnected: false)
    }

    /// The highest-token runs in a window, for the Token Usage window's Top
    /// runs tab. Like the other usage requests it is never queued while
    /// disconnected.
    @discardableResult
    func sendGetTopCostConsumers(_ query: TopCostQuery) -> String? {
        let payload: [String: Any] = [
            "type": "get_top_cost_consumers",
            "since_epoch_s": query.sinceEpochS,
            "until_epoch_s": query.untilEpochS,
            "limit": query.limit,
            "estimate_usd": query.estimateUsd,
        ]
        return sendLine(payload, queueIfDisconnected: false, reportIfDisconnected: false)
    }

    /// Stored routing decisions for the Token Usage Routing tab. Never queued
    /// while disconnected; the tab re-requests on reconnect.
    @discardableResult
    func sendListRouteDecisions(_ filter: RouteDecisionFilter) -> String? {
        var payload: [String: Any] = ["type": "list_route_decisions"]
        for (key, value) in filter.wireValue {
            payload[key] = value
        }
        return sendLine(payload, queueIfDisconnected: false, reportIfDisconnected: false)
    }

    /// Read-only router state for the Token Usage Capacity tab: switch,
    /// health, allowances, windows and single-driver classes. Never queued
    /// while disconnected; the tab re-requests on reconnect.
    @discardableResult
    func sendGetRouterState() -> String? {
        sendLine(
            ["type": "get_router_state"],
            queueIfDisconnected: false,
            reportIfDisconnected: false
        )
    }

    /// Stored routing decisions for one execution. Never queued while
    /// disconnected; the work-item section re-requests on reconnect.
    @discardableResult
    func sendGetExecutionRouteDecisions(executionId: String) -> String? {
        sendLine(
            ["type": "get_execution_route_decisions", "execution_id": executionId],
            queueIfDisconnected: false,
            reportIfDisconnected: false
        )
    }

    /// One work item's lifetime cost with its revisions rolled up. Never queued
    /// while disconnected; the section re-requests on reconnect.
    @discardableResult
    func sendGetWorkItemCostReport(workItemId: String, estimateUsd: Bool) -> String? {
        let payload: [String: Any] = [
            "type": "get_work_item_cost_report",
            "work_item_id": workItemId,
            "estimate_usd": estimateUsd,
            "include_revisions": true,
        ]
        return sendLine(payload, queueIfDisconnected: false, reportIfDisconnected: false)
    }

    /// Signal the engine that the Boss app window just became active.
    /// The engine schedules an immediate pass of every PR-state reconciler
    /// so the kanban reflects upstream GitHub changes (merged PRs, new
    /// review decisions, check-status updates) without waiting for the
    /// next periodic tick. Engine-side quiescing (15 s window) prevents
    /// repeated GitHub API calls on rapid focus-toggle events.
    func sendKickPrReconcilers() {
        sendLine(["type": "kick_pr_reconcilers"])
    }

    /// Ask the engine for the registered feature-flag set. Used by
    /// the Feature Flags debug pane on appear and after every toggle
    /// so the rendered state matches what the engine persisted.
    func sendListFeatureFlags() {
        sendLine(["type": "list_feature_flags"], queueIfDisconnected: true)
    }

    /// Toggle one feature flag. Engine persists to
    /// `feature-flags.toml`, updates the in-memory store, and replies
    /// with `feature_flag_set` once consumer-side `is_enabled` calls
    /// see the new value.
    @discardableResult
    func sendSetFeatureFlag(name: String, enabled: Bool) -> String? {
        sendLine([
            "type": "set_feature_flag",
            "name": name,
            "enabled": enabled,
        ])
    }

    /// Clear one feature flag's stored override so it reads the registry
    /// default again. Engine replies with `feature_flag_set` carrying the
    /// effective value now in force. Used by Resume GitHub, matching
    /// `bossctl github resume`.
    @discardableResult
    func sendUnsetFeatureFlag(name: String) -> String? {
        sendLine([
            "type": "unset_feature_flag",
            "name": name,
        ])
    }

    /// Report the capability IDs compiled into this build to the
    /// engine, with the transport's own capability. The engine interleaves
    /// large frames only for a connection that has sent this, so the client
    /// also repeats the last report as soon as a socket opens, ahead of any
    /// queued read. The engine replies with `feature_flags_list` so
    /// the flag pane immediately reflects `capability_present`.
    func sendRegisterCapabilities(capabilityIds: [String]) {
        reportedCapabilities.withLock { $0 = capabilityIds }
        sendLine(Self.registerCapabilitiesPayload(capabilityIds))
    }

    static func registerCapabilitiesPayload(_ capabilityIds: [String]) -> [String: Any] {
        [
            "type": "register_capabilities",
            "capability_ids": capabilityIds + [InterleavedFrameReader.capability],
        ]
    }

    func sendSubscribe(topics: [String]) {
        sendLine([
            "type": "subscribe",
            "topics": topics,
        ])
    }

    /// Queue `text` for a worker as an explicit probe. Not an interrupt: it is
    /// delivered at the worker's next boundary, so a probe from the read-only
    /// pane viewer never cuts a turn short (the Interrupt button does that).
    @discardableResult
    func sendProbeRun(runId: String, text: String) -> String? {
        sendLine(["type": "probe_run", "run_id": runId, "text": text, "interrupt": false])
    }

    /// Press Esc in the worker's pane — the engine's explicit interrupt.
    @discardableResult
    func sendInterruptWorkerPane(runId: String) -> String? {
        sendLine(["type": "interrupt_worker_pane", "run_id": runId])
    }

    /// The latest page of a worker's conversation, or the one before `beforeSeq`.
    /// The pane reports its own failure to load, so a drop is not reported here.
    func sendWorkerConversationRequest(runId: String, beforeSeq: UInt64?) -> String? {
        var payload: [String: Any] = ["type": "worker_conversation", "run_id": runId, "limit": WorkerConversationModel.pageSize]
        if let beforeSeq { payload["before_seq"] = beforeSeq }
        return sendLine(payload, reportIfDisconnected: false)
    }

    /// Tear down the worker's session and release its workspace.
    func sendStopRun(runId: String) {
        sendLine(["type": "stop_run", "run_id": runId])
    }

    func sendUnsubscribe(topics: [String]) {
        sendLine([
            "type": "unsubscribe",
            "topics": topics,
        ])
    }

    /// `flow` tags the population-timing log so cold-start and
    /// product-switch breakdowns can be grepped apart, and lets
    /// [[PopulationTiming]] record the send timestamp for the
    /// request→reply segment plus the per-product session issue count
    /// (which surfaces duplicate fetches).
    /// Returns the envelope id of the request.
    @discardableResult
    func sendGetWorkTree(productId: String, flow: PopulationFlow, delta: Bool = true) -> String {
        // Propagate the app-side `fetch_seq` on the wire so the engine can
        // stamp it on its `engine-population-timing-*.jsonl` segments and the
        // two sides join on `(product_id, fetch_seq)`.
        let requestId = UUID().uuidString
        let fetchSeq = populationTiming.fetchIssued(productId: productId, flow: flow, requestId: requestId)
        onWorkTreeRequested?(productId, requestId)
        sendLine([
            "type": "get_work_tree",
            "delta": delta,
            "product_id": productId,
            "fetch_seq": fetchSeq,
            "done_sections": doneRequests.selection(productID: productId, requestID: requestId).wire,
        ], queueIfDisconnected: true, envelopeRequestId: requestId)
        return requestId
    }

    /// Re-read a few cards of `productId` (and their revision chains) without
    /// the engine assembling the board: the answer to a runtime-class
    /// `work_invalidated` push. Replies with `work_runtime_patch`.
    func sendGetWorkRuntimePatch(productId: String, itemIds: [String]) -> String? {
        sendLine([
            "type": "get_work_runtime_patch",
            "product_id": productId,
            "item_ids": itemIds,
        ])
    }

    /// Accept an open `deferred_scope` attention item without filing a
    /// followup task. Replies with `attention_item_updated`.
    @discardableResult
    func sendAcceptDeferredScopeAttention(id: String) -> String? {
        sendLine([
            "type": "accept_deferred_scope_attention",
            "id": id,
        ])
    }

    /// File a followup task from an open `deferred_scope` attention item.
    /// Replies with `attention_item_converted`.
    @discardableResult
    func sendCreateTaskFromDeferredScopeAttention(attentionID: String) -> String? {
        sendLine([
            "type": "create_task_from_deferred_scope_attention",
            "attention_id": attentionID,
        ])
    }

    /// List every open `deferred_scope` attention item across a product.
    /// Replies with `deferred_scope_attentions_list`.
    func sendListDeferredScopeAttentions(productId: String) {
        sendLine([
            "type": "list_deferred_scope_attentions",
            "product_id": productId,
        ], queueIfDisconnected: true)
    }

    // MARK: Planner review/release/undo (auto-populate-project-tasks-on-design-pr-merge.md)

    /// List every `planner_runs` audit row for a project, newest first.
    /// Replies with `planner_runs_list`.
    func sendListPlannerRuns(projectId: String) {
        sendLine([
            "type": "list_planner_runs",
            "project_id": projectId,
        ], queueIfDisconnected: true)
    }

    /// Release a project's staged auto-populate batch: flips `autostart =
    /// true` on every task tagged with the project's live (staged) planner
    /// run. Replies with `release_project_result`.
    @discardableResult
    func sendReleaseProject(projectId: String) -> String? {
        sendLine([
            "type": "release_project",
            "project_id": projectId,
        ])
    }

    /// Undo an auto-populate batch: soft-deletes every task tagged with
    /// `runId` that has no execution yet, and clears the run's idempotency
    /// gate. Replies with `unpopulate_project_result`.
    @discardableResult
    func sendUnpopulateProject(projectId: String, runId: String) -> String? {
        sendLine([
            "type": "unpopulate_project",
            "project_id": projectId,
            "run_id": runId,
        ])
    }

    // MARK: Attention groups (attentions.md — Notifications toolbar + window)

    /// Fetch one group (`atg_…` or `A<n>`) plus its members. Replies with
    /// `attention_group_result`.
    func sendGetAttentionGroup(id: String) {
        sendLine(["type": "get_attention_group", "id": id], queueIfDisconnected: true)
    }

    /// Record the human's resolution of one member (`atn_…`): an `answer`
    /// (value for questions, omitted to "accept" a followup), `skip`, or
    /// `dismiss`. Replies with `attention_group_updated`.
    /// Returns the envelope id so a refusal can be matched to its group.
    @discardableResult
    func sendAnswerAttention(id: String, answer: String?, skip: Bool, dismiss: Bool) -> String? {
        var payload: [String: Any] = [
            "type": "answer_attention",
            "id": id,
            "skip": skip,
            "dismiss": dismiss,
        ]
        if let answer { payload["answer"] = answer }
        return sendLine(payload)
    }

    /// Action a group (`atg_…` or `A<n>`) — produce the downstream artifact
    /// and transition it to `actioned`. `skipUnanswered` marks every open
    /// member skipped first so the human needn't touch every row. Replies
    /// with `attention_group_actioned`.
    /// Returns the envelope id so a refusal can be matched to its group.
    @discardableResult
    func sendActionAttentionGroup(id: String, skipUnanswered: Bool) -> String? {
        sendLine([
            "type": "action_attention_group",
            "id": id,
            "skip_unanswered": skipUnanswered,
        ])
    }

    /// Dismiss a whole group (`atg_…`) or a single member (`atn_…`) without
    /// producing anything. Replies with `attention_group_updated`.
    func sendDismissAttention(id: String, reason: String? = nil) {
        var payload: [String: Any] = ["type": "dismiss_attention", "id": id]
        if let reason { payload["reason"] = reason }
        sendLine(payload)
    }

    /// Fetch the `attention_merges` provenance rows folded into one
    /// canonical `Attention` (`atn_…`) — feeds the Notifications window's
    /// merge-provenance affordance. Replies with `attention_merges_list`.
    func sendListAttentionMerges(attentionID: String) {
        sendLine(["type": "list_attention_merges", "attention_id": attentionID], queueIfDisconnected: true)
    }

    /// Ask the engine to lease a workspace for the given Review-column
    /// work item, check out the PR head branch, and return the workspace
    /// path for opening a Ghostty terminal. The engine replies with
    /// `review_terminal_ready` or `work_error`.
    @discardableResult
    func sendOpenReviewTerminal(workItemID: String) -> String? {
        sendLine([
            "type": "open_review_terminal",
            "work_item_id": workItemID,
        ])
    }

    /// Ask the engine for a terminal into a Doing-column work item's
    /// already-live execution workspace — no new lease, just the path.
    /// The engine replies with `live_workspace_terminal_ready` or
    /// `work_error`.
    @discardableResult
    func sendOpenLiveWorkspaceTerminal(workItemID: String) -> String? {
        sendLine([
            "type": "open_live_workspace_terminal",
            "work_item_id": workItemID,
        ])
    }

    /// Refresh the open guide's engine-owned findings and tracking state.
    /// `seriesId`, when known, scopes the lookup to the PR series the caller
    /// is actually displaying — passing it prevents a replacement PR opened
    /// on the same root task from silently swapping in a different PR's
    /// findings while the original guide is still on screen.
    func sendGetReviewGuideSummary(rootTaskId: String, seriesId: String? = nil) {
        var payload: [String: Any] = ["type": "get_review_guide_summary", "root_task_id": rootTaskId]
        if let seriesId { payload["series_id"] = seriesId }
        sendLine(payload, queueIfDisconnected: true)
    }

    /// Ask the engine to merge (or queue for merging) the PR associated
    /// with `workItemID`. The task must be `in_review` and carry a PR URL;
    /// any violation is surfaced as a `workError` event. On success the
    /// engine replies with a `mergeWhenReadyAccepted` event and kicks the
    /// PR-reconciler so the kanban state updates promptly.
    @discardableResult
    func sendMergeWhenReady(
        workItemID: String,
        confirmedRevisions: [OpenMergeRevision] = [],
        designPlanConsent: WorkDesignPlanSignoff? = nil
    ) -> String? {
        var payload: [String: Any] = [
            "type": "merge_when_ready",
            "work_item_id": workItemID,
            "confirmed_revisions": confirmedRevisions.map(\.wirePayload),
        ]
        if let consent = designPlanConsent, !consent.proposalId.isEmpty, !consent.reviewedPrUrl.isEmpty {
            payload["design_plan_consent"] = [
                "proposal_id": consent.proposalId,
                "pr_url": consent.reviewedPrUrl,
                "reviewed_head_sha": consent.reviewedPrHeadSha,
            ]
        }
        return sendLine(payload)
    }

    /// Notify the engine that a review terminal window closed so it can
    /// release the associated workspace lease. Fire-and-forget.
    func sendReleaseReviewTerminal(leaseID: String) {
        sendLine([
            "type": "release_review_terminal",
            "lease_id": leaseID,
        ])
    }

    // MARK: GitHub OAuth device-flow (OAuth device-flow design §4)
    //
    // Four unit requests drive the engine-owned device-flow state machine.
    // The engine replies to each with a `git_hub_auth_state` event and also
    // pushes further `git_hub_auth_state` events on the `github.auth` topic
    // as its poll loop advances. The `type` strings are serde's snake_case
    // rendering of the `FrontendRequest::GitHubAuth*` variants.

    /// Begin (or restart) the GitHub OAuth device flow for github.com.
    func sendGitHubAuthStart() {
        sendLine(["type": "git_hub_auth_start"])
    }

    /// Abort an in-progress device-flow authorization.
    func sendGitHubAuthCancel() {
        sendLine(["type": "git_hub_auth_cancel"])
    }

    /// Delete the stored OAuth token and return to `Disconnected`.
    func sendGitHubAuthDisconnect() {
        sendLine(["type": "git_hub_auth_disconnect"])
    }

    /// Request the current GitHub auth state. When connected this also
    /// re-runs the engine's org/SSO probe, so it doubles as the "Re-check"
    /// affordance behind the org-approval / SSO banners (design §7).
    func sendGitHubAuthStatus() {
        sendLine(["type": "git_hub_auth_status"], queueIfDisconnected: true)
    }

    /// Store the Trunk org API token (never logged, persisted to the OS
    /// Keychain by the engine). Replies with `trunk_status` reflecting the
    /// newly stored token.
    func sendTrunkSetToken(token: String) {
        sendLine([
            "type": "trunk_set_token",
            "token": token,
        ])
    }

    /// Request whether a Trunk org API token is currently configured.
    func sendTrunkStatus() {
        sendLine(["type": "trunk_status"], queueIfDisconnected: true)
    }

    func sendCreateProduct(name: String, description: String, repoRemoteURL: String) {
        sendLine([
            "type": "create_product",
            "name": name,
            "description": description,
            "repo_remote_url": repoRemoteURL,
        ])
    }

    func sendCreateProject(productId: String, name: String, description: String, goal: String) {
        sendLine([
            "type": "create_project",
            "product_id": productId,
            "name": name,
            "description": description,
            "goal": goal,
        ])
    }

    func sendCreateTask(
        productId: String,
        projectId: String,
        name: String,
        description: String,
        repoRemoteURL: String? = nil
    ) {
        var payload: [String: Any] = [
            "type": "create_task",
            "product_id": productId,
            "project_id": projectId,
            "name": name,
            "description": description,
            "created_via": "mac_app",
        ]
        if let repoRemoteURL, !repoRemoteURL.isEmpty {
            payload["repo_remote_url"] = repoRemoteURL
        }
        sendLine(payload)
    }

    func sendCreateChore(
        productId: String,
        name: String,
        description: String,
        repoRemoteURL: String? = nil
    ) {
        var payload: [String: Any] = [
            "type": "create_chore",
            "product_id": productId,
            "name": name,
            "description": description,
            "created_via": "mac_app",
        ]
        if let repoRemoteURL, !repoRemoteURL.isEmpty {
            payload["repo_remote_url"] = repoRemoteURL
        }
        sendLine(payload)
    }

    /// Tick or untick the checklist item on `line` of `seenDescription`, the
    /// description as it was on screen. The engine edits that one character,
    /// or refuses if the item can no longer be told apart.
    @discardableResult
    func sendSetDescriptionChecklistItem(
        id: String, line: Int, checked: Bool, seenDescription: String
    ) -> String? {
        sendLine(
            [
                "type": "set_description_checklist_item",
                "id": id,
                "line": line,
                "checked": checked,
                "seen_description": seenDescription,
            ],
            returnRetainedRequestId: true)
    }

    /// Returns the envelope request id so a caller can correlate a
    /// `work_error` reply back to this patch (the engine echoes the id on
    /// its reply envelope). `nil` means the line was not sent at all.
    @discardableResult
    func sendUpdateWorkItem(id: String, patch: [String: Any]) -> String? {
        sendLine([
            "type": "update_work_item",
            "id": id,
            "patch": patch,
        ])
    }

    /// Park (`parked == true`) or un-park a task, chore or project. Its own
    /// request rather than an `update_work_item` patch so the engine applies
    /// the parking-only rules (a park never rides along with another edit).
    /// `wake` sets, moves or removes the date a parked item resumes on; `nil`
    /// leaves it as it is.
    /// Returns the request id of the line, or `nil` when it was not sent.
    @discardableResult
    func sendParkWorkItem(id: String, parked: Bool, reason: String? = nil, wake: ParkWakeChange? = nil) -> String? {
        var payload: [String: Any] = [
            "type": "park_work_item",
            "id": id,
            "parked": parked,
        ]
        if let reason, !reason.isEmpty {
            payload["reason"] = reason
        }
        if let wake {
            payload["wake"] = wake.wireValue
        }
        return sendLine(payload)
    }

    /// Report where a kanban drag ended and let the engine decide what the
    /// drop meant. We send the observed drop target — never a status —
    /// because the board's columns and groups are both *derived* from engine
    /// state, so the same target is a reorder for a card already there and a
    /// transition for one arriving from elsewhere, and only the engine holds
    /// the state that tells them apart. See the `boss-engine-board-gesture`
    /// crate docs.
    ///
    /// `group` is `nil` when the drop landed on the column but not on one of
    /// its groups — the column's padding, or a column with no groups.
    ///
    /// `bypassDispatchPause` / `observedPauseSinceEpochS` carry a confirmed
    /// pause-only override — set only after `sendEvaluateDispatchAdmission`
    /// reported an active, overridable pause and the operator confirmed the
    /// dialog naming it. `observedPauseSinceEpochS` is the pause generation
    /// that evaluation observed, so the engine can tell a stale confirmation
    /// (the pause changed or lifted) from a fresh one — see
    /// `docs/designs/operator-forced-dispatch-while-dispatch-is-paused.md`.
    ///
    /// Returns the envelope id (also for a move retained for Retry, which is
    /// replayed under the same id) so a `work_error` can be matched to it.
    @discardableResult
    func sendMoveWorkItemOnBoard(
        id: String,
        column: WorkBoardColumnKey,
        group: WorkBoardGroupKey?,
        bypassDispatchPause: Bool = false,
        observedPauseSinceEpochS: UInt64? = nil,
        explicitStatus: String? = nil
    ) -> String? {
        var target: [String: Any] = ["column": column.rawValue]
        if let group {
            target["group"] = group.rawValue
        }
        var payload: [String: Any] = [
            "type": "move_work_item_on_board",
            "id": id,
            "target": target,
            "bypass_dispatch_pause": bypassDispatchPause,
        ]
        if let observedPauseSinceEpochS {
            payload["observed_pause_since_epoch_s"] = observedPauseSinceEpochS
        }
        if let explicitStatus {
            payload["explicit_status"] = explicitStatus
        }
        return sendLine(payload, returnRetainedRequestId: true)
    }

    /// Read-only: ask whether `workItemId` would dispatch right now, and if
    /// not, why not — the current dispatch-pause snapshot plus every
    /// non-overridable blocker. Called before a drag-to-Doing that would
    /// request execution, so the app can show a pause-only confirmation (or
    /// bounce the card back) instead of reproducing engine admission rules
    /// client-side. Reply arrives as `.dispatchAdmissionEvaluated`.
    func sendEvaluateDispatchAdmission(workItemId: String, requestId: String = UUID().uuidString) {
        sendLine([
            "type": "evaluate_dispatch_admission",
            "work_item_id": workItemId,
        ], envelopeRequestId: requestId)
    }

    /// Ask the engine to schedule an execution for `workItemId`.
    /// Mirrors the bossctl `work start` path. Idempotent — the
    /// engine treats a non-terminal latest execution as the current
    /// owner and won't create a duplicate. Used by the kanban's
    /// drop-into-Doing flow described in
    /// `tools/boss/docs/designs/work-kanban.md` §1.
    func sendRequestExecution(workItemId: String) {
        sendLine([
            "type": "request_execution",
            "work_item_id": workItemId,
        ])
    }

    /// Answer a blocked worker's question. `id` is the question id (`oq_…`)
    /// or its task's id. The engine replies with `work_item_updated` (the
    /// task as it stands after the answer) or `operator_question_error`
    /// (`not_found`, `conflict`, `validation_failed`). Yes re-authorizes and
    /// restarts the task; No parks it in Backlog.
    /// Returns the envelope id (see `sendLine`) so the caller can match a
    /// refusal to the answer that provoked it; `nil` when nothing was sent.
    @discardableResult
    func sendAnswerOperatorQuestion(id: String, answer: OperatorAnswer) -> String? {
        sendLine([
            "type": "answer_operator_question",
            "id": id,
            "answer": answer.wirePayload,
        ])
    }

    /// Dismiss without answering; the engine keeps the work item blocked.
    @discardableResult
    func sendDismissOperatorQuestion(id: String) -> String? {
        sendLine(["type": "dismiss_operator_question", "id": id])
    }


    func sendDeleteWorkItem(id: String) {
        sendLine([
            "type": "delete_work_item",
            "id": id,
        ])
    }

    func sendSetProductExternalTracker(
        productId: String,
        kind: String,
        config: [String: Any]
    ) {
        sendLine([
            "type": "set_product_external_tracker",
            "product_id": productId,
            "kind": kind,
            "config": config,
            "unset": false,
        ])
    }

    func sendUnsetProductExternalTracker(productId: String) {
        sendLine([
            "type": "set_product_external_tracker",
            "product_id": productId,
            "unset": true,
        ])
    }

    /// Set a product's merge mechanism. `mechanism` must be `"direct"` or
    /// `"trunk_queue"` — the engine validates against `MergeMechanism::parse`
    /// and rejects anything else.
    func sendSetProductMergeMechanism(productId: String, mechanism: String) {
        sendLine([
            "type": "set_product_merge_mechanism",
            "product_id": productId,
            "mechanism": mechanism,
        ])
    }

    /// Returns the envelope request id so a `work_error` reply can be
    /// correlated back to the card whose Move Up/Down produced it.
    @discardableResult
    func sendReorderProjectTasks(projectId: String, taskIds: [String], movedTaskId: String? = nil) -> String? {
        var payload: [String: Any] = [
            "type": "reorder_project_tasks",
            "project_id": projectId,
            "task_ids": taskIds,
        ]
        if let movedTaskId {
            payload["moved_task_id"] = movedTaskId
        }
        return sendLine(payload)
    }

    /// File a revision on `parentTaskId`'s open PR. The worker's deliverable
    /// is a new commit on the parent's PR branch, not a new PR.
    @discardableResult
    func sendCreateRevision(
        parentTaskId: String,
        description: String,
        ciFix: Bool = false,
        ciFixTargetHeadSha: String? = nil,
        ciFixTargetAttemptId: String? = nil
    ) -> String? {
        var payload: [String: Any] = [
            "type": "create_revision",
            "parent_task_id": parentTaskId,
            "description": description,
            "created_via": "operator",
        ]
        if ciFix {
            payload["ci_fix"] = true
        }
        if let ciFixTargetHeadSha, !ciFixTargetHeadSha.isEmpty {
            payload["ci_fix_target_head_sha"] = ciFixTargetHeadSha
        }
        if let ciFixTargetAttemptId, !ciFixTargetAttemptId.isEmpty {
            payload["ci_fix_target_attempt_id"] = ciFixTargetAttemptId
        }
        return sendLine(payload)
    }

    /// Grant one extra CI-fix attempt after automatic repair is exhausted.
    @discardableResult
    func sendGrantCiFixAttempt(workItemID: String) -> String? {
        sendLine([
            "type": "grant_ci_fix_attempt",
            "work_item_id": workItemID,
        ])
    }

    /// Re-enqueue the automated AI review pipeline for an open PR
    /// (`trigger_pr_review`), matching `bossctl review start`.
    @discardableResult
    func sendTriggerPrReview(prNumber: Int, repo: String?) -> String? {
        var payload: [String: Any] = [
            "type": "trigger_pr_review",
            "pr_number": prNumber,
        ]
        if let repo, !repo.isEmpty {
            payload["repo"] = repo
        }
        return sendLine(payload)
    }

    func sendRegisterAppSession() {
        sendLine([
            "type": "register_app_session",
        ])
    }

    /// Request the engine-owned, explicitly confirmed replacement of the
    /// coordinator tmux session. The token guards against a delayed UI action
    /// destroying a newer session after recovery. `reason` distinguishes an
    /// operator-initiated reset from the automatic model-mismatch prompt in
    /// the engine's audit log — both paths call the same engine-owned recreate.
    func sendRecreateCoordinator(expectedSpawnToken: String, reason: CoordinatorRecreateReason, forceWithoutHandoff: Bool = false) {
        sendLine([
            "type": "recreate_coordinator",
            "expected_spawn_token": expectedSpawnToken,
            "reason": reason.rawValue,
            "force_without_handoff": forceWithoutHandoff,
        ])
    }

    /// Report that the app can once again host worker panes after a
    /// sleep/wake cycle — `GhosttyRuntime` observed `NSWorkspace`
    /// sleep/wake notifications and confirmed an active display is
    /// present. Lets the engine kick the scheduler immediately instead
    /// of waiting for the next periodic sweep to redispatch anything the
    /// sleep stranded. Fire-and-forget; no response expected.
    func sendSpawnCapabilityRestored() {
        sendLine([
            "type": "spawn_capability_restored",
        ])
    }

    /// Ask the engine to send `AttachWorkerPane` for `runId` again: the
    /// Agents view is showing that live worker without a terminal. Sent
    /// when the pane comes into view, never on a timer. Fire-and-forget;
    /// the outcome arrives as the attach request itself or as
    /// `viewer_attach_error` on the worker live-state topic.
    func sendRequestWorkerPaneAttach(runId: String) {
        sendLine([
            "type": "request_worker_pane_attach",
            "run_id": runId,
        ])
    }

    /// Ask the engine for all historical executions of `taskId`, newest-first.
    /// The engine replies with `executions_list`. The wire field is
    /// `work_item_id` — the engine's `ListExecutions` request and
    /// `ExecutionsList` reply both key on it (a task id *is* a work-item
    /// id); sending `task_id` here previously left the filter unset, so the
    /// engine returned every task's executions and the reply (also keyed on
    /// `work_item_id`) was dropped, leaving the viewer's left pane spinning.
    func sendListExecutions(taskId: String) {
        sendLine([
            "type": "list_executions",
            "work_item_id": taskId,
            "include_revision_chain": true,
        ], queueIfDisconnected: true)
    }

    /// Ask the engine for every screenshot filed against `taskId`'s revision
    /// chain, newest first. The engine replies with `attachments_list`.
    /// `list_attachments` (worker-facing, peer-attributed) doesn't work from
    /// the app — this is the app-facing counterpart that names the work
    /// item directly, exactly like `list_executions` above.
    func sendListAttachmentsForWorkItem(taskId: String) {
        sendLine([
            "type": "list_attachments_for_work_item",
            "work_item_id": taskId,
            "include_revision_chain": true,
        ], queueIfDisconnected: true)
    }

    /// Ask the engine for the rendered transcript of one execution. The
    /// engine resolves the durable `work_executions` row (stable, even for
    /// finished/historical runs), reads the JSONL, and replies with
    /// `execution_transcript_result` (segments + live/complete flags) or
    /// `execution_transcript_unavailable` when the file is gone.
    func sendExecutionTranscript(executionId: String, runId: String? = nil) {
        var payload: [String: Any] = [
            "type": "execution_transcript",
            "execution_id": executionId,
        ]
        if let runId, !runId.isEmpty {
            payload["run_id"] = runId
        }
        sendLine(payload, queueIfDisconnected: true)
    }

    // MARK: - Automation RPCs (designs/maintenance-tasks.md, Engine ownership)

    /// Ask the engine for all automations for a product, ordered `created_at ASC`.
    /// The engine replies with `automations_list`.
    func sendListAutomations(productId: String) {
        sendLine([
            "type": "list_automations",
            "product_id": productId,
        ], queueIfDisconnected: true)
    }

    /// Create a new automation. The engine replies with `automation_created`.
    func sendCreateAutomation(
        productId: String,
        name: String,
        cron: String,
        timezone: String,
        standingInstruction: String,
        openTaskLimit: Int = 1,
        enabled: Bool = true,
        repoRemoteURL: String? = nil
    ) {
        var payload: [String: Any] = [
            "type": "create_automation",
            "product_id": productId,
            "name": name,
            "trigger": [
                "kind": "schedule",
                "cron": cron,
                "timezone": timezone,
            ] as [String: Any],
            "standing_instruction": standingInstruction,
            "open_task_limit": openTaskLimit,
            "enabled": enabled,
            "created_via": "mac_app",
        ]
        if let repoRemoteURL, !repoRemoteURL.isEmpty {
            payload["repo_remote_url"] = repoRemoteURL
        }
        sendLine(payload)
    }

    /// Enable an automation (set `enabled = true`). Engine replies with `automation_updated`.
    func sendEnableAutomation(id: String) {
        sendLine(["type": "enable_automation", "id": id])
    }

    /// Disable an automation (set `enabled = false`). Engine replies with `automation_updated`.
    func sendDisableAutomation(id: String) {
        sendLine(["type": "disable_automation", "id": id])
    }

    /// Delete an automation and its run history. Engine replies with `automation_deleted`.
    func sendDeleteAutomation(id: String) {
        sendLine(["type": "delete_automation", "id": id])
    }

    /// Update an automation's mutable fields. Engine replies with `automation_updated`.
    func sendUpdateAutomation(id: String, patch: [String: Any]) {
        sendLine(["type": "update_automation", "id": id, "patch": patch])
    }

    /// List the run history for an automation (newest first). Engine replies
    /// with `automation_runs_list`.
    func sendListAutomationRuns(automationId: String) {
        sendLine(["type": "list_automation_runs", "automation_id": automationId], queueIfDisconnected: true)
    }

    // MARK: - Idea RPCs

    /// Create a new idea (markdown draft) for a product. Engine replies
    /// with `idea_created`. `body` is `nil` for a brand-new empty draft —
    /// ideas are typically authored incrementally after creation.
    func sendCreateIdea(productId: String, name: String, body: String?) {
        var payload: [String: Any] = [
            "type": "create_idea",
            "product_id": productId,
            "name": name,
            "created_via": "mac_app",
        ]
        if let body {
            payload["body"] = body
        }
        sendLine(payload)
    }

    /// Apply a name/body patch to an idea. Engine replies with `idea_updated`.
    func sendUpdateIdea(id: String, name: String, body: String) {
        sendLine([
            "type": "update_idea",
            "id": id,
            "patch": [
                "name": name,
                "body": body,
            ] as [String: Any],
        ])
    }

    // MARK: Editorial controls

    /// Set a product's editorial rules. Engine replies with `work_item_updated`
    /// carrying the updated product row. Pass `nil` for `rules` to clear.
    func sendSetProductEditorialRules(productId: String, rules: EditorialRules?) {
        if let rules = rules,
           let data = try? JSONEncoder().encode(rules),
           let rulesObj = try? JSONSerialization.jsonObject(with: data) {
            sendLine([
                "type": "set_product_editorial_rules",
                "product_id": productId,
                "rules": rulesObj,
            ])
        } else {
            sendLine([
                "type": "set_product_editorial_rules",
                "product_id": productId,
                "rules": NSNull(),
            ])
        }
    }

    /// List recent editorial hook decisions for a product, freshest first.
    /// Engine replies with `editorial_actions_list`.
    func sendListEditorialActions(productId: String, limit: Int? = nil) {
        var msg: [String: Any] = [
            "type": "list_editorial_actions",
            "product_id": productId,
        ]
        if let limit { msg["limit"] = limit }
        sendLine(msg, queueIfDisconnected: true)
    }

    /// Evaluate a product's editorial rules against a candidate PR body +
    /// optional title without touching GitHub. The engine replies with
    /// `editorial_rules_evaluated` carrying the decision, findings list, and
    /// (when decision == "rewrite") the sanitised body.
    func sendEvaluateEditorialRules(productId: String, body: String, title: String? = nil) {
        var payload: [String: Any] = [
            "type": "evaluate_editorial_rules",
            "product_id": productId,
            "body": body,
        ]
        if let title {
            payload["title"] = title
        }
        sendLine(payload)
    }

    // MARK: - Comments in the markdown viewer
    //
    // Adapts the engine comment RPCs (`engine/app/src/app/comments.rs`).
    // Requests are `FrontendRequest` variants
    // tagged by a snake_case `type`; `comments_create` / `comments_revise_doc`
    // flatten their input struct, so those fields sit at the top level. The
    // engine's `CommentAnchor` serialises `{exact, prefix, suffix}`.

    /// Create an `active` comment on an artifact. Engine replies `comment_result`
    /// with the persisted `WorkComment`.
    func sendCommentsCreate(
        artifactKind: String,
        artifactId: String,
        anchor: CommentAnchor,
        body: String,
        author: String,
        docVersion: String,
        plainTextProjectionVersion: Int,
        guideVersionId: String? = nil
    ) {
        var payload: [String: Any] = [
            "type": "comments_create",
            "artifact_kind": artifactKind,
            "artifact_id": artifactId,
            "anchor": anchorPayload(anchor),
            "body": body,
            "author": author,
            "doc_version": docVersion,
            "plain_text_projection_version": plainTextProjectionVersion,
        ]
        if let guideVersionId { payload["guide_version_id"] = guideVersionId }
        sendLine(payload)
    }

    /// List comments for an artifact. Excludes `resolved` / `dismissed` unless
    /// `includeResolved`. Engine replies `comments_list` with `CommentWithThread`s.
    func sendCommentsList(artifactKind: String, artifactId: String, includeResolved: Bool = false) {
        sendLine([
            "type": "comments_list",
            "artifact_kind": artifactKind,
            "artifact_id": artifactId,
            "include_resolved": includeResolved,
        ], queueIfDisconnected: true)
    }

    /// Resolve every active comment on the artifact against the renderer's
    /// current plain-text projection. The engine re-anchors (persisting fuzzy
    /// hits and flipping unresolvable comments to `orphaned`) and replies
    /// `comments_resolved` with each comment + its `CommentResolution`.
    func sendCommentsResolve(
        artifactKind: String,
        artifactId: String,
        plainText: String,
        plainTextProjectionVersion: Int,
        guideVersionId: String? = nil
    ) {
        var payload: [String: Any] = [
            "type": "comments_resolve",
            "artifact_kind": artifactKind,
            "artifact_id": artifactId,
            "plain_text": plainText,
            "plain_text_projection_version": plainTextProjectionVersion,
        ]
        if let guideVersionId { payload["guide_version_id"] = guideVersionId }
        sendLine(payload)
    }

    /// Soft-dismiss: transition a comment to `resolved`. Engine replies
    /// `comment_result`.
    func sendCommentsDismiss(commentId: String, actor: String? = nil) {
        var payload: [String: Any] = ["type": "comments_dismiss", "comment_id": commentId]
        if let actor { payload["actor"] = actor }
        sendLine(payload)
    }

    /// Set a comment's status (`active` / `resolved` / `orphaned` / `dismissed`).
    /// Engine replies `comment_result`.
    func sendCommentsSetStatus(commentId: String, status: String, actor: String? = nil) {
        var payload: [String: Any] = [
            "type": "comments_set_status",
            "comment_id": commentId,
            "status": status,
        ]
        if let actor { payload["actor"] = actor }
        sendLine(payload)
    }

    /// Write back a re-resolved anchor (used for a renderer-side re-anchor).
    /// Engine replies `comment_result`. Note the engine also persists fuzzy
    /// re-anchors as a side effect of `comments_resolve`, so the resolve-on-load
    /// loop does not need this in the common case.
    func sendCommentsUpdateAnchor(
        commentId: String,
        anchor: CommentAnchor,
        newDocVersion: String,
        plainTextProjectionVersion: Int
    ) {
        sendLine([
            "type": "comments_update_anchor",
            "comment_id": commentId,
            "anchor": anchorPayload(anchor),
            "new_doc_version": newDocVersion,
            "plain_text_projection_version": plainTextProjectionVersion,
        ])
    }

    private func anchorPayload(_ anchor: CommentAnchor) -> [String: Any] {
        ["exact": anchor.exact, "prefix": anchor.prefix, "suffix": anchor.suffix]
    }

    /// Manually reclassify a comment's intent (sidebar badge override).
    /// Engine replies `comment_result` with the updated `WorkComment`, or a
    /// `work_error` carrying the reason it refused — correlated to the
    /// returned envelope request id for sent or retained requests; `nil` means rejected.
    @discardableResult
    func sendCommentsSetIntent(commentId: String, intent: String) -> String? {
        sendLine([
            "type": "comments_set_intent",
            "comment_id": commentId,
            "intent": intent,
        ], returnRetainedRequestId: true)
    }

    /// Operator-authored reply in a bucket-2 comment's thread. Only valid
    /// while the comment is `answered`; the engine transitions it to
    /// `awaiting_followup` and kicks off the async reclassifier off the
    /// request's critical path — its outcome arrives on the artifact's
    /// `comments.artifact.*` topic push, not a direct reply.
    func sendCommentsPostFollowup(commentId: String, body: String, author: String) {
        sendLine([
            "type": "comments_post_followup",
            "comment_id": commentId,
            "body": body,
            "author": author,
        ])
    }

    /// Read-only `[Revise]`-banner summary for an artifact. Engine replies
    /// `comments_banner_state`.
    func sendCommentsBannerState(artifactKind: String, artifactId: String) {
        sendLine([
            "type": "comments_banner_state",
            "artifact_kind": artifactKind,
            "artifact_id": artifactId,
        ], queueIfDisconnected: true)
    }

    /// Approve a proposed answer-agent edit as a same-PR revision.
    @discardableResult
    func sendCommentsApproveEdit(entryID: String, instruction: String?) -> String? {
        var request: [String: Any] = ["type": "comments_approve_edit", "entry_id": entryID]
        if let instruction { request["instruction"] = instruction }
        return sendLine(request, returnRetainedRequestId: true)
    }

    /// Dismiss a proposed answer-agent edit without creating a revision.
    func sendCommentsDismissEdit(entryID: String) {
        sendLine(["type": "comments_dismiss_edit", "entry_id": entryID])
    }

    /// The `[Revise]`-banner or per-comment Retry action: address unaddressed
    /// `revision` comments (or `commentIds` when specified) on the artifact.
    /// Engine replies `comments_revise_doc_result`.
    @discardableResult
    func sendCommentsReviseDoc(artifactKind: String, artifactId: String, commentIds: [String]? = nil) -> String? {
        var payload: [String: Any] = [
            "type": "comments_revise_doc",
            "artifact_kind": artifactKind,
            "artifact_id": artifactId,
        ]
        if let commentIds {
            payload["comment_ids"] = commentIds
        }
        return sendLine(payload)
    }

    /// Resolve a project's design-doc pointer. Engine replies with
    /// `project_design_doc_resolved` carrying a
    /// `ResolveProjectDesignDocOutput` whose `state` discriminator
    /// drives the kanban affordance and the open dispatcher. No DB
    /// writes; no topic events — callers can re-issue lazily as cards
    /// scroll into view without polluting the work tree.
    func sendResolveProjectDesignDoc(projectID: String) {
        sendLine([
            "type": "resolve_project_design_doc",
            "project_id": projectID,
        ], queueIfDisconnected: true)
    }

    /// Resolve the work-item label (short id, title, PR, what the run was for)
    /// of each execution from the engine's durable bindings. The Agents view
    /// sends the ids of runs the engine has released, whose live state is
    /// gone. Engine replies with `execution_labels_resolved`. Read-only.
    func sendResolveExecutionLabels(executionIds: [String]) {
        sendLine([
            "type": "resolve_execution_labels",
            "execution_ids": executionIds,
        ], queueIfDisconnected: true)
    }

    /// Fetch one immutable review-guide version's full Markdown. Engine
    /// replies with `review_guide_content` carrying a
    /// `ReviewGuideVersionContent` (`content: nil` when the version id is
    /// unknown). `onOpen` marks the fetch a person opening the guide caused,
    /// which the engine counts; refreshes and version-history lookups leave it
    /// off.
    @discardableResult
    func sendGetReviewGuideContent(versionID: String, onOpen: Bool = false) -> String? {
        var line: [String: Any] = [
            "type": "get_review_guide_content",
            "version_id": versionID,
        ]
        if onOpen { line["on_open"] = true }
        return sendLine(line, queueIfDisconnected: true)
    }

    /// Capture sources if needed and generate a guide for an existing PR.
    /// `onOpen` marks a request made because a person opened a PR's guide and
    /// none existed for its current comparison; the engine counts it. The
    /// generation is the same as for a Generate click.
    @discardableResult
    func sendGenerateReviewGuide(rootTaskID: String, idempotencyToken: String, onOpen: Bool = false) -> String? {
        var line: [String: Any] = [
            "type": "generate_review_guide",
            "root_task_id": rootTaskID,
            "idempotency_token": idempotencyToken,
        ]
        if onOpen { line["on_open"] = true }
        return sendLine(line)
    }

    /// Idempotently request another generation attempt for a PR's current
    /// review-guide series. Engine replies with `review_guide_retry_queued`
    /// carrying a `ReviewGuideAttempt`.
    @discardableResult
    func sendRetryReviewGuide(rootTaskID: String, idempotencyToken: String) -> String? {
        sendLine([
            "type": "retry_review_guide",
            "root_task_id": rootTaskID,
            "idempotency_token": idempotencyToken,
        ])
    }

    /// Ask the engine for the markdown files at HEAD of `productID`'s
    /// configured repo. Engine replies with `product_design_docs_list`
    /// carrying a `DesignDocTreeState`. Read-only; nothing on this
    /// machine's filesystem is consulted.
    ///
    /// The engine validates its listing cache against the repo's live
    /// HEAD on every call, so the default (`refresh: false`) is already
    /// never stale. Pass `refresh: true` only for the explicit reload
    /// affordance — it additionally re-reads the repo's default branch.
    func sendListProductDesignDocs(productID: String, refresh: Bool = false) {
        sendLine([
            "type": "list_product_design_docs",
            "product_id": productID,
            "refresh": refresh,
        ], queueIfDisconnected: true)
    }

    /// Fetch one document's body from GitHub. `gitRef` is the commit sha
    /// the listing was read at, so the body returned is the one the
    /// operator saw listed even if the branch has since moved. Engine
    /// replies with `product_design_doc_content`.
    func sendGetProductDesignDoc(ref: DesignDocRef) {
        sendLine([
            "type": "get_product_design_doc",
            "repo_remote_url": ref.repoRemoteURL,
            "path": ref.path,
            "git_ref": ref.gitRef,
        ], queueIfDisconnected: true)
    }

    /// Fetch the merged, shallow engine-attempt feed. Detailed records remain
    /// behind their source-specific get requests so list refreshes stay small.
    /// `limit: 0` is the background-only polling form: `attempts` comes back
    /// empty while `background_work` is still populated when requested.
    /// Returns the envelope `request_id` so the model can drop out-of-order
    /// snapshot replies, or `nil` when the line was not written.
    @discardableResult
    func sendListEngineAttempts(limit: Int? = nil, includeBackgroundWork: Bool = false, openPRsOnly: Bool = false) -> String? {
        var payload: [String: Any] = ["type": "list_engine_attempts"]
        if openPRsOnly { payload["open_prs_only"] = true }
        if let limit {
            payload["limit"] = limit
        }
        if includeBackgroundWork {
            payload["include_background_work"] = true
        }
        // Background-only polls restart on .connected and must not register
        // a queued in-flight entry that suppresses the next poll. Activity's
        // on-demand history read still queues for delivery after reconnect.
        return sendLine(payload, queueIfDisconnected: limit != 0, reportIfDisconnected: limit != 0)
    }

    /// Fetch detailed fields for a selected unified attempt row. Rebase rows
    /// have no source-specific get endpoint yet, so their shared list fields
    /// remain the complete available detail.
    func sendGetEngineAttemptDetail(_ attempt: EngineAttemptListEntry) {
        guard let requestType = attempt.detailRequestType else { return }
        sendLine([
            "type": requestType,
            "attempt_id": attempt.id,
        ], queueIfDisconnected: true)
    }

    // MARK: - Coordinator Chat

    /// Fetch coordinator-chat items created or updated after journal sequence
    /// `afterSeq`, together with connection state and any in-progress message.
    @discardableResult
    func sendCoordinatorChatFetch(afterSeq: UInt64) -> String? {
        sendLine([
            "type": "coordinator_chat",
            "op": "fetch",
            "after_seq": NSNumber(value: afterSeq),
        ], queueIfDisconnected: false, reportIfDisconnected: false)
    }

    /// Hide everything the chat shows now, or bring it back. The coordinator
    /// session itself is not touched.
    @discardableResult
    func sendCoordinatorChatSetCleared(_ cleared: Bool) -> String? {
        sendLine([
            "type": "coordinator_chat",
            "op": "set_cleared",
            "cleared": cleared,
        ], queueIfDisconnected: false, reportIfDisconnected: false)
    }

    /// Fetch a cursor-paginated page of durable cross-session coordinator chat
    /// history strictly older than `beforeCursor`, optionally scoped to
    /// `productId`.
    @discardableResult
    func sendCoordinatorChatFetchHistory(
        beforeCursor: String? = nil,
        productId: String? = nil,
        threadId: String? = nil,
        limit: UInt32 = 100
    ) -> String? {
        var payload: [String: Any] = [
            "type": "coordinator_chat",
            "op": "fetch_history",
            "limit": NSNumber(value: limit),
        ]
        if let beforeCursor, !beforeCursor.isEmpty {
            payload["before_cursor"] = beforeCursor
        }
        if let productId, !productId.isEmpty {
            payload["product_id"] = productId
        }
        if let threadId, !threadId.isEmpty {
            payload["thread_id"] = threadId
        }
        return sendLine(payload, queueIfDisconnected: false, reportIfDisconnected: false)
    }

    /// Wire body of one `CoordinatorChat` thread operation (`list_threads`,
    /// `close_thread`, `reopen_thread`, `mark_thread_seen`). Empty optional
    /// fields are omitted.
    static func coordinatorChatThreadPayload(
        op: String,
        threadId: String? = nil,
        productId: String? = nil,
        includeClosed: Bool? = nil,
        search: String? = nil,
        seenTsMs: UInt64? = nil
    ) -> [String: Any] {
        var payload: [String: Any] = ["type": "coordinator_chat", "op": op]
        if let threadId, !threadId.isEmpty { payload["thread_id"] = threadId }
        if let productId, !productId.isEmpty { payload["product_id"] = productId }
        if let includeClosed { payload["include_closed"] = includeClosed }
        if let search, !search.isEmpty { payload["search"] = search }
        if let seenTsMs { payload["seen_ts_ms"] = NSNumber(value: seenTsMs) }
        return payload
    }

    /// List coordinator threads for `productId`. With `includeClosed` the
    /// answer also carries resolved, closed, and expired threads, optionally
    /// narrowed by a title/status `search`. Engine replies with a `threads`
    /// outcome.
    @discardableResult
    func sendCoordinatorChatListThreads(
        productId: String?,
        includeClosed: Bool = false,
        search: String? = nil
    ) -> String? {
        sendLine(Self.coordinatorChatThreadPayload(
            op: "list_threads", productId: productId, includeClosed: includeClosed, search: search
        ), queueIfDisconnected: false, reportIfDisconnected: false)
    }

    /// Manually close `threadId`; it stays searchable under "Closed".
    @discardableResult
    func sendCoordinatorChatCloseThread(threadId: String) -> String? {
        sendLine(
            Self.coordinatorChatThreadPayload(op: "close_thread", threadId: threadId),
            queueIfDisconnected: false, reportIfDisconnected: false
        )
    }

    /// Reopen a resolved, closed, or expired thread.
    @discardableResult
    func sendCoordinatorChatReopenThread(threadId: String) -> String? {
        sendLine(
            Self.coordinatorChatThreadPayload(op: "reopen_thread", threadId: threadId),
            queueIfDisconnected: false, reportIfDisconnected: false
        )
    }

    /// Report that the owner has seen `threadId` (or, with no id, every thread
    /// in the engine's selected product) as of `seenTsMs`.
    @discardableResult
    func sendCoordinatorChatMarkThreadSeen(threadId: String?, seenTsMs: UInt64) -> String? {
        sendLine(
            Self.coordinatorChatThreadPayload(op: "mark_thread_seen", threadId: threadId, seenTsMs: seenTsMs),
            queueIfDisconnected: false, reportIfDisconnected: false
        )
    }

    /// Queue an operator message for the coordinator. `clientMessageId` is the
    /// idempotency key: sending the same id again never queues a second copy.
    /// Not queued across a disconnect — the chat model resends whatever is
    /// still unacknowledged once the app session registers again.
    @discardableResult
    func sendCoordinatorChatSend(
        text: String,
        clientMessageId: String,
        attachments: [CoordinatorChatSendAttachment] = [],
        activeThreadId: String? = nil
    ) -> String? {
        var payload: [String: Any] = [
            "type": "coordinator_chat",
            "op": "send",
            "text": text,
            "client_message_id": clientMessageId,
        ]
        if !attachments.isEmpty {
            payload["attachments"] = attachments.map { ["path": $0.path] }
        }
        if let activeThreadId, !activeThreadId.isEmpty {
            payload["active_thread_id"] = activeThreadId
        }
        return sendLine(payload, queueIfDisconnected: false, reportIfDisconnected: false)
    }

    /// Withdraw this generation's queued message without stopping its active turn.
    @discardableResult
    func sendCoordinatorChatWithdrawMessage(generation: String, clientMessageId: String) -> String? {
        sendLine([
            "type": "coordinator_chat", "op": "withdraw_message",
            "generation": generation, "client_message_id": clientMessageId,
        ], queueIfDisconnected: false, reportIfDisconnected: false)
    }

    /// Stop the active turn and return queued operator messages to the composer.
    @discardableResult
    func sendCoordinatorChatCancel() -> String? {
        sendLine([
            "type": "coordinator_chat",
            "op": "cancel",
        ], queueIfDisconnected: false, reportIfDisconnected: false)
    }

    /// Choose `optionId` on the pending permission request `requestId`. Not
    /// queued across a disconnect: an answer to a request the engine no longer
    /// holds would be wrong to replay, and the card is still pending on
    /// reconnect and can be answered again.
    @discardableResult
    func sendCoordinatorChatAnswerPermission(requestId: String, optionId: String) -> String? {
        sendLine([
            "type": "coordinator_chat",
            "op": "answer_permission",
            "request_id": requestId,
            "option_id": optionId,
        ], queueIfDisconnected: false, reportIfDisconnected: false)
    }

    /// Ask the engine to resolve `id` (a short-form id (`T` or `P` followed by
    /// a positive integer) or a canonical id) using the engine's selected-product rules
    /// and reveal that work item in the app.
    @discardableResult
    func sendRevealWorkItem(id: String) -> String? {
        sendLine([
            "type": "reveal_work_item",
            "id": id,
        ])
    }

    // MARK: Gatekeeper Digest (background-coordinator-gatekeeper-for-worker-questions.md)

    /// Fetch recent gatekeeper events (with actions) and rolling background
    /// coordinator notes. `productId == nil` fetches across all products; the
    /// engine clamps `limit` to `1...100` (default 20). Never queued while
    /// disconnected — the view model re-requests on reconnect.
    @discardableResult
    func sendGetGatekeeperDigest(productId: String? = nil, limit: Int? = nil) -> String? {
        var payload: [String: Any] = ["type": "get_gatekeeper_digest"]
        if let productId {
            payload["product_id"] = productId
        }
        if let limit {
            payload["limit"] = limit
        }
        return sendLine(payload, queueIfDisconnected: false, reportIfDisconnected: false)
    }

    /// Fetch one gatekeeper event and its recorded actions by id (`gk_…`).
    /// Never queued while disconnected.
    @discardableResult
    func sendGetGatekeeperEvent(eventId: String) -> String? {
        sendLine([
            "type": "get_gatekeeper_event",
            "event_id": eventId,
        ], queueIfDisconnected: false, reportIfDisconnected: false)
    }
}
