import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class NavigatorReviewTests: XCTestCase {
    private var windows: [NSWindow] = []

    override func tearDown() {
        // Drain focus updates while their owning windows and hosting trees are
        // still alive, then detach explicitly before releasing the fixtures.
        for window in windows { window.makeFirstResponder(nil) }
        RunLoop.current.run(until: Date().addingTimeInterval(0.05))
        for window in windows { window.contentView = nil }
        RunLoop.current.run(until: Date().addingTimeInterval(0.05))
        windows.removeAll()
        super.tearDown()
    }

    private func window(contentRect: NSRect, styleMask: NSWindow.StyleMask,
                        backing: NSWindow.BackingStoreType, defer flag: Bool) -> NSWindow {
        let window = NSWindow(contentRect: contentRect, styleMask: styleMask, backing: backing, defer: flag)
        windows.append(window)
        return window
    }

    func testDiffTabTracksPRBindingAndFallsBackWhenRemoved() {
        var root = NavigatorTestFixture.task(section: "ready")
        root.prURL = nil
        let model = NavigatorTestFixture.model([root])
        model.selectNavigatorRoot(root.id)
        XCTAssertFalse(WorkNavigatorDetail.visibleTabs(model: model).contains(.diff))
        root.prURL = "https://github.com/spinyfin/mono/pull/4929"
        NavigatorTestFixture.snapshot(model, [root])
        XCTAssertTrue(WorkNavigatorDetail.visibleTabs(model: model).contains(.diff))
        model.navigator.tab = .diff
        root.prURL = nil
        NavigatorTestFixture.snapshot(model, [root])
        XCTAssertFalse(WorkNavigatorDetail.visibleTabs(model: model).contains(.diff))
        XCTAssertEqual(model.navigator.tab, .activity)
    }

    func testDiffRemainsReadableForLandedAndArchivedItems() {
        var root = NavigatorTestFixture.task(section: "landed")
        let model = NavigatorTestFixture.model([root])
        model.selectNavigatorRoot(root.id)
        model.navigator.tab = .diff
        XCTAssertTrue(WorkNavigatorDetail.visibleTabs(model: model).contains(.diff))
        root.status = "archived"
        let value = NavigatorTabValue(model: model, root: root, slot: .diff)
        XCTAssertTrue(value.readOnly)
        XCTAssertNotNil(NavigatorDetailRegistry.navigator(workspace: nil).bodies[.diff])
    }
    func testHeaderMergeAvailabilityDoesNotDependOnGuide() {
        var task = NavigatorTestFixture.task(section: "ready")
        for lifecycle in [nil, "ready", "generating", "failed"] as [String?] {
            task.reviewGuideLifecycle = lifecycle
            task.reviewGuideReadableVersionId = lifecycle == "ready" ? "guide" : nil
            XCTAssertNil(WorkItemMergeAction.Value(task: task, connected: true, requesting: false).disabledReason)
            XCTAssertEqual(WorkItemMergeAction.Value(task: task, connected: false, requesting: false).disabledReason,
                           "Reconnect to Boss to request a merge")
            XCTAssertEqual(WorkItemMergeAction.Value(task: task, connected: true, requesting: true).disabledReason,
                           "Requesting merge…")
        }
        task.mergeQueueState = "queued"
        XCTAssertEqual(WorkItemMergeAction.Value(task: task, connected: true, requesting: false).disabledReason,
                       "Merge already requested")
        task.mergeQueueState = nil
        task.status = "done"
        XCTAssertNotNil(WorkItemMergeAction.Value(task: task, connected: true, requesting: false).disabledReason)
        task.status = "blocked"
        task.blockedReason = "review_feedback"
        XCTAssertNotNil(WorkItemMergeAction.Value(task: task, connected: true, requesting: false).disabledReason)
        task.blockedReason = "ci_failure"
        XCTAssertNil(WorkItemMergeAction.Value(task: task, connected: true, requesting: false).disabledReason)
    }

    func testSpecificDisabledReasonWinsOverReadOnly() {
        var task = NavigatorTestFixture.task(section: "ready")
        let offline = WorkItemMergeAction.Value(task: task, connected: false, requesting: false)
        XCTAssertEqual(offline.disabledReason(isReadOnly: true), "Reconnect to Boss to request a merge")
        task.mergeQueueState = "queued"
        let queued = WorkItemMergeAction.Value(task: task, connected: true, requesting: false)
        XCTAssertEqual(queued.disabledReason(isReadOnly: true), "Merge already requested")
        task.mergeQueueState = nil
        let eligible = WorkItemMergeAction.Value(task: task, connected: true, requesting: false)
        XCTAssertEqual(eligible.disabledReason(isReadOnly: true), "Item is read-only")
        task.status = "archived"
        XCTAssertEqual(WorkItemMergeAction.Value(task: task, connected: true, requesting: false).disabledReason(isReadOnly: true),
                       "Item is archived")
    }

    func testRemovedTaskDisablesRetainedMergeControl() throws {
        try AccessibilityTestHelpers.withAccessibilityTree {
            let task = NavigatorTestFixture.task(section: "ready")
            let model = NavigatorTestFixture.model([task])
            model.engine.onEvent = nil
            model.isConnected = true
            let hosting = host(WorkItemMergeAction(model: model, task: task, surface: "test"))
            settle(hosting)
            let enabled = try XCTUnwrap(AccessibilityTestHelpers.findButton(labeled: "Merge When Ready", in: hosting))
            XCTAssertTrue(AccessibilityTestHelpers.isEnabled(enabled))
            model.taskIndexByID = [:]
            model.objectWillChange.send()
            settle(hosting)
            let disabled = try XCTUnwrap(AccessibilityTestHelpers.findButton(labeled: "Merge When Ready", in: hosting))
            XCTAssertFalse(AccessibilityTestHelpers.isEnabled(disabled))
            XCTAssertNotNil(AccessibilityTestHelpers.findFirst(in: hosting) {
                AccessibilityTestHelpers.value(of: $0) as? String == "Item was removed"
                    || AccessibilityTestHelpers.label(of: $0) == "Item was removed"
            })

        }
    }

    func testRequestingMergeHasNoRepeatedCaption() {
        let value = WorkItemMergeAction.Value(task: NavigatorTestFixture.task(section: "ready"), connected: true, requesting: true)
        XCTAssertNotNil(value.disabledReason)
        XCTAssertNil(value.caption(isReadOnly: false))
    }

    func testInlineGuideDoesNotRepeatNavigatorFeedbackOrNoGuideButton() {
        AccessibilityTestHelpers.withAccessibilityTree {
            let task = NavigatorTestFixture.task(section: "ready")
            let model = NavigatorTestFixture.model([task])
            model.engine.onEvent = nil
            model.isConnected = true
            for hasGuide in [true, false] {
                for isError in [true, false] {
                    let message = isError ? "Merge could not be sent" : "Merge accepted"
                    model.mergeFeedbackNotice = isError ? nil : .init(taskID: task.id, message: message)
                    model.mergeErrorNoticesByTaskID = isError ? [task.id: message] : [:]
                    let hosting = host(VStack {
                        WorkItemMergeAction(model: model, task: task, surface: "test", showsFeedback: true)
                        ReviewGuideViewerHeader(chatModel: model, rootTaskId: task.id, generatedAt: nil,
                            inlineGuide: InlineReviewGuideHeader(versionID: hasGuide ? "guide" : nil,
                                                                 comparisonID: nil, artifact: nil, openVersion: { _ in }))
                    })
                    settle(hosting)
                    var buttons = 0
                    var messages = 0
                    AccessibilityTestHelpers.walk(hosting) { node in
                        if AccessibilityTestHelpers.role(of: node) == "AXButton",
                           AccessibilityTestHelpers.label(of: node) == "Merge When Ready" { buttons += 1 }
                        if (AccessibilityTestHelpers.value(of: node) as? String)?.contains(message) == true
                            || AccessibilityTestHelpers.label(of: node)?.contains(message) == true { messages += 1 }
                    }
                    XCTAssertEqual(buttons, hasGuide ? 2 : 1)
                    XCTAssertEqual(messages, 1)

                }
            }
        }
    }

    func testHeaderOffersMergeWithoutGuideOnActivityTab() throws {
        try AccessibilityTestHelpers.withAccessibilityTree {
            let task = NavigatorTestFixture.task(section: "ready")
            let model = NavigatorTestFixture.model([task])
            model.isConnected = true
            model.selectWorkCard(task.id)
            model.navigator.tab = .activity
            let host = NSHostingView(rootView: WorkNavigatorDetail(model: model))
            let window = self.window(contentRect: NSRect(x: 0, y: 0, width: 900, height: 600),
                                  styleMask: [.borderless], backing: .buffered, defer: false)
            window.contentView = host
            host.frame = window.contentView!.bounds
            host.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: Date().addingTimeInterval(0.05))
            host.layoutSubtreeIfNeeded()
            let button = try XCTUnwrap(AccessibilityTestHelpers.findButton(labeled: "Merge When Ready", in: host))
            XCTAssertTrue(AccessibilityTestHelpers.performPress(button))
            XCTAssertTrue(model.mergingWhenReadyIDs.isEmpty, "confirmation must precede the shared merge action")
        }
    }

    private func root(_ id: String = "root", version: String = "version") -> WorkTask {
        var task = NavigatorTestFixture.task(id)
        task.reviewGuideReadableVersionId = version
        task.reviewGuideSelectedComparisonId = "source"
        task.reviewGuideLifecycle = "ready"
        return task
    }

    private func content(_ id: String = "version", comparison: String = "source",
                         markdown: String = "## Guide\nReview the change.") -> ReviewGuideVersionContent {
        ReviewGuideVersionContent(id: id, seriesId: "series", comparisonId: comparison,
                                  attemptId: "attempt", markdown: markdown, contentHash: "hash",
                                  promptVersion: "1", generatedAt: "2026-11-17T00:00:00Z")
    }

    func testReadersAndStandaloneWindowOwnRepliesIndependently() throws {
        let first = root()
        let second = root("second", version: "second-version")
        let model = NavigatorTestFixture.model([first, second])
        model.loadNavigatorReviewGuide(for: first)
        let inlineID = try XCTUnwrap(model.navigatorReviewGuides.readers[first.id]?.requestID)
        model.openReviewGuide(for: first)
        let windowID = try XCTUnwrap(model.pendingReviewGuideRequestId)
        XCTAssertNotEqual(inlineID, windowID)
        model.applyEventForTest(.reviewGuideContent(versionId: "version", content: content()))
        XCTAssertNil(model.navigatorReviewGuides.readers[first.id]?.content)
        guard case .loading = model.asyncMarkdownViewerVM.state else { return XCTFail("anonymous reply stole window ownership") }
        model.loadNavigatorReviewGuide(for: second)
        let secondID = try XCTUnwrap(model.navigatorReviewGuides.readers[second.id]?.requestID)
        model.applyEventForTest(.reviewGuideContent(versionId: "version", content: content(), requestId: inlineID))
        XCTAssertEqual(model.navigatorReviewGuides.readers[first.id]?.content, content())
        guard case .loading = model.asyncMarkdownViewerVM.state else { return XCTFail("inline reply stole window ownership") }
        model.applyEventForTest(.reviewGuideContent(versionId: "second-version", content: content("second-version"), requestId: secondID))
        XCTAssertEqual(model.navigatorReviewGuides.readers[second.id]?.content?.id, "second-version")
        model.applyEventForTest(.reviewGuideContent(versionId: "version", content: content(), requestId: windowID))
        guard case .loaded(_, let markdown, _) = model.asyncMarkdownViewerVM.state else { return XCTFail("window did not load") }
        XCTAssertEqual(markdown, content().markdown)
    }

    func testSameVersionRetryRejectsLateSuccessFailureAndAnonymousReplies() {
        let store = NavigatorReviewGuideStore()
        store.load(root: root()) { _ in "old" }
        store.load(root: root(), refresh: true) { _ in "new" }
        store.receive(versionID: "version", content: content(), requestID: "old")
        store.receive(versionID: "version", content: nil, requestID: nil)
        XCTAssertFalse(store.fail(message: "Old error", requestID: "old"))
        XCTAssertEqual(store.readers["root"]?.state, .loading)
        store.receive(versionID: "wrong", content: content(), requestID: "new")
        XCTAssertEqual(store.readers["root"]?.state, .loading)
        store.receive(versionID: "version", content: content(), requestID: "new")
        XCTAssertEqual(store.readers["root"]?.content, content())
        XCTAssertFalse(store.fail(message: "Late error", requestID: "new"))
    }

    func testPinnedVersionSurvivesNewReadableVersionAndPRRebindingClearsHistory() {
        let store = NavigatorReviewGuideStore()
        store.load(root: root()) { _ in "initial" }
        store.receive(versionID: "version", content: content(), requestID: "initial")
        var updated = root(version: "updated")
        store.load(root: updated) { _ in XCTFail("must not replace a pinned guide"); return nil }
        XCTAssertEqual(store.readers["root"]?.versionID, "version")
        store.load(root: updated, versionID: "updated") { _ in "updated-request" }
        store.receive(versionID: "updated", content: content("updated"), requestID: "updated-request")
        XCTAssertEqual(store.readers["root"]?.versions.map(\.id), ["version", "updated"])
        store.load(root: updated, versionID: "version") { _ in XCTFail("viewed immutable content is cached"); return nil }
        XCTAssertEqual(store.readers["root"]?.content?.id, "version")
        updated.prURL = "https://github.com/spinyfin/mono/pull/7"
        store.load(root: updated) { _ in "replacement" }
        XCTAssertEqual(store.readers["root"]?.versions.count, 0)
        XCTAssertEqual(store.readers["root"]?.versionID, "updated")
        store.receive(versionID: "version", content: content(), requestID: "initial")
        XCTAssertEqual(store.readers["root"]?.state, .loading)
    }

    func testDisconnectOnlyFailsPendingReadersAndRetryRejectsOldResponse() {
        let model = NavigatorTestFixture.model([root(), root("other")])
        let store = model.navigatorReviewGuides
        store.load(root: root()) { _ in "pending" }
        store.load(root: root("other")) { _ in "loaded" }
        store.receive(versionID: "version", content: content(), requestID: "loaded")
        model.applyEventForTest(.disconnected)
        XCTAssertEqual(store.readers["root"]?.state, .failed("Connection lost while loading this guide."))
        XCTAssertEqual(store.readers["other"]?.content, content())
        store.receive(versionID: "version", content: content(), requestID: "pending")
        XCTAssertNil(store.readers["root"]?.content)
        store.load(root: root(), refresh: true) { _ in "retry" }
        model.applyEventForTest(.workError(message: "Load refused", requestId: "unrelated"))
        XCTAssertEqual(store.readers["root"]?.state, .loading)
        model.applyEventForTest(.workError(message: "Load refused", requestId: "retry"))
        XCTAssertEqual(store.readers["root"]?.state, .failed("Load refused"))
        store.load(root: root(), refresh: true) { _ in nil }
        guard case .failed = store.readers["root"]?.state else { return XCTFail("dropped send must fail") }
    }

    func testMissingOrMismatchedContentIsRetryableFailure() {
        let store = NavigatorReviewGuideStore()
        store.load(root: root()) { _ in "request" }
        store.receive(versionID: "version", content: content("other"), requestID: "request")
        XCTAssertEqual(store.readers["root"]?.state, .failed("This review guide is no longer available."))
        store.load(root: root(), refresh: true) { _ in "retry" }
        store.receive(versionID: "version", content: nil, requestID: "retry")
        XCTAssertEqual(store.readers["root"]?.state, .failed("This review guide is no longer available."))
    }

    func testAllSlotsStayRegisteredAndReviewSurvivesSectionMovement() {
        let registry = NavigatorDetailRegistry.navigator(workspace: nil)
        XCTAssertEqual(Set(registry.bodies.keys), Set(NavigatorDetailSlot.allCases))
        let model = NavigatorTestFixture.model([root()])
        model.setWorkViewMode(.navigator)
        model.selectWorkCard("root")
        model.navigator.tab = .review
        model.isConnected = true
        model.beginNavigatorBriefEdit(root())
        model.setNavigatorBriefText("root", text: "Unsaved original")
        for section in ["ready", "working", "needs_attention", "backlog", "landed"] {
            let task = NavigatorTestFixture.task(section: section)
            NavigatorTestFixture.snapshot(model, [task])
            XCTAssertEqual(model.navigator.selectedRootID, "root")
            XCTAssertEqual(model.navigator.tab, .review)
            XCTAssertTrue(WorkNavigatorDetail.visibleTabs(model: model).contains(.review))
            XCTAssertEqual(model.navigatorBriefText(for: task), "Unsaved original")
            XCTAssertEqual(WorkNavigatorReview.diffURL(task.prURL)?.path, "/spinyfin/mono/pull/3629/files")
        }
    }

    func testMergeControlsFollowExistingEligibilityAndKeepWindowConfirmationSeparate() {
        var task = root()
        task.status = "in_review"
        XCTAssertTrue(task.isMergeWhenReadyEligible)
        XCTAssertTrue(WorkNavigatorReview.gateExplanation(task).contains("checks the current PR gates"))
        task.mergeQueueState = "queued"
        XCTAssertFalse(task.isMergeWhenReadyEligible)
        XCTAssertTrue(WorkNavigatorReview.gateExplanation(task).contains("Waiting for the engine"))
        let model = NavigatorTestFixture.model([task])
        model.isReviewGuideViewerWindowOpen = true
        model.mergingWhenReadyIDs.insert(task.id)
        model.mergeRequestIDsByTaskID[task.id] = "request-" + task.id
        model.mergeRevisionConfirmationOrigins[task.id] = .board
        model.handleMergeConfirmation(workItemID: task.id, requestID: model.mergeRequestIDsByTaskID[task.id], revisions: [OpenMergeRevision(id: "revision", label: "Revision", status: "active")])
        XCTAssertTrue(model.shouldPresentMergeRevisionConfirmation(on: .board))
        XCTAssertFalse(model.shouldPresentMergeRevisionConfirmation(on: .reviewGuideViewer))
    }
    func testHostedInlineCommentsLoadSubmitAndCoexistWithStandaloneReader() throws {
        let task = root()
        let model = NavigatorTestFixture.model([task])
        model.navigator.tab = .review
        model.navigatorReviewGuides.load(root: task) { _ in "load" }
        model.navigatorReviewGuides.receive(versionID: "version", content: content(), requestID: "load")
        let inline = host(WorkNavigatorReview(context: NavigatorDetailContext(
            model: model, root: task, ask: nil, isReadOnly: false)))
        settle(inline)
        let inlineLayer = try XCTUnwrap(model.commentBridge.registeredLayersForTesting.first)
        let standalone = host(MarkdownViewerView(title: "Standalone", source: content().markdown,
            artifact: .reviewGuide(seriesID: "series", versionID: "version"))
            .environment(\.commentBackend, model.commentBridge))
        settle(inline)
        settle(standalone)
        let layers = model.commentBridge.registeredLayersForTesting
        XCTAssertEqual(layers.count, 2, "Both hosted readers must bind the engine backend")
        let persisted = CommentWithThread(comment: WorkComment(
            id: "persisted", artifactId: "series", anchor: CommentAnchor(exact: "Review"),
            artifactKind: WireArtifactKind.reviewGuide, author: "user:test", body: "Saved feedback",
            createdAt: "2026-11-17T00:00:00Z",
            guideContext: GuideCommentContext(versionId: "version", comparisonId: "source",
                packetHash: "hash", baseSha: "base", mergeBaseSha: "merge", headSha: "head")),
            threadEntries: [], answerAgentRunning: false, answerAgentFailed: false)
        model.commentBridge.handleCommentsList(artifactKind: WireArtifactKind.reviewGuide,
            artifactId: "series", comments: [persisted])
        XCTAssertTrue(layers.allSatisfy { $0.comments.first?.body == "Saved feedback" })
        inlineLayer.addComment(quoted: "Review", body: "Inline submission")
        XCTAssertTrue(model.engine.hasUnsentAction(kind: "comments_create"),
                      "A disconnected transport retains the backend submission for retry")
        XCTAssertFalse(inlineLayer.comments.contains { $0.body == "Inline submission" },
                       "Engine-backed submissions must wait for the persisted echo")
        withExtendedLifetime((inline, standalone)) {}
    }

    func testHostedReadOnlyReaderLoadsCommentsButCannotComposeOrSubmit() throws {
        let task = root("root", version: "readonly-compose")
        let model = NavigatorTestFixture.model([task])
        model.navigator.tab = .review
        model.navigatorReviewGuides.load(root: task) { _ in "load" }
        model.navigatorReviewGuides.receive(
            versionID: "readonly-compose", content: content("readonly-compose"), requestID: "load")
        let hosting = host(WorkNavigatorReview(context: NavigatorDetailContext(
            model: model, root: task, ask: nil, isReadOnly: false)))
        settle(hosting)
        let layer = try XCTUnwrap(model.commentBridge.registeredLayersForTesting.first)
        XCTAssertTrue(layer.isEngineBacked)
        layer.ownsGuideDraft = true
        layer.saveGuideDraft(body: "Keep my draft")
        XCTAssertEqual(layer.guideDraft?.body, "Keep my draft")
        layer.isShowingPopover = true
        var archived = task
        archived.status = "archived"
        hosting.rootView = WorkNavigatorReview(context: NavigatorDetailContext(
            model: model, root: archived, ask: nil, isReadOnly: true))
        settle(hosting)
        XCTAssertTrue(layer.isReadOnly)
        XCTAssertFalse(layer.isShowingPopover)
        XCTAssertTrue(layer.guideDrafts.contains { $0.body == "Keep my draft" },
                      "Becoming read-only must keep the parked draft")
        layer.requestNewComment()
        XCTAssertFalse(layer.isShowingPopover)
        layer.addComment(quoted: "Review", body: "Must not submit")
        XCTAssertFalse(model.engine.hasUnsentAction(kind: "comments_create"))
    }

    func testHostedReadOnlyReaderBrowsesResolvedComments() throws {
        var task = root("root", version: "readonly-browse")
        task.status = "archived"
        let model = NavigatorTestFixture.model([task])
        model.navigator.tab = .review
        model.navigatorReviewGuides.load(root: task) { _ in "load" }
        model.navigatorReviewGuides.receive(
            versionID: "readonly-browse", content: content("readonly-browse"), requestID: "load")
        let hosting = host(WorkNavigatorReview(context: NavigatorDetailContext(
            model: model, root: task, ask: nil, isReadOnly: true)))
        settle(hosting)
        let layer = try XCTUnwrap(model.commentBridge.registeredLayersForTesting.first)
        XCTAssertTrue(layer.isReadOnly)
        XCTAssertTrue(layer.isActive)
        layer.sidebarExpanded = false
        settle(hosting)
        XCTAssertFalse(layer.sidebarExpanded, "Resolved-only feedback is reachable from the collapsed rail")
        XCTAssertTrue(CollapsedCommentRail.shouldOfferExpand(commentCount: 0, isEngineBacked: true))
        XCTAssertTrue(CollapsedCommentRail.addCommentDisabled(readOnly: true))
        layer.sidebarExpanded = true
        layer.showResolved = true
        model.commentBridge.handleCommentsList(
            artifactKind: WireArtifactKind.reviewGuide, artifactId: "series",
            comments: [resolvedGuideComment()])
        settle(hosting)
        XCTAssertTrue(layer.sidebarExpanded)
        XCTAssertTrue(layer.showResolved)
        XCTAssertEqual(layer.comments.first?.body, "Saved feedback")
        layer.requestNewComment()
        XCTAssertFalse(layer.isShowingPopover)
        layer.addComment(quoted: "Review", body: "Must not submit")
        XCTAssertFalse(model.engine.hasUnsentAction(kind: "comments_create"))
        if let comment = layer.comments.first {
            layer.dismiss(comment)
            layer.setIntent(.revision, for: comment)
            XCTAssertFalse(layer.postFollowup(body: "reply", for: comment))
        }
        layer.reviseDoc()
        XCTAssertFalse(model.engine.hasUnsentAction(kind: "comments_dismiss"))
        XCTAssertFalse(model.engine.hasUnsentAction(kind: "comments_set_intent"))
        XCTAssertFalse(model.engine.hasUnsentAction(kind: "comments_post_followup"))
        XCTAssertFalse(model.engine.hasUnsentAction(kind: "comments_revise_doc"))
    }

    func testHostedReadOnlyReaderReopensCollapsedSidebarFromRail() throws {
        let task = root()
        let model = NavigatorTestFixture.model([task])
        model.navigator.tab = .review
        model.navigatorReviewGuides.load(root: task) { _ in "load" }
        model.navigatorReviewGuides.receive(versionID: "version", content: content(), requestID: "load")
        let hosting = host(WorkNavigatorReview(context: NavigatorDetailContext(
            model: model, root: task, ask: nil, isReadOnly: false)))
        settle(hosting)
        let layer = try XCTUnwrap(model.commentBridge.registeredLayersForTesting.first)
        model.commentBridge.handleCommentsList(
            artifactKind: WireArtifactKind.reviewGuide, artifactId: "series",
            comments: [resolvedGuideComment(status: "active")])
        settle(hosting)
        XCTAssertTrue(layer.sidebarExpanded, "Arriving comments auto-expand the sidebar")
        layer.sidebarExpanded = false
        settle(hosting)
        XCTAssertFalse(layer.sidebarExpanded)
        var archived = task
        archived.status = "archived"
        hosting.rootView = WorkNavigatorReview(context: NavigatorDetailContext(
            model: model, root: archived, ask: nil, isReadOnly: true))
        settle(hosting)
        XCTAssertTrue(layer.isReadOnly)
        XCTAssertFalse(layer.sidebarExpanded)
        layer.sidebarExpanded = true
        settle(hosting)
        XCTAssertTrue(layer.sidebarExpanded)
        XCTAssertTrue(CollapsedCommentRail.addCommentDisabled(readOnly: true))
        layer.requestNewComment()
        XCTAssertFalse(layer.isShowingPopover)
    }

    func testConnectionBlipKeepsInlineComposerOpen() throws {
        let task = root()
        let model = NavigatorTestFixture.model([task])
        model.navigatorReviewGuides.load(root: task) { _ in "load" }
        model.navigatorReviewGuides.receive(versionID: "version", content: content(), requestID: "load")
        let hosting = host(WorkNavigatorReview(context: NavigatorDetailContext(
            model: model, root: task, ask: nil, isReadOnly: false)))
        settle(hosting)
        let layer = try XCTUnwrap(model.commentBridge.registeredLayersForTesting.first)
        layer.isShowingPopover = true
        hosting.rootView = WorkNavigatorReview(context: NavigatorDetailContext(
            model: model, root: task, ask: nil, isReadOnly: true))
        settle(hosting)
        XCTAssertFalse(layer.isReadOnly, "A disconnect alone is not a durable read-only condition")
        XCTAssertTrue(layer.isShowingPopover)
    }

    func testCommentEventsIgnoreSelectionsOutsideTheReaderRegion() throws {
        for active in [true, false] {
            let task = root()
            let model = NavigatorTestFixture.model([task])
            model.navigator.tab = active ? .review : .activity
            model.navigatorReviewGuides.load(root: task) { _ in "load" }
            model.navigatorReviewGuides.receive(versionID: "version", content: content(), requestID: "load")
            let window = self.window(contentRect: NSRect(x: 0, y: 0, width: 1000, height: 700),
                                  styleMask: [.titled], backing: .buffered, defer: false)
            let container = NSView(frame: NSRect(x: 0, y: 0, width: 1000, height: 700))
            let review = NSHostingView(rootView: WorkNavigatorReview(context: NavigatorDetailContext(
                model: model, root: task, ask: nil, isReadOnly: false)))
            review.frame = NSRect(x: 0, y: 0, width: 700, height: 700)
            let field = NSTextField(frame: NSRect(x: 750, y: 600, width: 200, height: 24))
            field.stringValue = "selected text"
            container.addSubview(review)
            container.addSubview(field)
            window.contentView = container
            settle(review)
            let layer = try XCTUnwrap(model.commentBridge.registeredLayersForTesting.first)
            layer.setHostWindow(window)
            XCTAssertEqual(layer.isActive, active)
            XCTAssertNotNil(layer.scopeView)
            field.selectText(nil)
            XCTAssertTrue(window.makeFirstResponder(field))
            let editor = try XCTUnwrap(field.currentEditor() as? NSTextView, "field editor must exist")
            editor.selectAll(nil)
            XCTAssertGreaterThan(editor.selectedRange().length, 0)
            XCTAssertFalse(layer.shouldConsumeKeyEvent(chars: "a", mods: [], window: window))
            XCTAssertFalse(layer.handleRightClick(
                locationInWindow: NSPoint(x: 800, y: 612), window: window))
            XCTAssertFalse(layer.isShowingPopover)

        }
    }

    func testCommentEventsConsumeSelectionsInsideTheActiveReader() throws {
        let task = root()
        let model = NavigatorTestFixture.model([task])
        model.navigator.tab = .review
        model.navigatorReviewGuides.load(root: task) { _ in "load" }
        model.navigatorReviewGuides.receive(versionID: "version", content: content(), requestID: "load")
        let window = self.window(contentRect: NSRect(x: 0, y: 0, width: 1000, height: 700),
                              styleMask: [.titled], backing: .buffered, defer: false)
        let review = NSHostingView(rootView: WorkNavigatorReview(context: NavigatorDetailContext(
            model: model, root: task, ask: nil, isReadOnly: false)))
        review.frame = NSRect(x: 0, y: 0, width: 1000, height: 700)
        window.contentView = review
        settle(review)
        let layer = try XCTUnwrap(model.commentBridge.registeredLayersForTesting.first)
        XCTAssertTrue(layer.isActive)
        XCTAssertNotNil(layer.scopeView)
        let interaction = try XCTUnwrap(
            textInteractionView(in: review),
            "Textual interaction view must exist inside the hosted reader")
        XCTAssertTrue(window.makeFirstResponder(interaction))
        interaction.perform(#selector(NSText.selectAll(_:)), with: nil)
        layer.liveSelectionProvider = { "Review" }
        XCTAssertTrue(layer.hasCurrentSelection())
        let binder = descendants(review).first {
            String(describing: type(of: $0)).contains("CommentLayerScopeView")
        }
        XCTAssertNil(binder?.hitTest(NSPoint(x: 1, y: 1)))
        let click = interaction.convert(
            NSPoint(x: interaction.visibleRect.midX, y: interaction.visibleRect.midY), to: nil)
        XCTAssertTrue(layer.canHandleRightClick(locationInWindow: click, window: window))
        XCTAssertTrue(layer.shouldConsumeKeyEvent(chars: "a", mods: [], window: window))
        XCTAssertTrue(layer.isShowingPopover)

    }

    func testOpenComposerIgnoresKeysAfterLeavingReviewOrFocusingSibling() throws {
        let task = root()
        let model = NavigatorTestFixture.model([task])
        model.navigator.tab = .review
        model.navigatorReviewGuides.load(root: task) { _ in "load" }
        model.navigatorReviewGuides.receive(versionID: "version", content: content(), requestID: "load")
        let window = self.window(contentRect: NSRect(x: 0, y: 0, width: 1000, height: 700),
                              styleMask: [.titled], backing: .buffered, defer: false)
        let container = NSView(frame: NSRect(x: 0, y: 0, width: 1000, height: 700))
        let review = NSHostingView(rootView: WorkNavigatorReview(context: NavigatorDetailContext(
            model: model, root: task, ask: nil, isReadOnly: false)))
        review.frame = NSRect(x: 0, y: 0, width: 700, height: 700)
        let field = NSTextField(frame: NSRect(x: 750, y: 600, width: 200, height: 24))
        field.stringValue = "unrelated"
        container.addSubview(review)
        container.addSubview(field)
        window.contentView = container
        settle(review)
        let layer = try XCTUnwrap(model.commentBridge.registeredLayersForTesting.first)
        XCTAssertTrue(layer.isActive)
        layer.isShowingPopover = true
        layer.needsCommentTextFocus = true
        layer.pendingTypeahead = "h"
        field.selectText(nil)
        XCTAssertTrue(window.makeFirstResponder(field))
        let editor = try XCTUnwrap(field.currentEditor() as? NSTextView)
        editor.selectAll(nil)
        XCTAssertFalse(layer.shouldConsumeKeyEvent(chars: "a", mods: [], window: window),
                       "A sibling field in the host window must keep its keystrokes")
        XCTAssertEqual(layer.pendingTypeahead, "h")
        model.navigator.tab = .activity
        settle(review)
        XCTAssertFalse(layer.isActive)
        XCTAssertFalse(layer.isShowingPopover)
        XCTAssertFalse(layer.shouldConsumeKeyEvent(chars: "b", mods: [], window: window))

    }

    func testTypeToCommentSurvivesTallSectionWhoseMidpointIsOffscreen() throws {
        let task = root()
        let model = NavigatorTestFixture.model([task])
        model.navigator.tab = .review
        model.navigatorReviewGuides.load(root: task) { _ in "load" }
        model.navigatorReviewGuides.receive(versionID: "version", content: content(), requestID: "load")
        let window = self.window(contentRect: NSRect(x: 0, y: 0, width: 720, height: 240),
                              styleMask: [.titled], backing: .buffered, defer: false)
        let review = NSHostingView(rootView: WorkNavigatorReview(context: NavigatorDetailContext(
            model: model, root: task, ask: nil, isReadOnly: false)))
        review.frame = NSRect(x: 0, y: 0, width: 720, height: 240)
        window.contentView = review
        settle(review)
        let layer = try XCTUnwrap(model.commentBridge.registeredLayersForTesting.first)
        XCTAssertTrue(layer.isActive)
        let scope = try XCTUnwrap(layer.scopeView)
        let binder = descendants(review).first {
            String(describing: type(of: $0)).contains("CommentLayerScopeView")
        }
        XCTAssertNotNil(binder)
        XCTAssertNil(binder?.hitTest(NSPoint(x: 1, y: 1)))
        // Textual's per-heading interaction view is asserted in the in-region
        // consume test. This fixture plants a section taller than the hosted
        // reader so the responder midpoint sits outside the real scope view.
        let tall = NSTextView(frame: NSRect(x: 0, y: 0, width: 400, height: 2400))
        tall.minSize = NSSize(width: 0, height: 2400)
        tall.isVerticallyResizable = true
        tall.string = String(repeating: "line of review guide text\n", count: 120)
        tall.setFrameSize(NSSize(width: 400, height: 2400))
        review.addSubview(tall)
        XCTAssertTrue(window.makeFirstResponder(tall))
        let bounds = tall.convert(tall.bounds, to: nil)
        let mid = NSPoint(x: bounds.midX, y: bounds.midY)
        XCTAssertGreaterThan(tall.bounds.height, scope.bounds.height)
        XCTAssertFalse(scope.convert(scope.bounds, to: nil).contains(mid),
                       "section midpoint must sit off-screen; mid=\(mid) scope=\(scope.convert(scope.bounds, to: nil))")
        layer.liveSelectionProvider = { "line" }
        XCTAssertTrue(layer.hasCurrentSelection())
        XCTAssertTrue(layer.shouldConsumeKeyEvent(chars: "a", mods: [], window: window))

    }

    func testInactiveReviewDoesNotLoadUntilSelected() {
        let task = root()
        let model = NavigatorTestFixture.model([task])
        model.setWorkViewMode(.navigator)
        model.selectWorkCard(task.id)
        model.navigator.tab = .activity
        let hosting = host(WorkNavigatorDetail(model: model, registry: .navigator(workspace: nil)))
        settle(hosting)
        XCTAssertNil(model.navigatorReviewGuides.readers[task.id])
        model.navigator.tab = .review
        settle(hosting)
        XCTAssertNotNil(model.navigatorReviewGuides.readers[task.id])
    }

    func testLandedEvidenceHidesMergeAndExplainsRetainedGuide() throws {
        var task = root()
        task.status = "in_review"
        XCTAssertNil(WorkItemMergeAction.Value(task: task, connected: true, requesting: false).disabledReason)
        task.navigator = NavigatorProjection.parse([
            "version": 1, "root_task_id": task.id,
            "root": ["section": "landed", "sort_key": "0", "default_detail": "review",
                     "reason": ["type": "merged"], "reason_label": "Merged",
                     "revisions": ["open": 0, "total": 0],
                     "merge_evidence": ["pr_url": task.prURL!, "observed_at": "now"]]])
        XCTAssertNotNil(task.navigator?.root?.mergeEvidence)
        XCTAssertFalse(WorkItemMergeAction.Value(task: task, connected: true, requesting: false).isVisible)
        assertMergeControlAbsent(task)
        XCTAssertEqual(WorkNavigatorReview.gateExplanation(task),
                       "Merged — review guide and evidence are retained for this completed attempt.")
        task.navigator = nil
        task.status = "done"
        XCTAssertFalse(WorkItemMergeAction.Value(task: task, connected: true, requesting: false).isVisible)
        assertMergeControlAbsent(task)
    }

    func testDisplayedSourceComparisonAndStalenessLabels() {
        XCTAssertEqual(ReviewGuideViewerHeader.sourceLabels(comparisonID: "old", selectedID: "new"),
                       ["Source comparison: old", "This guide covers an older source revision."])
        XCTAssertEqual(ReviewGuideViewerHeader.sourceLabels(comparisonID: "same", selectedID: "same"),
                       ["Source comparison: same"])
        XCTAssertEqual(ReviewGuideViewerHeader.sourceLabels(comparisonID: "old", selectedID: nil),
                       ["Source comparison: old"])
    }

    func testMergeRetryAndGenerateRespectReadOnlyAndDisconnectedStates() {
        let task = root()
        let model = NavigatorTestFixture.model([task])
        for connected in [false, true] {
            model.isConnected = connected
            for readOnly in [false, true] {
                let header = ReviewGuideViewerHeader(chatModel: model, rootTaskId: task.id,
                    generatedAt: nil, isReadOnly: readOnly)
                let review = WorkNavigatorReview(context: NavigatorDetailContext(
                    model: model, root: task, ask: nil, isReadOnly: readOnly))
                XCTAssertEqual(header.actionsDisabled, readOnly || !connected)
                XCTAssertEqual(review.actionsDisabled, readOnly || !connected)
            }
        }
    }

    func testHeaderPollingStopsWhenReviewBecomesInactive() {
        let task = root()
        let model = NavigatorTestFixture.model([task])
        var polls = 0
        model.engine.outboundRecorder = { payload in
            if payload["type"] as? String == "get_review_guide_summary" { polls += 1 }
        }
        func header(active: Bool) -> ReviewGuideViewerHeader {
            ReviewGuideViewerHeader(chatModel: model, rootTaskId: task.id, generatedAt: nil,
                inlineGuide: InlineReviewGuideHeader(versionID: "version", comparisonID: "source",
                    artifact: .reviewGuide(seriesID: "series", versionID: "version"), openVersion: { _ in }),
                isActive: active)
        }
        let hosting = host(header(active: false))
        settle(hosting)
        XCTAssertEqual(polls, 0)
        hosting.rootView = header(active: true)
        settle(hosting)
        XCTAssertEqual(polls, 1)
        hosting.rootView = header(active: false)
        settle(hosting)
        RunLoop.current.run(until: Date().addingTimeInterval(5.2))
        XCTAssertEqual(polls, 1, "The hidden header must cancel the five-second polling task")
    }

    private func assertMergeControlAbsent(_ task: WorkTask, file: StaticString = #filePath, line: UInt = #line) {
        AccessibilityTestHelpers.withAccessibilityTree {
            let model = NavigatorTestFixture.model([task])
            model.isConnected = true
            let hosting = host(WorkItemMergeAction(model: model, task: task, surface: "test"))
            settle(hosting)
            XCTAssertNil(AccessibilityTestHelpers.findButton(labeled: "Merge When Ready", in: hosting), file: file, line: line)

        }
    }

    private func host<V: View>(_ view: V) -> NSHostingView<V> {
        let hosting = NSHostingView(rootView: view)
        hosting.frame = NSRect(x: 0, y: 0, width: 1000, height: 700)
        let window = window(contentRect: hosting.frame, styleMask: [.borderless], backing: .buffered, defer: false)
        window.contentView = hosting
        return hosting
    }

    private func settle<V: View>(_ host: NSHostingView<V>) {
        host.layoutSubtreeIfNeeded()
        RunLoop.current.run(until: Date().addingTimeInterval(0.05))
        host.layoutSubtreeIfNeeded()
    }

    private func descendants(_ view: NSView) -> [NSView] {
        [view] + view.subviews.flatMap(descendants)
    }

    private func textInteractionView(in root: NSView) -> NSView? {
        descendants(root).first {
            String(describing: type(of: $0)).contains("NSTextInteractionView")
        } ?? descendants(root).first { $0 is NSTextView && $0.bounds.height > 40 }
    }

    private func resolvedGuideComment(status: String = "resolved") -> CommentWithThread {
        CommentWithThread(comment: WorkComment(
            id: "persisted", artifactId: "series", anchor: CommentAnchor(exact: "Review"),
            artifactKind: WireArtifactKind.reviewGuide, author: "user:test", body: "Saved feedback",
            createdAt: "2026-11-17T00:00:00Z", status: status,
            guideContext: GuideCommentContext(versionId: "version", comparisonId: "source",
                packetHash: "hash", baseSha: "base", mergeBaseSha: "merge", headSha: "head")),
            threadEntries: [], answerAgentRunning: false, answerAgentFailed: false)
    }

}
