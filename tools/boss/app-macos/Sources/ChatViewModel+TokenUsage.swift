import Foundation

extension ChatViewModel {
    /// One round trip for the Token Usage window. A generation counter and
    /// expected request id drop any reply that belongs to an earlier query.
    /// Skipped while disconnected; the window re-requests on reconnect.
    func requestTokenUsage(_ query: TokenUsageQuery) {
        guard isConnected else {
            return
        }
        let requestId = engine.sendGetTokenUsageRows(query)
        guard let generation = tokenUsage.beginRequest(requestId: requestId) else {
            return
        }
        Task { @MainActor [weak self] in
            try? await Task.sleep(nanoseconds: 45_000_000_000)
            guard let self else { return }
            _ = self.tokenUsage.failOnTimeout(generation: generation)
        }
    }

    /// Drop any in-flight reply while a debounced toolbar change is pending.
    func invalidatePendingTokenUsage() {
        tokenUsage.invalidatePending()
    }

    func invalidatePendingTokenUsageSeries() {
        tokenUsageSeries.invalidatePending()
    }

    func invalidatePendingExperimentComparison() {
        experimentUsage.invalidatePending(clearingReport: true)
        experimentOutcomes.invalidatePending(clearingReport: true)
        solComparison.invalidatePending(clearingReport: true)
    }

    /// One round trip for the Over time tab, with the same generation and
    /// request-id rules as `requestTokenUsage`.
    func requestTokenUsageSeries(_ query: TokenUsageSeriesQuery) {
        guard isConnected else {
            return
        }
        let requestId = engine.sendGetTokenUsageSeries(query)
        guard let generation = tokenUsageSeries.beginRequest(requestId: requestId) else {
            return
        }
        Task { @MainActor [weak self] in
            try? await Task.sleep(nanoseconds: 45_000_000_000)
            guard let self else { return }
            _ = self.tokenUsageSeries.failOnTimeout(generation: generation)
        }
    }

    /// Arm-grouped usage rows for the Experiments tab, kept separate from
    /// Breakdown's `tokenUsage` state via per-request id correlation.
    func requestExperimentUsage(_ query: TokenUsageQuery) {
        guard isConnected else {
            return
        }
        let requestId = engine.sendGetTokenUsageRows(query)
        guard let generation = experimentUsage.beginRequest(requestId: requestId, clearingReport: true) else {
            return
        }
        Task { @MainActor [weak self] in
            try? await Task.sleep(nanoseconds: 45_000_000_000)
            guard let self else { return }
            _ = self.experimentUsage.failOnTimeout(generation: generation)
        }
    }

    /// PR-family outcomes and experiment listing for the Experiments tab.
    func requestExperimentOutcomes(_ query: ExperimentOutcomesQuery) {
        guard isConnected else {
            return
        }
        let requestId = engine.sendGetExperimentOutcomes(query)
        guard let generation = experimentOutcomes.beginRequest(requestId: requestId, clearingReport: true) else {
            return
        }
        Task { @MainActor [weak self] in
            try? await Task.sleep(nanoseconds: 45_000_000_000)
            guard let self else { return }
            _ = self.experimentOutcomes.failOnTimeout(generation: generation)
        }
    }

    /// Dedicated Sol/Astra comparison report (`boss cost sol`).
    func requestSolComparison(since: Int64? = nil, until: Int64? = nil) {
        guard isConnected else {
            return
        }
        let requestId = engine.sendGetSolComparisonReport(since: since, until: until)
        guard let generation = solComparison.beginRequest(requestId: requestId, clearingReport: true) else {
            return
        }
        Task { @MainActor [weak self] in
            try? await Task.sleep(nanoseconds: 45_000_000_000)
            guard let self else { return }
            _ = self.solComparison.failOnTimeout(generation: generation)
        }
    }

    func invalidatePendingTopRuns() {
        topRuns.invalidatePending()
    }

    /// One round trip for the Top runs tab, with the same generation and
    /// request-id rules as `requestTokenUsage`.
    func requestTopRuns(_ query: TopCostQuery) {
        guard isConnected else {
            return
        }
        let requestId = engine.sendGetTopCostConsumers(query)
        guard let generation = topRuns.beginRequest(requestId: requestId) else {
            return
        }
        Task { @MainActor [weak self] in
            try? await Task.sleep(nanoseconds: 45_000_000_000)
            guard let self else { return }
            _ = self.topRuns.failOnTimeout(generation: generation)
        }
    }

    func receiveTopCostConsumers(_ report: TopCostReport, requestId: String?) {
        _ = topRuns.receive(report, requestId: requestId)
    }

