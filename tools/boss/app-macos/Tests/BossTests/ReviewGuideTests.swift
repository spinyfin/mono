import AppKit
import SwiftUI
import XCTest
@testable import Boss

/// Covers the PR review-guide viewer-open flow — the response-identity
/// guard, old-content retention, and Retry in-flight guard — plus isolated
/// renders of the card/popover badge across its five brief states. See
/// `tools/boss/docs/designs/automatic-pr-review-guides.md`, "Review card
/// and viewer".
@MainActor
final class ReviewGuideTests: XCTestCase {

    func testHeaderPRLinkUsesCardDiffNavigation() throws {
        var task = Self.makeTask(id: "root", readableVersionId: nil)
        let url = "https://www.github.com/spinyfin/mono/pull/5020"
        task.prURL = url
        let header = ReviewGuideViewerHeader(chatModel: makeModel(), rootTaskId: task.id, generatedAt: nil)
        let link = try XCTUnwrap(header.pullRequestLink(for: task))
        var destinations: [(String, String)] = []
        link.open { destinations.append(($0, $1)) }
        PRDiffLink(urlString: url, font: .caption).open { destinations.append(($0, $1)) }
        XCTAssertEqual(destinations.map(\.0), ["pr-diff", "pr-diff"])
        XCTAssertEqual(destinations.map(\.1), [
            "https://github.com/spinyfin/mono/pull/5020",
            "https://github.com/spinyfin/mono/pull/5020",
        ])
        XCTAssertEqual(link.title, "spinyfin/mono #5020")
        task.prURL = nil
        XCTAssertNil(header.pullRequestLink(for: task))
    }

    func testDisconnectedGenerationAndRetryShowNonModalNotice() {
        let model = makeModel()
        let task = Self.makeTask(id: "root", readableVersionId: nil)
        model.generateReviewGuide(for: task)
        XCTAssertNil(model.workErrorMessage)
        XCTAssertTrue(model.disconnectedActionNotice?.contains("try again") == true)
        XCTAssertTrue(model.retryingReviewGuideRootTaskIDs.isEmpty)
        model.disconnectedActionNotice = nil
        model.retryReviewGuide(for: task)
        XCTAssertNil(model.workErrorMessage)
        XCTAssertTrue(model.disconnectedActionNotice?.contains("try again") == true)
        XCTAssertTrue(model.retryingReviewGuideRootTaskIDs.isEmpty)
    }

    func testSkippedAndStaleGuidesOfferGenerationOnlyInMenus() {
        var task = Self.makeTask(id: "root", readableVersionId: nil)
        task.reviewGuideEligible = false
        task.reviewGuideSkipReason = "Automatic guides are skipped for documents."
        XCTAssertEqual(task.generateReviewGuideMenuTitle, "Generate Review Guide")
        XCTAssertFalse(makeModel().shouldRequestReviewGuideOnOpen(task))
        let presentation = ReviewGuideCardPresentation.from(
            lifecycle: nil, readableVersionId: nil, canGenerate: task.isEligibleForReviewGuide
        )
        XCTAssertNil(presentation, "the footer offers nothing for an ineligible PR")
        let stale = ReviewGuideCardPresentation.from(lifecycle: "idle", readableVersionId: "old", staleSource: true)
        XCTAssertTrue(stale?.showsDocumentButton == true)
        XCTAssertTrue(stale?.showsGenerate == false)
    }

    func testGenerationErrorsStayOnTheRequestingCard() {
        let model = makeModel()
        model.retryingReviewGuideRootTaskIDs = ["one", "two"]
        model.reviewGuideRequests = ["request-one": "one", "request-two": "two"]
        model.applyEventForTest(.workError(message: "capture failed", requestId: "request-one"))
        XCTAssertEqual(model.reviewGuideRequestErrors["one"], "capture failed")
        XCTAssertNil(model.reviewGuideRequestErrors["two"])
        XCTAssertEqual(model.retryingReviewGuideRootTaskIDs, ["two"])
        model.applyReviewGuideRetryQueued(rootTaskId: "two")
        XCTAssertTrue(model.reviewGuideRequests.isEmpty)
    }

    // MARK: - Opening

    func testGenerateMenuVisibilityAndLabelIncludingDoneWork() {
        var task = Self.makeTask(id: "task_1", readableVersionId: nil)
        for url: String? in [nil, "", " "] {
            task.prURL = url
            XCTAssertNil(task.generateReviewGuideMenuTitle)
        }
        task.prURL = "https://github.com/acme/widget/pull/9"
        for status in ["in_review", "done"] {
            task.status = status
            task.reviewGuideReadableVersionId = nil
            XCTAssertEqual(task.generateReviewGuideMenuTitle, "Generate Review Guide")
            task.reviewGuideReadableVersionId = "old-guide"
            XCTAssertEqual(task.generateReviewGuideMenuTitle, "Regenerate Review Guide")
        }
    }

    func testRevisionCardDoesNotOfferGeneration() {
        var task = Self.makeTask(id: "revision", readableVersionId: nil, kind: "revision")
        // The engine reports revision cards ineligible (the chain root owns
        // the review-guide series); the app must not override that.
        task.reviewGuideEligible = false
        XCTAssertNotNil(task.prURL)
        XCTAssertNil(task.generateReviewGuideMenuTitle)
    }

    func testGenerateMenuVisibilityFollowsEngineEligibility() {
        var task = Self.makeTask(id: "task_1", readableVersionId: nil)
        task.reviewGuideEligible = false
        XCTAssertNil(task.generateReviewGuideMenuTitle)
        task.reviewGuideEligible = true
        XCTAssertEqual(task.generateReviewGuideMenuTitle, "Generate Review Guide")
        // No engine verdict (an older payload) must not offer the action.
        task.reviewGuideEligible = nil
        XCTAssertNil(task.generateReviewGuideMenuTitle)
    }

    func testCaptureProgressUsesInFlightStateAndClearsOnError() {
        let model = makeModel()
        var task = Self.makeTask(id: "root", readableVersionId: nil)
        task.reviewGuideLifecycle = nil
        func snapshot(_ column: WorkBoardColumnKey) -> WorkCardSnapshot {
            model.workCardSnapshot(
                for: task, column: column, isSelected: false, isFrontierHighlighted: false,
                boardStyle: .classic, liveState: nil
            )
        }
        XCTAssertEqual(snapshot(.review).reviewGuidePresentation?.kind, .generate)
        model.retryingReviewGuideRootTaskIDs.insert(task.id)
        XCTAssertEqual(snapshot(.review).reviewGuidePresentation?.kind, .generating)
        XCTAssertEqual(snapshot(.done).reviewGuidePresentation?.kind, .generating)
        task.reviewGuideReadableVersionId = "old"
        XCTAssertEqual(snapshot(.review).reviewGuidePresentation?.kind, .refreshing)
        XCTAssertEqual(snapshot(.review).reviewGuidePresentation?.readableVersionId, "old")
        model.reviewGuideRequests["request"] = task.id
        model.applyEventForTest(.workError(message: "capture failed", requestId: "request"))
        XCTAssertEqual(snapshot(.review).reviewGuidePresentation?.kind, .refreshFailed)
        XCTAssertEqual(snapshot(.review).reviewGuidePresentation?.error, "capture failed")
    }

