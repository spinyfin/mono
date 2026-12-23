import Foundation

/// Merge-when-ready and review/live-workspace terminal actions.
extension ChatViewModel {
    /// Inline confirmation banner shown next to a card whose
    /// `merge_when_ready_accepted` reply just arrived (e.g. "Submitted to
    /// Trunk merge queue"), keyed by the wire `action` value in
    /// `ChatViewModel+EventHandling`. Single-slot and auto-dismissed —
    /// mirrors `dragRefusalNotice`.
    struct MergeFeedbackNotice: Equatable {
        let taskID: String
        let message: String
    }

    /// Window that initiated a merge-when-ready attempt. Recorded on
    /// `mergeWhenReady(for:origin:)` and copied onto the confirmation so
    /// each window's alert only presents the dialog it owns.
    enum MergeRevisionConfirmationOrigin: Equatable {
        case board
        case reviewGuideViewer
    }

    /// Set once `MergeConfirmationRequired` reports open revisions blocking
    /// an in-flight merge attempt — the confirmation dialog binds to this,
    /// mirroring `pendingPauseOverrideConfirmation`'s declarative shape.
    /// `origin` names the window that should present it. `nil` means no
    /// confirmation is showing.
    struct MergeRevisionConfirmation: Equatable {
        let id = UUID()
        let workItemID: String
        let revisions: [OpenMergeRevision]
        let origin: MergeRevisionConfirmationOrigin
        var requestID: String? = nil
        var designPlanConsent: WorkDesignPlanSignoff? = nil

        var alertMessage: String {
            revisions.map(\.confirmationLine).joined(separator: "\n")
                + "\n\nThese revisions may still change this PR. Merge anyway?"
        }
    }

    /// Source of design-plan consent sent with a merge request. Surfaces that
    /// present a confirmation dialog capture the signoff at presentation time
    /// and pass `.captured(...)` so a plan replaced while the dialog is open
    /// is never approved unseen.
    enum DesignPlanConsentSource {
        case task
        case captured(WorkDesignPlanSignoff?)
    }

    /// Ask the engine to merge (or queue for merging) the PR for the given
    /// Review-column task. Guards against a duplicate tap while the RPC is
    /// in flight. The engine runs `gh pr merge --auto --squash` and kicks
    /// the PR-reconciler so the kanban state updates promptly on success.
    /// `origin` is the window whose merge control was used, so the
    /// open-revision confirmation can present on that window.
    func mergeWhenReady(
        for task: WorkTask,
        origin: MergeRevisionConfirmationOrigin = .board,
        consent: DesignPlanConsentSource = .task
    ) {
        MergeRequestDiagnostics.record("request_started", body: [
            "work_item_id": task.id, "origin": String(describing: origin),
            "pr_url": task.prURL ?? "", "head_sha": task.lastReviewedSha ?? "",
        ])
        guard let prURL = task.prURL, !prURL.isEmpty else {
            MergeRequestDiagnostics.record("click_dropped", body: ["work_item_id": task.id, "reason": "no_pr"])
            recordMergeClick(for: task.id, outcome: "no pull request")
            mergeErrorNoticesByTaskID[task.id] = "This card has no pull request to merge."
            return
        }
        _ = prURL  // consumed by the engine; kept here for the guard above
        guard !mergingWhenReadyIDs.contains(task.id) else {
            MergeRequestDiagnostics.record("click_dropped", body: ["work_item_id": task.id, "reason": "request_in_flight"])
            recordMergeClick(for: task.id, outcome: "waiting for reply")
            if !mergeReconciliationEnabled {
                mergeErrorNoticesByTaskID[task.id] = "A merge request is still waiting for a reply. Boss will restore the control if it times out."
            }
            return
        }
        // Consent outlives the RPC guard. Repeated attempts must not discard it.
        if pendingMergeRevisionConfirmation?.workItemID == task.id
            || queuedMergeRevisionConfirmations.contains(where: { $0.workItemID == task.id }) {
            MergeRequestDiagnostics.record("click_dropped", body: ["work_item_id": task.id, "reason": "awaiting_revision_decision"])
            recordMergeClick(for: task.id, outcome: "awaiting revision decision")
            // The open-revisions modal is already showing, will re-present
            // after the false→true transition below, or is queued to present
            // after the current other-task dialog. Do not also raise an
            // inline banner that only restates that confirmation.
            mergeErrorNoticesByTaskID.removeValue(forKey: task.id)
            if let pending = pendingMergeRevisionConfirmation, pending.workItemID == task.id {
                // Force a new presentation transition without changing the consent
                // payload or sending an RPC. Old window callbacks stay invalid.
                pendingMergeRevisionConfirmation = nil
                queuedMergeRevisionConfirmations.insert(MergeRevisionConfirmation(
                    workItemID: pending.workItemID, revisions: pending.revisions, origin: pending.origin, requestID: pending.requestID, designPlanConsent: pending.designPlanConsent
                ), at: 0)
                presentNextQueuedMergeRevisionConfirmationIfNeeded()
            }
            return
        }
        let effectiveConsent: WorkDesignPlanSignoff? = switch consent {
        case .task: task.designPlanSignoff
        case .captured(let captured): captured
        }
        // A prior failure banner must not survive a fresh attempt — otherwise
        // a later accept shows the green notice for five seconds and then
        // falls through to the stale error for the rest of the session.
        mergeErrorNoticesByTaskID.removeValue(forKey: task.id)
        if mergeFeedbackNotice?.taskID == task.id { clearMergeFeedback() }
        mergingWhenReadyIDs.insert(task.id)
        mergeRevisionConfirmationOrigins[task.id] = origin
        if origin == .board { beginNavigatorReadyMerge(for: task.id) }
        mergeViewerPresentationIDsByTaskID[task.id] =
            origin == .reviewGuideViewer && isReviewGuideViewerWindowOpen ? reviewGuideViewerPresentationID : nil
        beginMergeRequestFeedback(for: task.id, designPlanConsent: effectiveConsent)
        // A send dropped while disconnected never gets a reply; release the
        // in-flight state now so the control isn't stuck.
        if let requestID = engine.sendMergeWhenReady(workItemID: task.id, designPlanConsent: effectiveConsent) {
            mergeRequestIDsByTaskID[task.id] = requestID
            mergeRequestBaselines[task.id]?.requestID = requestID
        } else {
            cancelNavigatorReadyMerge(for: task.id)
            MergeRequestDiagnostics.record("send_failed", body: ["work_item_id": task.id])
            mergingWhenReadyIDs.remove(task.id)
            mergeRequestStartedAt.removeValue(forKey: task.id)
            mergeRequestBaselines.removeValue(forKey: task.id)
            mergeRevisionConfirmationOrigins.removeValue(forKey: task.id)
            mergeViewerPresentationIDsByTaskID.removeValue(forKey: task.id)
            mergeErrorNoticesByTaskID[task.id] = "This PR’s merge request could not be sent; reconnect to Boss and try again."
        }
    }

