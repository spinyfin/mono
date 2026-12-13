import Foundation

/// Holds the engine's `worker.live_states` snapshot in its own
/// observable, so a hook event arriving on every Claude tool turn does
/// not invalidate every view that observes `ChatViewModel`. Only the
/// kanban Doing-column cards and the worker pane titlebar consume
/// this; everything else (toolbar pickers, sidebar, Boss panel)
/// observes only `ChatViewModel` and is unaffected by the high-rate
/// `worker.live_states` traffic.
@MainActor
final class LiveWorkerStateStore: ObservableObject {
    @Published private(set) var byRunID: [String: WorkerLiveState] = [:]
    enum CheckState: Equatable {
        case checking
        case failed(String)
    }
    @Published private(set) var checksByRunID: [String: CheckState] = [:]
    private var checkRequests: [String: String] = [:]
    @Published private(set) var prChecksByTaskID: [String: CheckState] = [:]
    private var prCheckRequests: [String: String] = [:]

    @discardableResult
    func recheck(_ status: WorkCardStatus, send: (String, String) -> Bool) -> String? {
        guard status.id == .worker, status.tone == .attention || status.tone == .pending,
              let runID = status.workerRunID, checksByRunID[runID] != .checking else { return nil }
        let requestID = UUID().uuidString
        checkRequests[requestID] = runID
        checksByRunID[runID] = .checking
        guard send(runID, requestID) else {
            finishCheck(requestID: requestID, error: "Engine unavailable. Click to try again.")
            return nil
        }
        Task { [weak self] in
            try? await Task.sleep(for: .seconds(20))
            self?.finishCheck(requestID: requestID, error: "Worker check did not respond. Click to try again.")
        }
        return requestID
    }

    @discardableResult
    func finishCheck(requestID: String?, error: String? = nil) -> Bool {
        guard let requestID, let runID = checkRequests.removeValue(forKey: requestID) else { return false }
        checksByRunID[runID] = error.map(CheckState.failed)
        return true
    }

    @discardableResult
    func recheckPR(_ status: WorkCardStatus, send: (String, String) -> Bool) -> String? {
        guard status.id == .ci, let taskID = status.workItemID,
              prChecksByTaskID[taskID] != .checking else { return nil }
        let requestID = UUID().uuidString
        prCheckRequests[requestID] = taskID
        prChecksByTaskID[taskID] = .checking
        guard send(taskID, requestID) else {
            finishPRCheck(requestID: requestID, error: "Engine unavailable. Click to try again.")
            return nil
        }
        Task { [weak self] in
            try? await Task.sleep(for: .seconds(20))
            self?.finishPRCheck(requestID: requestID, error: "Check refresh did not respond. Click to try again.")
        }
        return requestID
    }

    @discardableResult
    func finishPRCheck(requestID: String?, error: String? = nil) -> Bool {
        guard let requestID, let taskID = prCheckRequests.removeValue(forKey: requestID) else { return false }
        prChecksByTaskID[taskID] = error.map(CheckState.failed)
        return true
    }

    @Published private(set) var bySlot: [Int: WorkerLiveState] = [:]

    /// Workers in a non-terminal "alive" state. Only `errored` and
    /// `terminated` are excluded; an `idle` worker still holds its slot
    /// and conversation state.
    private static let aliveActivities: Set<WorkerActivity> = [
        .idle, .spawning, .working, .waitingForInput, .waitingOnWork, .waitOverdue,
    ]

    /// Count of currently alive workers. Used by the quit-confirmation
    /// guard — from the user's perspective a worker idle at a Claude
    /// prompt is still worth confirming (live conversation history,
    /// possibly in-progress edits in its leased workspace).
    @Published private(set) var activeAgentCount = 0

    /// True while the engine feed is down. The last accepted snapshot
    /// stays in `byRunID`/`bySlot`; disconnection is not an empty
    /// snapshot and must not clear the Agents grid.
    @Published private(set) var feedUnavailable = false

    /// Replace the snapshot with `states`. Skips the publish when the
    /// new snapshot is value-equal to the previous one — a hook event
    /// that nudged `lastEventAt` but left every per-slot field
    /// otherwise unchanged still reaches us, and republishing it would
    /// invalidate every observing card for no visible delta.
    ///
    /// Duplicate run or slot ids are malformed: the previous snapshot
    /// is kept. An empty list is an accepted authoritative snapshot
    /// (no local workers) and does replace membership.
    func update(states: [WorkerLiveState]) {
        guard WorkerLiveState.hasUniqueIds(states) else { return }
        let newByRunID = Dictionary(uniqueKeysWithValues: states.map { ($0.runId, $0) })
        checkRequests = checkRequests.filter { newByRunID[$0.value] != nil }
        let prunedChecks = checksByRunID.filter { runID, check in
            guard let state = newByRunID[runID] else { return false }
            guard case .failed = check else { return true }
            return !feedUnavailable && state.needsAttention
        }
        if prunedChecks != checksByRunID {
            checksByRunID = prunedChecks
        }
        let newBySlot = Dictionary(uniqueKeysWithValues: states.map { ($0.slotId, $0) })
        let newActiveAgentCount = newBySlot.values.count { Self.aliveActivities.contains($0.activity) }
        if newByRunID != byRunID {
            byRunID = newByRunID
        }
        if newBySlot != bySlot {
            bySlot = newBySlot
        }
        if newActiveAgentCount != activeAgentCount {
            activeAgentCount = newActiveAgentCount
        }
        if feedUnavailable {
            feedUnavailable = false
        }
    }

    /// Mark the live-state feed unavailable without touching membership.
    /// Call on engine disconnect; the next accepted `update` clears it.
    func markFeedUnavailable() {
        for requestID in Array(checkRequests.keys) {
            finishCheck(requestID: requestID, error: "Engine disconnected. Click to try again.")
        }
        for requestID in Array(prCheckRequests.keys) {
            finishPRCheck(requestID: requestID, error: "Engine disconnected. Click to try again.")
        }
        if !feedUnavailable {
            feedUnavailable = true
        }
    }
}

@MainActor
extension ChatViewModel {
    @discardableResult
    func recheckWorker(_ status: WorkCardStatus) -> String? {
        if status.id == .ci {
            return recheckPRChecks(status)
        }
        return liveWorkerStates.recheck(status) { runID, requestID in
            engine.sendLine(["type": "recheck_worker_liveness", "run_id": runID],
                            reportIfDisconnected: false, envelopeRequestId: requestID) != nil
        }
    }

    @discardableResult
    func recheckPRChecks(_ status: WorkCardStatus) -> String? {
        liveWorkerStates.recheckPR(status) { taskID, requestID in
            engine.sendLine(["type": "recheck_pr_checks", "work_item_id": taskID],
                            reportIfDisconnected: false, envelopeRequestId: requestID) != nil
        }
    }
}
