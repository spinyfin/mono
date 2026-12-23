import Foundation
import OSLog

private let mergeRequestLog = Logger(subsystem: "dev.spinyfin.bossmacapp", category: "merge-request")

struct MergeRequestBaseline {
    let prURL: String?
    let intentID: String?
    var requestID: String? = nil
    var startedAt: ContinuousClock.Instant = .now
    var designPlanConsent: WorkDesignPlanSignoff? = nil
}

enum MergeRequestDiagnostics {
    static func record(_ event: String, requestID: String = "", direction: String = "app", body: [String: Any]) {
        let encoded = (try? JSONSerialization.data(withJSONObject: body, options: [.sortedKeys])) ?? Data()
        let detail = String(data: encoded, encoding: .utf8) ?? "{}"
        mergeRequestLog.info("merge \(event, privacy: .public): request=\(requestID, privacy: .public) \(detail, privacy: .public)")
        IpcLog.shared.log(requestId: requestID, direction: direction, kind: "merge_\(event)", body: body)
        MergeClickLedger.shared.observe(event, requestID: requestID, body: body)
    }
}

extension ChatViewModel {
    static let mergeReconciliationFlagName = "merge_request_state_reconciliation"

    var mergeReconciliationEnabled: Bool {
        featureFlags.first(where: { $0.name == Self.mergeReconciliationFlagName })?.enabled ?? true
    }

    func failOutstandingMergeRequests(message: String) {
        MergeClickLedger.shared.connectionLost(message: message)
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
        mergeRequestBaselines.removeValue(forKey: taskID)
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

    func beginMergeRequestFeedback(for taskID: String, designPlanConsent: WorkDesignPlanSignoff?) {
        let task = task(withID: taskID)
        mergeRequestBaselines[taskID] = MergeRequestBaseline(
            prURL: task?.prURL,
            intentID: task?.mergeIntent?.id,
            designPlanConsent: designPlanConsent
        )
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
        MergeRequestDiagnostics.record("timed_out", requestID: mergeRequestIDsByTaskID[taskID] ?? "", body: ["work_item_id": taskID])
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
        mergeRequestBaselines.removeValue(forKey: taskID)
        if let started = mergeRequestStartedAt.removeValue(forKey: taskID) {
            let elapsed = started.duration(to: .now)
            mergeRequestLog.info("merge acknowledgement applied to banner: task=\(taskID, privacy: .public) elapsed=\(String(describing: elapsed), privacy: .public)")
        }
    }

    /// A durable engine outcome also answers the local duplicate-send guard.
    /// Recovery evidence expires after two minutes so unrelated later intents
    /// cannot answer an abandoned click.
    func reconcileMergeRequest(from task: WorkTask) {
        guard let baseline = mergeRequestBaselines[task.id] else { return }
        guard baseline.startedAt.duration(to: .now) < .seconds(120) else {
            mergeRequestBaselines.removeValue(forKey: task.id)
            return
        }
        guard mergeReconciliationEnabled,
              let prURL = baseline.prURL, task.prURL == prURL else { return }
        let intentID = task.mergeIntent?.id
        let freshIntent = intentID.map { !$0.isEmpty && $0 != baseline.intentID } ?? false
        // Merged cards may no longer carry a standing intent at all.
        guard freshIntent || task.status == "done" else { return }
        MergeRequestDiagnostics.record("settled_from_intent", requestID: baseline.requestID ?? "",
                                       body: ["work_item_id": task.id, "intent_id": intentID ?? "merged"])
        let originatedInViewerWindow = mergeViewerPresentationIDsByTaskID[task.id] == reviewGuideViewerPresentationID
        recordMergeAcknowledgement(for: task.id)
        mergingWhenReadyIDs.remove(task.id)
        clearMergeRevisionConfirmation(for: task.id)
        mergeRevisionConfirmationOrigins.removeValue(forKey: task.id)
        mergeErrorNoticesByTaskID.removeValue(forKey: task.id)
        if mergeFeedbackNotice?.taskID == task.id { clearMergeFeedback() }
        if task.mergeIntent?.isActive == true, originatedInViewerWindow, isReviewGuideViewerWindowOpen {
            reviewGuideViewerCloseRequest += 1
        }
        if task.mergeIntent?.isActive == false { cancelNavigatorReadyMerge(for: task.id) }
        // The card already carries the engine's current outcome, including an
        // ended request. Do not replace it with an optimistic success notice.
    }

    func reconcilePendingMergeRequests() {
        for id in Array(mergeRequestBaselines.keys) {
            if let task = task(withID: id) { reconcileMergeRequest(from: task) }
        }
    }
}