    /// Queue decisions independently of outstanding requests. The reply
    /// releases the RPC guard even when no window can present its dialog.
    func handleMergeConfirmation(workItemID: String, requestID: String?, revisions: [OpenMergeRevision]) {
        guard let requestID, mergeRequestIDsByTaskID[workItemID] == requestID else { return }
        MergeRequestDiagnostics.record("confirmation_accepted", requestID: requestID, body: ["work_item_id": workItemID])
        let capturedConsent = mergeRequestBaselines[workItemID]?.designPlanConsent
        mergingWhenReadyIDs.remove(workItemID)
        mergeRequestStartedAt.removeValue(forKey: workItemID)
        mergeRequestIDsByTaskID.removeValue(forKey: workItemID)
        mergeRequestBaselines.removeValue(forKey: workItemID)
        // The modal is the confirmation UI. A queued confirmation for a
        // different card presents as soon as the current dialog is
        // dismissed; a status banner on that card would only duplicate the
        // upcoming modal (and would point at the wrong dialog while it waits).
        mergeErrorNoticesByTaskID.removeValue(forKey: workItemID)
        let origin = mergeRevisionConfirmationOrigins[workItemID] ?? .board
        let confirmation = MergeRevisionConfirmation(
            workItemID: workItemID, revisions: revisions, origin: origin, requestID: requestID,
            designPlanConsent: capturedConsent
        )
        if pendingMergeRevisionConfirmation == nil {
            pendingMergeRevisionConfirmation = confirmation
        } else if pendingMergeRevisionConfirmation?.workItemID == workItemID {
            // A repeat confirmation for the task already showing — refresh it.
            pendingMergeRevisionConfirmation = confirmation
        } else {
            queuedMergeRevisionConfirmations.removeAll { $0.workItemID == workItemID }
            queuedMergeRevisionConfirmations.append(confirmation)
        }
    }

