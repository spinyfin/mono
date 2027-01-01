import Foundation

extension ChatViewModel {
    /// One round trip for the Token Usage Routing tab.
    func requestRouteDecisions(_ filter: RouteDecisionFilter) {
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
        if state.loading { return }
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
        }
    }

    func receiveRouteDecisionError(message: String, requestId: String?) -> Bool {
        if routeDecisions.receiveError(message: message, requestId: requestId) { return true }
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
        for key in Array(executionRoutes.keys) {
            if var state = executionRoutes[key], state.failOnDisconnect() {
                executionRoutes[key] = state
            }
        }
    }
}