    func testFailedPresentationRendersEngineProvidedReason() {
        let reason = "Codex refused to trust the session hooks.\nSee ~/.codex/logs."
        let failed = ReviewGuideCardPresentation.from(
            lifecycle: "failed",
            readableVersionId: nil,
            error: reason
        )
        XCTAssertEqual(failed?.kind, .failed)
        XCTAssertEqual(failed?.error, reason)
        XCTAssertEqual(failed?.errorSummary, "Codex refused to trust the session hooks.")
        XCTAssertTrue(failed?.tooltip.contains("Codex refused to trust the session hooks.") ?? false)
        XCTAssertTrue(failed?.accessibilityLabel.contains("Codex refused to trust the session hooks.") ?? false)

        let refreshFailed = ReviewGuideCardPresentation.from(
            lifecycle: "failed",
            readableVersionId: "prgv_1",
            error: reason
        )
        XCTAssertEqual(refreshFailed?.kind, .refreshFailed)
        XCTAssertTrue(refreshFailed?.tooltip.contains(reason) ?? false)

        var task = Self.makeTask(id: "root", readableVersionId: nil)
        task.reviewGuideLifecycle = "failed"
        task.reviewGuideError = reason
        let model = makeModel()
        let snapshot = model.workCardSnapshot(
            for: task, column: .review, isSelected: false, isFrontierHighlighted: false,
            boardStyle: .classic, liveState: nil
        )
        XCTAssertEqual(snapshot.reviewGuidePresentation?.error, reason)
        XCTAssertEqual(
            snapshot.reviewGuidePresentation?.errorSummary,
            "Codex refused to trust the session hooks."
        )

        let viewer = ReviewGuideViewerCurrentness.from(
            lifecycle: "failed",
            readableVersionId: nil,
            selectedComparisonId: nil,
            displayedVersionId: nil,
            displayedComparisonId: nil,
            error: reason
        )
        guard case .failed(let viewerError) = viewer.status else {
            return XCTFail("failed lifecycle with no readable version must surface the engine reason")
        }
        XCTAssertEqual(viewerError, reason)
    }

    func testContextMenuFailureTitleUsesErrorSummary() {
        let reason = "Codex refused to trust the session hooks.\nSee ~/.codex/logs."
        let failed = ReviewGuideCardPresentation.from(
            lifecycle: "failed",
            readableVersionId: nil,
            error: reason
        )
        XCTAssertEqual(
            failed?.contextMenuFailureTitle,
            "Last attempt failed: Codex refused to trust the session hooks."
        )

        let ready = ReviewGuideCardPresentation.from(lifecycle: "ready", readableVersionId: "prgv_1")
        XCTAssertNil(ready?.contextMenuFailureTitle)

        let failedWithoutReason = ReviewGuideCardPresentation.from(
            lifecycle: "failed",
            readableVersionId: nil
        )
        XCTAssertNil(failedWithoutReason?.contextMenuFailureTitle)
    }

    func testGeneratingPresentationKeepsProgressAndPriorDocument() {
        let initial = ReviewGuideCardPresentation.from(lifecycle: "generating", readableVersionId: nil)
        XCTAssertEqual(initial?.kind, .generating)
        XCTAssertEqual(initial?.showsProgress, true)
        XCTAssertEqual(initial?.showsDocumentButton, false)
        let refresh = ReviewGuideCardPresentation.from(lifecycle: "generating", readableVersionId: "old")
        XCTAssertEqual(refresh?.kind, .refreshing)
        XCTAssertEqual(refresh?.showsProgress, true)
        XCTAssertEqual(refresh?.showsDocumentButton, true)
        XCTAssertEqual(refresh?.readableVersionId, "old")
        let viewer = ReviewGuideViewerCurrentness.from(
            lifecycle: "generating", readableVersionId: "old", selectedComparisonId: "comparison",
            displayedVersionId: "old", displayedComparisonId: "comparison"
        )
        XCTAssertEqual(viewer.status, .refreshing)
    }

    func testGenerateUsesWireRequestAndSurfacesDisconnectedError() {
        let model = makeModel()
        var sent: [[String: Any]] = []
        model.engine.outboundRecorder = { sent.append($0) }
        let task = Self.makeTask(id: "task_1", readableVersionId: nil)
        model.generateReviewGuide(for: task)
        XCTAssertEqual(sent.count, 1)
        XCTAssertEqual(sent[0]["type"] as? String, "generate_review_guide")
        XCTAssertEqual(sent[0]["root_task_id"] as? String, task.id)
        XCTAssertNotNil(UUID(uuidString: sent[0]["idempotency_token"] as? String ?? ""))
        XCTAssertNil(model.workErrorMessage)
        XCTAssertNotNil(model.disconnectedActionNotice)
        XCTAssertFalse(model.retryingReviewGuideRootTaskIDs.contains(task.id))
    }

