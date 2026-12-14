import Foundation

/// Opening PR review guides in the shared async markdown viewer, and the
/// Review-card Retry affordance. Mirrors `ChatViewModel+DesignDocs.swift`'s
/// `openDesignDocViaEngine` / `applyContentToAsyncViewerIfPending` shape,
/// with the immutable version id (rather than a repo/path/ref triple) as
/// the response-identity key. See
/// `tools/boss/docs/designs/automatic-pr-review-guides.md`, "Review card
/// and viewer".
/// Snapshot of a task's authoritative review-guide state at the moment a
/// client request error was recorded, so later engine progress or publication
/// clears the stale client error while unrelated task updates keep it.
struct ReviewGuideErrorBaseline: Equatable {
    let lifecycle: String?
    let readableVersionId: String?
    let selectedComparisonId: String?
    let staleSource: Bool?
    let error: String?

    init(task: WorkTask?) {
        self.lifecycle = task?.reviewGuideLifecycle
        self.readableVersionId = task?.reviewGuideReadableVersionId
        self.selectedComparisonId = task?.reviewGuideSelectedComparisonId
        self.staleSource = task?.reviewGuideStaleSource
        self.error = task?.reviewGuideError
    }
}

extension ChatViewModel {
    /// A replacement document or closed window cannot inherit a prior merge action.
    func invalidateReviewGuideViewerPresentation() {
        reviewGuideViewerPresentationID = UUID()
        mergeViewerPresentationIDsByTaskID.removeAll()
    }

    /// Open a task's current readable review-guide version in the async
    /// markdown viewer. No-op when the task has no readable version yet —
    /// the card only ever shows the document button when one exists, so
    /// this should not be reachable without one, but a live task can race
    /// the click (e.g. a concurrent history change clears the pointer).
    @MainActor
    func openReviewGuide(for task: WorkTask) {
        guard let versionId = task.reviewGuideReadableVersionId else { return }
        openReviewGuide(versionId: versionId, rootTaskId: task.id, onOpen: !shouldRequestReviewGuideOnOpen(task))
        // The version on hand may be for an earlier head of the PR.
        requestReviewGuideOnOpen(for: task)
    }

    /// Open one guide version in the viewer window. `onOpen` is true for a
    /// person opening a guide, false for switching versions inside a viewer or
    /// retrying a failed load, which the engine does not count as opens.
    @MainActor
    func openReviewGuide(versionId: String, rootTaskId: String, onOpen: Bool = true) {
        invalidateReviewGuideViewerPresentation()
        pendingReviewGuideVersionId = versionId
        pendingReviewGuideRootTaskId = rootTaskId
        loadAttachments(taskId: rootTaskId)
        // Clear the design-doc / task-description identity guards for this
        // shared singleton window so a late reply for either cannot
        // overwrite the guide we are about to show.
        pendingAsyncViewerRef = nil
        asyncMarkdownViewerVM.clickStartTime = Date()
        asyncMarkdownViewerVM.collapsedByDefaultHeadings = []
        asyncMarkdownViewerVM.reviewGuideRootTaskId = rootTaskId
        asyncMarkdownViewerVM.reviewGuideGeneratedAt = nil
        asyncMarkdownViewerVM.reviewGuideComparisonId = nil
        asyncMarkdownViewerVM.state = .loading(title: reviewGuideViewerTitle(rootTaskId: rootTaskId))
        asyncMarkdownViewerVM.staleReason = nil
        asyncMarkdownViewerVM.canRetry = false
        asyncMarkdownViewerVM.onRetry = { [weak self] in
            if let self, let task = self.task(withID: rootTaskId) { self.retryReviewGuide(for: task) }
        }
        asyncMarkdownViewerVM.pendingRenderProjectShortID = nil
        asyncMarkdownViewerOpener?()
        pendingReviewGuideRequestId = engine.sendGetReviewGuideContent(versionID: versionId, onOpen: onOpen)
        if pendingReviewGuideRequestId == nil {
            asyncMarkdownViewerVM.state = .failed(title: "Review guide", message: "Guide request could not be sent. Reconnect and retry.")
            asyncMarkdownViewerVM.canRetry = true
            asyncMarkdownViewerVM.onRetry = { [weak self] in
                self?.openReviewGuide(versionId: versionId, rootTaskId: rootTaskId, onOpen: false)
            }
        }
    }

