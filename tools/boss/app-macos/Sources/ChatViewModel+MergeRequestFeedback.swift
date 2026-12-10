import Foundation
import OSLog

private let mergeRequestLog = Logger(subsystem: "dev.spinyfin.bossmacapp", category: "merge-request")

enum MergeRequestDiagnostics {
    static func record(_ event: String, requestID: String = "", direction: String = "app", body: [String: Any]) {
        let encoded = (try? JSONSerialization.data(withJSONObject: body, options: [.sortedKeys])) ?? Data()
        let detail = String(data: encoded, encoding: .utf8) ?? "{}"
        mergeRequestLog.info("merge \(event, privacy: .public): request=\(requestID, privacy: .public) \(detail, privacy: .public)")
        IpcLog.shared.log(requestId: requestID, direction: direction, kind: "merge_\(event)", body: body)
    }
}

extension ChatViewModel {
    func failOutstandingMergeRequests(message: String) {
        navigator.pendingReadyMerge = nil
        var affected = mergingWhenReadyIDs.union(queuedMergeRevisionConfirmations.map(\.workItemID))
        if let pending = pendingMergeRevisionConfirmation { affected.insert(pending.workItemID) }
        for taskID in affected {
            mergeErrorNoticesByTaskID[taskID] = message
        }
        pendingMergeRevisionConfirmation = nil
        queuedMergeRevisionConfirmations.removeAll()
        mergingWhenReadyIDs.removeAll()
        mergeRequestStartedAt.removeAll()
        mergeRequestIDsByTaskID.removeAll()
        mergeRevisionConfirmationOrigins.removeAll()
        mergeViewerPresentationIDsByTaskID.removeAll()
    }

    /// Generic work errors also answer unrelated board reads. Only the
    /// merge envelope's own error may release its duplicate-send guard.
    func settleMergeRequestError(message: String, requestID: String?) -> Bool {
        guard let requestID,
              let taskID = mergeRequestIDsByTaskID.first(where: { $0.value == requestID })?.key else { return false }
        cancelNavigatorReadyMerge(for: taskID)
        mergingWhenReadyIDs.remove(taskID)
        mergeRequestStartedAt.removeValue(forKey: taskID)
        mergeRequestIDsByTaskID.removeValue(forKey: taskID)
        clearMergeRevisionConfirmation(for: taskID)
        mergeErrorNoticesByTaskID[taskID] = message
        return true
    }

    func recordMergeClick(for taskID: String, outcome: String) {
        mergeRequestLog.info("merge click: task=\(taskID, privacy: .public) outcome=\(outcome, privacy: .public)")
    }

    func presentInitialMergeConfirmation(for taskID: String) {
        recordMergeClick(for: taskID, outcome: "showing confirmation")
    }

    func beginMergeRequestFeedback(for taskID: String) {
        let started = ContinuousClock.now
        mergeRequestStartedAt[taskID] = started
        MergeRequestDiagnostics.record("awaiting_reply", body: ["work_item_id": taskID])
        recordMergeClick(for: taskID, outcome: "sending request")
        Task { @MainActor [weak self] in
            try? await Task.sleep(for: .seconds(60))
            self?.expireMergeRequest(for: taskID, startedAt: started)
        }
    }

    func expireMergeRequest(for taskID: String, startedAt: ContinuousClock.Instant) {
        guard mergingWhenReadyIDs.contains(taskID), mergeRequestStartedAt[taskID] == startedAt else { return }
        cancelNavigatorReadyMerge(for: taskID)
        mergingWhenReadyIDs.remove(taskID)
        mergeRequestStartedAt.removeValue(forKey: taskID)
        mergeRequestIDsByTaskID.removeValue(forKey: taskID)
        mergeRevisionConfirmationOrigins.removeValue(forKey: taskID)
        mergeViewerPresentationIDsByTaskID.removeValue(forKey: taskID)
        mergeErrorNoticesByTaskID[taskID] = "This PR’s merge request timed out; check the PR on GitHub before trying again."
        mergeRequestLog.error("merge request timed out: task=\(taskID, privacy: .public)")
    }

    func recordMergeAcknowledgement(for taskID: String) {
        mergeRequestIDsByTaskID.removeValue(forKey: taskID)
        if let started = mergeRequestStartedAt.removeValue(forKey: taskID) {
            let elapsed = started.duration(to: .now)
            mergeRequestLog.info("merge acknowledgement applied to banner: task=\(taskID, privacy: .public) elapsed=\(String(describing: elapsed), privacy: .public)")
        }
    }
}
