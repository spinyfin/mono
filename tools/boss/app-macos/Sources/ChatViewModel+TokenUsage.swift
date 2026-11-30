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
    }

    func failTokenUsageOnDisconnect() {
        tokenUsage.failOnDisconnect()
        tokenUsageSeries.failOnDisconnect()
        experimentUsage.failOnDisconnect()
        experimentOutcomes.failOnDisconnect()
        solComparison.failOnDisconnect()
    }
}