    /// One round trip for a work item's cost section. Each item keeps its own
    /// request state, so two open sections never claim each other's reply.
    func requestWorkItemCost(workItemId: String, estimateUsd: Bool) {
        guard isConnected else {
            return
        }
        let requestId = engine.sendGetWorkItemCostReport(workItemId: workItemId, estimateUsd: estimateUsd)
        var state = workItemCosts[workItemId] ?? WorkItemCostSessionState()
        let generation = state.beginRequest(requestId: requestId)
        workItemCosts[workItemId] = state
        guard let generation else {
            return
        }
        Task { @MainActor [weak self] in
            try? await Task.sleep(nanoseconds: 45_000_000_000)
            guard let self else { return }
            _ = self.workItemCosts[workItemId]?.failOnTimeout(generation: generation)
        }
    }

    /// Accept a reply only for the item whose latest request carries this id.
    func receiveWorkItemCost(_ report: TaskCostReport, requestId: String?) {
        guard let key = workItemCosts.first(where: { $0.value.expectedRequestId == requestId && requestId != nil })?.key else {
            return
        }
        _ = workItemCosts[key]?.receive(report, requestId: requestId)
        fulfillPendingTokenUsageOpen(for: key)
    }

    func receiveWorkItemCostError(message: String, requestId: String?) -> Bool {
        guard let requestId,
              let key = workItemCosts.first(where: { $0.value.pendingRequestId == requestId })?.key
        else {
            return false
        }
        return workItemCosts[key]?.receiveError(message: message, requestId: requestId) ?? false
    }

    /// Ask the Token Usage window to show one work item's runs. The caller
    /// opens the window; the window applies and clears the request.
    func requestTokenUsageFocus(
        workItemId: String,
        firstRunCreatedAtEpochS: Int64? = nil,
        lastRunCreatedAtEpochS: Int64? = nil
    ) {
        tokenUsageFocus = TokenUsageFocusRequest(
            workItemId: workItemId,
            firstRunCreatedAtEpochS: firstRunCreatedAtEpochS,
            lastRunCreatedAtEpochS: lastRunCreatedAtEpochS
        )
    }

    /// Open Token Usage for a work item. Issues the jump immediately when the
    /// cost report is already loaded, including the no-runs case (nil span).
    /// While the first report is still in flight, records the intent and waits:
    /// jumping now would fall back to unscoped all-history.
    func openWorkItemInTokenUsage(workItemId: String) {
        if let report = workItemCosts[workItemId]?.report {
            pendingTokenUsageOpenWorkItemId = nil
            requestTokenUsageFocus(
                workItemId: workItemId,
                firstRunCreatedAtEpochS: report.firstRunCreatedAtEpochS,
                lastRunCreatedAtEpochS: report.lastRunCreatedAtEpochS
            )
            return
        }
        pendingTokenUsageOpenWorkItemId = workItemId
        tokenUsageFocus = nil
    }

    private func fulfillPendingTokenUsageOpen(for workItemId: String) {
        guard pendingTokenUsageOpenWorkItemId == workItemId else { return }
        pendingTokenUsageOpenWorkItemId = nil
        guard let report = workItemCosts[workItemId]?.report else { return }
        requestTokenUsageFocus(
            workItemId: workItemId,
            firstRunCreatedAtEpochS: report.firstRunCreatedAtEpochS,
            lastRunCreatedAtEpochS: report.lastRunCreatedAtEpochS
        )
    }

    func receiveTokenUsageSeries(_ report: TokenUsageSeriesReport, requestId: String?) {
        _ = tokenUsageSeries.receive(report, requestId: requestId)
    }

    func receiveTokenUsageRows(_ report: TokenUsageRowsReport, requestId: String?) {
        if !tokenUsage.receiveRows(report, requestId: requestId) {
            _ = experimentUsage.receiveRows(report, requestId: requestId)
        }
    }

    func receiveExperimentOutcomes(_ report: ExperimentOutcomesReport, requestId: String?) {
        _ = experimentOutcomes.receive(report, requestId: requestId)
    }

    func receiveSolComparison(_ report: SolComparisonReport, requestId: String?) {
        _ = solComparison.receive(report, requestId: requestId)
    }

    /// Keep the last reply on screen (dimmed by the window) and show the
    /// engine's reason inline. Returns true only when this error's request id
    /// matches an in-flight usage or experiment request.
    func receiveTokenUsageError(message: String, requestId: String?) -> Bool {
        tokenUsage.receiveError(message: message, requestId: requestId)
            || tokenUsageSeries.receiveError(message: message, requestId: requestId)
            || experimentUsage.receiveError(message: message, requestId: requestId)
            || experimentOutcomes.receiveError(message: message, requestId: requestId)
            || solComparison.receiveError(message: message, requestId: requestId)
            || topRuns.receiveError(message: message, requestId: requestId)
            || receiveWorkItemCostError(message: message, requestId: requestId)
    }

    func failTokenUsageOnDisconnect() {
        tokenUsage.failOnDisconnect()
        tokenUsageSeries.failOnDisconnect()
        experimentUsage.failOnDisconnect()
        experimentOutcomes.failOnDisconnect()
        solComparison.failOnDisconnect()
        topRuns.failOnDisconnect()
        for key in Array(workItemCosts.keys) {
            workItemCosts[key]?.failOnDisconnect()
        }
    }
}
