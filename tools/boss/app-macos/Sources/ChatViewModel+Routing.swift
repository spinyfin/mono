import Foundation

extension ChatViewModel {
    /// One round trip for the Token Usage Routing tab. `selection` names the
    /// filters and range the user picked; rows of a different selection are
    /// dropped, while polls and refreshes of the same one keep them.
    func requestRouteDecisions(_ filter: RouteDecisionFilter, selection: String) {
        if let previous = routeDecisionsSelection, previous != selection {
            routeDecisions.invalidatePending(clearingReport: true)
            routeDecisions.loading = false
            routeDecisions.error = nil
            routeDecisions.receivedAt = nil
        }
        routeDecisionsSelection = selection
        guard isConnected else { return }
        let requestId = engine.sendListRouteDecisions(filter)
        guard let generation = routeDecisions.beginRequest(requestId: requestId) else {
            return
        }
        Task { @MainActor [weak self] in
            try? await Task.sleep(nanoseconds: 45_000_000_000)
            guard let self else { return }
            _ = self.routeDecisions.failOnTimeout(generation: generation)
        }
    }

    func receiveRouteDecisions(_ decisions: [RouteDecision], requestId: String?) {
        _ = routeDecisions.receive(decisions, requestId: requestId)
    }

    // MARK: - Capacity tab

    /// One router-state round trip for the Token Usage Capacity tab. The
    /// report is a point-in-time projection, so a newer request supersedes any
    /// reply still in flight.
    func requestRouterState() {
        guard isConnected else { return }
        let requestId = engine.sendGetRouterState()
        guard let generation = routerState.beginRequest(requestId: requestId) else { return }
        Task { @MainActor [weak self] in
            try? await Task.sleep(nanoseconds: 45_000_000_000)
            guard let self else { return }
            _ = self.routerState.failOnTimeout(generation: generation)
        }
    }

    func receiveRouterState(_ report: RouterStateReport, requestId: String?) {
        _ = routerState.receive(report, requestId: requestId)
    }

    // MARK: - Work item route section

    /// A route section for `workItemId` is on screen. It holds a live
    /// execution consumer, so invalidations refetch the execution list, and
    /// each list reply re-reads the decisions.
    func beginRouteConsumer(workItemId: String, token: UUID) {
        routeConsumerTokensByTaskID[workItemId, default: []].insert(token)
        beginExecutionsConsumer(taskID: workItemId, token: token)
        requestWorkItemRoutes(workItemId: workItemId)
    }

    func endRouteConsumer(workItemId: String, token: UUID) {
        routeConsumerTokensByTaskID[workItemId]?.remove(token)
        if routeConsumerTokensByTaskID[workItemId]?.isEmpty == true {
            routeConsumerTokensByTaskID.removeValue(forKey: workItemId)
        }
        endExecutionsConsumer(taskID: workItemId, token: token)
    }

    /// An execution list arrived: re-read decisions when a route section shows
    /// it, even if the execution ids are unchanged.
    func refreshWatchedWorkItemRoutes(workItemId: String) {
        guard routeConsumerTokensByTaskID[workItemId] != nil else { return }
        requestWorkItemRoutes(workItemId: workItemId)
    }

    /// Explicit refresh: re-read the execution list (keeping the shown rows)
    /// and, through its reply, every decision.
    func refreshWorkItemRoutes(workItemId: String) {
        guard isConnected, !executionsInFlightTaskIDs.contains(workItemId) else { return }
        if executionsByTaskID[workItemId] == nil {
            loadExecutions(taskId: workItemId)
        } else {
            executionsStaleTaskIDs.remove(workItemId)
            engine.sendListExecutions(taskId: workItemId)
        }
    }

    /// Latest stored decisions for every execution of a work item. Loads the
    /// execution list first when it is missing, then one request per execution.
    func requestWorkItemRoutes(workItemId: String) {
        guard isConnected else { return }
        if executionsByTaskID[workItemId] == nil {
            if executionsLoadFailureByTaskID[workItemId] == nil,
               !executionsInFlightTaskIDs.contains(workItemId)
            {
                loadExecutions(taskId: workItemId)
            }
            return
        }
        for execution in executionsByTaskID[workItemId] ?? [] {
            requestExecutionRoutes(executionId: execution.id)
        }
    }

    func requestExecutionRoutes(executionId: String) {
        guard isConnected else { return }
        var state = executionRoutes[executionId] ?? RouteDecisionSessionState()
        if state.loading {
            // The reply in flight may predate this update; ask again after it.
            executionRoutesStale.insert(executionId)
            return
        }
        executionRoutesStale.remove(executionId)
        let requestId = engine.sendGetExecutionRouteDecisions(executionId: executionId)
        let generation = state.beginRequest(requestId: requestId)
        executionRoutes[executionId] = state
        guard let generation else { return }
        Task { @MainActor [weak self] in
            try? await Task.sleep(nanoseconds: 45_000_000_000)
            guard let self, var state = self.executionRoutes[executionId] else { return }
            if state.failOnTimeout(generation: generation) {
                self.executionRoutes[executionId] = state
            }
        }
    }

    func receiveExecutionRouteDecisions(
        executionId: String,
        decisions: [RouteDecision],
        requestId: String?
    ) {
        let key: String?
        if executionRoutes[executionId] != nil {
            key = executionId
        } else {
            key = requestId.flatMap { id in
                executionRoutes.first { $0.value.expectedRequestId == id }?.key
            }
        }
        guard let key, var state = executionRoutes[key] else { return }
        if state.receive(decisions, requestId: requestId) {
            executionRoutes[key] = state
            if executionRoutesStale.contains(key) { requestExecutionRoutes(executionId: key) }
        }
    }

    func receiveRouteDecisionError(message: String, requestId: String?) -> Bool {
        if routeDecisions.receiveError(message: message, requestId: requestId) { return true }
        if routerState.receiveError(message: message, requestId: requestId) { return true }
        guard let requestId,
              let key = executionRoutes.first(where: { $0.value.pendingRequestId == requestId })?.key,
              var state = executionRoutes[key]
        else { return false }
        let claimed = state.receiveError(message: message, requestId: requestId)
        if claimed { executionRoutes[key] = state }
        return claimed
    }

    func failRouteDecisionsOnDisconnect() {
        routeDecisions.failOnDisconnect()
        routerState.failOnDisconnect()
        for key in Array(executionRoutes.keys) {
            if var state = executionRoutes[key], state.failOnDisconnect() {
                executionRoutes[key] = state
            }
        }
    }
}