    /// Whether `surface`'s alert should be on screen. Viewer-origin
    /// confirmations present on the viewer while it is open, and fall back
    /// to the board when it is not, so a confirmation always has a window.
    func shouldPresentMergeRevisionConfirmation(on surface: MergeRevisionConfirmationOrigin) -> Bool {
        guard let pending = pendingMergeRevisionConfirmation else { return false }
        return presentingSurface(for: pending) == surface
    }

    /// The pending confirmation if `surface` is the one that should show it.
    func mergeRevisionConfirmation(for surface: MergeRevisionConfirmationOrigin) -> MergeRevisionConfirmation? {
        guard shouldPresentMergeRevisionConfirmation(on: surface) else { return nil }
        return pendingMergeRevisionConfirmation
    }

    /// User confirmed merging while revisions are open: resend the merge
    /// request with the confirmed revisions attached. Ignored when
    /// the decision no longer matches the pending confirmation. A stale
    /// window callback must not approve a newer decision, even for the same PR.
    func confirmMergeRevision(workItemID: String, confirmationID: UUID) {
        let pending = pendingMergeRevisionConfirmation
        let matchesPending = pending?.workItemID == workItemID && pending?.id == confirmationID
        MergeRequestDiagnostics.record("confirmation_answer", requestID: matchesPending ? (pending?.requestID ?? "") : "", body: ["work_item_id": workItemID, "dialog": "open_revisions", "answer": "confirm", "matches_pending": matchesPending])
        guard let confirmation = pending, matchesPending else { return }
        pendingMergeRevisionConfirmation = nil
        mergingWhenReadyIDs.insert(workItemID)
        mergeErrorNoticesByTaskID.removeValue(forKey: workItemID)
        mergeRevisionConfirmationOrigins[workItemID] = confirmation.origin
        beginMergeRequestFeedback(for: workItemID, designPlanConsent: confirmation.designPlanConsent)
        if let requestID = engine.sendMergeWhenReady(
            workItemID: confirmation.workItemID,
            confirmedRevisions: confirmation.revisions,
            designPlanConsent: confirmation.designPlanConsent
        ) {
            mergeRequestIDsByTaskID[workItemID] = requestID
            mergeRequestBaselines[workItemID]?.requestID = requestID
        } else {
            cancelNavigatorReadyMerge(for: workItemID)
            MergeRequestDiagnostics.record("send_failed", body: ["work_item_id": workItemID])
            mergingWhenReadyIDs.remove(workItemID)
            mergeRequestStartedAt.removeValue(forKey: workItemID)
            mergeRequestBaselines.removeValue(forKey: workItemID)
            mergeRevisionConfirmationOrigins.removeValue(forKey: workItemID)
            mergeViewerPresentationIDsByTaskID.removeValue(forKey: workItemID)
            mergeErrorNoticesByTaskID[workItemID] = "This PR’s merge request could not be sent; reconnect to Boss and try again."
        }
        presentNextQueuedMergeRevisionConfirmationIfNeeded()
    }

    /// User declined merging while revisions are open: drop the in-flight
    /// guard so a fresh attempt can be made later. Ignored when
    /// `workItemID` is not the currently pending confirmation.
    func cancelMergeRevisionConfirmation(workItemID: String, confirmationID: UUID) {
        let pending = pendingMergeRevisionConfirmation
        let matchesPending = pending?.workItemID == workItemID && pending?.id == confirmationID
        MergeRequestDiagnostics.record("confirmation_answer", requestID: matchesPending ? (pending?.requestID ?? "") : "", body: ["work_item_id": workItemID, "dialog": "open_revisions", "answer": "cancel", "matches_pending": matchesPending])
        guard let confirmation = pending, matchesPending else { return }
        pendingMergeRevisionConfirmation = nil
        cancelNavigatorReadyMerge(for: workItemID)
        mergingWhenReadyIDs.remove(confirmation.workItemID)
        mergeErrorNoticesByTaskID.removeValue(forKey: workItemID)
        mergeRevisionConfirmationOrigins.removeValue(forKey: confirmation.workItemID)
        mergeViewerPresentationIDsByTaskID.removeValue(forKey: confirmation.workItemID)
        presentNextQueuedMergeRevisionConfirmationIfNeeded()
    }

