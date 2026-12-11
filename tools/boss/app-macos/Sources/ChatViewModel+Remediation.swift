import Foundation

extension ChatViewModel {
    func refreshRemediationState() {
        if let old = remediationStateRequestID { remediationEventsDuringRead.removeValue(forKey: old) }
        remediationStateRequestID = engine.sendListEngineAttempts(openPRsOnly: true)
        if let id = remediationStateRequestID { remediationEventsDuringRead[id] = [] }
    }

    func recordRemediationEvent(_ event: EngineEvent) {
        guard !replayingRemediationEvents else { return }
        switch event {
        case .conflictResolutionStarted, .conflictResolutionSucceeded,
             .conflictResolutionFailed, .conflictResolutionAbandoned,
             .ciRemediationStarted, .ciRemediationSucceeded,
             .ciRemediationFailed, .ciRemediationAbandoned,
             .ciRemediationExhausted, .ciFailureCleared:
            for id in Array(remediationEventsDuringRead.keys) {
                remediationEventsDuringRead[id, default: []].append(event)
            }
        default: break
        }
    }

    /// The compact row a lifecycle push carries, if any. Pushes without a
    /// projection (exhausted) have no history row.
    func remediationRow(of event: EngineEvent) -> EngineAttemptListEntry? {
        switch event {
        case .conflictResolutionStarted(_, _, _, _, let attempt),
             .conflictResolutionSucceeded(_, _, _, _, let attempt),
             .conflictResolutionFailed(_, _, _, _, _, let attempt),
             .conflictResolutionAbandoned(_, _, _, _, _, let attempt),
             .ciRemediationStarted(_, _, _, _, _, let attempt),
             .ciRemediationSucceeded(_, _, _, _, let attempt),
             .ciRemediationFailed(_, _, _, _, _, let attempt),
             .ciRemediationAbandoned(_, _, _, _, _, let attempt),
             .ciFailureCleared(_, _, _, let attempt):
            return attempt
        default:
            return nil
        }
    }

    /// Fold pushes buffered during a history read into the history it
    /// replaced. Deliberately touches only `engineAttempts`: the source rows
    /// and chips were already updated when each push arrived, and a newer
    /// open-set snapshot may since have superseded them.
    func replayRemediationEventsIntoHistory(for requestID: String) {
        let events = remediationEventsDuringRead.removeValue(forKey: requestID) ?? []
        for event in events {
            if let row = remediationRow(of: event) {
                engineAttempts = upserting(row, into: engineAttempts, limit: 200)
            }
        }
    }

    func applyRemediationPush(_ row: EngineAttemptListEntry) {
        storeRemediationRow(row)
        let rows = row.kind == "conflict" ? conflictResolutions : row.kind == "ci" ? ciRemediations : []
        if rows.first(where: { $0.prURL == row.prURL })?.id == row.id {
            reconcileRemediationBadge(row)
        }
    }

    /// Replace the held copy of an attempt row with the engine's, without
    /// deciding any chip from it.
    func storeRemediationRow(_ row: EngineAttemptListEntry) {
        // Keep any cached detail: it is refreshed by the Activity detail pane
        // when the selected row's status or finish time changes.
        engineAttempts = upserting(row, into: engineAttempts, limit: 200)
        if row.kind == "conflict" {
            conflictResolutions = upserting(row, into: conflictResolutions)
        } else if row.kind == "ci" {
            ciRemediations = upserting(row, into: ciRemediations)
        }
    }

    private func upserting(
        _ row: EngineAttemptListEntry, into rows: [EngineAttemptListEntry], limit: Int? = nil
    ) -> [EngineAttemptListEntry] {
        let sorted = (rows.filter { $0.id != row.id || $0.kind != row.kind } + [row]).sorted {
            $0.createdAt == $1.createdAt ? $0.id > $1.id : $0.createdAt > $1.createdAt
        }
        return limit.map { Array(sorted.prefix($0)) } ?? sorted
    }