    /// Load a guide version into the navigator's inline reader. `onOpen` is
    /// true for the load that follows a person opening the Review tab; the
    /// engine counts it. A guide the reader already holds is not fetched
    /// again, so that open is reported with a fetch whose reply is not wanted.
    func loadNavigatorReviewGuide(for root: WorkTask, versionID: String? = nil, refresh: Bool = false, onOpen: Bool = false) {
        let countContentOpen = onOpen && !shouldRequestReviewGuideOnOpen(root)
        var fetched = false
        navigatorReviewGuides.load(root: root, versionID: versionID, refresh: refresh) {
            fetched = true
            return engine.sendGetReviewGuideContent(versionID: $0, onOpen: countContentOpen)
        }
        if countContentOpen, !fetched,
           let heldVersionID = versionID ?? root.reviewGuideReadableVersionId {
            _ = engine.sendGetReviewGuideContent(versionID: heldVersionID, onOpen: true)
        }
    }

    /// Whether the task has a readable guide generated for its PR's current
    /// comparison. A guide for an earlier head of the PR is not current.
    func hasCurrentReviewGuide(_ task: WorkTask) -> Bool {
        task.reviewGuideReadableVersionId != nil && task.reviewGuideStaleSource != true
    }

    /// The navigator's Review tab came up for `root`. Returns whether this is a
    /// new open (the tab was not already showing this root). A new open asks the
    /// engine for a guide when there is none for the PR's current comparison.
    @MainActor
    func reviewGuideSurfaceOpened(root: WorkTask) -> Bool {
        guard reviewGuideSurfaceRootTaskID != root.id else { return false }
        reviewGuideSurfaceRootTaskID = root.id
        requestReviewGuideOnOpen(for: root)
        return true
    }

    @MainActor
    func reviewGuideSurfaceClosed(rootTaskID: String) {
        if reviewGuideSurfaceRootTaskID == rootTaskID { reviewGuideSurfaceRootTaskID = nil }
    }

    /// Generate-on-open: a person opening a PR's guide when none exists for its
    /// current comparison asks the engine for one, through the ordinary generate
    /// request marked as made on open. Whether the guide is made now, was
    /// already queued, or is held for the PR to be ready is the engine's
    /// business; the app does not know which experiment arm a PR is in. The
    /// engine runs one attempt per PR, so asking again while one is live is safe.
    ///
    /// Not asked for work that the engine reports as ineligible for a
    /// review guide (design and investigation PRs), nor for a PR with no
    /// URL. The eligibility flag is engine-owned; the app does not
    /// reimplement the rule from `kind`/`status`. Failed guides are
    /// reported too; the engine counts the open without retrying the failed
    /// attempt.
    func shouldRequestReviewGuideOnOpen(_ task: WorkTask) -> Bool {
        task.reviewGuideEligible == true && task.generateReviewGuideMenuTitle != nil && !hasCurrentReviewGuide(task)
    }

    @MainActor
    func requestReviewGuideOnOpen(for task: WorkTask) {
        guard shouldRequestReviewGuideOnOpen(task) else { return }
        if let requestID = engine.sendGenerateReviewGuide(rootTaskID: task.id, idempotencyToken: UUID().uuidString, onOpen: true) {
            reviewGuideOpenRequests.insert(requestID)
        }
    }

    /// Window title for a review guide, shared by the loading and loaded
    /// states so the title does not change while the content arrives.
    @MainActor
    func reviewGuideViewerTitle(rootTaskId: String?) -> String {
        rootTaskId.flatMap { task(withID: $0) }.map { "Review guide: \($0.name)" } ?? "Review guide"
    }

    /// Apply a `review_guide_content` reply. Dropped when `versionId` no
    /// longer matches the pending open (response-identity guard) — a
    /// stale/late response for a since-abandoned guide must never overwrite
    /// whatever the user has since opened in this shared window. Only a
    /// `nil` content for the CURRENTLY pending version counts as a real
    /// failure worth showing.
    @MainActor
    func applyReviewGuideContent(versionId: String, content: ReviewGuideVersionContent?, requestId: String? = nil) {
        guard pendingReviewGuideVersionId == versionId,
              requestId == nil || pendingReviewGuideRequestId == requestId else { return }
        pendingReviewGuideRequestId = nil
        guard let content else {
            asyncMarkdownViewerVM.state = .failed(
                title: "Review guide",
                message: "This review guide is no longer available."
            )
            return
        }
        let rootTaskId = pendingReviewGuideRootTaskId
        let title = reviewGuideViewerTitle(rootTaskId: rootTaskId)
        asyncMarkdownViewerVM.renderStartTime = Date()
        asyncMarkdownViewerVM.renderContentID = UUID()
        asyncMarkdownViewerVM.staleReason = nil
        asyncMarkdownViewerVM.canRetry = false
        asyncMarkdownViewerVM.reviewGuideGeneratedAt = content.generatedAt
        asyncMarkdownViewerVM.reviewGuideComparisonId = content.comparisonId
        asyncMarkdownViewerVM.state = .loaded(title: title, markdown: content.markdown, artifact: .reviewGuide(seriesID: content.seriesId, versionID: content.id))
    }