    func testParseTaskReadsEngineReviewGuideEligibility() {
        let client = EngineClient(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        let base: [String: Any] = [
            "id": "design",
            "product_id": "prod_test",
            "kind": "design",
            "name": "Design",
            "description": "",
            "status": "todo",
            "created_at": "2026-05-14T00:00:00Z",
            "updated_at": "2026-05-14T00:00:00Z",
        ]
        var ineligible = base
        ineligible["review_guide_eligible"] = false
        ineligible["review_guide_skip_reason"] = "No guide: doc-only PR"
        XCTAssertEqual(client.parseTask(ineligible)?.reviewGuideEligible, false)
        XCTAssertEqual(client.parseTask(ineligible)?.reviewGuideSkipReason, "No guide: doc-only PR")
        var eligible = base
        eligible["review_guide_eligible"] = true
        XCTAssertEqual(client.parseTask(eligible)?.reviewGuideEligible, true)
        XCTAssertNil(client.parseTask(eligible)?.reviewGuideSkipReason)
        XCTAssertNil(client.parseTask(base)?.reviewGuideEligible)
        XCTAssertNil(client.parseTask(base)?.reviewGuideSkipReason)
    }

    func testGenerationRefusalClearsInFlightAndSurfacesEngineMessage() {
        let model = makeModel()
        model.retryingReviewGuideRootTaskIDs.insert("root")
        model.applyEventForTest(.reviewGuideGenerationRefused(
            rootTaskId: "root",
            reason: "doc_only",
            message: "review guides are only generated for implementation PRs",
            requestId: "request"
        ))
        XCTAssertFalse(model.retryingReviewGuideRootTaskIDs.contains("root"))
        XCTAssertEqual(
            model.reviewGuideRequestErrors["root"],
            "review guides are only generated for implementation PRs"
        )
    }

    func testOnOpenRefusalLeavesOtherLoadsAndExplicitRetryAlone() {
        let model = makeModel()
        model.reviewGuideOpenRequests = ["open-request", "other-open"]
        model.retryingReviewGuideRootTaskIDs.insert("explicit")
        model.attachmentsInFlightTaskIDs.insert("root")
        model.applyEventForTest(.workError(message: "source access refused", requestId: "open-request"))
        XCTAssertNil(model.workErrorMessage)
        XCTAssertNil(model.attachmentsLoadFailureByTaskID["root"])
        XCTAssertTrue(model.attachmentsInFlightTaskIDs.contains("root"))
        XCTAssertEqual(model.retryingReviewGuideRootTaskIDs, ["explicit"])
        XCTAssertEqual(model.reviewGuideOpenRequests, ["other-open"])
    }

    func testOnOpenReplySettlesOnlyItsOwnRequest() {
        let model = makeModel()
        model.reviewGuideOpenRequests = ["open-request", "other-open"]
        model.retryingReviewGuideRootTaskIDs.insert("root")
        let attempt = ReviewGuideAttempt(id: "attempt", seriesId: "series", comparisonId: "comparison", requestEpoch: 1, status: "queued", error: nil)
        model.applyEventForTest(.reviewGuideRetryQueued(rootTaskId: "root", attempt: attempt, alreadyRequested: true, requestId: "open-request"))
        XCTAssertEqual(model.reviewGuideOpenRequests, ["other-open"])
        XCTAssertEqual(model.retryingReviewGuideRootTaskIDs, ["root"])
        XCTAssertNil(model.workErrorMessage)
    }

    // MARK: - Generate on open

    private func recordedRequests(_ model: ChatViewModel) -> RequestLog {
        let log = RequestLog()
        model.engine.outboundRecorder = { log.all.append($0) }
        return log
    }

    /// Only the review-guide requests: opening a guide also loads attachments.
    private final class RequestLog {
        var all: [[String: Any]] = []
        var sent: [[String: Any]] {
            all.filter { ["get_review_guide_content", "generate_review_guide"].contains($0["type"] as? String ?? "") }
        }
        func types() -> [String] { sent.compactMap { $0["type"] as? String } }
    }

    func testOpeningAPRWithNoGuideAsksForOneThroughTheGenerateRequestMarkedAsOnOpen() {
        let model = makeModel()
        let log = recordedRequests(model)
        let task = Self.makeTask(id: "task_1", readableVersionId: nil)
        XCTAssertTrue(model.reviewGuideSurfaceOpened(root: task))
        XCTAssertEqual(log.types(), ["generate_review_guide"])
        XCTAssertEqual(log.sent[0]["root_task_id"] as? String, task.id)
        XCTAssertEqual(log.sent[0]["on_open"] as? Bool, true)
        // The tab's inputs changing while it stays up is not another visit.
        XCTAssertFalse(model.reviewGuideSurfaceOpened(root: task))
        XCTAssertEqual(log.sent.count, 1)
        // Leaving and coming back is.
        model.reviewGuideSurfaceClosed(rootTaskID: task.id)
        model.retryingReviewGuideRootTaskIDs.removeAll()
        XCTAssertTrue(model.reviewGuideSurfaceOpened(root: task))
        XCTAssertEqual(log.sent.count, 2)
    }

    func testOpeningAPRWithACurrentGuideDoesNotAskForAnother() {
        let model = makeModel()
        let log = recordedRequests(model)
        let task = Self.makeTask(id: "task_1", readableVersionId: "prgv_1")
        XCTAssertTrue(model.reviewGuideSurfaceOpened(root: task))
        XCTAssertEqual(log.sent.count, 0)
        XCTAssertFalse(model.retryingReviewGuideRootTaskIDs.contains(task.id))
    }

    func testAGuideForAnEarlierHeadCountsAsNoCurrentGuideOnOpen() {
        let model = makeModel()
        let log = recordedRequests(model)
        var task = Self.makeTask(id: "task_1", readableVersionId: "prgv_old")
        task.reviewGuideStaleSource = true
        XCTAssertFalse(model.hasCurrentReviewGuide(task))
        model.openReviewGuide(for: task)
        // The old version opens, and the engine is asked for one for the new head.
        XCTAssertEqual(log.types(), ["get_review_guide_content", "generate_review_guide"])
        XCTAssertNil(log.sent[0]["on_open"])
        XCTAssertEqual(log.sent[1]["on_open"] as? Bool, true)
        XCTAssertEqual(log.sent.filter { ($0["on_open"] as? Bool) == true }.count, 1)
    }

    func testGenerateOnOpenSkipsWorkThatGetsNoAutomaticGuideAndCountsFailedGuides() {
        let model = makeModel()
        let log = recordedRequests(model)
        for kind in ["design", "investigation"] {
            var task = Self.makeTask(id: "doc_\(kind)", readableVersionId: nil, kind: kind)
            task.reviewGuideEligible = false
            XCTAssertTrue(model.reviewGuideSurfaceOpened(root: task))
        }
        var failed = Self.makeTask(id: "failed", readableVersionId: nil)
        failed.reviewGuideLifecycle = "failed"
        XCTAssertTrue(model.reviewGuideSurfaceOpened(root: failed))
        var noPR = Self.makeTask(id: "no_pr", readableVersionId: nil)
        noPR.prURL = nil
        XCTAssertTrue(model.reviewGuideSurfaceOpened(root: noPR))
        var revision = Self.makeTask(id: "revision", readableVersionId: nil, kind: "revision")
        revision.reviewGuideEligible = false
        XCTAssertTrue(model.reviewGuideSurfaceOpened(root: revision))
        XCTAssertEqual(log.types(), ["generate_review_guide"])
        XCTAssertEqual(log.sent[0]["root_task_id"] as? String, failed.id)
        XCTAssertEqual(log.sent[0]["on_open"] as? Bool, true)
    }

    func testOnlyAnOpenMarksTheContentFetchAndTheMarkerIsOmittedOtherwise() {
        let model = makeModel()
        let log = recordedRequests(model)
        model.openReviewGuide(versionId: "prgv_1", rootTaskId: "root")
        model.openReviewGuide(versionId: "prgv_2", rootTaskId: "root", onOpen: false)
        XCTAssertEqual(log.sent[0]["on_open"] as? Bool, true)
        XCTAssertNil(log.sent[1]["on_open"], "switching versions in a viewer is not an open")
        model.generateReviewGuide(for: Self.makeTask(id: "task_9", readableVersionId: nil))
        XCTAssertNil(log.sent.last?["on_open"], "a Generate click is not an open")
    }

    func testGenerateSharesRetryGuardAndEngineErrorsAreVisible() {
        let model = makeModel()
        var sent = 0
        model.engine.outboundRecorder = { _ in sent += 1 }
        let task = Self.makeTask(id: "task_1", readableVersionId: nil)
        model.taskIndexByID = [task.id: task]
        model.retryingReviewGuideRootTaskIDs.insert(task.id)
        model.generateReviewGuide(for: task)
        XCTAssertEqual(sent, 0)
        model.reviewGuideRequests["request"] = task.id
        model.applyEventForTest(.workError(message: "source access refused", requestId: "request"))
        XCTAssertEqual(model.reviewGuideRequestErrors[task.id], "source access refused")
        XCTAssertNil(model.workErrorMessage, "Review card surfaces the error inline without a redundant banner")
        XCTAssertFalse(model.retryingReviewGuideRootTaskIDs.contains(task.id))
    }

    func testNonReviewCardGenerationErrorsSurfaceInWorkErrorMessage() {
        let model = makeModel()
        var doneTask = Self.makeTask(id: "done_task", readableVersionId: nil)
        doneTask.status = "done"
        model.taskIndexByID = [doneTask.id: doneTask]

        model.retryingReviewGuideRootTaskIDs.insert(doneTask.id)
        model.reviewGuideRequests["req_work_err"] = doneTask.id
        model.applyEventForTest(.workError(message: "capture failed", requestId: "req_work_err"))
        XCTAssertEqual(model.reviewGuideRequestErrors[doneTask.id], "capture failed")
        XCTAssertEqual(model.workErrorMessage, "capture failed")
        let headerValue = ReviewHeaderValue(model: model, rootID: doneTask.id, seriesID: nil, inline: true)
        XCTAssertEqual(headerValue.reviewGuideRequestError, "capture failed")

        model.workErrorMessage = nil
        model.retryingReviewGuideRootTaskIDs.insert(doneTask.id)
        model.reviewGuideRequests["req_err"] = doneTask.id
        model.applyEventForTest(.error(message: "transport failure", requestId: "req_err"))
        XCTAssertEqual(model.reviewGuideRequestErrors[doneTask.id], "transport failure")
        XCTAssertEqual(model.workErrorMessage, "transport failure")

        model.workErrorMessage = nil
        model.retryingReviewGuideRootTaskIDs.insert(doneTask.id)
        model.applyEventForTest(.reviewGuideGenerationRefused(
            rootTaskId: doneTask.id,
            reason: "doc_only",
            message: "doc PR refused",
            requestId: "req_refused"
        ))
        XCTAssertEqual(model.reviewGuideRequestErrors[doneTask.id], "doc PR refused")
        XCTAssertEqual(model.workErrorMessage, "doc PR refused")
    }

    func testDisconnectErrorReconcilesWhenEngineProgressesAndPublishes() {
        let model = makeModel()
        let product = WorkProduct(
            id: "prod_test",
            name: "Test",
            slug: "test",
            description: "",
            status: "active",
            createdAt: "2026-05-14T00:00:00Z",
            updatedAt: "2026-05-14T00:00:00Z"
        )
        var task = Self.makeTask(id: "root", readableVersionId: nil)
        task.reviewGuideLifecycle = nil
        model.applyWorkTree(
            product: product, projects: [], tasks: [task], chores: [],
            taskRuntimes: [], dependencies: [], ideas: [],
            attentionItems: [], attentionGroups: [], attentionMembers: []
        )

        func snapshot(_ current: WorkTask) -> WorkCardSnapshot {
            model.workCardSnapshot(
                for: current, column: .review, isSelected: false, isFrontierHighlighted: false,
                boardStyle: .classic, liveState: nil
            )
        }

        // Disconnect while Generate is in flight records a client error.
        model.retryingReviewGuideRootTaskIDs.insert(task.id)
        model.reviewGuideRequests["req_1"] = task.id
        model.applyEventForTest(.disconnected)
        XCTAssertEqual(model.reviewGuideRequestErrors[task.id], "Connection lost. Reconnect and retry.")
        XCTAssertEqual(snapshot(task).reviewGuidePresentation?.kind, .failed)

        // An unrelated task update with identical review-guide state preserves the error.
        var unrelated = task
        unrelated.ciRequiredState = "passed"
        model.handleUpdatedWorkItem(.task(unrelated))
        XCTAssertEqual(model.reviewGuideRequestErrors[task.id], "Connection lost. Reconnect and retry.")
        XCTAssertEqual(snapshot(unrelated).reviewGuidePresentation?.kind, .failed)

        // Reconnect full snapshot showing engine progress clears the stale client error.
        var generating = unrelated
        generating.reviewGuideLifecycle = "generating"
        model.applyWorkTree(
            product: product, projects: [], tasks: [generating], chores: [],
            taskRuntimes: [], dependencies: [], ideas: [],
            attentionItems: [], attentionGroups: [], attentionMembers: []
        )
        XCTAssertNil(model.reviewGuideRequestErrors[task.id])
        XCTAssertEqual(snapshot(generating).reviewGuidePresentation?.kind, .generating)

        // Engine publication transitions cleanly to ready.
        var ready = generating
        ready.reviewGuideLifecycle = "ready"
        ready.reviewGuideReadableVersionId = "prgv_1"
        model.handleUpdatedWorkItem(.task(ready))
        XCTAssertNil(model.reviewGuideRequestErrors[task.id])
        XCTAssertEqual(snapshot(ready).reviewGuidePresentation?.kind, .ready)
        XCTAssertEqual(snapshot(ready).reviewGuidePresentation?.readableVersionId, "prgv_1")
    }

    func testOnOpenQueuedReplyClearsStaleClientRequestError() {
        let model = makeModel()
        model.reviewGuideOpenRequests = ["open-request"]
        model.reviewGuideRequestErrors["root"] = "Connection lost. Reconnect and retry."
        let attempt = ReviewGuideAttempt(
            id: "attempt", seriesId: "series", comparisonId: "comparison",
            requestEpoch: 1, status: "queued", error: nil
        )
        model.applyEventForTest(.reviewGuideRetryQueued(
            rootTaskId: "root", attempt: attempt, alreadyRequested: false, requestId: "open-request"
        ))
        XCTAssertNil(model.reviewGuideRequestErrors["root"])
        XCTAssertTrue(model.reviewGuideOpenRequests.isEmpty)
    }

    func testRetryOrGenerateUsesIncrementalRetryOnlyForEngineRefreshFailure() {
        let model = makeModel()
        var sentTypes: [String] = []
        model.engine.outboundRecorder = { payload in
            if let type = payload["type"] as? String {
                sentTypes.append(type)
            }
        }

        // Engine-recorded refresh failure on an existing series with a captured comparison -> retry_review_guide.
        var refreshFailed = Self.makeTask(id: "task_refresh", readableVersionId: "prgv_1")
        refreshFailed.reviewGuideLifecycle = "failed"
        refreshFailed.reviewGuideSelectedComparisonId = "prgc_2"
        model.retryOrGenerateReviewGuide(for: refreshFailed)
        XCTAssertEqual(sentTypes.last, "retry_review_guide")
        model.retryingReviewGuideRootTaskIDs.removeAll()
        model.reviewGuideRequestErrors.removeAll()

        // Client request error -> generate_review_guide.
        model.reviewGuideRequestErrors[refreshFailed.id] = "Connection lost. Reconnect and retry."
        model.retryOrGenerateReviewGuide(for: refreshFailed)
        XCTAssertEqual(sentTypes.last, "generate_review_guide")
        model.retryingReviewGuideRootTaskIDs.removeAll()
        model.reviewGuideRequestErrors.removeAll()

        // No captured comparison -> generate_review_guide (Retry would return NoComparison).
        var noComparison = Self.makeTask(id: "task_no_comp", readableVersionId: "prgv_1")
        noComparison.reviewGuideLifecycle = "failed"
        noComparison.reviewGuideSelectedComparisonId = nil
        model.retryOrGenerateReviewGuide(for: noComparison)
        XCTAssertEqual(sentTypes.last, "generate_review_guide")
        model.retryingReviewGuideRootTaskIDs.removeAll()
        model.reviewGuideRequestErrors.removeAll()

        // Initial generation failure with no readable version -> generate_review_guide.
        var initialFailed = Self.makeTask(id: "task_initial", readableVersionId: nil)
        initialFailed.reviewGuideLifecycle = "failed"
        initialFailed.reviewGuideSelectedComparisonId = "prgc_1"
        model.retryOrGenerateReviewGuide(for: initialFailed)
        XCTAssertEqual(sentTypes.last, "generate_review_guide")
    }

    func testOpenReviewGuideNoOpWithoutReadableVersion() {
        let model = makeModel()
        let task = Self.makeTask(id: "task_1", readableVersionId: nil)

        model.openReviewGuide(for: task)

        XCTAssertNil(model.pendingReviewGuideVersionId)
        XCTAssertNil(model.pendingReviewGuideRootTaskId)
        guard case .loading = model.asyncMarkdownViewerVM.state else {
            return XCTFail("no readable version: viewer must not be disturbed")
        }
    }

    func testOpenReviewGuideSetsLoadingAndPendingIdentity() {
        let model = makeModel()
        let task = Self.makeTask(id: "task_1", readableVersionId: "prgv_1")

        model.openReviewGuide(for: task)

        XCTAssertEqual(model.pendingReviewGuideVersionId, "prgv_1")
        XCTAssertEqual(model.pendingReviewGuideRootTaskId, "task_1")
        XCTAssertNotNil(model.pendingReviewGuideRequestId, "disconnected reads retain their queued envelope identity")
        XCTAssertEqual(model.asyncMarkdownViewerVM.reviewGuideRootTaskId, "task_1")
        guard case .loading = model.asyncMarkdownViewerVM.state else {
            return XCTFail("expected .loading immediately on open")
        }
    }

    /// Opening a design doc afterward must not leave a stale review-guide
    /// pending identity around to falsely match a later reply.
    func testOpenDesignDocClearsReviewGuidePendingIdentity() {
        let model = makeModel()
        model.openReviewGuide(for: Self.makeTask(id: "task_1", readableVersionId: "prgv_1"))
        XCTAssertNotNil(model.pendingReviewGuideVersionId)

        model.openDesignDocViaEngine(
            ref: DesignDocRef(repoRemoteURL: "https://github.com/x/y", path: "docs/a.md", gitRef: "main"),
            title: "A doc",
            artifact: nil,
            projectShortID: "1"
        )

        XCTAssertNil(model.pendingReviewGuideVersionId)
        XCTAssertNil(model.pendingReviewGuideRequestId)
        XCTAssertNil(model.asyncMarkdownViewerVM.reviewGuideRootTaskId)
    }

    // MARK: - Loading-state title

    private func loadingTitle(_ model: ChatViewModel, file: StaticString = #filePath, line: UInt = #line) -> String? {
        guard case .loading(let title) = model.asyncMarkdownViewerVM.state else {
            XCTFail("expected .loading; got \(model.asyncMarkdownViewerVM.state)", file: file, line: line)
            return nil
        }
        return title
    }

    /// The loading window names the document kind from the first frame
    /// (not a generic placeholder) and keeps the same title once loaded.
    func testReviewGuideLoadingTitleMatchesLoadedTitle() {
        let model = makeModel()
        let task = Self.makeTask(id: "task_1", readableVersionId: "prgv_1", name: "Fix widgets")
        model.tasksByProjectID["proj_1"] = [task]
        model.openReviewGuide(versionId: "prgv_1", rootTaskId: "task_1")
        XCTAssertEqual(loadingTitle(model), "Review guide: Fix widgets")

        model.applyReviewGuideContent(
            versionId: "prgv_1",
            content: ReviewGuideVersionContent(
                id: "prgv_1",
                seriesId: "prgs_1",
                comparisonId: "prgc_1",
                attemptId: "prga_1",
                markdown: "# Guide",
                contentHash: "hash",
                promptVersion: "review-guide-v1",
                generatedAt: "2026-09-01T00:00:00Z"
            )
        )
        guard case .loaded(let title, _, _) = model.asyncMarkdownViewerVM.state else {
            return XCTFail("expected .loaded")
        }
        XCTAssertEqual(title, "Review guide: Fix widgets")
    }

    func testReviewGuideLoadingTitleFallsBackForUnknownTask() {
        let model = makeModel()
        model.openReviewGuide(versionId: "prgv_1", rootTaskId: "missing_task")
        XCTAssertEqual(loadingTitle(model), "Review guide")
    }

    func testDesignDocLoadingTitleIsDocumentName() {
        let model = makeModel()
        model.openDesignDocViaEngine(
            ref: DesignDocRef(repoRemoteURL: "https://github.com/x/y", path: "docs/a.md", gitRef: "main"),
            title: "My Project",
            artifact: nil,
            projectShortID: "1"
        )
        XCTAssertEqual(loadingTitle(model), "My Project")
        model.applyProductDesignDocContent(
            ref: DesignDocRef(repoRemoteURL: "https://github.com/x/y", path: "docs/a.md", gitRef: "main"),
            content: .loaded(markdown: "# A")
        )
        guard case .loaded(let title, _, _) = model.asyncMarkdownViewerVM.state else {
            return XCTFail("expected .loaded")
        }
        XCTAssertEqual(title, "My Project")
    }

    // MARK: - Response-identity guard / old-content retention

    /// A late reply for a version the user has since navigated away from
    /// (a second `openReviewGuide` for a different version) must not
    /// overwrite the now-current open — the shared singleton's core
    /// invariant.
    func testApplyReviewGuideContentDropsReplyForAbandonedVersion() {
        let model = makeModel()
        model.openReviewGuide(for: Self.makeTask(id: "task_1", readableVersionId: "prgv_old"))
        model.openReviewGuide(for: Self.makeTask(id: "task_2", readableVersionId: "prgv_new"))

        // The late reply for the abandoned "prgv_old" open.
        model.applyReviewGuideContent(
            versionId: "prgv_old",
            content: ReviewGuideVersionContent(
                id: "prgv_old",
                seriesId: "prgs_1",
                comparisonId: "prgc_1",
                attemptId: "prga_1",
                markdown: "# Old guide",
                contentHash: "hash-old",
                promptVersion: "review-guide-v1",
                generatedAt: "2026-09-01T00:00:00Z"
            )
        )

        guard case .loading = model.asyncMarkdownViewerVM.state else {
            return XCTFail("stale reply for an abandoned version must not touch viewer state")
        }
    }

    func testApplyReviewGuideContentAppliesMatchingReply() {
        let model = makeModel()
        model.taskIndexByID = ["task_1": Self.makeTask(id: "task_1", readableVersionId: "prgv_1", name: "Fix retry")]
        model.openReviewGuide(for: model.taskIndexByID!["task_1"]!)

        model.applyReviewGuideContent(
            versionId: "prgv_1",
            content: ReviewGuideVersionContent(
                id: "prgv_1",
                seriesId: "prgs_1",
                comparisonId: "prgc_1",
                attemptId: "prga_1",
                markdown: "# The guide",
                contentHash: "hash-1",
                promptVersion: "review-guide-v1",
                generatedAt: "2026-09-16T00:00:00Z"
            )
        )

        guard case .loaded(let title, let markdown, let artifact) = model.asyncMarkdownViewerVM.state else {
            return XCTFail("matching reply must load")
        }
        XCTAssertEqual(title, "Review guide: Fix retry")
        XCTAssertEqual(markdown, "# The guide")
        XCTAssertEqual(artifact, .reviewGuide(seriesID: "prgs_1", versionID: "prgv_1"))
        XCTAssertEqual(model.asyncMarkdownViewerVM.reviewGuideGeneratedAt, "2026-09-16T00:00:00Z")
    }

    func testApplyReviewGuideContentNilShowsFailed() {
        let model = makeModel()
        model.openReviewGuide(for: Self.makeTask(id: "task_1", readableVersionId: "prgv_1"))

        model.applyReviewGuideContent(versionId: "prgv_1", content: nil)

        guard case .failed = model.asyncMarkdownViewerVM.state else {
            return XCTFail("a nil content reply for the pending version must surface as failed")
        }
    }

    // MARK: - Retry in-flight guard

    func testRetryReviewGuideSetsInFlightGuard() {
        let model = makeModel()
        let task = Self.makeTask(id: "task_1", readableVersionId: nil)
        model.outboundRecorder = { _ in
            XCTAssertTrue(model.retryingReviewGuideRootTaskIDs.contains("task_1"))
        }
        model.retryReviewGuide(for: task)
        XCTAssertFalse(model.retryingReviewGuideRootTaskIDs.contains("task_1"), "a dropped send clears the guard")
    }

    func testApplyReviewGuideRetryQueuedClearsGuardForEchoedTask() {
        let model = makeModel()
        model.retryingReviewGuideRootTaskIDs.insert("task_1")
        model.retryingReviewGuideRootTaskIDs.insert("task_2")

        model.applyReviewGuideRetryQueued(rootTaskId: "task_1")

        XCTAssertFalse(model.retryingReviewGuideRootTaskIDs.contains("task_1"))
        XCTAssertTrue(model.retryingReviewGuideRootTaskIDs.contains("task_2"), "unrelated in-flight guards must survive")
    }

    /// A disconnect while a retry request is in flight can never receive
    /// `review_guide_retry_queued` or `work_error` — without clearing the
    /// guard here, Retry becomes a permanent no-op for that task for the
    /// rest of the session.
    func testDisconnectClearsRetryInFlightGuard() {
        let model = makeModel()
        model.retryingReviewGuideRootTaskIDs.insert("task_1")

        model.applyEventForTest(.disconnected)

        XCTAssertTrue(model.retryingReviewGuideRootTaskIDs.isEmpty)
    }

    /// A disconnect while the async viewer is `.loading` a guide's content
    /// can equally never receive a reply — the viewer must fail with a
    /// retry action rather than spin forever.
    func testDisconnectFailsAViewerStuckLoadingGuideContent() {
        let model = makeModel()
        let task = Self.makeTask(id: "task_1", readableVersionId: "prgv_1")
        model.taskIndexByID = [task.id: task]
        model.openReviewGuide(for: task)
        guard case .loading = model.asyncMarkdownViewerVM.state else {
            return XCTFail("expected .loading immediately after open")
        }

        model.applyEventForTest(.disconnected)

        guard case .failed = model.asyncMarkdownViewerVM.state else {
            return XCTFail("a request that can never complete must fail, not stay loading forever")
        }
        XCTAssertTrue(model.asyncMarkdownViewerVM.canRetry)
        model.asyncMarkdownViewerVM.onRetry?()
        XCTAssertTrue(
            model.retryingReviewGuideRootTaskIDs.isEmpty,
            "retry must re-fetch content, not enqueue a new generation"
        )
        guard case .loading = model.asyncMarkdownViewerVM.state else {
            return XCTFail("retry must re-open the pending version")
        }
    }

    /// A `WorkError` while the async viewer is `.loading` a guide's content
    /// is the engine's actual reply when the version lookup fails — the
    /// viewer must fail with a retry that re-opens (re-fetches) the guide,
    /// not stay spinning, and not count as an untracked request that
    /// paints the raw message onto an unrelated attachments viewer.
    func testWorkErrorFailsAViewerStuckLoadingGuideContent() {
        let model = makeModel()
        let task = Self.makeTask(id: "task_1", readableVersionId: "prgv_1")
        model.taskIndexByID = [task.id: task]
        model.openReviewGuide(for: task)
        guard case .loading = model.asyncMarkdownViewerVM.state else {
            return XCTFail("expected .loading immediately after open")
        }
        model.pendingReviewGuideRequestId = "req_guide"
        model.attachmentsInFlightTaskIDs.insert("task_2")

        model.applyEventForTest(.workError(message: "no such version", requestId: "req_guide"))

        guard case .failed(title: _, message: let message) = model.asyncMarkdownViewerVM.state else {
            return XCTFail("a content-fetch WorkError must fail the loading viewer")
        }
        XCTAssertEqual(message, "no such version")
        XCTAssertTrue(model.asyncMarkdownViewerVM.canRetry)
        XCTAssertNil(model.pendingReviewGuideRequestId)
        XCTAssertEqual(
            model.attachmentsLoadFailureByTaskID["task_2"], "Loading failed. Retry?",
            "an in-flight guide fetch must count as another tracked request"
        )
        model.asyncMarkdownViewerVM.onRetry?()
        XCTAssertTrue(
            model.retryingReviewGuideRootTaskIDs.isEmpty,
            "retry must re-fetch content, not enqueue a new generation"
        )
        guard case .loading = model.asyncMarkdownViewerVM.state else {
            return XCTFail("retry must re-open the pending version")
        }
    }

    /// A WorkError for an abandoned guide must not fail the guide the
    /// user has since switched to.
    func testWorkErrorForAbandonedGuideDoesNotFailCurrentViewer() {
        let model = makeModel()
        let taskA = Self.makeTask(id: "task_a", readableVersionId: "prgv_a")
        let taskB = Self.makeTask(id: "task_b", readableVersionId: "prgv_b")
        model.taskIndexByID = [taskA.id: taskA, taskB.id: taskB]
        model.openReviewGuide(for: taskA)
        model.pendingReviewGuideRequestId = "req_a"
        model.openReviewGuide(for: taskB)
        model.pendingReviewGuideRequestId = "req_b"
        guard case .loading = model.asyncMarkdownViewerVM.state else {
            return XCTFail("expected .loading for the current open")
        }

        model.applyEventForTest(.workError(message: "no such version", requestId: "req_a"))

        guard case .loading = model.asyncMarkdownViewerVM.state else {
            return XCTFail("an abandoned guide's WorkError must not fail the current viewer")
        }
        XCTAssertEqual(model.pendingReviewGuideRequestId, "req_b")
        XCTAssertEqual(model.pendingReviewGuideVersionId, "prgv_b")
    }

    /// A WorkError for an unrelated in-flight request must not paint its
    /// message into a loading review-guide viewer.
    func testUnrelatedWorkErrorDoesNotFailLoadingGuideViewer() {
        let model = makeModel()
        let task = Self.makeTask(id: "task_1", readableVersionId: "prgv_1")
        model.taskIndexByID = [task.id: task]
        model.openReviewGuide(for: task)
        model.pendingReviewGuideRequestId = "req_guide"
        model.mergingWhenReadyIDs.insert("task_other")
        model.mergeRequestIDsByTaskID["task_other"] = "req_merge"

        model.applyEventForTest(.workError(message: "merge queue failed", requestId: "req_merge"))

        guard case .loading = model.asyncMarkdownViewerVM.state else {
            return XCTFail("an unrelated WorkError must not fail the loading guide viewer")
        }
        XCTAssertEqual(model.pendingReviewGuideRequestId, "req_guide")
        XCTAssertEqual(
            model.mergeErrorNoticesByTaskID["task_other"], "merge queue failed",
            "the merge path still records its own failure"
        )
    }

    /// Keep version A open; version B publishes for a newer comparison;
    /// a retry on B's comparison then fails. The task-level stale flag
    /// is false (B matches the series' selected comparison) and lifecycle
    /// is `"failed"`, but the viewer is still showing A — it must offer
    /// the published B and still describe A as covering an older revision.
    func testViewerCurrentnessWhenOpenVersionLagsPublishedThenRetryFails() {
        let currentness = ReviewGuideViewerCurrentness.from(
            lifecycle: "failed",
            readableVersionId: "prgv_B",
            selectedComparisonId: "prgc_2",
            displayedVersionId: "prgv_A",
            displayedComparisonId: "prgc_1"
        )
        XCTAssertTrue(
            currentness.showsOpenUpdatedGuide,
            "a different readable version must be offered even when the latest attempt failed"
        )
        guard case .refreshFailed(let displayedStaleSource, _) = currentness.status else {
            return XCTFail("latest attempt failed, so the viewer still surfaces that failure")
        }
        XCTAssertTrue(
            displayedStaleSource,
            "displayed version A's comparison is not the series' current comparison"
        )
    }

    func testApplyReviewGuideContentRetainsDisplayedComparisonIdentity() {
        let model = makeModel()
        model.taskIndexByID = ["task_1": Self.makeTask(id: "task_1", readableVersionId: "prgv_1")]
        model.openReviewGuide(for: model.taskIndexByID!["task_1"]!)
        XCTAssertNil(model.asyncMarkdownViewerVM.reviewGuideComparisonId)

        model.applyReviewGuideContent(
            versionId: "prgv_1",
            content: ReviewGuideVersionContent(
                id: "prgv_1",
                seriesId: "prgs_1",
                comparisonId: "prgc_1",
                attemptId: "prga_1",
                markdown: "# The guide",
                contentHash: "hash-1",
                promptVersion: "review-guide-v1",
                generatedAt: "2026-09-16T00:00:00Z"
            )
        )

        XCTAssertEqual(model.asyncMarkdownViewerVM.reviewGuideComparisonId, "prgc_1")
    }

    /// `hasOtherTrackedAppRequestInFlight` exists precisely so an ambiguous
    /// `WorkError` is not painted onto the transcript/attachment viewers —
    /// a review-guide retry in flight must count as "some other tracked
    /// request", the same as every sibling in-flight set.
    func testWorkErrorWhileRetryInFlightIsNotAttributedToAttachmentsViewer() {
        let model = makeModel()
        model.retryingReviewGuideRootTaskIDs.insert("task_1")
        model.attachmentsInFlightTaskIDs.insert("task_2")

        model.applyEventForTest(.workError(message: "some ambiguous failure", requestId: nil))

        XCTAssertEqual(
            model.attachmentsLoadFailureByTaskID["task_2"], "Loading failed. Retry?",
            "the retry in flight should make the failure ambiguous, not attributed to the attachments viewer"
        )
    }

    // MARK: - Card badge: isolated renders across the five brief states

    func testCardBadgeHostsAndRendersEveryState() {
        let states: [ReviewGuideCardPresentation] = [
            ReviewGuideCardPresentation.from(lifecycle: "generating", readableVersionId: nil)!,
            ReviewGuideCardPresentation.from(lifecycle: "generating", readableVersionId: "prgv_1")!,
            ReviewGuideCardPresentation.from(lifecycle: "queued", readableVersionId: nil)!,
            ReviewGuideCardPresentation.from(lifecycle: "queued", readableVersionId: "prgv_1")!,
            ReviewGuideCardPresentation.from(lifecycle: "ready", readableVersionId: "prgv_1")!,
            ReviewGuideCardPresentation.from(lifecycle: "failed", readableVersionId: nil)!,
            ReviewGuideCardPresentation.from(lifecycle: "failed", readableVersionId: "prgv_1")!,
        ]
        for presentation in states {
            let view = ReviewGuideCardBadge(presentation: presentation, onOpen: {}, onRetry: {})
            let hosting = NSHostingView(rootView: view)
            hosting.frame = NSRect(x: 0, y: 0, width: 120, height: 30)
            hosting.layoutSubtreeIfNeeded()
            XCTAssertGreaterThan(
                hosting.fittingSize.width, 0,
                "kind \(presentation.kind) must render at least one control"
            )
        }
    }

    func testRenderReviewGuideSkipStates() throws {
        let model = makeModel()

        var docTask = Self.makeTask(
            id: "doc-skip",
            readableVersionId: nil,
            name: "Design runtime kill switch for CI polling guard",
            kind: "design"
        )
        docTask.shortID = 4907
        docTask.prURL = "https://github.com/spinyfin/mono/pull/4907"
        docTask.ciRequiredState = "success"
        docTask.prMergeableState = "mergeable"
        docTask.reviewGuideLifecycle = nil
        docTask.reviewGuideEligible = false
        docTask.reviewGuideSkipReason = "No guide: doc-only PR"

        // Verify snapshot gating across lanes, in-flight requests, and existing readable guides.
        XCTAssertEqual(
            model.workCardSnapshot(
                for: docTask, column: .review, isSelected: false, isFrontierHighlighted: false,
                boardStyle: .classic, liveState: nil
            ).reviewGuideSkipReason,
            "No guide: doc-only PR"
        )
        XCTAssertNil(
            model.workCardSnapshot(
                for: docTask, column: .done, isSelected: false, isFrontierHighlighted: false,
                boardStyle: .classic, liveState: nil
            ).reviewGuideSkipReason,
            "skip notice only renders on Review cards"
        )
        var docWithoutPR = docTask
        docWithoutPR.prURL = nil
        XCTAssertNil(
            model.workCardSnapshot(
                for: docWithoutPR, column: .review, isSelected: false, isFrontierHighlighted: false,
                boardStyle: .classic, liveState: nil
            ).reviewGuideSkipReason
        )
        model.retryingReviewGuideRootTaskIDs.insert(docTask.id)
        XCTAssertNil(
            model.workCardSnapshot(
                for: docTask, column: .review, isSelected: false, isFrontierHighlighted: false,
                boardStyle: .classic, liveState: nil
            ).reviewGuideSkipReason,
            "an in-flight explicit generation hides the skip notice"
        )
        model.retryingReviewGuideRootTaskIDs.remove(docTask.id)

        var docWithManualGuide = Self.makeTask(
            id: "doc-manual-guide",
            readableVersionId: "prgv_manual",
            name: "Investigate review guide coverage across PR lanes",
            kind: "investigation"
        )
        docWithManualGuide.shortID = 4249
        docWithManualGuide.prURL = "https://github.com/spinyfin/mono/pull/4249"
        docWithManualGuide.ciRequiredState = "success"
        docWithManualGuide.prMergeableState = "mergeable"
        docWithManualGuide.reviewGuideEligible = false
        docWithManualGuide.reviewGuideSkipReason = "No guide: doc-only PR"
        XCTAssertNil(
            model.workCardSnapshot(
                for: docWithManualGuide, column: .review, isSelected: false, isFrontierHighlighted: false,
                boardStyle: .classic, liveState: nil
            ).reviewGuideSkipReason,
            "an existing readable guide suppresses the skip notice"
        )
        docWithManualGuide.reviewGuideSkipReason = nil

        var implReady = Self.makeTask(
            id: "impl-ready",
            readableVersionId: "prgv_ready",
            name: "Add CI polling guard feature flag and launch toggle",
            kind: "chore"
        )
        implReady.shortID = 4900
        implReady.prURL = "https://github.com/spinyfin/mono/pull/4900"
        implReady.ciRequiredState = "success"
        implReady.prMergeableState = "conflicting"
        implReady.conflictResolutionDeferred = true

        func cardView(_ task: WorkTask) -> some View {
            var context = WorkCardSnapshotContext(column: .review)
            context.showsTerminalButton = true
            context.showsMergeWhenReady = true
            let snapshot = WorkCardSnapshot.build(task: task, context: context)
            return WorkBoardCardView(
                snapshot: snapshot,
                onOpenTerminal: {},
                onMergeWhenReady: {},
                onOpenReviewGuide: snapshot.reviewGuidePresentation?.showsDocumentButton == true ? {} : nil,
                onRetryReviewGuide: snapshot.reviewGuidePresentation?.showsRetry == true ? {} : nil
            )
            .frame(width: 268)
            .fixedSize(horizontal: false, vertical: true)
        }

        func writePNG<V: View>(_ view: V, name: String) throws {
            let wrapped = view
                .padding(16)
                .background(Color(nsColor: .windowBackgroundColor))
            let host = NSHostingView(rootView: wrapped)
            host.appearance = NSAppearance(named: .aqua)
            host.frame = NSRect(origin: .zero, size: host.fittingSize)
            host.layoutSubtreeIfNeeded()
            let rep = try XCTUnwrap(host.bitmapImageRepForCachingDisplay(in: host.bounds))
            host.cacheDisplay(in: host.bounds, to: rep)
            let data = try XCTUnwrap(rep.representation(using: .png, properties: [:]))
            XCTAssertFalse(data.isEmpty)
            if let dir = ProcessInfo.processInfo.environment["TEST_UNDECLARED_OUTPUTS_DIR"] {
                try data.write(to: URL(fileURLWithPath: dir).appendingPathComponent(name))
            }
        }

        func fileRuleTask(kind: String, name: String) -> WorkTask {
            var task = Self.makeTask(id: "file-rule-\(kind)", readableVersionId: nil, name: name, kind: kind)
            task.ciRequiredState = "success"
            task.prMergeableState = "mergeable"
            task.reviewGuideLifecycle = nil
            return task
        }
        var codeBefore = fileRuleTask(kind: "investigation", name: "Fix automatic review guides")
        codeBefore.reviewGuideEligible = false
        codeBefore.reviewGuideSkipReason = "No guide: doc-only PR"
        var codeAfter = codeBefore
        codeAfter.reviewGuideEligible = true
        codeAfter.reviewGuideSkipReason = nil
        var choreBefore = fileRuleTask(kind: "chore", name: "Update the contributor guide")
        choreBefore.reviewGuideEligible = true
        choreBefore.reviewGuideSkipReason = nil
        var choreAfter = choreBefore
        choreAfter.reviewGuideEligible = false
        choreAfter.reviewGuideSkipReason = "No guide: doc-only PR"
        for (label, before, after) in [
            ("investigation-code", codeBefore, codeAfter),
            ("chore-markdown", choreBefore, choreAfter),
        ] {
            try writePNG(cardView(before), name: "\(label)-card-before.png")
            try writePNG(cardView(after), name: "\(label)-card-after.png")
            try writePNG(WorkCardPopoverView(model: model, task: before), name: "\(label)-popover-before.png")
            try writePNG(WorkCardPopoverView(model: model, task: after), name: "\(label)-popover-after.png")
            for (phase, task) in [("before", before), ("after", after)] {
                try writePNG(
                    WorkNavigatorReview(context: NavigatorDetailContext(
                        model: model, root: task, ask: nil, isReadOnly: false, isActive: false
                    )).frame(width: 520, height: 220),
                    name: "\(label)-navigator-\(phase).png"
                )
            }
        }
        try writePNG(
            VStack(alignment: .leading, spacing: 10) {
                cardView(codeBefore)
                cardView(choreBefore)
                cardView(docTask)
            }, name: "file-rule-cards-before.png"
        )
        try writePNG(
            VStack(alignment: .leading, spacing: 10) {
                cardView(codeAfter)
                cardView(choreAfter)
                cardView(docTask)
            }, name: "file-rule-cards-after.png"
        )

        try writePNG(cardView(docTask), name: "doc-only-review-card.png")
        var silentDocTask = docTask
        silentDocTask.reviewGuideSkipReason = nil
        let withNoticeHeight = NSHostingView(rootView: cardView(docTask)).fittingSize.height
        let silentHeight = NSHostingView(rootView: cardView(silentDocTask)).fittingSize.height
        XCTAssertGreaterThan(
            withNoticeHeight,
            silentHeight,
            "the deliberate skip reason must render visibly on the Review card"
        )
        var implBefore = implReady
        implBefore.reviewGuideLifecycle = "idle"
        implBefore.reviewGuideReadableVersionId = nil
        try writePNG(cardView(implBefore), name: "deferred-conflict-card-before.png")
        try writePNG(cardView(implReady), name: "deferred-conflict-card-after.png")
        try writePNG(
            VStack(alignment: .leading, spacing: 10) {
                cardView(silentDocTask)
                cardView(docWithManualGuide)
                cardView(implBefore)
            },
            name: "review-column-cards-before.png"
        )
        try writePNG(
            VStack(alignment: .leading, spacing: 10) {
                cardView(docTask)
                cardView(docWithManualGuide)
                cardView(implReady)
            },
            name: "review-column-cards.png"
        )
        try writePNG(
            WorkCardPopoverView(model: model, task: docTask),
            name: "doc-only-popover.png"
        )
        try writePNG(
            WorkNavigatorReview(
                context: NavigatorDetailContext(
                    model: model,
                    root: docTask,
                    ask: nil,
                    isReadOnly: false,
                    isActive: false
                )
            )
            .frame(width: 520, height: 220),
            name: "doc-only-navigator-review.png"
        )
    }

    // MARK: - Helpers

    private func makeModel() -> ChatViewModel {
        ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
    }

    private static func makeTask(id: String, readableVersionId: String?, name: String = "Test work", kind: String = "task") -> WorkTask {
        var task = WorkTask(
            id: id,
            productID: "prod_test",
            projectID: nil,
            kind: kind,
            name: name,
            description: "",
            status: "in_review",
            priority: "medium",
            ordinal: nil,
            prURL: "https://github.com/spinyfin/mono/pull/1",
            deletedAt: nil,
            createdAt: "2026-05-14T00:00:00Z",
            updatedAt: "2026-05-14T00:00:00Z"
        )
        task.reviewGuideLifecycle = readableVersionId == nil ? "queued" : "ready"
        task.reviewGuideReadableVersionId = readableVersionId
        task.reviewGuideEligible = true
        return task
    }
}

/// The footer's Generate action is offered only for a PR the engine reports as
/// eligible that has no guide yet, and never costs the card its PR link.
@MainActor
final class ReviewGuideFooterGatingTests: XCTestCase {
    func testDocOnlyPRHasNoGenerate() throws {
        var task = makeTask(kind: "design", name: "Design runtime kill switch for CI polling guard")
        task.reviewGuideEligible = false
        task.reviewGuideSkipReason = "No guide: doc-only PR"

        let snapshot = try render(task, name: "doc-only", showsDesignDoc: true)

        XCTAssertNil(snapshot.reviewGuidePresentation)
        XCTAssertEqual(snapshot.reviewGuideSkipReason, "No guide: doc-only PR")
    }

