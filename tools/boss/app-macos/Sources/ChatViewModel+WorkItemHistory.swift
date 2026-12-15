import Foundation

extension EngineClient {
    func sendGetWorkItemHistory(workItemId: String) -> String? {
        sendLine(["type": "get_work_item_history", "work_item_id": workItemId, "estimate_usd": true],
                 queueIfDisconnected: false, reportIfDisconnected: false)
    }
}

extension ChatViewModel {
    func requestWorkItemHistory(_ id: String) {
        guard isConnected else { return }
        let requestId = engine.sendGetWorkItemHistory(workItemId: id)
        var state = workItemHistories[id] ?? WorkItemHistoryState()
        let generation = state.beginRequest(requestId: requestId)
        if generation == nil { state.error = "Could not request history. Try again when connected." }
        workItemHistories[id] = state
        guard let generation else { return }
        Task { @MainActor [weak self] in
            try? await Task.sleep(for: .seconds(45))
            _ = self?.workItemHistories[id]?.failOnTimeout(generation: generation)
        }
    }

    func receiveWorkItemHistory(_ history: WorkItemHistory, requestId: String?) {
        _ = workItemHistories[history.workItemId]?.receive(history, requestId: requestId)
    }

    func receiveWorkItemHistoryError(message: String, requestId: String?) -> Bool {
        guard let requestId,
              let id = workItemHistories.first(where: { $0.value.pendingRequestId == requestId })?.key
        else { return false }
        return workItemHistories[id]?.receiveError(message: message, requestId: requestId) ?? false
    }

    func disconnectWorkItemHistories() {
        for id in Array(workItemHistories.keys) {
            if workItemHistories[id]?.failOnDisconnect() == true {
                workItemHistories[id]?.error = "Connection lost while loading history."
            }
        }
    }

    /// Joins the existing coalesced invalidation burst; hidden tabs do no work.
    func refreshVisibleWorkItemHistory(productID: String) {
        guard navigationMode == .work, navigator.mode == .navigator, navigator.tab == .history,
              let root = navigatorSelectedTask,
              productID == Self.unscopedRefetchKey || productID == root.productID else { return }
        requestWorkItemHistory(root.id)
    }
}