    /// Called directly from the card's generation menu action. Uses the same
    /// in-flight guard and queued/error replies as Retry.
    func generateReviewGuide(for task: WorkTask) {
        guard !retryingReviewGuideRootTaskIDs.contains(task.id) else { return }
        retryingReviewGuideRootTaskIDs.insert(task.id)
        clearReviewGuideRequestError(for: task.id)
        if let requestID = engine.sendGenerateReviewGuide(rootTaskID: task.id, idempotencyToken: UUID().uuidString) {
            reviewGuideRequests[requestID] = task.id
        } else {
            failReviewGuideRequests(
                message: "Reconnect to Boss and retry.",
                taskID: task.id,
                surfaceOffReviewBanner: false
            )
            showDisconnectedActionNotice()
        }
    }

    /// Ask the engine for another generation attempt. Guards against a
    /// duplicate tap while one is already in flight for this task.
    func retryReviewGuide(for task: WorkTask) {
        guard !retryingReviewGuideRootTaskIDs.contains(task.id) else { return }
        retryingReviewGuideRootTaskIDs.insert(task.id)
        clearReviewGuideRequestError(for: task.id)
        if let requestID = engine.sendRetryReviewGuide(rootTaskID: task.id, idempotencyToken: UUID().uuidString) {
            reviewGuideRequests[requestID] = task.id
        } else {
            failReviewGuideRequests(
                message: "Reconnect to Boss and retry.",
                taskID: task.id,
                surfaceOffReviewBanner: false
            )
            showDisconnectedActionNotice()
        }
    }

    /// Whether `RetryReviewGuide` has an engine-recorded failed refresh on an
    /// existing series with a captured comparison to resume incrementally.
    /// Client-side request errors (e.g. a failed send before reaching the
    /// engine) and series with no captured comparison fall back to
    /// `GenerateReviewGuide`, which recaptures sources and starts a full run.
    func shouldResumeReviewGuideRetry(for task: WorkTask) -> Bool {
        reviewGuideRequestErrors[task.id] == nil
            && task.reviewGuideLifecycle == "failed"
            && task.reviewGuideReadableVersionId != nil
            && task.reviewGuideSelectedComparisonId != nil
    }

    /// Resume an engine-recorded refresh failure incrementally via
    /// `RetryReviewGuide`, or fall back to `GenerateReviewGuide` for client
    /// request failures and series with no captured comparison to resume.
    func retryOrGenerateReviewGuide(for task: WorkTask) {
        if shouldResumeReviewGuideRetry(for: task) {
            retryReviewGuide(for: task)
        } else {
            generateReviewGuide(for: task)
        }
    }

    /// Apply a `review_guide_retry_queued` reply — clears the in-flight
    /// guard for the echoed task. The card's own state
    /// (`reviewGuideLifecycle` / `reviewGuideReadableVersionId`) updates
    /// through the normal task event pipeline once the engine's broadcast
    /// lands, not from this reply directly.
    func applyReviewGuideRetryQueued(rootTaskId: String) {
        retryingReviewGuideRootTaskIDs.remove(rootTaskId)
        reviewGuideRequests = reviewGuideRequests.filter { $0.value != rootTaskId }
        clearReviewGuideRequestError(for: rootTaskId)
    }

    func clearReviewGuideRequestError(for taskID: String) {
        reviewGuideRequestErrors.removeValue(forKey: taskID)
        reviewGuideRequestErrorBaselines.removeValue(forKey: taskID)
    }

    func reconcileReviewGuideRequestErrors(from tasks: [WorkTask]) {
        guard !reviewGuideRequestErrors.isEmpty else { return }
        for task in tasks where reviewGuideRequestErrors[task.id] != nil {
            let current = ReviewGuideErrorBaseline(task: task)
            let isActiveProgress = task.reviewGuideLifecycle == "queued" || task.reviewGuideLifecycle == "generating"
            if isActiveProgress || reviewGuideRequestErrorBaselines[task.id] != current {
                clearReviewGuideRequestError(for: task.id)
            }
        }
    }

    func failReviewGuideRequests(
        message: String,
        taskID: String? = nil,
        surfaceOffReviewBanner: Bool = true
    ) {
        let ids = taskID.map { Set([$0]) } ?? retryingReviewGuideRootTaskIDs
        var needsBanner = false
        for id in ids {
            let currentTask = task(withID: id)
            reviewGuideRequestErrors[id] = message
            reviewGuideRequestErrorBaselines[id] = ReviewGuideErrorBaseline(task: currentTask)
            retryingReviewGuideRootTaskIDs.remove(id)
            if currentTask?.boardColumn != .review {
                needsBanner = true
            }
        }
        reviewGuideRequests = reviewGuideRequests.filter { !ids.contains($0.value) }
        if surfaceOffReviewBanner && needsBanner {
            workErrorMessage = message
        }
    }
}
