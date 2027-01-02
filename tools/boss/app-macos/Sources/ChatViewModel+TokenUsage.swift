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
        tokenUsage.paging.overviewIssued(query)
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
        tokenUsage.paging.queryChanged()
    }

    /// Fetch rows under `node` once the window shows them. While an overview is
    /// in flight the node is only noted; it is read when that overview lands.
    func requestTokenUsagePage(_ node: UsageNodeRef) {
        tokenUsage.paging.want(node)
        tokenUsage.paging.askedForNext(node)
        sendTokenUsagePage(node, refreshing: false)
    }

    /// Page reads wait while the Token Usage window cannot be seen.
    func setTokenUsageWindowVisible(_ visible: Bool) {
        for (node, refreshing) in tokenUsage.paging.setVisible(visible) {
            sendTokenUsagePage(node, refreshing: refreshing)
        }
    }

    private func sendTokenUsagePage(_ node: UsageNodeRef, refreshing: Bool) {
        // Rows already held past the overview's own are the root's offset base.
        var base = 0
        if case .tasks(let group) = node, group.isEmpty, let report = tokenUsage.report, report.groupBy.isEmpty {
            base = min(report.tasks.count, TokenUsagePaging.pageSize)
        }
        guard isConnected, !tokenUsage.loading,
              let query = tokenUsage.paging.request(for: node, base: base, refreshing: refreshing),
              let requestId = engine.sendGetTokenUsageRows(query)
        else { return }
        tokenUsage.paging.sent(node, requestId: requestId, refreshing: refreshing)
        Task { @MainActor [weak self] in
            try? await Task.sleep(nanoseconds: 45_000_000_000)
            _ = self?.tokenUsage.paging.fail(requestId: requestId)
        }
    }

    func invalidatePendingTokenUsageSeries() {
        tokenUsageSeries.invalidatePending()
    }

    func invalidatePendingTokenUsageStageBreakdown() {
        tokenUsageStageBreakdown.invalidatePending()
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

    /// One round trip for the By stage tab. Uncapped on the engine side, with
    /// the same generation and request-id rules as the other usage requests.
    func requestTokenUsageStageBreakdown(_ query: TokenUsageQuery) {
        guard isConnected else {
            return
        }
        let requestId = engine.sendGetTokenUsageStageBreakdown(query)
        guard let generation = tokenUsageStageBreakdown.beginRequest(requestId: requestId) else {
            return
        }
        Task { @MainActor [weak self] in
            try? await Task.sleep(nanoseconds: 45_000_000_000)
            guard let self else { return }
            _ = self.tokenUsageStageBreakdown.failOnTimeout(generation: generation)
        }
    }

    /// Arm-grouped usage rows for the Experiments tab, kept separate from
    /// Breakdown's `tokenUsage` state via per-request id correlation.
    func requestExperimentUsage(_ query: TokenUsageQuery, clearingReport: Bool = true) {
        guard isConnected else {
            return
        }
        let requestId = engine.sendGetTokenUsageRows(query)
        guard let generation = experimentUsage.beginRequest(requestId: requestId, clearingReport: clearingReport) else {
            return
        }
        Task { @MainActor [weak self] in
            try? await Task.sleep(nanoseconds: 45_000_000_000)
            guard let self else { return }
            _ = self.experimentUsage.failOnTimeout(generation: generation)
        }
    }

    /// PR-family outcomes and experiment listing for the Experiments tab.
    func requestExperimentOutcomes(_ query: ExperimentOutcomesQuery, clearingReport: Bool = true) {
        guard isConnected else {
            return
        }
        let requestId = engine.sendGetExperimentOutcomes(query)
        guard let generation = experimentOutcomes.beginRequest(requestId: requestId, clearingReport: clearingReport) else {
            if let message = experimentOutcomes.error {
                experimentRegistry.receiveFailure(message)
            }
            return
        }
        experimentRegistry.clearError()
        Task { @MainActor [weak self] in
            try? await Task.sleep(nanoseconds: 45_000_000_000)
            guard let self else { return }
            if self.experimentOutcomes.failOnTimeout(generation: generation),
               let message = self.experimentOutcomes.error
            {
                self.experimentRegistry.receiveFailure(message)
            }
        }
    }

    /// Picker options backed by the held engine registry roster rather than the
    /// per-experiment outcomes slot, so refreshes and per-key failures do not
    /// blank or disable the Experiments picker.
    func experimentPickerOptions(observed: [UsageObservedExperiment]) -> [ExperimentPickerOption] {
        ExperimentComparisonBuilder.pickerOptions(
            registered: experimentRegistry.entries,
            finished: experimentRegistry.finished,
            observed: observed
        )
    }

    /// Dismiss inline comparison errors. If no experiment registry roster is
    /// held and no request is in flight, re-requests the roster so the picker
    /// does not stay stuck in a loading state with nothing pending.
    func dismissExperimentComparisonError(sinceEpochS: Int64? = nil, untilEpochS: Int64? = nil) {
        experimentUsage.error = nil
        experimentOutcomes.error = nil
        solComparison.error = nil
        experimentRegistry.clearError()
        if experimentRegistry.entries == nil, !experimentOutcomes.loading {
            requestExperimentOutcomes(ExperimentOutcomesQuery(
                experiment: nil,
                sinceEpochS: sinceEpochS,
                untilEpochS: untilEpochS
            ))
        }
    }

    /// Dedicated Sol/Astra comparison report (`boss cost sol`).
    func requestSolComparison(since: Int64? = nil, until: Int64? = nil, clearingReport: Bool = true) {
        guard isConnected else {
            return
        }
        let requestId = engine.sendGetSolComparisonReport(since: since, until: until)
        guard let generation = solComparison.beginRequest(requestId: requestId, clearingReport: clearingReport) else {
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

    /// Open Token Usage using the loaded report's run span, or all history for an item with no runs.
    func openWorkItemInTokenUsage(workItemId: String) {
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
        guard tokenUsage.receiveRows(report, requestId: requestId) else {
            _ = experimentUsage.receiveRows(report, requestId: requestId)
            return
        }
        if let query = tokenUsage.paging.takeReload() {
            requestTokenUsage(query)
            return
        }
        if let node = report.page?.node {
            if let refreshing = tokenUsage.paging.followUp(for: node) {
                sendTokenUsagePage(node, refreshing: refreshing)
            }
        } else {
            // A new overview: re-read the rows the window has open against it.
            for node in tokenUsage.paging.wanted {
                sendTokenUsagePage(node, refreshing: true)
            }
        }
    }

    func receiveExperimentOutcomes(_ report: ExperimentOutcomesReport, requestId: String?) {
        if experimentOutcomes.receive(report, requestId: requestId) {
            experimentRegistry.receive(report)
        }
    }

    func receiveSolComparison(_ report: SolComparisonReport, requestId: String?) {
        _ = solComparison.receive(report, requestId: requestId)
    }

    /// Keep the last reply on screen (dimmed by the window) and show the
    /// engine's reason inline. Returns true only when this error's request id
    /// matches an in-flight usage or experiment request.
    func receiveTokenUsageError(message: String, requestId: String?) -> Bool {
        if tokenUsage.receiveError(message: message, requestId: requestId) { return true }
        if tokenUsage.paging.fail(requestId: requestId) { return true }
        if tokenUsageSeries.receiveError(message: message, requestId: requestId) { return true }
        if tokenUsageStageBreakdown.receiveError(message: message, requestId: requestId) { return true }
        if experimentUsage.receiveError(message: message, requestId: requestId) { return true }
        if experimentOutcomes.receiveError(message: message, requestId: requestId) {
            experimentRegistry.receiveFailure(message)
            return true
        }
        if reviewYield.receiveError(message: message, requestId: requestId) { return true }
        if findingRejections.receiveError(message: message, requestId: requestId) { return true }
        if solComparison.receiveError(message: message, requestId: requestId) { return true }
        if topRuns.receiveError(message: message, requestId: requestId) { return true }
        if receiveWorkItemCostError(message: message, requestId: requestId) { return true }
        return receiveRouteDecisionError(message: message, requestId: requestId)
    }

    func failTokenUsageOnDisconnect() {
        tokenUsage.failOnDisconnect()
        tokenUsageSeries.failOnDisconnect()
        tokenUsageStageBreakdown.failOnDisconnect()
        experimentUsage.failOnDisconnect()
        if experimentOutcomes.failOnDisconnect(), let message = experimentOutcomes.error {
            experimentRegistry.receiveFailure(message)
        }
        solComparison.failOnDisconnect()
        reviewYield.failOnDisconnect()
        findingRejections.failOnDisconnect()
        topRuns.failOnDisconnect()
        for key in Array(workItemCosts.keys) {
            workItemCosts[key]?.failOnDisconnect()
        }
        failRouteDecisionsOnDisconnect()
    }
}
