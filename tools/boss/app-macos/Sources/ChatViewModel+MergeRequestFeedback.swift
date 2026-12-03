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
        for taskID in mergingWhenReadyIDs {
            mergeErrorNoticesByTaskID[taskID] = message
        }
        mergingWhenReadyIDs.removeAll()
        mergeRequestStartedAt.removeAll()
        mergeRevisionConfirmationOrigins.removeAll()
    }

    func beginMergeRequestFeedback(for taskID: String) {
        let started = ContinuousClock.now
        mergeRequestStartedAt[taskID] = started
        MergeRequestDiagnostics.record("awaiting_reply", body: ["work_item_id": taskID])
        Task { @MainActor [weak self] in
            try? await Task.sleep(for: .seconds(60))
            self?.expireMergeRequest(for: taskID, startedAt: started)
        }
    }

    func expireMergeRequest(for taskID: String, startedAt: ContinuousClock.Instant) {
        guard mergingWhenReadyIDs.contains(taskID), mergeRequestStartedAt[taskID] == startedAt else { return }
        mergingWhenReadyIDs.remove(taskID)
        mergeRequestStartedAt.removeValue(forKey: taskID)
        mergeRevisionConfirmationOrigins.removeValue(forKey: taskID)
        mergeErrorNoticesByTaskID[taskID] = "This PR’s merge request timed out; check the PR on GitHub before trying again."
        mergeRequestLog.error("merge request timed out: task=\(taskID, privacy: .public)")
    }

    func recordMergeAcknowledgement(for taskID: String) {
        if let started = mergeRequestStartedAt.removeValue(forKey: taskID) {
            let elapsed = started.duration(to: .now)
            mergeRequestLog.info("merge acknowledgement applied to banner: task=\(taskID, privacy: .public) elapsed=\(String(describing: elapsed), privacy: .public)")
        }
    }
}