    func testEligiblePRWithoutGuideOffersGenerate() throws {
        var task = makeTask(kind: "chore", name: "Add CI polling guard feature flag")
        task.reviewGuideEligible = true

        let snapshot = try render(task, name: "eligible-without-guide")

        XCTAssertEqual(snapshot.reviewGuidePresentation?.showsGenerate, true)
    }

    func testPRWithGuideHasNoGenerate() throws {
        for (stale, name) in [(false, "with-guide"), (true, "with-stale-guide")] {
            var task = makeTask(kind: "chore", name: "Add CI polling guard feature flag")
            task.reviewGuideEligible = true
            task.reviewGuideLifecycle = "ready"
            task.reviewGuideReadableVersionId = "prgv_ready"
            task.reviewGuideStaleSource = stale

            let snapshot = try render(task, name: name)

            XCTAssertEqual(snapshot.reviewGuidePresentation?.showsDocumentButton, true)
            XCTAssertEqual(snapshot.reviewGuidePresentation?.showsGenerate, false)
        }
    }

    /// Eligibility the engine has not reported is not eligibility.
    func testUnreportedEligibilityHasNoGenerate() throws {
        var task = makeTask(kind: "chore", name: "Add CI polling guard feature flag")
        task.reviewGuideEligible = nil

        let snapshot = try render(task, name: "unreported")

        XCTAssertNil(snapshot.reviewGuidePresentation)
    }