    func reconcileRemediationBadge(_ row: EngineAttemptListEntry) {
        let date = AutomationTime.parse(row.finishedAt ?? row.createdAt)
        let fresh = date.flatMap { Date().timeIntervalSince($0) < badgeFreshnessWindow ? $0 : nil }
        if row.kind == "conflict" {
            switch row.status {
            case "pending", "running": recentlyClearedConflictPRs.removeValue(forKey: row.prURL)
            case "succeeded": recentlyClearedConflictPRs[row.prURL] = fresh
            default:
                // The latest attempt did not succeed, so any earlier
                // "conflict cleared" chip no longer describes the PR.
                recentlyClearedConflictPRs.removeValue(forKey: row.prURL)
            }
            return
        }
        let badge = CiFailureBadge(
            state: row.status == "exhausted" ? .exhausted : .inFlight,
            attemptsUsed: Int(row.extra["attempts_used"] ?? "") ?? 0,
            budget: Int(row.extra["budget"] ?? "") ?? 0,
            attemptsGranted: Int(row.extra["attempts_granted"] ?? "") ?? 0
        )
        if row.kind == "ci_state" {
            if row.status == "clear" {
                ciFailureBadges.removeValue(forKey: row.prURL)
            } else {
                ciFailureBadges[row.prURL] = badge
                recentlyClearedCIPRs.removeValue(forKey: row.prURL)
            }
            return
        }
        switch row.status {
        case "pending", "running":
            ciFailureBadges[row.prURL] = badge
            recentlyClearedCIPRs.removeValue(forKey: row.prURL)
        case "succeeded":
            ciFailureBadges.removeValue(forKey: row.prURL)
            recentlyClearedCIPRs[row.prURL] = fresh
        default:
            // Terminal failed/abandoned attempt (possibly with no preceding
            // start): the engine's card state decides the failure chip, since
            // not every abandonment means CI is failing (manual clearance too).
            recentlyClearedCIPRs.removeValue(forKey: row.prURL)
            switch row.extra["card_state"] {
            case "exhausted": ciFailureBadges[row.prURL] = CiFailureBadge(
                state: .exhausted, attemptsUsed: badge.attemptsUsed, budget: badge.budget,
                attemptsGranted: badge.attemptsGranted)
            case "in_flight": ciFailureBadges[row.prURL] = badge
            case "clear": ciFailureBadges.removeValue(forKey: row.prURL)
            default: break
            }
        }
    }

    func applyOpenRemediationState(_ rows: [EngineAttemptListEntry], requestID: String) {
        remediationStateRequestID = nil
        conflictResolutions = rows.filter { $0.kind == "conflict" }
        ciRemediations = rows.filter { $0.kind == "ci" }
        ciFailureBadges.removeAll()
        recentlyClearedCIPRs.removeAll()
        recentlyClearedConflictPRs.removeAll()
        for row in rows { reconcileRemediationBadge(row) }
        replayRemediationEvents(for: requestID)
    }

    func grantCiFixAttempt(workItemID: String) {
        let prURL = grantBadgeKey(forWorkItemID: workItemID)
        var badge = ciFailureBadges[prURL] ?? CiFailureBadge(state: .exhausted, attemptsUsed: 0, budget: 0)
        badge.grantWorkItemID = workItemID
        if let requestID = engine.sendGrantCiFixAttempt(workItemID: workItemID) {
            badge.grantRequestID = requestID
            badge.grantError = nil
        } else {
            badge.grantRequestID = nil
            badge.grantError = "Could not send the extra CI-fix attempt. Reconnect and try again."
        }
        ciFailureBadges[prURL] = badge
    }

    func settleGrantCiFixWorkError(message: String, requestId: String?) -> Bool {
        guard let requestId,
              let prURL = ciFailureBadges.first(where: { $0.value.grantRequestID == requestId })?.key
        else { return false }
        failGrantCiFixBadge(prURL: prURL, message: message)
        return true
    }

    func failPendingGrantCiFixAttempts(message: String) {
        for (prURL, badge) in ciFailureBadges where badge.grantIsPending {
            failGrantCiFixBadge(prURL: prURL, message: message)
        }
    }

    func hasPendingGrantCiFixAttempt() -> Bool {
        ciFailureBadges.values.contains { $0.grantRequestID != nil }
    }

    private func grantBadgeKey(forWorkItemID workItemID: String) -> String {
        if let url = task(withID: workItemID)?.prURL { return url }
        if let url = ciFailureBadges.first(where: { $0.value.grantWorkItemID == workItemID })?.key {
            return url
        }
        return workItemID
    }

    private func failGrantCiFixBadge(prURL: String, message: String) {
        var badge = ciFailureBadges[prURL] ?? CiFailureBadge(state: .exhausted, attemptsUsed: 0, budget: 0)
        badge.grantRequestID = nil
        badge.grantError = message
        ciFailureBadges[prURL] = badge
    }

    func startAIReview(target: WorkCardStatus.StartAIReviewTarget) {
        guard aiReviewStartInFlightByTaskID[target.workItemID] == nil else { return }
        aiReviewStartErrorByTaskID.removeValue(forKey: target.workItemID)
        if let requestID = engine.sendTriggerPrReview(prNumber: target.prNumber, repo: target.repo) {
            aiReviewStartInFlightByTaskID[target.workItemID] = requestID
        } else {
            aiReviewStartErrorByTaskID[target.workItemID] =
                "Could not send the start-review request. Reconnect to Boss and try again."
        }
    }

