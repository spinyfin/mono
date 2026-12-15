import Foundation

extension EngineClient {
    func sendGetWorkItemHistory(workItemId: String) -> String? {
        sendLine(["type": "get_work_item_history", "work_item_id": workItemId, "estimate_usd": true],
                 queueIfDisconnected: false, reportIfDisconnected: false)
    }
}

extension ChatViewModel {
    func requestWorkItemHistory(_ id: String) {
        guard isConnected, workItemHistories[id]?.loading != true else { return }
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

    /// Bound product-wide invalidations to one automatic refresh per ten seconds.
    /// Keep a trailing refresh so the last update in a burst is not lost.
    func refreshVisibleWorkItemHistory(productID: String, delay: Duration = .seconds(10)) {
        guard let root = visibleHistoryTask,
              productID == Self.unscopedRefetchKey || productID == root.productID else { return }
        let id = root.id
        if workItemHistoryRefreshTask != nil {
            guard workItemHistoryRefreshTaskID != id else { return }
            workItemHistoryRefreshTask?.cancel()
            workItemHistoryRefreshTask = nil
            workItemHistoryRefreshTaskID = nil
        }
        workItemHistoryRefreshTaskID = id
        workItemHistoryRefreshTask = Task { @MainActor [weak self] in
            try? await Task.sleep(for: delay)
            guard !Task.isCancelled, let self else { return }
            if self.workItemHistoryRefreshTaskID == id {
                self.workItemHistoryRefreshTask = nil
                self.workItemHistoryRefreshTaskID = nil
            }
            guard self.isConnected, self.visibleHistoryTask?.id == id else { return }
            if self.workItemHistories[id]?.loading == true {
                self.refreshVisibleWorkItemHistory(productID: productID, delay: delay)
            } else {
                self.requestWorkItemHistory(id)
            }
        }
    }

    private var visibleHistoryTask: WorkTask? {
        guard navigationMode == .work, navigator.mode == .navigator, navigator.tab == .history else { return nil }
        return navigatorSelectedTask
    }
}