    /// Presents the next queued confirmation (if any) on the next runloop
    /// tick, after the current one has already cleared. Deferring is
    /// required for the alert to re-present at all: SwiftUI's
    /// `isPresented`/`presenting:` alert only triggers on a genuine
    /// false→true transition, so setting the property directly to the next
    /// value in the same call as clearing the old one would never surface a
    /// second dialog.
    ///
    /// The queued item stays in the array until this callback runs. If
    /// `handleMergeConfirmation` installs a new pending confirmation in
    /// between, the callback leaves the queue untouched rather than
    /// overwriting that newer pending item. Failures clear the queue
    /// directly, independently of the RPC guard.
    private func presentNextQueuedMergeRevisionConfirmationIfNeeded() {
        guard pendingMergeRevisionConfirmation == nil, !queuedMergeRevisionConfirmations.isEmpty else { return }
        DispatchQueue.main.async { [weak self] in
            guard let self else { return }
            guard self.pendingMergeRevisionConfirmation == nil else { return }
            guard !self.queuedMergeRevisionConfirmations.isEmpty else { return }
            self.pendingMergeRevisionConfirmation = self.queuedMergeRevisionConfirmations.removeFirst()
        }
    }

    func clearMergeRevisionConfirmation(for workItemID: String) {
        queuedMergeRevisionConfirmations.removeAll { $0.workItemID == workItemID }
        if pendingMergeRevisionConfirmation?.workItemID == workItemID {
            pendingMergeRevisionConfirmation = nil
        }
        mergeRevisionConfirmationOrigins.removeValue(forKey: workItemID)
        mergeViewerPresentationIDsByTaskID.removeValue(forKey: workItemID)
        presentNextQueuedMergeRevisionConfirmationIfNeeded()
    }

    private func presentingSurface(for confirmation: MergeRevisionConfirmation) -> MergeRevisionConfirmationOrigin {
        if confirmation.origin == .reviewGuideViewer, isReviewGuideViewerWindowOpen {
            return .reviewGuideViewer
        }
        return .board
    }

    /// Ask the engine to lease a workspace for the given Review-column
    /// task's PR branch and open a terminal there. Opens the window
    /// immediately with preparation progress; the terminal becomes live once
    /// the engine sends back `ReviewTerminalReady`.
    func openReviewTerminal(for task: WorkTask) {
        guard let prURL = task.prURL, !prURL.isEmpty else { return }
        if case .loading = reviewTerminalVM.state, reviewTerminalVM.workItemID == task.id {
            // Same task still loading — just re-focus the window.
            reviewTerminalOpener?()
            return
        }
        if case .ready(let content) = reviewTerminalVM.state, let leaseID = content.leaseID {
            releaseReviewTerminal(leaseID: leaseID)
        }
        reviewTerminalVM.begin(workItemID: task.id, taskName: task.name)
        reviewTerminalOpener?()
        openingReviewTerminalIDs.insert(task.id)
        reviewTerminalVM.onPreparationStopped = { [weak self] in
            self?.openingReviewTerminalIDs.remove(task.id)
        }
        let requestID = engine.sendOpenReviewTerminal(workItemID: task.id)
        reviewTerminalVM.bind(requestID: requestID)
        if requestID == nil {
            openingReviewTerminalIDs.remove(task.id)
        }
    }

    /// Notify the engine that the review terminal for `leaseID` has
    /// closed so the workspace lease can be released. Called from the
    /// `ReviewTerminalView.onDisappear` handler.
    func releaseReviewTerminal(leaseID: String) {
        engine.sendReleaseReviewTerminal(leaseID: leaseID)
    }

    /// Ask the engine for a terminal into a Doing-column task's already-
    /// live execution workspace — no new lease, just the path the running
    /// worker is already using. Opens the same window as
    /// `openReviewTerminal` with preparation progress; becomes live once the
    /// engine sends back `LiveWorkspaceTerminalReady`. Unlike the review
    /// flow, the window's `onDisappear` never releases a lease, since the
    /// worker owns it for the lifetime of its run.
    func openLiveWorkspaceTerminal(for task: WorkTask) {
        if case .loading = reviewTerminalVM.state, reviewTerminalVM.workItemID == task.id {
            // Same task still loading — just re-focus the window.
            reviewTerminalOpener?()
            return
        }
        if case .ready(let content) = reviewTerminalVM.state, let leaseID = content.leaseID {
            releaseReviewTerminal(leaseID: leaseID)
        }
        reviewTerminalVM.begin(workItemID: task.id, taskName: task.name)
        reviewTerminalOpener?()
        openingLiveWorkspaceTerminalIDs.insert(task.id)
        reviewTerminalVM.onPreparationStopped = { [weak self] in
            self?.openingLiveWorkspaceTerminalIDs.remove(task.id)
        }
        let requestID = engine.sendOpenLiveWorkspaceTerminal(workItemID: task.id)
        reviewTerminalVM.bind(requestID: requestID)
        if requestID == nil {
            openingLiveWorkspaceTerminalIDs.remove(task.id)
        }
    }
}