    func settlePrReviewTriggered(workItemId: String, requestId: String?) {
        var matchedTaskIDs: Set<String> = []
        if let requestId {
            for (taskID, pendingID) in aiReviewStartInFlightByTaskID where pendingID == requestId {
                matchedTaskIDs.insert(taskID)
                aiReviewStartInFlightByTaskID.removeValue(forKey: taskID)
            }
        }
        if !workItemId.isEmpty {
            matchedTaskIDs.insert(workItemId)
            aiReviewStartInFlightByTaskID.removeValue(forKey: workItemId)
        }
        for taskID in matchedTaskIDs {
            aiReviewStartErrorByTaskID.removeValue(forKey: taskID)
            aiReviewStartQueuedTaskIDs.insert(taskID)
            aiReviewStartAdmittedTaskIDs.remove(taskID)
            aiReviewStartQueuedAt[taskID] = Date()
        }
    }

    func settleStartAIReviewWorkError(message: String, requestId: String?) -> Bool {
        guard let requestId,
              let taskID = aiReviewStartInFlightByTaskID.first(where: { $0.value == requestId })?.key
        else { return false }
        aiReviewStartInFlightByTaskID.removeValue(forKey: taskID)
        aiReviewStartErrorByTaskID[taskID] = Self.formatStartAIReviewError(message)
        return true
    }

    func failPendingStartAIReviewRequests(message: String) {
        guard !aiReviewStartInFlightByTaskID.isEmpty else { return }
        let pendingIDs = Array(aiReviewStartInFlightByTaskID.keys)
        aiReviewStartInFlightByTaskID.removeAll()
        for taskID in pendingIDs {
            aiReviewStartErrorByTaskID[taskID] = message
        }
    }

    /// Reconciles the optimistic "queued" marker with an authoritative task
    /// snapshot. An observed active or completed review marks the start as
    /// admitted; once admitted, the marker retires as soon as the review is
    /// no longer active (stopped, superseded, failed, or finished). A marker
    /// never seen admitted is bounded by `Self.queuedStartAIReviewTTL`, so a
    /// review that was admitted and stopped between snapshots cannot hide
    /// the Start review action indefinitely.
    func clearQueuedStartAIReviewIfUpdated(_ updatedTask: WorkTask, now: Date = Date()) {
        guard aiReviewStartQueuedTaskIDs.contains(updatedTask.id) else { return }
        let activeStates: Set<String> = ["reviewing", "review_queued"]
        let doneStates: Set<String> = ["reviewed_all_clear", "reviewed_clean_pending", "reviewed_with_findings"]
        let state = updatedTask.aiReviewState ?? ""
        let isActive = updatedTask.aiReviewing || activeStates.contains(state)
        if isActive {
            aiReviewStartAdmittedTaskIDs.insert(updatedTask.id)
            return
        }
        if doneStates.contains(state) || aiReviewStartAdmittedTaskIDs.contains(updatedTask.id) {
            retireQueuedStartAIReview(taskID: updatedTask.id)
            return
        }
        if let queuedAt = aiReviewStartQueuedAt[updatedTask.id],
           now.timeIntervalSince(queuedAt) > Self.queuedStartAIReviewTTL {
            retireQueuedStartAIReview(taskID: updatedTask.id)
        }
    }

    func clearAllQueuedStartAIReviews() {
        aiReviewStartQueuedTaskIDs.removeAll()
        aiReviewStartAdmittedTaskIDs.removeAll()
        aiReviewStartQueuedAt.removeAll()
    }

    private func retireQueuedStartAIReview(taskID: String) {
        aiReviewStartQueuedTaskIDs.remove(taskID)
        aiReviewStartAdmittedTaskIDs.remove(taskID)
        aiReviewStartQueuedAt.removeValue(forKey: taskID)
    }

    static func formatStartAIReviewError(_ rawMessage: String) -> String {
        let lower = rawMessage.lowercased()
        if lower.contains("pr is closed") {
            return "Could not start review: this pull request is closed. Reopen the pull request if you still want it reviewed."
        }
        if lower.contains("pr is merged") {
            return "Could not start review: this pull request is already merged. No further review is needed."
        }
        if lower.contains("parked") {
            return "Could not start review: this card is parked. Unpark it and try again."
        }
        if lower.contains("pr metadata unavailable") {
            return "Could not start review: pull request details could not be loaded from GitHub. Check your connection and try again."
        }
        if lower.contains("no work item bound") {
            return "Could not start review: no work item is bound to this pull request. Refresh the board and try again."
        }
        if lower.contains("ambiguous across") {
            return "Could not start review: multiple repositories matched this pull request number. Open the pull request on GitHub or start the review from bossctl."
        }
        var cleaned = rawMessage.trimmingCharacters(in: .whitespacesAndNewlines)
        let prefix = "cannot start review batch: "
        if cleaned.lowercased().hasPrefix(prefix) {
            cleaned = String(cleaned.dropFirst(prefix.count))
        }
        if !cleaned.isEmpty && !".!?".contains(cleaned.last!) {
            cleaned += "."
        }
        return cleaned.isEmpty
            ? "Could not start review. Try again, or open the pull request on GitHub."
            : "Could not start review: \(cleaned) Try again, or open the pull request on GitHub."
    }
}