    private func makeTask(kind: String, name: String) -> WorkTask {
        var task = WorkTask(
            id: "footer-gating", productID: "fixture", projectID: nil,
            kind: kind, name: name, description: "", status: "in_review",
            priority: "medium", ordinal: nil,
            prURL: "https://github.com/spinyfin/mono/pull/5070",
            deletedAt: nil, createdAt: "", updatedAt: ""
        )
        task.shortID = 1234
        task.ciRequiredState = "success"
        task.prMergeableState = "mergeable"
        return task
    }

    /// Renders the real card at the default column width, asserts the PR link
    /// is in the footer, and writes the PNG to the test outputs.
    private func render(_ task: WorkTask, name: String, showsDesignDoc: Bool = false) throws -> WorkCardSnapshot {
        var context = WorkCardSnapshotContext(column: .review)
        context.showsTerminalButton = true
        context.showsMergeWhenReady = true
        if showsDesignDoc {
            context.designDocPresentation = ProjectDesignDocAffordancePresentation(
                systemImage: "doc.text", tooltip: "Design doc",
                accessibilityLabel: "Open design doc", kind: .resolved
            )
        }
        let snapshot = WorkCardSnapshot.build(task: task, context: context)
        var prFrames: [CGRect] = []
        let card = WorkBoardCardView(
            snapshot: snapshot, onOpenDesignDoc: {}, onOpenTerminal: {}, onMergeWhenReady: {},
            onOpenReviewGuide: {}, onRetryReviewGuide: {}
        )
        .frame(width: 252)
        .padding(14)
        .background(Color(nsColor: .windowBackgroundColor))
        .onPreferenceChange(FooterPRFramePreferenceKey.self) { prFrames = $0 }
        let host = NSHostingView(rootView: card)
        host.appearance = NSAppearance(named: .aqua)
        host.frame = NSRect(origin: .zero, size: host.fittingSize)
        host.layoutSubtreeIfNeeded()
        let rep = try XCTUnwrap(host.bitmapImageRepForCachingDisplay(in: host.bounds))
        host.cacheDisplay(in: host.bounds, to: rep)
        let data = try XCTUnwrap(rep.representation(using: .png, properties: [:]))
        if let dir = ProcessInfo.processInfo.environment["TEST_UNDECLARED_OUTPUTS_DIR"] {
            try data.write(to: URL(fileURLWithPath: dir).appendingPathComponent(name + ".png"))
        }
        let link = try XCTUnwrap(prFrames.first, "PR link stays in the footer")
        XCTAssertTrue(host.bounds.width >= link.width && link.width > 20)
        return snapshot
    }
}
