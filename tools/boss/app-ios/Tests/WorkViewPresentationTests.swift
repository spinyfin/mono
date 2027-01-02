import BossClientKit
import BossClientProtocol
import Foundation
import GRPCCore
import Synchronization
import XCTest

@testable import BossIOS

private struct RecordedDesignPlanConsent: Equatable, Sendable {
    let proposalID: String
    let prURL: String
    let reviewedHeadSHA: String
}

private struct RecordedMergeRequest: Equatable, Sendable {
    let workItemID: String
    let clientRequestID: String
    let expectedHeadSHA: String
    let designPlanConsent: RecordedDesignPlanConsent?
}

private final class StubBoardTransport: BoardTransport, Sendable {
    private let requestedProducts = Mutex<[String]>([])
    private let requestedSections = Mutex<[[Boss_Client_V1_NavigatorSection]]>([])
    private let subscribeHandler: @Sendable (String, StreamStore<NavigatorProjection>.Deliver) async throws -> Void
    private let itemHandler: @Sendable (String) async throws -> Boss_Client_V1_WorkItem
    private let capabilityHandler: @Sendable (String) async -> Bool
    private let guideHandler: @Sendable (String, Bool) async throws -> Boss_Client_V1_GetReviewGuideResponse
    private let mergeHandler: @Sendable (RecordedMergeRequest) async throws -> Boss_Client_V1_MergeWhenReadyResponse
    private let documentHandler: @Sendable (String) async throws -> String
    private let guideOpens = Mutex<[Bool]>([])
    private let mergeCalls = Mutex<[RecordedMergeRequest]>([])

    init(
        subscribe: @escaping @Sendable (String, StreamStore<NavigatorProjection>.Deliver) async throws -> Void = { _, _ in
            try await Task.sleep(for: .seconds(60))
        },
        getWorkItem: @escaping @Sendable (String) async throws -> Boss_Client_V1_WorkItem = { id in
            throw RPCError(code: .notFound, message: "missing \(id)")
        },
        hasCapability: @escaping @Sendable (String) async -> Bool = { _ in false },
        getReviewGuide: @escaping @Sendable (String, Bool) async throws -> Boss_Client_V1_GetReviewGuideResponse = { _, _ in
            throw RPCError(code: .unimplemented, message: "review-guide/1 is not available")
        },
        mergeWhenReady: @escaping @Sendable (RecordedMergeRequest) async throws -> Boss_Client_V1_MergeWhenReadyResponse = { _ in
            throw RPCError(code: .unimplemented, message: "merge-when-ready/1 is not available")
        },
        getWorkItemDocument: @escaping @Sendable (String) async throws -> String = { _ in
            throw RPCError(code: .unimplemented, message: "documents are not available")
        }
    ) {
        self.subscribeHandler = subscribe
        self.itemHandler = getWorkItem
        self.capabilityHandler = hasCapability
        self.guideHandler = getReviewGuide
        self.mergeHandler = mergeWhenReady
        self.documentHandler = getWorkItemDocument
    }

    var recordedGuideOpens: [Bool] { guideOpens.withLock { $0 } }
    var recordedMergeCalls: [RecordedMergeRequest] { mergeCalls.withLock { $0 } }

    var products: [String] { requestedProducts.withLock { $0 } }
    var sections: [[Boss_Client_V1_NavigatorSection]] { requestedSections.withLock { $0 } }

    @MainActor func navigator(
        productID: String,
        sections: [Boss_Client_V1_NavigatorSection]
    ) -> NavigatorStreamStore {
        requestedProducts.withLock { $0.append(productID) }
        requestedSections.withLock { $0.append(sections) }
        let handler = subscribeHandler
        return NavigatorStreamStore(projection: NavigatorProjection()) { _, deliver in
            try await handler(productID, deliver)
        }
    }

    func getWorkItem(workItemID: String) async throws -> Boss_Client_V1_WorkItem {
        try await itemHandler(workItemID)
    }

    func getWorkItemDocument(workItemID: String) async throws -> String {
        try await documentHandler(workItemID)
    }

    func hasCapability(_ name: String) async -> Bool {
        await capabilityHandler(name)
    }

    func getReviewGuide(workItemID: String, onOpen: Bool) async throws -> Boss_Client_V1_GetReviewGuideResponse {
        guideOpens.withLock { $0.append(onOpen) }
        return try await guideHandler(workItemID, onOpen)
    }

    func mergeWhenReady(
        workItemID: String,
        clientRequestID: String,
        expectedHeadSHA: String,
        designPlanConsent: Boss_Client_V1_DesignPlanMergeConsent?
    ) async throws -> Boss_Client_V1_MergeWhenReadyResponse {
        let recorded = RecordedMergeRequest(
            workItemID: workItemID,
            clientRequestID: clientRequestID,
            expectedHeadSHA: expectedHeadSHA,
            designPlanConsent: designPlanConsent.map {
                RecordedDesignPlanConsent(
                    proposalID: $0.proposalID,
                    prURL: $0.prURL,
                    reviewedHeadSHA: $0.reviewedHeadSha
                )
            }
        )
        mergeCalls.withLock { $0.append(recorded) }
        return try await mergeHandler(recorded)
    }
}

private func readySummary(
    state: Boss_Client_V1_ReviewGuideState = .ready,
    version: String? = "ver-1",
    current: Bool = true
) -> Boss_Client_V1_ReviewGuideSummary {
    var summary = Boss_Client_V1_ReviewGuideSummary()
    summary.state = state
    if let version {
        summary.readableVersionID = version
    }
    summary.current = current
    return summary
}

private func guideResponse(versionID: String, markdown: String = "# Guide") -> Boss_Client_V1_GetReviewGuideResponse {
    var guide = Boss_Client_V1_ReviewGuide()
    guide.versionID = versionID
    guide.markdown = markdown
    guide.current = true
    var response = Boss_Client_V1_GetReviewGuideResponse()
    response.state = .ready
    response.guide = guide
    return response
}

private func makeProduct(_ id: String, _ name: String) -> Boss_Client_V1_ProductSummary {
    var product = Boss_Client_V1_ProductSummary()
    product.productID = id
    product.name = name
    return product
}

private func makeCard(
    _ rootID: String,
    section: Boss_Client_V1_NavigatorSection,
    sortKey: String,
    productID: String = "prod-a",
    shortID: UInt64? = nil,
    title: String? = nil,
    reason: String = "",
    prURL: String? = nil,
    ciStatus: String = "",
    mergeReadiness: String = ""
) -> Boss_Client_V1_NavigatorCard {
    var card = Boss_Client_V1_NavigatorCard()
    card.rootID = rootID
    card.productID = productID
    card.title = title ?? rootID
    card.section = section
    card.sortKey = sortKey
    card.reasonLabel = reason
    if let shortID { card.shortID = shortID }
    if let prURL { card.prURL = prURL }
    card.ciStatus = ciStatus
    card.mergeReadiness = mergeReadiness
    return card
}

private func snapshotFrames(
    epoch: String = "nav-1",
    seq: UInt64 = 1,
    cards: [Boss_Client_V1_NavigatorCard]
) -> [Boss_Client_V1_NavigatorFrame] {
    var cursor = Boss_Client_V1_Cursor()
    cursor.epochID = epoch
    cursor.seq = seq
    var snapshot = Boss_Client_V1_NavigatorSnapshot()
    snapshot.cards = cards
    var frame = Boss_Client_V1_NavigatorFrame()
    frame.cursor = cursor
    frame.body = .snapshot(snapshot)
    var caughtUp = Boss_Client_V1_NavigatorFrame()
    caughtUp.cursor = cursor
    caughtUp.body = .caughtUp(Boss_Client_V1_CaughtUp())
    return [frame, caughtUp]
}

private func deltaFrame(
    epoch: String = "nav-1",
    baseSeq: UInt64,
    seq: UInt64,
    upserted: [Boss_Client_V1_NavigatorCard] = [],
    removed: [String] = []
) -> Boss_Client_V1_NavigatorFrame {
    var cursor = Boss_Client_V1_Cursor()
    cursor.epochID = epoch
    cursor.seq = seq
    var delta = Boss_Client_V1_NavigatorDelta()
    delta.baseSeq = baseSeq
    delta.upsertedCards = upserted
    delta.removedRootIds = removed
    var frame = Boss_Client_V1_NavigatorFrame()
    frame.cursor = cursor
    frame.body = .delta(delta)
    return frame
}

final class WorkPresentationTests: XCTestCase {
    func testShortIDLabel() {
        XCTAssertNil(WorkPresentation.shortIDLabel(nil))
        XCTAssertNil(WorkPresentation.shortIDLabel(0))
        XCTAssertEqual(WorkPresentation.shortIDLabel(42), "T42")
    }

    func testSafeWebURLAllowsOnlyHTTPAndHTTPSWithHost() {
        XCTAssertEqual(
            WorkPresentation.safeWebURL("https://github.com/spinyfin/mono/pull/5555")?.absoluteString,
            "https://github.com/spinyfin/mono/pull/5555")
        XCTAssertEqual(
            WorkPresentation.safeWebURL("  http://example.com/pr/1  ")?.absoluteString,
            "http://example.com/pr/1")
        XCTAssertNil(WorkPresentation.safeWebURL(nil))
        XCTAssertNil(WorkPresentation.safeWebURL(""))
        XCTAssertNil(WorkPresentation.safeWebURL("javascript:alert(1)"))
        XCTAssertNil(WorkPresentation.safeWebURL("file:///etc/passwd"))
        XCTAssertNil(WorkPresentation.safeWebURL("https://"))
    }

    func testPRLinkLabelExtractsGitHubPRNumber() {
        XCTAssertEqual(
            WorkPresentation.prLinkLabel("https://github.com/spinyfin/mono/pull/5555"),
            "PR #5555")
        XCTAssertEqual(WorkPresentation.prLinkLabel("https://example.com/review/abc"), "View PR")
        XCTAssertEqual(WorkPresentation.prLinkLabel(nil), "View PR")
    }

    func testCIAndMergeBadges() {
        XCTAssertNil(WorkPresentation.ciBadge("  "))

        let ciPassing = WorkPresentation.ciBadge("passing")
        XCTAssertEqual(ciPassing?.label, "CI passing")
        XCTAssertEqual(ciPassing?.tone, .positive)
        XCTAssertEqual(ciPassing?.isIconOnly, true)

        let ciFailing = WorkPresentation.ciBadge("failure")
        XCTAssertEqual(ciFailing?.label, "CI failing")
        XCTAssertEqual(ciFailing?.tone, .negative)
        XCTAssertEqual(ciFailing?.isIconOnly, false)

        let ciRunning = WorkPresentation.ciBadge("running")
        XCTAssertEqual(ciRunning?.label, "CI running")
        XCTAssertEqual(ciRunning?.tone, .warning)
        XCTAssertEqual(ciRunning?.isIconOnly, false)

        let ciSkipped = WorkPresentation.ciBadge("skipped")
        XCTAssertEqual(ciSkipped?.tone, .neutral)
        XCTAssertEqual(ciSkipped?.isIconOnly, false)

        // Unknown CI states must stay worded and never look like passing.
        let ciUnknown = WorkPresentation.ciBadge("mystery")
        XCTAssertEqual(ciUnknown?.label, "CI: mystery")
        XCTAssertEqual(ciUnknown?.tone, .neutral)
        XCTAssertEqual(ciUnknown?.isIconOnly, false)

        XCTAssertNil(WorkPresentation.mergeBadge("", tone: "good"))
        XCTAssertNil(WorkPresentation.mergeBadge("Merge: not requested", tone: "neutral"))
        XCTAssertNil(WorkPresentation.mergeBadge("  merge: not requested  ", tone: ""))

        let mergeClean = WorkPresentation.mergeBadge("Merge: no conflicts", tone: "good")
        XCTAssertEqual(mergeClean?.label, "Merge: no conflicts")
        XCTAssertEqual(mergeClean?.tone, .positive)
        XCTAssertEqual(mergeClean?.isIconOnly, true)
        // Other "good" summaries keep their words; only a clean merge is icon-only.
        let merged = WorkPresentation.mergeBadge("Merge: merged", tone: "good")
        XCTAssertEqual(merged?.isIconOnly, false)
        XCTAssertEqual(merged?.tone, .positive)
        let mergedPaused = WorkPresentation.mergeBadge("Merge: merged before pause", tone: "good")
        XCTAssertEqual(mergedPaused?.isIconOnly, false)
        // Passing CI and clean merge use distinct symbols so icon-only states are distinguishable.
        XCTAssertNotEqual(ciPassing?.systemImage, mergeClean?.systemImage)

        // The tone comes from the engine, never from the summary text.
        let waiting = WorkPresentation.mergeBadge("Merge: checks failed", tone: "progress")
        XCTAssertEqual(waiting?.label, "Merge: checks failed")
        XCTAssertEqual(waiting?.tone, .info)
        XCTAssertEqual(waiting?.isIconOnly, false)

        let attention = WorkPresentation.mergeBadge("Merge: future summary", tone: "attention")
        XCTAssertEqual(attention?.tone, .negative)
        XCTAssertEqual(attention?.isIconOnly, false)

        let unknownMerge = WorkPresentation.mergeBadge("conflicting", tone: "")
        XCTAssertEqual(unknownMerge?.tone, .neutral)
        XCTAssertEqual(unknownMerge?.isIconOnly, false)
    }

    func testElapsedLabelFormatsUnits() {
        let now = Date(timeIntervalSince1970: 1_750_000_000)
        func msAgo(_ seconds: TimeInterval) -> UInt64 {
            UInt64(now.addingTimeInterval(-seconds).timeIntervalSince1970 * 1000)
        }
        XCTAssertNil(WorkPresentation.elapsedLabel(startedAtMs: nil, now: now))
        XCTAssertNil(WorkPresentation.elapsedLabel(startedAtMs: 0, now: now))
        XCTAssertEqual(WorkPresentation.elapsedLabel(startedAtMs: msAgo(25), now: now), "25s")
        XCTAssertEqual(WorkPresentation.elapsedLabel(startedAtMs: msAgo(180), now: now), "3m")
        XCTAssertEqual(WorkPresentation.elapsedLabel(startedAtMs: msAgo(7200), now: now), "2h")
        XCTAssertEqual(WorkPresentation.elapsedLabel(startedAtMs: msAgo(7500), now: now), "2h 5m")
        XCTAssertEqual(WorkPresentation.elapsedLabel(startedAtMs: msAgo(90_000), now: now), "1d 1h")
    }

    func testAskCoordinatorPromptIncludesIdentifiersAndValidPR() {
        XCTAssertEqual(
            WorkPresentation.askCoordinatorPrompt(
                title: "Ship streaming",
                shortID: 42,
                workItemID: "task-1",
                prURL: "https://github.com/spinyfin/mono/pull/99"),
            "About T42 \"Ship streaming\" (task-1) (https://github.com/spinyfin/mono/pull/99): ")
        XCTAssertEqual(
            WorkPresentation.askCoordinatorPrompt(
                title: "Draft task",
                shortID: nil,
                workItemID: "task-2",
                prURL: "javascript:alert(1)"),
            "About \"Draft task\" (task-2): ")
    }

    func testDescribeWorkItemErrors() {
        XCTAssertEqual(
            WorkPresentation.describe(RPCError(code: .notFound, message: "missing")),
            "This work item is no longer available.")
        XCTAssertEqual(
            WorkPresentation.describe(RPCError(code: .unavailable, message: "down")),
            "Could not reach the engine.")
        XCTAssertEqual(
            WorkPresentation.describe(RPCError(code: .unauthenticated, message: "revoked")),
            "This iPhone is no longer authorized to view this work item.")
    }

    func testDetailLeadUsesGuideOnlyForReadyReadableFinishedGuides() {
        let ready = readySummary()

        XCTAssertEqual(
            WorkPresentation.detailLead(section: .ready, hasCapability: true, summary: ready),
            .reviewGuide)
        XCTAssertEqual(
            WorkPresentation.detailLead(section: .working, hasCapability: true, summary: ready),
            .brief)
        XCTAssertEqual(
            WorkPresentation.detailLead(section: .ready, hasCapability: false, summary: ready),
            .brief)

        var outdated = ready
        outdated.current = false
        XCTAssertEqual(
            WorkPresentation.detailLead(section: .ready, hasCapability: true, summary: outdated),
            .reviewGuide)

        let generating = readySummary(state: .generating)
        XCTAssertEqual(
            WorkPresentation.detailLead(section: .ready, hasCapability: true, summary: generating),
            .reviewGuide)

        let queued = readySummary(state: .queued)
        XCTAssertEqual(
            WorkPresentation.detailLead(section: .ready, hasCapability: true, summary: queued),
            .reviewGuide)

        let failed = readySummary(state: .failed, version: nil)
        XCTAssertEqual(
            WorkPresentation.detailLead(section: .ready, hasCapability: true, summary: failed),
            .brief)

        XCTAssertEqual(
            WorkPresentation.detailLead(section: .ready, hasCapability: true, summary: nil),
            .brief)
    }

    func testGuideWritingAndReadableAreDistinct() {
        let writing = readySummary(state: .generating, version: nil)
        XCTAssertTrue(WorkPresentation.isGuideWriting(writing))
        XCTAssertFalse(WorkPresentation.hasReadableGuide(writing))
        XCTAssertFalse(WorkPresentation.isGuideFailedWithoutVersion(writing))
        XCTAssertTrue(WorkPresentation.isGuideFailedWithoutVersion(readySummary(state: .failed, version: nil)))
        XCTAssertFalse(WorkPresentation.isGuideFailedWithoutVersion(readySummary(state: .failed)))
    }

    func testGuideFetchMomentDefersInProgressUntilExpand() {
        let ready = readySummary()
        XCTAssertEqual(
            WorkPresentation.guideFetchMoment(section: .ready, hasCapability: true, summary: ready),
            .onAppear)
        XCTAssertEqual(
            WorkPresentation.guideFetchMoment(section: .working, hasCapability: true, summary: ready),
            .onExpand)
        XCTAssertEqual(
            WorkPresentation.guideFetchMoment(section: .working, hasCapability: false, summary: ready),
            .never)
        XCTAssertEqual(
            WorkPresentation.guideFetchMoment(
                section: .ready, hasCapability: true, summary: readySummary(state: .failed, version: nil)),
            .never)
    }

    func testReviewGuideRetryPolicyNeverWhenOnOpen() {
        XCTAssertEqual(WorkPresentation.reviewGuideRetryPolicy(onOpen: true), .never)
        XCTAssertEqual(WorkPresentation.reviewGuideRetryPolicy(onOpen: false), .interactive)
    }

    func testDescribeReviewGuideErrors() {
        XCTAssertEqual(
            WorkPresentation.describeReviewGuide(RPCError(code: .unimplemented, message: "old")),
            "This engine does not serve review guides.")
        XCTAssertEqual(
            WorkPresentation.describeReviewGuide(RPCError(code: .unavailable, message: "down")),
            "Could not reach the engine.")
        XCTAssertEqual(
            WorkPresentation.describeReviewGuide(RPCError(code: .unauthenticated, message: "revoked")),
            "This iPhone is no longer authorized to view this review guide.")
        XCTAssertEqual(
            WorkPresentation.describeReviewGuide(
                RPCError(code: .resourceExhausted, message: "review guide markdown is 3145729 bytes; the unary limit is 3145728")),
            "This review guide is too large to load.")
        XCTAssertEqual(
            WorkPresentation.describeReviewGuide(RPCError(code: .resourceExhausted, message: "shedding")),
            "Could not reach the engine.")
    }

    func testChatMarkdownLeavesImagesUnlessReplacementIsOptedIn() {
        let source = "See ![Diagram](https://example.com/a.png \"Architecture\") here."
        XCTAssertEqual(ChatMarkdownText.displayedMarkdown(source, replaceUnservedImages: false), source)
        XCTAssertEqual(
            ChatMarkdownText.displayedMarkdown(source, replaceUnservedImages: true),
            "See *Architecture* here.")
    }

    func testReviewGuideStreamMustAddUpToItsDeclaredLength() throws {
        var header = Boss_Client_V1_GetReviewGuideResponse()
        header.state = .ready
        var guide = Boss_Client_V1_ReviewGuide()
        guide.versionID = "ver-1"
        header.guide = guide

        var first = Boss_Client_V1_ReviewGuideChunk()
        first.header = header
        first.markdownByteLen = 5
        first.offset = 0
        first.markdown = Data("hello".utf8)
        first.eof = true
        var whole = ReviewGuideAssembly()
        try whole.append(first)
        XCTAssertEqual(try whole.response().guide.markdown, "hello")

        var short = Boss_Client_V1_ReviewGuideChunk()
        short.header = header
        short.markdownByteLen = 5
        short.markdown = Data("hi".utf8)
        short.eof = true
        var incomplete = ReviewGuideAssembly()
        try incomplete.append(short)
        XCTAssertThrowsError(try incomplete.response())
    }

    func testPhoneMarkdownReplacesImagesWithCaptionOrAlt() {
        XCTAssertEqual(
            PhoneMarkdown.replacingUnservedImages("See ![Diagram](https://example.com/a.png \"Architecture\") here."),
            "See *Architecture* here.")
        XCTAssertEqual(
            PhoneMarkdown.replacingUnservedImages("![alt text](https://example.com/a.png)"),
            "*alt text*")
        XCTAssertEqual(
            PhoneMarkdown.replacingUnservedImages("![](https://example.com/a.png)"),
            "*Image*")
        XCTAssertEqual(
            PhoneMarkdown.replacingUnservedImages("No images, just **bold**."),
            "No images, just **bold**.")
        XCTAssertEqual(
            PhoneMarkdown.replacingUnservedImages("`![alt](https://example.com/a.png)`"),
            "`![alt](https://example.com/a.png)`")
        XCTAssertEqual(
            PhoneMarkdown.replacingUnservedImages("```\n![alt](https://example.com/a.png)\n```"),
            "```\n![alt](https://example.com/a.png)\n```")
        XCTAssertEqual(
            PhoneMarkdown.replacingUnservedImages(
                "See ![Diagram](https://example.com/a.png) and `![x](https://example.com/x.png)`."),
            "See *Diagram* and `![x](https://example.com/x.png)`.")
        XCTAssertEqual(
            PhoneMarkdown.replacingUnservedImages("~~~\n![tilde](https://example.com/a.png)\n~~~"),
            "~~~\n![tilde](https://example.com/a.png)\n~~~")
    }
}

@MainActor
final class WorkBoardViewModelTests: XCTestCase {
    func testNewBoardRestoresUserChoiceFromTheSameStore() {
        let preferences = MemoryProductSelectionStore()
        let first = makeProduct("prod-a", "Alpha")
        let second = makeProduct("prod-b", "Beta")
        let board = WorkBoardViewModel(selectionStore: preferences, transport: StubBoardTransport())
        board.syncProducts([first, second])
        XCTAssertEqual(board.selectedProductID, "prod-a")
        XCTAssertTrue(preferences.writes.isEmpty)
        board.selectProduct("prod-b")

        let transport = StubBoardTransport()
        let restored = WorkBoardViewModel(selectionStore: preferences, transport: transport)
        restored.syncProducts([first, second])
        restored.activate()
        XCTAssertEqual(restored.selectedProductID, "prod-b")
        XCTAssertEqual(transport.products, ["prod-b"])
        XCTAssertEqual(preferences.writes, ["prod-b"])
        restored.stop()
    }

    func testEmptyListBeforeLoadingSubscribesOnlyToRestoredProduct() {
        let preferences = MemoryProductSelectionStore("prod-b")
        let transport = StubBoardTransport()
        let board = WorkBoardViewModel(selectionStore: preferences, transport: transport)
        board.activate()
        board.syncProducts([])
        board.resume()
        XCTAssertNil(board.selectedProductID)
        XCTAssertTrue(transport.products.isEmpty)
        XCTAssertEqual(preferences.load(), "prod-b")

        board.syncProducts([makeProduct("prod-a", "Alpha"), makeProduct("prod-b", "Beta")])
        XCTAssertEqual(board.selectedProductID, "prod-b")
        XCTAssertEqual(transport.products, ["prod-b"])
        XCTAssertTrue(preferences.writes.isEmpty)
        board.stop()
    }

    func testMissingSavedProductFallsBackWithoutOverwritingAndReturnsWhenAvailable() {
        let preferences = MemoryProductSelectionStore("prod-b")
        let transport = StubBoardTransport()
        let board = WorkBoardViewModel(selectionStore: preferences, transport: transport)
        let first = makeProduct("prod-a", "Alpha")
        board.syncProducts([first])
        board.activate()
        XCTAssertEqual(board.selectedProductID, "prod-a")
        XCTAssertEqual(preferences.load(), "prod-b")

        board.syncProducts([])
        XCTAssertNil(board.selectedProductID)
        XCTAssertEqual(preferences.load(), "prod-b")
        board.syncProducts([first])
        XCTAssertEqual(board.selectedProductID, "prod-a")
        board.syncProducts([first, makeProduct("prod-b", "Beta")])
        XCTAssertEqual(board.selectedProductID, "prod-b")
        XCTAssertEqual(transport.products, ["prod-a", "prod-a", "prod-b"])
        XCTAssertTrue(preferences.writes.isEmpty)
        board.stop()
    }

    func testUserCanSaveTheCurrentFallbackAsANewPreference() {
        let preferences = MemoryProductSelectionStore("prod-b")
        let board = WorkBoardViewModel(selectionStore: preferences, transport: StubBoardTransport())
        let first = makeProduct("prod-a", "Alpha")
        board.syncProducts([first])
        board.selectProduct("prod-a")
        board.syncProducts([first, makeProduct("prod-b", "Beta")])
        XCTAssertEqual(board.selectedProductID, "prod-a")
        XCTAssertEqual(preferences.writes, ["prod-a"])
    }

    func testSyncProductsSelectsFirstAndFallsBackWhenRemoved() {
        let transport = StubBoardTransport()
        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
        let first = makeProduct("prod-a", "Alpha")
        let second = makeProduct("prod-b", "Beta")

        board.syncProducts([first, second])
        XCTAssertEqual(board.selectedProductID, "prod-a")

        board.selectProduct("prod-b")
        XCTAssertEqual(board.selectedProductID, "prod-b")

        // Still present: keep selection.
        board.syncProducts([first, second])
        XCTAssertEqual(board.selectedProductID, "prod-b")

        // Removed: fall back to the first available product.
        board.syncProducts([first])
        XCTAssertEqual(board.selectedProductID, "prod-a")

        board.syncProducts([])
        XCTAssertNil(board.selectedProductID)
        XCTAssertNil(board.store)
    }

    func testSplitsSectionsPreservesOrderAndAppliesLivePromotionDelta() async throws {
        let readyToPromote = Mutex<CheckedContinuation<Void, Never>?>(nil)
        let transport = StubBoardTransport(subscribe: { _, deliver in
            let initial = snapshotFrames(cards: [
                makeCard("w-b", section: .working, sortKey: "2"),
                makeCard("w-a", section: .working, sortKey: "1"),
                makeCard("r-a", section: .ready, sortKey: "0"),
            ])
            for frame in initial {
                guard await deliver(frame) else { return }
            }
            await withCheckedContinuation { continuation in
                readyToPromote.withLock { $0 = continuation }
            }
            let promoted = makeCard("w-a", section: .ready, sortKey: "1", ciStatus: "passing")
            guard await deliver(deltaFrame(baseSeq: 1, seq: 2, upserted: [promoted])) else { return }
            try await Task.sleep(for: .seconds(60))
        })

        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
        board.syncProducts([makeProduct("prod-a", "Alpha")])
        board.activate()

        try await waitUntil { board.status == .live }
        XCTAssertEqual(transport.products, ["prod-a"])
        XCTAssertEqual(transport.sections, [[.working, .ready, .needsAttention]])
        XCTAssertEqual(board.workingCards.map(\.rootID), ["w-a", "w-b"])
        XCTAssertEqual(board.readyCards.map(\.rootID), ["r-a"])

        readyToPromote.withLock { $0?.resume(); $0 = nil }
        try await waitUntil { board.readyCards.map(\.rootID) == ["r-a", "w-a"] }
        XCTAssertEqual(board.workingCards.map(\.rootID), ["w-b"])
        board.stop()
    }

    func testResumeRestartsAFailedBoardStream() async throws {
        let attempts = Mutex(0)
        let transport = StubBoardTransport(subscribe: { _, deliver in
            let attempt = attempts.withLock { value in value += 1; return value }
            if attempt == 1 {
                throw RPCError(code: .internalError, message: "board projection unavailable")
            }
            for frame in snapshotFrames(cards: [makeCard("w-1", section: .working, sortKey: "0")]) {
                guard await deliver(frame) else { return }
            }
            try await Task.sleep(for: .seconds(60))
        })
        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
        board.syncProducts([makeProduct("prod-a", "Alpha")])
        board.activate()

        try await waitUntil { board.status == .failed("board projection unavailable") }
        board.resume()
        try await waitUntil { board.status == .live }
        XCTAssertEqual(attempts.withLock { $0 }, 2)
        XCTAssertEqual(board.workingCards.map(\.rootID), ["w-1"])
        board.stop()
    }

    func testLoadWorkItemReturnsTransportItemAndPropagatesErrors() async throws {
        let transport = StubBoardTransport(getWorkItem: { id in
            guard id == "task-1" else {
                throw RPCError(code: .notFound, message: "not found")
            }
            var item = Boss_Client_V1_WorkItem()
            item.workItemID = id
            item.title = "Real item"
            item.descriptionMarkdown = "Brief body"
            return item
        })
        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
        let item = try await board.loadWorkItem(workItemID: "task-1")
        XCTAssertEqual(item.title, "Real item")
        XCTAssertEqual(item.descriptionMarkdown, "Brief body")

        do {
            _ = try await board.loadWorkItem(workItemID: "missing")
            XCTFail("expected notFound")
        } catch let error as RPCError {
            XCTAssertEqual(error.code, .notFound)
        }
    }

    func testLoadReviewGuideRecordsOnOpenThenRetryWithoutCapabilityFallback() async throws {
        let transport = StubBoardTransport(
            hasCapability: { $0 == BoardCapabilities.reviewGuide },
            getReviewGuide: { id, _ in
                guard id == "task-1" else {
                    throw RPCError(code: .notFound, message: "missing")
                }
                return guideResponse(versionID: "ver-1")
            }
        )
        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
        let capable = await board.hasReviewGuideCapability()
        XCTAssertTrue(capable)
        let first = try await board.loadReviewGuide(workItemID: "task-1", onOpen: true)
        XCTAssertEqual(first.guide.versionID, "ver-1")
        let retry = try await board.loadReviewGuide(workItemID: "task-1", onOpen: false)
        XCTAssertEqual(retry.guide.versionID, "ver-1")
        XCTAssertEqual(transport.recordedGuideOpens, [true, false])

        let missingCapability = StubBoardTransport()
        let fallback = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: missingCapability)
        let fallbackCapable = await fallback.hasReviewGuideCapability()
        XCTAssertFalse(fallbackCapable)
        do {
            _ = try await fallback.loadReviewGuide(workItemID: "task-1", onOpen: true)
            XCTFail("expected unimplemented")
        } catch let error as RPCError {
            XCTAssertEqual(error.code, .unimplemented)
        }
    }

    func testLoaderFailedLoadThenRetryRecordsExactlyOneOpen() async throws {
        let attempts = Mutex(0)
        let transport = StubBoardTransport(
            hasCapability: { _ in true },
            getReviewGuide: { _, _ in
                let attempt = attempts.withLock { value in value += 1; return value }
                if attempt == 1 {
                    throw RPCError(code: .unavailable, message: "down")
                }
                return guideResponse(versionID: "ver-retry", markdown: "ok")
            }
        )
        let loader = ReviewGuideLoader(board: WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport), workItemID: "task-1")
        await loader.load()
        XCTAssertNil(loader.guide)
        XCTAssertNotNil(loader.errorMessage)
        XCTAssertEqual(transport.recordedGuideOpens, [true])

        await loader.load()
        XCTAssertEqual(loader.guide?.versionID, "ver-retry")
        XCTAssertNil(loader.errorMessage)
        XCTAssertEqual(transport.recordedGuideOpens, [true, true])

        await loader.load()
        XCTAssertEqual(transport.recordedGuideOpens, [true, true, false])
    }

    func testLoaderRecordsNoOpenUntilExpandAndOneOpenOnExpand() async throws {
        let transport = StubBoardTransport(
            hasCapability: { _ in true },
            getReviewGuide: { _, _ in guideResponse(versionID: "ver-working") }
        )
        let loader = ReviewGuideLoader(board: WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport), workItemID: "task-working")
        // An in-progress item appears: nothing is fetched until the guide is expanded.
        XCTAssertEqual(
            WorkPresentation.guideFetchMoment(section: .working, hasCapability: true, summary: readySummary()),
            .onExpand)
        XCTAssertTrue(transport.recordedGuideOpens.isEmpty)
        XCTAssertNil(loader.guide)

        await loader.load()
        XCTAssertEqual(loader.guide?.versionID, "ver-working")
        XCTAssertEqual(transport.recordedGuideOpens, [true])

        await loader.load()
        XCTAssertEqual(transport.recordedGuideOpens, [true, false])
    }

    func testLoaderResponseWithoutGuideKeepsTheOpenPending() async throws {
        let responses = Mutex<[Boss_Client_V1_GetReviewGuideResponse]>([
            Boss_Client_V1_GetReviewGuideResponse(),
            guideResponse(versionID: "ver-late"),
        ])
        let transport = StubBoardTransport(
            hasCapability: { _ in true },
            getReviewGuide: { _, _ in responses.withLock { $0.removeFirst() } }
        )
        let loader = ReviewGuideLoader(board: WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport), workItemID: "task-1")
        await loader.load()
        XCTAssertNil(loader.guide)
        XCTAssertTrue(loader.loadedWithoutGuide)
        XCTAssertNil(loader.errorMessage)

        await loader.load()
        XCTAssertEqual(loader.guide?.versionID, "ver-late")
        XCTAssertFalse(loader.loadedWithoutGuide)
        XCTAssertEqual(transport.recordedGuideOpens, [true, true])
    }

    func testAskCoordinatorPrefillPreservesExistingDraft() {
        let chat = CoordinatorChatViewModel(deviceID: "device-1", transport: FixtureChatTransport())
        chat.prefillDraft("About #1 \"A\": ")
        XCTAssertEqual(chat.draft, "About #1 \"A\": ")

        chat.draft = "Earlier question"
        chat.prefillDraft("About #2 \"B\": ")
        XCTAssertEqual(chat.draft, "Earlier question\nAbout #2 \"B\": ")
    }

    private func waitUntil(_ condition: () -> Bool) async throws {
        let deadline = ContinuousClock.now + .seconds(2)
        while !condition() {
            guard ContinuousClock.now < deadline else {
                return XCTFail("timed out waiting for condition")
            }
            try await Task.sleep(for: .milliseconds(10))
        }
    }
}

private func makeMerge(
    state: Boss_Client_V1_MergeState = .none,
    canMerge: Bool = true,
    sha: String? = "sha-ready-1",
    waitingOn: Boss_Client_V1_MergeWaitReason = .unspecified,
    dropReason: Boss_Client_V1_MergeDropReason = .unspecified,
    detail: String = "",
    refusalReason: Boss_Client_V1_MergeRefusalReason = .unspecified,
    refusalDetail: String = ""
) -> Boss_Client_V1_WorkItemMerge {
    var merge = Boss_Client_V1_WorkItemMerge()
    merge.state = state
    merge.canMerge = canMerge
    if let sha {
        merge.prHeadSha = sha
    }
    merge.waitingOn = waitingOn
    merge.dropReason = dropReason
    merge.detail = detail
    merge.refusalReason = refusalReason
    merge.refusalDetail = refusalDetail
    return merge
}

private func makeReadyCardWithMerge(
    rootID: String = "task-1",
    shortID: UInt64 = 42,
    title: String = "Ship phone merge",
    prURL: String? = "https://github.com/spinyfin/mono/pull/99",
    merge: Boss_Client_V1_WorkItemMerge? = makeMerge()
) -> Boss_Client_V1_NavigatorCard {
    var card = makeCard(
        rootID,
        section: .ready,
        sortKey: "0-0001",
        shortID: shortID,
        title: title,
        reason: "Ready to merge",
        prURL: prURL,
        ciStatus: "passing",
        mergeReadiness: "Merge: no conflicts"
    )
    if let merge {
        card.merge = merge
    }
    return card
}

private func makeWorkItem(for card: Boss_Client_V1_NavigatorCard, workItemID: String? = nil) -> Boss_Client_V1_WorkItem {
    var item = Boss_Client_V1_WorkItem()
    item.workItemID = workItemID ?? card.rootID
    item.rootID = card.rootID
    item.productID = card.productID
    item.title = card.title
    if card.hasShortID {
        item.shortID = card.shortID
    }
    item.status = "in_review"
    item.card = card
    return item
}

private func makeDesignPlanSignoff(
    proposalID: String,
    state: Boss_Client_V1_DesignPlanMergeSignoffState = .pendingMerge,
    head: String = "sha-ready-1",
    sizeSummary: String = "2 implementation tasks (~4 files, ~80 lines)",
    scopeDecisions: [String] = [
        "Decision S1: Keep the phone flow in the existing work-item sheet.",
        "Decision S2: Reuse the engine's pinned plan approval check.",
    ]
) -> Boss_Client_V1_DesignPlanMergeSignoff {
    var signoff = Boss_Client_V1_DesignPlanMergeSignoff()
    signoff.state = state
    signoff.proposalID = proposalID
    signoff.reviewedPrURL = "https://github.com/spinyfin/mono/pull/99"
    signoff.reviewedPrHeadSha = head
    signoff.currentPrHeadSha = head
    signoff.inScopeEntryCount = 2
    signoff.estimatedChangedFiles = 4
    signoff.estimatedChangedLines = 80
    signoff.sizeSignoffRequired = true
    signoff.sizeSummary = sizeSummary
    signoff.scopeDecisions = scopeDecisions
    signoff.approvalStatement = "Choosing Merge approves this plan."
    return signoff
}

@MainActor
final class MergeWhenReadyControllerTests: XCTestCase {
    func testHiddenAndNoOpWhenServerLacksMergeCapability() async {
        let card = makeReadyCardWithMerge()
        let transport = StubBoardTransport(hasCapability: { _ in false })
        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
        let controller = MergeWhenReadyController(card: card, board: board)

        controller.applyLoaded(workItem: makeWorkItem(for: card), hasCapability: false)
        XCTAssertEqual(controller.presentation, .hidden)

        controller.requestConfirmation()
        XCTAssertFalse(controller.isShowingConfirmation)
        XCTAssertNil(controller.pendingConfirmation)

        await controller.confirmMerge()
        XCTAssertTrue(transport.recordedMergeCalls.isEmpty)
    }

    func testEachMergeStateRendersEngineStateAndRefusalReasons() {
        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: StubBoardTransport(hasCapability: { _ in true }))

        // 1. NONE + eligible: enabled Merge When Ready button, no status banner.
        let readyCard = makeReadyCardWithMerge(merge: makeMerge(state: .none, canMerge: true))
        let readyController = MergeWhenReadyController(card: readyCard, board: board)
        readyController.applyLoaded(workItem: makeWorkItem(for: readyCard), hasCapability: true)
        XCTAssertEqual(
            readyController.presentation,
            .visible(
                .init(
                    statusBanner: nil,
                    button: .init(
                        title: "Merge When Ready",
                        isEnabled: true,
                        isSubmitting: false,
                        disabledReason: nil
                    ),
                    feedbackBanner: nil
                )
            )
        )

        // 2. NONE + blocked with engine refusalDetail: disabled button with engine's plain-words detail.
        let blockedCard = makeReadyCardWithMerge(
            merge: makeMerge(
                state: .none,
                canMerge: false,
                refusalReason: .changesRequested,
                refusalDetail: "Address the requested review changes before merging."
            )
        )
        let blockedController = MergeWhenReadyController(card: blockedCard, board: board)
        blockedController.applyLoaded(workItem: makeWorkItem(for: blockedCard), hasCapability: true)
        if case let .visible(state) = blockedController.presentation {
            XCTAssertNil(state.statusBanner)
            XCTAssertEqual(state.button?.isEnabled, false)
            XCTAssertEqual(
                state.button?.disabledReason,
                "Address the requested review changes before merging."
            )
        } else {
            XCTFail("expected visible blocked merge section")
        }
        blockedController.requestConfirmation()
        XCTAssertFalse(blockedController.isShowingConfirmation)

        // 3. NONE + blocked with empty refusalDetail falls back to typed refusalReason copy.
        let fallbackBlockedCard = makeReadyCardWithMerge(
            merge: makeMerge(state: .none, canMerge: false, refusalReason: .checksFailing, refusalDetail: "")
        )
        let fallbackBlocked = MergeWhenReadyController(card: fallbackBlockedCard, board: board)
        fallbackBlocked.applyLoaded(workItem: makeWorkItem(for: fallbackBlockedCard), hasCapability: true)
        if case let .visible(state) = fallbackBlocked.presentation {
            XCTAssertEqual(state.button?.isEnabled, false)
            XCTAssertEqual(
                state.button?.disabledReason,
                "Required checks are failing; fix them before merging."
            )
        } else {
            XCTFail("expected visible fallback blocked merge section")
        }

        // 4. REQUESTED: in-progress banner, no action button.
        let requestedCard = makeReadyCardWithMerge(
            merge: makeMerge(
                state: .requested,
                canMerge: false,
                detail: "Merge requested; Boss is checking readiness."
            )
        )
        let requestedController = MergeWhenReadyController(card: requestedCard, board: board)
        requestedController.applyLoaded(workItem: makeWorkItem(for: requestedCard), hasCapability: true)
        XCTAssertEqual(
            requestedController.presentation,
            .visible(
                .init(
                    statusBanner: .inProgress(
                        headline: "Merge requested",
                        detail: "Merge requested; Boss is checking readiness."
                    ),
                    button: nil,
                    feedbackBanner: nil
                )
            )
        )

        // 5. WAITING: each MergeWaitReason maps to plain-words headline + detail.
        let waitCases: [(Boss_Client_V1_MergeWaitReason, String)] = [
            (.checks, "Waiting for checks"),
            (.conflictResolution, "Resolving merge conflicts"),
            (.ciRepair, "Repairing failing checks"),
            (.aiReview, "Waiting for AI review"),
            (.revision, "Waiting for revision"),
            (.baseUpdate, "Updating base branch"),
            (.githubRetry, "Retrying GitHub"),
            (.humanReview, "Waiting on review"),
        ]
        for (waitReason, expectedHeadline) in waitCases {
            let waitingCard = makeReadyCardWithMerge(
                merge: makeMerge(
                    state: .waiting,
                    canMerge: false,
                    waitingOn: waitReason,
                    detail: "Detail for \(expectedHeadline)"
                )
            )
            let waitingController = MergeWhenReadyController(card: waitingCard, board: board)
            waitingController.applyLoaded(workItem: makeWorkItem(for: waitingCard), hasCapability: true)
            XCTAssertEqual(
                waitingController.presentation,
                .visible(
                    .init(
                        statusBanner: .inProgress(
                            headline: expectedHeadline,
                            detail: "Detail for \(expectedHeadline)"
                        ),
                        button: nil,
                        feedbackBanner: nil
                    )
                )
            )
        }

        // 6. IN_QUEUE: in-progress queue banner, no button.
        let queuedCard = makeReadyCardWithMerge(
            merge: makeMerge(
                state: .inQueue,
                canMerge: false,
                detail: "Queued at position 1 on main."
            )
        )
        let queuedController = MergeWhenReadyController(card: queuedCard, board: board)
        queuedController.applyLoaded(workItem: makeWorkItem(for: queuedCard), hasCapability: true)
        XCTAssertEqual(
            queuedController.presentation,
            .visible(
                .init(
                    statusBanner: .inProgress(
                        headline: "In merge queue",
                        detail: "Queued at position 1 on main."
                    ),
                    button: nil,
                    feedbackBanner: nil
                )
            )
        )

        // 7. MERGED: merged banner, no button.
        let mergedCard = makeReadyCardWithMerge(
            merge: makeMerge(
                state: .merged,
                canMerge: false,
                detail: "Merged into main."
            )
        )
        let mergedController = MergeWhenReadyController(card: mergedCard, board: board)
        mergedController.applyLoaded(workItem: makeWorkItem(for: mergedCard), hasCapability: true)
        XCTAssertEqual(
            mergedController.presentation,
            .visible(
                .init(
                    statusBanner: .merged(headline: "Merged", detail: "Merged into main."),
                    button: nil,
                    feedbackBanner: nil
                )
            )
        )

        // 8. DROPPED_OUT: each MergeDropReason maps to plain-words headline + retry button.
        let dropCases: [(Boss_Client_V1_MergeDropReason, String)] = [
            (.removedFromQueue, "Removed from merge queue"),
            (.checksFailed, "Left merge queue: checks failed"),
            (.conflict, "Left merge queue: merge conflict"),
            (.prChanged, "Merge paused: pull request changed"),
            (.changesRequested, "Merge stopped: changes requested"),
            (.parked, "Merge stopped: item parked"),
            (.blocked, "Merge paused"),
            (.githubRefused, "GitHub refused the merge"),
        ]
        for (dropReason, expectedHeadline) in dropCases {
            let droppedCard = makeReadyCardWithMerge(
                merge: makeMerge(
                    state: .droppedOut,
                    canMerge: true,
                    dropReason: dropReason,
                    detail: "Dropped detail"
                )
            )
            let droppedController = MergeWhenReadyController(card: droppedCard, board: board)
            droppedController.applyLoaded(workItem: makeWorkItem(for: droppedCard), hasCapability: true)
            if case let .visible(state) = droppedController.presentation {
                XCTAssertEqual(
                    state.statusBanner,
                    .droppedOut(headline: expectedHeadline, detail: "Dropped detail")
                )
                XCTAssertEqual(state.button?.isEnabled, true)
            } else {
                XCTFail("expected visible dropped-out merge section")
            }
        }
    }

    func testLostReplyObservedRequestedThenDroppedOutUsesNewRequestID() async throws {
        let initial = makeReadyCardWithMerge(merge: makeMerge(sha: "same-head"))
        var active = initial
        active.merge.state = .requested
        active.merge.attemptID = "received-request"
        let activeSnapshot = active
        let transport = StubBoardTransport(
            getWorkItem: { _ in makeWorkItem(for: activeSnapshot) },
            hasCapability: { _ in true },
            mergeWhenReady: { _ in throw RPCError(code: .unavailable, message: "lost reply") }
        )
        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
        let controller = MergeWhenReadyController(card: initial, board: board)
        controller.applyLoaded(workItem: makeWorkItem(for: initial), hasCapability: true)
        controller.requestConfirmation()
        await controller.confirmMerge()
        var dropped = active
        dropped.merge.state = .droppedOut
        dropped.merge.canMerge = true
        dropped.merge.detail = "Queue removed the request."
        controller.applyLoaded(workItem: makeWorkItem(for: dropped), hasCapability: true)
        controller.requestConfirmation()
        XCTAssertNotNil(controller.pendingConfirmation)
        await controller.confirmMerge()
        XCTAssertEqual(transport.recordedMergeCalls.count, 2)
        XCTAssertNotEqual(transport.recordedMergeCalls[0].clientRequestID, transport.recordedMergeCalls[1].clientRequestID)
    }

    func testAcceptedThenDirectDropoutFromRefreshShowsReasonAndRetry() async {
        var previous = makeReadyCardWithMerge(merge: makeMerge(state: .droppedOut, sha: "head", dropReason: .removedFromQueue))
        previous.merge.attemptID = "previous"
        var dropped = previous
        dropped.merge.attemptID = "submitted"
        dropped.merge.detail = "Removed after checks failed."
        let droppedSnapshot = dropped
        let transport = StubBoardTransport(
            getWorkItem: { _ in makeWorkItem(for: droppedSnapshot) },
            hasCapability: { _ in true },
            mergeWhenReady: { _ in
                var response = Boss_Client_V1_MergeWhenReadyResponse()
                response.outcome = .accepted
                return response
            }
        )
        let controller = MergeWhenReadyController(card: previous, board: WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport))
        controller.applyLoaded(workItem: makeWorkItem(for: previous), hasCapability: true)
        controller.requestConfirmation()
        await controller.confirmMerge()
        guard case let .visible(view) = controller.presentation else { return XCTFail("missing view") }
        XCTAssertEqual(view.statusBanner, .droppedOut(headline: "Removed from merge queue", detail: dropped.merge.detail))
        XCTAssertEqual(view.button?.isEnabled, true)
    }

    func testAcceptedIgnoresStaleDropoutThenNewStreamAttemptShowsRetry() async throws {
        var previous = makeReadyCardWithMerge(merge: makeMerge(state: .droppedOut, sha: "head", dropReason: .removedFromQueue))
        previous.merge.attemptID = "previous"
        let previousSnapshot = previous
        var dropped = previous
        dropped.merge.attemptID = "submitted"
        dropped.merge.detail = "Queue removed the new request."
        let droppedSnapshot = dropped
        let advance = Mutex<CheckedContinuation<Void, Never>?>(nil)
        let transport = StubBoardTransport(
            subscribe: { _, deliver in
                for frame in snapshotFrames(cards: [previousSnapshot]) {
                    guard await deliver(frame) else { return }
                }
                await withCheckedContinuation { c in advance.withLock { $0 = c } }
                guard await deliver(deltaFrame(baseSeq: 1, seq: 2, upserted: [droppedSnapshot])) else { return }
                try await Task.sleep(for: .seconds(60))
            },
            getWorkItem: { _ in makeWorkItem(for: previousSnapshot) },
            hasCapability: { _ in true },
            mergeWhenReady: { _ in
                var response = Boss_Client_V1_MergeWhenReadyResponse()
                response.outcome = .accepted
                return response
            }
        )
        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
        board.syncProducts([makeProduct("prod-a", "Alpha")])
        board.activate()
        defer { board.stop() }
        let deadline = ContinuousClock.now + .seconds(2)
        while advance.withLock({ $0 == nil }), ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(5))
        }
        let controller = MergeWhenReadyController(card: previous, board: board)
        controller.applyLoaded(workItem: makeWorkItem(for: previous), hasCapability: true)
        controller.requestConfirmation()
        await controller.confirmMerge()
        controller.observeStreamState()
        guard case let .visible(stale) = controller.presentation else { return XCTFail("missing view") }
        XCTAssertNil(stale.button)
        advance.withLock { $0?.resume(); $0 = nil }
        let updateDeadline = ContinuousClock.now + .seconds(2)
        while board.liveCard(rootID: previous.rootID)?.merge.attemptID != "submitted", ContinuousClock.now < updateDeadline {
            try await Task.sleep(for: .milliseconds(5))
        }
        controller.observeStreamState()
        guard case let .visible(view) = controller.presentation else { return XCTFail("missing view") }
        XCTAssertEqual(view.button?.isEnabled, true)
        XCTAssertEqual(view.statusBanner, .droppedOut(headline: "Removed from merge queue", detail: dropped.merge.detail))
    }

    func testConfirmationNamesItemAndPRAndCancellingSendsNothing() async {
        let card = makeReadyCardWithMerge(
            shortID: 42,
            title: "Ship phone merge",
            prURL: "https://github.com/spinyfin/mono/pull/99",
            merge: makeMerge(sha: "head-abc")
        )
        let transport = StubBoardTransport(hasCapability: { _ in true })
        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
        let controller = MergeWhenReadyController(card: card, board: board)
        controller.applyLoaded(workItem: makeWorkItem(for: card), hasCapability: true)

        controller.requestConfirmation()
        XCTAssertTrue(controller.isShowingConfirmation)
        XCTAssertEqual(controller.confirmationTitle, "Merge PR #99 when ready?")
        XCTAssertEqual(
            controller.confirmationMessage,
            "Queue T42 \"Ship phone merge\" (PR #99) to merge once required checks pass."
        )

        controller.cancelConfirmation()
        XCTAssertFalse(controller.isShowingConfirmation)
        XCTAssertNil(controller.pendingConfirmation)

        await controller.confirmMerge()
        XCTAssertTrue(transport.recordedMergeCalls.isEmpty)
    }

    func testDoubleTapSendsOneRequestShowsProgressImmediatelyAndNeverShowsMergedPrematurely() async throws {
        let card = makeReadyCardWithMerge(merge: makeMerge(sha: "head-123"))
        let releaseRPC = Mutex<CheckedContinuation<Void, Never>?>(nil)
        let rpcEntered = Mutex(false)
        let itemSnapshot = Mutex(makeWorkItem(for: card))

        let transport = StubBoardTransport(
            getWorkItem: { _ in itemSnapshot.withLock { $0 } },
            hasCapability: { _ in true },
            mergeWhenReady: { _ in
                rpcEntered.withLock { $0 = true }
                await withCheckedContinuation { continuation in
                    releaseRPC.withLock { $0 = continuation }
                }
                var response = Boss_Client_V1_MergeWhenReadyResponse()
                response.outcome = .accepted
                response.detail = "Queued behind passing checks."
                return response
            }
        )
        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
        let controller = MergeWhenReadyController(card: card, board: board)
        controller.applyLoaded(workItem: makeWorkItem(for: card), hasCapability: true)

        controller.requestConfirmation()
        let capturedConfirmation = try XCTUnwrap(controller.pendingConfirmation)
        // Simulate SwiftUI confirmationDialog dismissing `isPresented` when the action button is tapped.
        controller.isShowingConfirmation = false

        let firstTap = Task { await controller.confirmMerge(capturedConfirmation) }
        let deadline = ContinuousClock.now + .seconds(2)
        while !rpcEntered.withLock({ $0 }), ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(5))
        }
        XCTAssertTrue(controller.isSubmitting)

        // Immediately shows in-progress state while the RPC is in flight — never merged.
        if case let .visible(inFlightView) = controller.presentation {
            XCTAssertEqual(
                inFlightView.statusBanner,
                .inProgress(headline: "Requesting merge…", detail: "Sending merge request to Boss.")
            )
            XCTAssertEqual(inFlightView.button?.isEnabled, false)
            XCTAssertEqual(inFlightView.button?.isSubmitting, true)
        } else {
            XCTFail("expected visible in-flight merge state")
        }

        // Stray double-tap while in flight: neither opens a new dialog nor sends a second RPC.
        controller.requestConfirmation()
        XCTAssertNil(controller.pendingConfirmation)
        await controller.confirmMerge(capturedConfirmation)
        XCTAssertEqual(transport.recordedMergeCalls.count, 1)

        releaseRPC.withLock { $0?.resume(); $0 = nil }
        await firstTap.value

        // Even after ACCEPTED returns and before the engine projects MERGED, the UI stays in-progress (never Merged).
        if case let .visible(acceptedView) = controller.presentation {
            XCTAssertEqual(
                acceptedView.statusBanner,
                .inProgress(headline: "Merge requested", detail: "Queued behind passing checks.")
            )
            XCTAssertNil(acceptedView.button)
        } else {
            XCTFail("expected visible pending merge state")
        }

        // Tapping again after ACCEPTED is also ignored.
        controller.requestConfirmation()
        XCTAssertNil(controller.pendingConfirmation)
        await controller.confirmMerge(capturedConfirmation)
        XCTAssertEqual(transport.recordedMergeCalls.count, 1)
        XCTAssertEqual(transport.recordedMergeCalls.first?.expectedHeadSHA, "head-123")
    }

    func testLostReplyReportsUnknownOutcomeRefreshesAndReusesClientRequestIDOnRetry() async throws {
        let card = makeReadyCardWithMerge(merge: makeMerge(sha: "head-lost-1"))
        let currentItem = Mutex(makeWorkItem(for: card))
        let subscribeAttempts = Mutex(0)
        let mergeAttempts = Mutex(0)

        let transport = StubBoardTransport(
            subscribe: { _, deliver in
                let attempt = subscribeAttempts.withLock { count in count += 1; return count }
                if attempt == 1 {
                    throw RPCError(code: .unavailable, message: "stream dropped")
                }
                for frame in snapshotFrames(cards: [currentItem.withLock { $0.card }]) {
                    guard await deliver(frame) else { return }
                }
                try await Task.sleep(for: .seconds(60))
            },
            getWorkItem: { _ in currentItem.withLock { $0 } },
            hasCapability: { _ in true },
            mergeWhenReady: { _ in
                let attempt = mergeAttempts.withLock { count in count += 1; return count }
                if attempt == 1 {
                    throw RPCError(code: .unavailable, message: "connection reset before reply")
                }
                var response = Boss_Client_V1_MergeWhenReadyResponse()
                response.outcome = .alreadyRequested
                response.detail = "Merge already requested."
                return response
            }
        )
        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
        board.syncProducts([makeProduct("prod-a", "Alpha")])
        board.activate()
        let failDeadline = ContinuousClock.now + .seconds(2)
        while board.status != .failed("stream dropped"), ContinuousClock.now < failDeadline {
            try await Task.sleep(for: .milliseconds(10))
        }

        let controller = MergeWhenReadyController(card: card, board: board)
        controller.applyLoaded(workItem: currentItem.withLock { $0 }, hasCapability: true)

        controller.requestConfirmation()
        let firstConfirmation = try XCTUnwrap(controller.pendingConfirmation)
        await controller.confirmMerge(firstConfirmation)

        // Unknown outcome banner explicitly states the outcome could not be confirmed (never "failed")
        // and triggers a board stream refresh.
        if case let .visible(afterDrop) = controller.presentation,
            case let .unknownOutcome(message)? = afterDrop.feedbackBanner
        {
            XCTAssertTrue(message.contains("outcome could not be confirmed"), "unexpected banner: \(message)")
            XCTAssertFalse(message.localizedCaseInsensitiveContains("merge failed"))
        } else {
            XCTFail("expected unknownOutcome feedback banner, got \(controller.presentation)")
        }

        let reconnectDeadline = ContinuousClock.now + .seconds(2)
        while board.status != .live, ContinuousClock.now < reconnectDeadline {
            try await Task.sleep(for: .milliseconds(10))
        }
        XCTAssertEqual(subscribeAttempts.withLock { $0 }, 2)

        // Retrying for the same PR head reuses the exact same client_request_id so the engine can coalesce/replay.
        controller.requestConfirmation()
        let secondConfirmation = try XCTUnwrap(controller.pendingConfirmation)
        await controller.confirmMerge(secondConfirmation)

        XCTAssertEqual(transport.recordedMergeCalls.count, 2)
        XCTAssertEqual(
            transport.recordedMergeCalls[0].clientRequestID,
            transport.recordedMergeCalls[1].clientRequestID
        )
        board.stop()
    }

    func testLostReplyClearsUnknownBannerWhenRefreshFindsActiveEngineMerge() async throws {
        let initialCard = makeReadyCardWithMerge(merge: makeMerge(state: .none, sha: "head-lost-2"))
        let activeCard = makeReadyCardWithMerge(
            merge: makeMerge(
                state: .inQueue,
                canMerge: false,
                sha: "head-lost-2",
                detail: "Queued at position 1 on main."
            )
        )
        let transport = StubBoardTransport(
            getWorkItem: { _ in makeWorkItem(for: activeCard) },
            hasCapability: { _ in true },
            mergeWhenReady: { _ in
                throw RPCError(code: .deadlineExceeded, message: "deadline exceeded after server commit")
            }
        )
        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
        let controller = MergeWhenReadyController(card: initialCard, board: board)
        controller.applyLoaded(workItem: makeWorkItem(for: initialCard), hasCapability: true)

        controller.requestConfirmation()
        await controller.confirmMerge()

        // Refresh discovered the engine accepted the request into the merge queue, so the unknown banner clears.
        XCTAssertEqual(
            controller.presentation,
            .visible(
                .init(
                    statusBanner: .inProgress(
                        headline: "In merge queue",
                        detail: "Queued at position 1 on main."
                    ),
                    button: nil,
                    feedbackBanner: nil
                )
            )
        )
    }

    func testStreamHeadChangeRequiresReloadBeforeConfirmingMerge() async throws {
        let initial = makeReadyCardWithMerge(
            rootID: "task-head-change",
            merge: makeMerge(state: .none, canMerge: true, sha: "reviewed-head")
        )
        var changed = initial
        changed.merge.prHeadSha = "unseen-head"
        let changedCard = changed
        let transport = StubBoardTransport(
            subscribe: { _, deliver in
                for frame in snapshotFrames(cards: [changedCard]) {
                    guard await deliver(frame) else { return }
                }
                try await Task.sleep(for: .seconds(60))
            },
            getWorkItem: { _ in makeWorkItem(for: changedCard) },
            hasCapability: { _ in true },
            mergeWhenReady: { _ in
                return Boss_Client_V1_MergeWhenReadyResponse.with { $0.outcome = .accepted }
            }
        )
        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
        let controller = MergeWhenReadyController(card: initial, board: board)
        controller.applyLoaded(workItem: makeWorkItem(for: initial), hasCapability: true)
        controller.requestConfirmation()
        let oldConfirmation = try XCTUnwrap(controller.pendingConfirmation)
        XCTAssertEqual(oldConfirmation.expectedHeadSHA, "reviewed-head")

        board.syncProducts([makeProduct("prod-a", "Alpha")])
        board.activate()
        let deadline = ContinuousClock.now + .seconds(2)
        while board.status != .live, ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(10))
        }
        controller.observeStreamState()
        controller.requestConfirmation()
        XCTAssertNil(controller.pendingConfirmation)
        XCTAssertTrue(controller.requiresDetailReload)
        guard case let .visible(presentation) = controller.presentation else {
            return XCTFail("Expected disabled merge button")
        }
        XCTAssertEqual(presentation.button?.isEnabled, false)
        XCTAssertTrue(presentation.button?.disabledReason?.contains("Reload") == true)
        await controller.confirmMerge(oldConfirmation)
        XCTAssertTrue(transport.recordedMergeCalls.isEmpty)

        controller.applyLoaded(workItem: makeWorkItem(for: changedCard), hasCapability: true)
        XCTAssertFalse(controller.requiresDetailReload)
        controller.requestConfirmation()
        XCTAssertEqual(controller.pendingConfirmation?.expectedHeadSHA, "unseen-head")
        board.stop()
    }

    func testMissingReviewedHeadOffersReloadWhenStreamDeliversHead() async throws {
        let missingHeadCard = makeReadyCardWithMerge(
            rootID: "task-missing-head",
            merge: Boss_Client_V1_WorkItemMerge.with {
                $0.state = .none
                $0.canMerge = false
            }
        )
        let eligibleCard = makeReadyCardWithMerge(
            rootID: "task-missing-head",
            merge: makeMerge(state: .none, canMerge: true, sha: "new-head")
        )
        let transport = StubBoardTransport(
            subscribe: { _, deliver in
                for frame in snapshotFrames(cards: [eligibleCard]) {
                    guard await deliver(frame) else { return }
                }
                try await Task.sleep(for: .seconds(60))
            },
            getWorkItem: { _ in makeWorkItem(for: eligibleCard) },
            hasCapability: { _ in true },
            mergeWhenReady: { _ in
                Boss_Client_V1_MergeWhenReadyResponse.with { $0.outcome = .accepted }
            }
        )
        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
        let controller = MergeWhenReadyController(card: missingHeadCard, board: board)
        controller.applyLoaded(workItem: makeWorkItem(for: missingHeadCard), hasCapability: true)
        XCTAssertFalse(controller.requiresDetailReload)

        board.syncProducts([makeProduct("prod-a", "Alpha")])
        board.activate()
        let deadline = ContinuousClock.now + .seconds(2)
        while board.status != .live, ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(10))
        }
        controller.observeStreamState()
        XCTAssertTrue(controller.requiresDetailReload)
        controller.requestConfirmation()
        XCTAssertNil(controller.pendingConfirmation)
        guard case let .visible(beforeReload) = controller.presentation else {
            return XCTFail("Expected disabled merge button")
        }
        XCTAssertEqual(beforeReload.button?.isEnabled, false)
        XCTAssertTrue(beforeReload.button?.disabledReason?.contains("Reload") == true)

        controller.applyLoaded(workItem: makeWorkItem(for: eligibleCard), hasCapability: true)
        XCTAssertFalse(controller.requiresDetailReload)
        guard case let .visible(afterReload) = controller.presentation else {
            return XCTFail("Expected enabled merge button")
        }
        XCTAssertEqual(afterReload.button?.isEnabled, true)
        controller.requestConfirmation()
        let confirmation = try XCTUnwrap(controller.pendingConfirmation)
        XCTAssertEqual(confirmation.expectedHeadSHA, "new-head")
        await controller.confirmMerge(confirmation)
        XCTAssertEqual(transport.recordedMergeCalls.count, 1)
        XCTAssertEqual(transport.recordedMergeCalls.first?.expectedHeadSHA, "new-head")
        board.stop()
    }

    func testMergeStartedElsewhereUpdatesFromLiveNavigatorStreamThroughCompletion() async throws {
        let initialCard = makeReadyCardWithMerge(
            rootID: "task-mac-merge",
            merge: makeMerge(state: .none, canMerge: true, sha: "head-mac-1")
        )
        let nextStep = Mutex<CheckedContinuation<Void, Never>?>(nil)
        let finalWorkItem = Mutex(makeWorkItem(for: initialCard))

        let waitingCard = makeReadyCardWithMerge(
            rootID: "task-mac-merge",
            merge: makeMerge(
                state: .waiting,
                canMerge: false,
                sha: "head-mac-1",
                waitingOn: .checks,
                detail: "Waiting for Buildkite checks to finish."
            )
        )
        let queuedCard = makeReadyCardWithMerge(
            rootID: "task-mac-merge",
            merge: makeMerge(
                state: .inQueue,
                canMerge: false,
                sha: "head-mac-1",
                detail: "Queued at position 1 on main."
            )
        )
        let mergedCard = makeReadyCardWithMerge(
            rootID: "task-mac-merge",
            merge: makeMerge(
                state: .merged,
                canMerge: false,
                sha: "head-mac-1",
                detail: "Pull request merged."
            )
        )

        let transport = StubBoardTransport(
            subscribe: { _, deliver in
                for frame in snapshotFrames(cards: [initialCard]) {
                    guard await deliver(frame) else { return }
                }
                await withCheckedContinuation { cont in nextStep.withLock { $0 = cont } }
                guard await deliver(deltaFrame(baseSeq: 1, seq: 2, upserted: [waitingCard])) else { return }
                await withCheckedContinuation { cont in nextStep.withLock { $0 = cont } }
                guard await deliver(deltaFrame(baseSeq: 2, seq: 3, upserted: [queuedCard])) else { return }
                await withCheckedContinuation { cont in nextStep.withLock { $0 = cont } }
                // Merged items leave the active Ready stream; GetWorkItem reports MERGED.
                guard await deliver(deltaFrame(baseSeq: 3, seq: 4, removed: ["task-mac-merge"])) else { return }
                try await Task.sleep(for: .seconds(60))
            },
            getWorkItem: { _ in finalWorkItem.withLock { $0 } },
            hasCapability: { _ in true }
        )

        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
        board.syncProducts([makeProduct("prod-a", "Alpha")])
        board.activate()
        let liveDeadline = ContinuousClock.now + .seconds(2)
        while board.status != .live, ContinuousClock.now < liveDeadline {
            try await Task.sleep(for: .milliseconds(10))
        }

        let controller = MergeWhenReadyController(card: initialCard, board: board)
        controller.applyLoaded(workItem: makeWorkItem(for: initialCard), hasCapability: true)
        controller.observeStreamState()

        // Mac starts merge -> stream delta moves state to WAITING (CHECKS).
        nextStep.withLock { $0?.resume(); $0 = nil }
        let waitDeadline = ContinuousClock.now + .seconds(2)
        while board.liveCard(rootID: "task-mac-merge")?.merge.state != .waiting,
            ContinuousClock.now < waitDeadline
        {
            try await Task.sleep(for: .milliseconds(10))
        }
        controller.observeStreamState()
        XCTAssertEqual(
            controller.presentation,
            .visible(
                .init(
                    statusBanner: .inProgress(
                        headline: "Waiting for checks",
                        detail: "Waiting for Buildkite checks to finish."
                    ),
                    button: nil,
                    feedbackBanner: nil
                )
            )
        )

        // Enters GitHub merge queue -> IN_QUEUE.
        nextStep.withLock { $0?.resume(); $0 = nil }
        let queueDeadline = ContinuousClock.now + .seconds(2)
        while board.liveCard(rootID: "task-mac-merge")?.merge.state != .inQueue,
            ContinuousClock.now < queueDeadline
        {
            try await Task.sleep(for: .milliseconds(10))
        }
        controller.observeStreamState()
        XCTAssertEqual(
            controller.presentation,
            .visible(
                .init(
                    statusBanner: .inProgress(
                        headline: "In merge queue",
                        detail: "Queued at position 1 on main."
                    ),
                    button: nil,
                    feedbackBanner: nil
                )
            )
        )

        // Finishes merging -> leaves Ready stream and refreshes GetWorkItem to MERGED.
        finalWorkItem.withLock { $0 = makeWorkItem(for: mergedCard) }
        nextStep.withLock { $0?.resume(); $0 = nil }
        let removeDeadline = ContinuousClock.now + .seconds(2)
        while board.liveCard(rootID: "task-mac-merge") != nil, ContinuousClock.now < removeDeadline {
            try await Task.sleep(for: .milliseconds(10))
        }
        controller.observeStreamState()

        let mergedDeadline = ContinuousClock.now + .seconds(2)
        while controller.loadedWorkItem?.card.merge.state != .merged, ContinuousClock.now < mergedDeadline {
            try await Task.sleep(for: .milliseconds(10))
        }
        XCTAssertEqual(
            controller.presentation,
            .visible(
                .init(
                    statusBanner: .merged(headline: "Merged", detail: "Pull request merged."),
                    button: nil,
                    feedbackBanner: nil
                )
            )
        )
        XCTAssertTrue(transport.recordedMergeCalls.isEmpty)
        board.stop()
    }

    func testCloseRequestForEachOutcomeOfUsersOwnTap() async throws {
        // Accepted -> closes.
        do {
            let card = makeReadyCardWithMerge(merge: makeMerge(sha: "sha-acc"))
            let transport = StubBoardTransport(
                getWorkItem: { _ in makeWorkItem(for: card) },
                hasCapability: { _ in true },
                mergeWhenReady: { _ in
                    var r = Boss_Client_V1_MergeWhenReadyResponse()
                    r.outcome = .accepted
                    return r
                }
            )
            let controller = MergeWhenReadyController(
                card: card,
                board: WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
            )
            controller.applyLoaded(workItem: makeWorkItem(for: card), hasCapability: true)
            controller.requestConfirmation()
            await controller.confirmMerge()
            XCTAssertEqual(controller.closeRequest?.presentationID, controller.presentationID)
            XCTAssertEqual(controller.closeRequest?.rootID, card.rootID)
            XCTAssertEqual(controller.closeRequest?.announcement, "Merge requested")
        }

        // Already requested -> closes.
        do {
            let card = makeReadyCardWithMerge(merge: makeMerge(sha: "sha-dup"))
            let transport = StubBoardTransport(
                getWorkItem: { _ in makeWorkItem(for: card) },
                hasCapability: { _ in true },
                mergeWhenReady: { _ in
                    var r = Boss_Client_V1_MergeWhenReadyResponse()
                    r.outcome = .alreadyRequested
                    return r
                }
            )
            let controller = MergeWhenReadyController(
                card: card,
                board: WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
            )
            controller.applyLoaded(workItem: makeWorkItem(for: card), hasCapability: true)
            controller.requestConfirmation()
            await controller.confirmMerge()
            XCTAssertEqual(controller.closeRequest?.announcement, "Merge already requested")
        }

        // Already merged -> closes.
        do {
            let card = makeReadyCardWithMerge(merge: makeMerge(sha: "sha-merged"))
            let transport = StubBoardTransport(
                getWorkItem: { _ in makeWorkItem(for: card) },
                hasCapability: { _ in true },
                mergeWhenReady: { _ in
                    var r = Boss_Client_V1_MergeWhenReadyResponse()
                    r.outcome = .alreadyMerged
                    return r
                }
            )
            let controller = MergeWhenReadyController(
                card: card,
                board: WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
            )
            controller.applyLoaded(workItem: makeWorkItem(for: card), hasCapability: true)
            controller.requestConfirmation()
            await controller.confirmMerge()
            XCTAssertEqual(controller.closeRequest?.announcement, "Already merged")
        }

        // Refused -> stays open with message.
        do {
            let card = makeReadyCardWithMerge(merge: makeMerge(sha: "sha-ref"))
            let transport = StubBoardTransport(
                getWorkItem: { _ in makeWorkItem(for: card) },
                hasCapability: { _ in true },
                mergeWhenReady: { _ in
                    var r = Boss_Client_V1_MergeWhenReadyResponse()
                    r.outcome = .refused
                    r.refusalReason = .checksFailing
                    r.detail = "Required checks are failing."
                    return r
                }
            )
            let controller = MergeWhenReadyController(
                card: card,
                board: WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
            )
            controller.applyLoaded(workItem: makeWorkItem(for: card), hasCapability: true)
            controller.requestConfirmation()
            await controller.confirmMerge()
            XCTAssertNil(controller.closeRequest)
            if case let .visible(state) = controller.presentation {
                XCTAssertEqual(state.feedbackBanner, .refused("Required checks are failing."))
            } else {
                XCTFail("expected visible refused state")
            }
        }

        // Definite RPC error -> stays open with message.
        do {
            let card = makeReadyCardWithMerge(merge: makeMerge(sha: "sha-err"))
            let transport = StubBoardTransport(
                getWorkItem: { _ in makeWorkItem(for: card) },
                hasCapability: { _ in true },
                mergeWhenReady: { _ in
                    throw RPCError(code: .permissionDenied, message: "forbidden")
                }
            )
            let controller = MergeWhenReadyController(
                card: card,
                board: WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
            )
            controller.applyLoaded(workItem: makeWorkItem(for: card), hasCapability: true)
            controller.requestConfirmation()
            await controller.confirmMerge()
            XCTAssertNil(controller.closeRequest)
            if case let .visible(state) = controller.presentation {
                XCTAssertEqual(state.feedbackBanner, .error("This iPhone is no longer authorized to request merges."))
            } else {
                XCTFail("expected visible error state")
            }
        }
    }

    func testUnknownOutcomeStaysOpenThenClosesWhenLaterConfirmedAccepted() async throws {
        let initial = makeReadyCardWithMerge(merge: makeMerge(state: .none, sha: "sha-unk"))
        var active = initial
        active.merge.state = .requested
        active.merge.attemptID = "newly-accepted"
        active.merge.canMerge = false
        let currentItem = Mutex(makeWorkItem(for: initial))
        let transport = StubBoardTransport(
            getWorkItem: { _ in currentItem.withLock { $0 } },
            hasCapability: { _ in true },
            mergeWhenReady: { _ in
                throw RPCError(code: .unavailable, message: "connection lost")
            }
        )
        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
        let controller = MergeWhenReadyController(card: initial, board: board)
        controller.applyLoaded(workItem: makeWorkItem(for: initial), hasCapability: true)

        controller.requestConfirmation()
        await controller.confirmMerge()
        XCTAssertNil(controller.closeRequest)
        if case let .visible(state) = controller.presentation, case .unknownOutcome? = state.feedbackBanner {
            // Expected: sheet stays open with unknown outcome banner.
        } else {
            XCTFail("expected unknownOutcome banner, got \(controller.presentation)")
        }

        // Later update confirms the engine accepted the request -> now close.
        controller.applyLoaded(workItem: makeWorkItem(for: active), hasCapability: true)
        XCTAssertEqual(controller.closeRequest?.announcement, "Merge requested")
        XCTAssertEqual(controller.closeRequest?.presentationID, controller.presentationID)
    }

    func testUnknownRecoveryRequiresFreshAttemptOnSubmittedPRAndHead() async {
        for terminalState in [Boss_Client_V1_MergeState.requested, .waiting, .inQueue, .merged] {
            var initial = makeReadyCardWithMerge(merge: makeMerge(state: .waiting, canMerge: true, sha: "submitted-head"))
            initial.merge.attemptID = "old-attempt"
            let controller = unknownOutcomeController(initial)
            controller.requestConfirmation()
            await controller.confirmMerge()
            XCTAssertNil(controller.closeRequest, "Unchanged waiting attempt must not close")
            var update = initial
            update.merge.state = terminalState
            controller.applyLoaded(workItem: makeWorkItem(for: update), hasCapability: true)
            XCTAssertNil(controller.closeRequest, "Old attempt must not confirm even merged")
            update.merge.attemptID = "fresh-attempt"
            controller.applyLoaded(workItem: makeWorkItem(for: update), hasCapability: true)
            XCTAssertNotNil(controller.closeRequest, "A fresh matching delayed acceptance should close")
        }
    }

    func testUnknownRecoveryRetiresOwnershipAfterDropoutHeadOrPRChange() async {
        for invalidation in ["dropout", "head", "pr"] {
            let initial = makeReadyCardWithMerge(merge: makeMerge(sha: "submitted-head"))
            let controller = unknownOutcomeController(initial)
            controller.requestConfirmation()
            await controller.confirmMerge()
            var update = initial
            switch invalidation {
            case "dropout":
                update.merge.state = .droppedOut
                update.merge.attemptID = "ended-attempt"
            case "head": update.merge.prHeadSha = "another-head"
            default: update.prURL = "https://github.com/spinyfin/mono/pull/9999"
            }
            controller.applyLoaded(workItem: makeWorkItem(for: update), hasCapability: true)
            // Even a later matching-looking state cannot re-arm retired ownership.
            for state in [Boss_Client_V1_MergeState.requested, .inQueue, .merged] {
                var external = initial
                external.merge.state = state
                external.merge.attemptID = "external-attempt"
                controller.applyLoaded(workItem: makeWorkItem(for: external), hasCapability: true)
                XCTAssertNil(controller.closeRequest, invalidation)
            }
        }
    }

    func testUnknownRecoveryExpiresBeforeLaterMergeState() async {
        let initial = makeReadyCardWithMerge(merge: makeMerge(sha: "submitted-head"))
        let clock = Mutex(Date(timeIntervalSince1970: 1000))
        let controller = unknownOutcomeController(initial, now: { clock.withLock { $0 } })
        controller.requestConfirmation()
        await controller.confirmMerge()
        clock.withLock { $0 = $0.addingTimeInterval(121) }
        var external = initial
        external.merge.state = .requested
        external.merge.attemptID = "late-attempt"
        controller.applyLoaded(workItem: makeWorkItem(for: external), hasCapability: true)
        XCTAssertNil(controller.closeRequest)
        external.merge.state = .merged
        controller.applyLoaded(workItem: makeWorkItem(for: external), hasCapability: true)
        XCTAssertNil(controller.closeRequest)
    }

    func testExternalMergeNeverClosesWithoutTapOrAfterCancel() {
        for cancel in [false, true] {
            let initial = makeReadyCardWithMerge()
            let controller = unknownOutcomeController(initial)
            if cancel {
                controller.requestConfirmation()
                controller.cancelConfirmation()
            }
            for state in [Boss_Client_V1_MergeState.requested, .inQueue, .merged] {
                var external = initial
                external.merge.state = state
                external.merge.attemptID = "another-device"
                controller.applyLoaded(workItem: makeWorkItem(for: external), hasCapability: true)
                XCTAssertNil(controller.closeRequest)
            }
        }
    }

    private func unknownOutcomeController(
        _ initial: Boss_Client_V1_NavigatorCard,
        now: @escaping () -> Date = Date.init
    ) -> MergeWhenReadyController {
        let transport = StubBoardTransport(
            getWorkItem: { _ in makeWorkItem(for: initial) },
            hasCapability: { _ in true },
            mergeWhenReady: { _ in throw RPCError(code: .unavailable, message: "lost reply") }
        )
        let controller = MergeWhenReadyController(
            card: initial,
            board: WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport),
            now: now
        )
        controller.applyLoaded(workItem: makeWorkItem(for: initial), hasCapability: true)
        return controller
    }

    func testLongRefusalAndDisabledReasonRemainInScrollingDetails() async {
        let longReason = String(repeating: "The required checks failed; inspect the build output and retry after correcting the failure. ", count: 20).trimmingCharacters(in: .whitespacesAndNewlines)
        let initial = makeReadyCardWithMerge()
        let transport = StubBoardTransport(
            getWorkItem: { _ in makeWorkItem(for: initial) },
            hasCapability: { _ in true },
            mergeWhenReady: { _ in
                var response = Boss_Client_V1_MergeWhenReadyResponse()
                response.outcome = .refused
                response.detail = longReason
                return response
            }
        )
        let controller = MergeWhenReadyController(
            card: initial, board: WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
        )
        controller.applyLoaded(workItem: makeWorkItem(for: initial), hasCapability: true)
        controller.requestConfirmation()
        await controller.confirmMerge()
        guard case let .visible(state) = controller.presentation, let feedback = state.feedbackBanner else {
            return XCTFail("Expected refusal")
        }
        XCTAssertTrue(MergeWhenReadyDetailSectionView.explanations(for: state).contains(longReason))
        // The full reason appears only in the scrolling section.
        XCTAssertEqual(MergeWhenReadyFeedbackRow.summary(for: feedback), "See details above.")

        var blocked = initial
        blocked.merge.canMerge = false
        blocked.merge.refusalDetail = longReason
        controller.applyLoaded(workItem: makeWorkItem(for: blocked), hasCapability: true)
        guard case let .visible(blockedState) = controller.presentation else { return XCTFail("Expected disabled button") }
        XCTAssertEqual(blockedState.button?.disabledReason, longReason)
        XCTAssertTrue(MergeWhenReadyDetailSectionView.explanations(for: blockedState).contains(longReason))
        XCTAssertEqual(blockedState.button?.disabledSummary, longReason)
        XCTAssertNil(MergeWhenReadyBottomBarView.disabledSummary(for: blockedState))

        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
        let plainController = MergeWhenReadyController(card: initial, board: board)
        for (state, drop, refusal, reason) in [
            (Boss_Client_V1_MergeState.none, Boss_Client_V1_MergeDropReason.unspecified, Boss_Client_V1_MergeRefusalReason.parked, "Unpark this item before merging."),
            (.droppedOut, .checksFailed, .notInReview, "This item’s question was dismissed; start it again or move it back to Review before merging."),
            (.droppedOut, .blocked, .openQuestion, "Answer the open question on this item before merging."),
        ] {
            var card = initial
            (card.merge.state, card.merge.dropReason, card.merge.detail, card.merge.canMerge) = (state, drop, "", false)
            (card.merge.refusalReason, card.merge.refusalDetail) = (refusal, reason)
            plainController.applyLoaded(workItem: makeWorkItem(for: card), hasCapability: true)
            guard case let .visible(viewState) = plainController.presentation else { return XCTFail("Expected bar") }
            XCTAssertEqual(MergeWhenReadyBottomBarView.disabledSummary(for: viewState), reason)
            XCTAssertTrue(MergeWhenReadyDetailSectionView.explanations(for: viewState).isEmpty)
        }
        plainController.applyLoaded(workItem: makeWorkItem(for: blocked), hasCapability: true)
        guard case let .visible(longDisabled) = plainController.presentation else { return XCTFail("Expected bar") }
        XCTAssertEqual(MergeWhenReadyBottomBarView.disabledSummary(for: longDisabled), "See details above.")
        XCTAssertEqual(MergeWhenReadyDetailSectionView.explanations(for: longDisabled), [longReason])
    }

    func testDismissedQuestionGuidanceSurvivesRetainedOpenQuestionRefusal() async {
        let initial = makeReadyCardWithMerge()
        let refusal = "Answer the open question on this item before merging."
        let guidance = "This item’s question was dismissed; start it again or move it back to Review before merging."
        let transport = StubBoardTransport(
            getWorkItem: { _ in makeWorkItem(for: initial) },
            hasCapability: { _ in true },
            mergeWhenReady: { _ in
                var response = Boss_Client_V1_MergeWhenReadyResponse()
                response.outcome = .refused
                response.refusalReason = .openQuestion
                response.detail = refusal
                return response
            }
        )
        let controller = MergeWhenReadyController(
            card: initial, board: WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
        )
        controller.applyLoaded(workItem: makeWorkItem(for: initial), hasCapability: true)
        controller.requestConfirmation()
        await controller.confirmMerge()
        var dismissed = initial
        dismissed.merge.canMerge = false
        dismissed.merge.refusalReason = .notInReview
        dismissed.merge.refusalDetail = guidance
        controller.applyLoaded(workItem: makeWorkItem(for: dismissed), hasCapability: true)
        guard case let .visible(state) = controller.presentation else { return XCTFail("Expected bar") }
        XCTAssertEqual(state.feedbackBanner, .refused(refusal))
        XCTAssertEqual(MergeWhenReadyBottomBarView.disabledSummary(for: state), guidance)
        XCTAssertTrue(MergeWhenReadyDetailSectionView.explanations(for: state).isEmpty)

        dismissed.merge.refusalDetail = refusal
        controller.applyLoaded(workItem: makeWorkItem(for: dismissed), hasCapability: true)
        guard case let .visible(sameReason) = controller.presentation else { return XCTFail("Expected bar") }
        XCTAssertNil(MergeWhenReadyBottomBarView.disabledSummary(for: sameReason))
    }

    func testDetailsFirstGuideCaptureOffersRetryAfterEndedMerge() async throws {
        let transport = FixtureBoardTransport()
        let item = try await transport.getWorkItem(workItemID: FixtureBoardTransport.detailsGuideRootID)
        XCTAssertEqual(item.card.section, .working)
        XCTAssertEqual(item.card.merge.state, .droppedOut)
        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
        let controller = MergeWhenReadyController(card: item.card, board: board)
        controller.applyLoaded(workItem: item, hasCapability: true)
        guard case let .visible(state) = controller.presentation else { return XCTFail("Expected retry bar") }
        XCTAssertEqual(state.button?.title, "Merge When Ready")
        XCTAssertEqual(state.button?.isEnabled, true)
    }

    func testScrollingDetailsSuppressSubmissionAndOmitStatusHeadline() {
        let sending = MergeWhenReadyController.ViewState(
            statusBanner: .inProgress(headline: "Requesting merge…", detail: "Sending request"),
            button: .init(title: "Requesting merge…", isEnabled: false, isSubmitting: true, disabledReason: nil),
            feedbackBanner: nil
        )
        XCTAssertTrue(MergeWhenReadyDetailSectionView.explanations(for: sending).isEmpty)
        let waiting = MergeWhenReadyController.ViewState(
            statusBanner: .inProgress(headline: "Waiting for checks", detail: "The build is still running."),
            button: nil, feedbackBanner: nil
        )
        XCTAssertEqual(MergeWhenReadyDetailSectionView.explanations(for: waiting), ["The build is still running."])
    }

    func testLateReplyAfterInvalidatingPresentationDoesNotCloseSheet() async throws {
        let card = makeReadyCardWithMerge(rootID: "task-a", merge: makeMerge(sha: "sha-late"))
        let releaseRPC = Mutex<CheckedContinuation<Void, Never>?>(nil)
        let rpcEntered = Mutex(false)
        let transport = StubBoardTransport(
            getWorkItem: { _ in makeWorkItem(for: card) },
            hasCapability: { _ in true },
            mergeWhenReady: { _ in
                rpcEntered.withLock { $0 = true }
                await withCheckedContinuation { continuation in
                    releaseRPC.withLock { $0 = continuation }
                }
                var r = Boss_Client_V1_MergeWhenReadyResponse()
                r.outcome = .accepted
                return r
            }
        )
        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
        let controller = MergeWhenReadyController(card: card, board: board)
        controller.applyLoaded(workItem: makeWorkItem(for: card), hasCapability: true)

        controller.requestConfirmation()
        let confirmation = try XCTUnwrap(controller.pendingConfirmation)
        let task = Task { await controller.confirmMerge(confirmation) }
        let deadline = ContinuousClock.now + .seconds(2)
        while !rpcEntered.withLock({ $0 }), ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(5))
        }
        // User dismisses / switches to another item before the reply arrives.
        controller.invalidatePresentation()
        XCTAssertFalse(controller.isPresentationActive)

        releaseRPC.withLock { $0?.resume(); $0 = nil }
        await task.value
        XCTAssertNil(controller.closeRequest)
    }

    func testNeverClosesBeforeReplyArrivesOrWhenStreamChangesDuringInFlightRPC() async throws {
        let card = makeReadyCardWithMerge(rootID: "task-inflight", merge: makeMerge(sha: "sha-inf"))
        var waiting = card
        waiting.merge.state = .waiting
        waiting.merge.canMerge = false
        let releaseRPC = Mutex<CheckedContinuation<Void, Never>?>(nil)
        let rpcEntered = Mutex(false)
        let transport = StubBoardTransport(
            getWorkItem: { _ in makeWorkItem(for: card) },
            hasCapability: { _ in true },
            mergeWhenReady: { _ in
                rpcEntered.withLock { $0 = true }
                await withCheckedContinuation { continuation in
                    releaseRPC.withLock { $0 = continuation }
                }
                var r = Boss_Client_V1_MergeWhenReadyResponse()
                r.outcome = .refused
                r.detail = "Head changed."
                return r
            }
        )
        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
        let controller = MergeWhenReadyController(card: card, board: board)
        controller.applyLoaded(workItem: makeWorkItem(for: card), hasCapability: true)

        controller.requestConfirmation()
        let confirmation = try XCTUnwrap(controller.pendingConfirmation)
        let task = Task { await controller.confirmMerge(confirmation) }
        let deadline = ContinuousClock.now + .seconds(2)
        while !rpcEntered.withLock({ $0 }), ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(5))
        }
        // Even if the card flips to waiting while the RPC is still in flight, do not close.
        controller.applyLoaded(workItem: makeWorkItem(for: waiting), hasCapability: true)
        XCTAssertNil(controller.closeRequest)

        releaseRPC.withLock { $0?.resume(); $0 = nil }
        await task.value
        XCTAssertNil(controller.closeRequest)
    }

    func testAcceptedReplyClosesSheetAfterHeadChangeOrDropoutDuringRPC() async throws {
        for change in ["head", "dropout"] {
            let card = makeReadyCardWithMerge(merge: makeMerge(sha: "submitted-head"))
            var update = card
            if change == "head" {
                update.merge.prHeadSha = "another-head"
            } else {
                update.merge.state = .droppedOut
                update.merge.attemptID = "fresh-attempt"
            }
            let releaseRPC = Mutex<CheckedContinuation<Void, Never>?>(nil)
            let transport = StubBoardTransport(
                getWorkItem: { _ in makeWorkItem(for: card) },
                hasCapability: { _ in true },
                mergeWhenReady: { _ in
                    await withCheckedContinuation { continuation in
                        releaseRPC.withLock { $0 = continuation }
                    }
                    var r = Boss_Client_V1_MergeWhenReadyResponse()
                    r.outcome = .accepted
                    return r
                }
            )
            let controller = MergeWhenReadyController(
                card: card,
                board: WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
            )
            controller.applyLoaded(workItem: makeWorkItem(for: card), hasCapability: true)

            controller.requestConfirmation()
            let confirmation = try XCTUnwrap(controller.pendingConfirmation)
            let task = Task { await controller.confirmMerge(confirmation) }
            let deadline = ContinuousClock.now + .seconds(2)
            while releaseRPC.withLock({ $0 == nil }), ContinuousClock.now < deadline {
                try await Task.sleep(for: .milliseconds(5))
            }
            controller.applyLoaded(workItem: makeWorkItem(for: update), hasCapability: true)
            XCTAssertNil(controller.closeRequest, change)

            releaseRPC.withLock { $0?.resume(); $0 = nil }
            await task.value
            XCTAssertNotNil(controller.closeRequest, change)
        }
    }

    func testRetryAfterExpiredRecoveryReusesClientRequestID() async {
        let initial = makeReadyCardWithMerge(merge: makeMerge(sha: "submitted-head"))
        let clock = Mutex(Date(timeIntervalSince1970: 1000))
        let transport = StubBoardTransport(
            getWorkItem: { _ in makeWorkItem(for: initial) },
            hasCapability: { _ in true },
            mergeWhenReady: { _ in throw RPCError(code: .unavailable, message: "lost reply") }
        )
        let controller = MergeWhenReadyController(
            card: initial,
            board: WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport),
            now: { clock.withLock { $0 } }
        )
        controller.applyLoaded(workItem: makeWorkItem(for: initial), hasCapability: true)
        controller.requestConfirmation()
        await controller.confirmMerge()
        clock.withLock { $0 = $0.addingTimeInterval(121) }
        controller.applyLoaded(workItem: makeWorkItem(for: initial), hasCapability: true)
        controller.requestConfirmation()
        await controller.confirmMerge()

        XCTAssertEqual(transport.recordedMergeCalls.count, 2)
        XCTAssertEqual(
            transport.recordedMergeCalls.first?.clientRequestID,
            transport.recordedMergeCalls.last?.clientRequestID
        )
    }

    func testCapturedPlanConsentAndShortConfirmationAreUsed() async throws {
        let card = makeReadyCardWithMerge()
        let first = makeDesignPlanSignoff(proposalID: "prp_first")
        var firstitem = makeWorkItem(for: card)
        firstitem.designPlanSignoff = first
        let transport = StubBoardTransport(
            hasCapability: { _ in true },
            mergeWhenReady: { _ in
                Boss_Client_V1_MergeWhenReadyResponse.with { $0.outcome = .accepted }
            }
        )
        let controller = MergeWhenReadyController(
            card: card,
            board: WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
        )
        controller.applyLoaded(workItem: firstitem, hasCapability: true)
        controller.requestConfirmation()
        let pending = try XCTUnwrap(controller.pendingConfirmation)
        XCTAssertEqual(
            pending.designPlanConsent,
            WorkDesignPlanSignoff.Consent(
                proposalID: "prp_first",
                prURL: "https://github.com/spinyfin/mono/pull/99",
                reviewedHeadSHA: "sha-ready-1"
            )
        )
        XCTAssertTrue(pending.message.contains("2 implementation tasks"))
        XCTAssertTrue(pending.message.contains("2 scope decisions"))
        XCTAssertTrue(pending.message.contains("Merging approves this plan"))

        // A refreshed plan on the same head does not change what was captured
        // when the confirmation opened.
        var refreshed = makeWorkItem(for: card)
        refreshed.designPlanSignoff = makeDesignPlanSignoff(proposalID: "prp_second")
        controller.applyLoaded(workItem: refreshed, hasCapability: true)
        await controller.confirmMerge(pending)

        XCTAssertEqual(transport.recordedMergeCalls.count, 1)
        XCTAssertEqual(
            transport.recordedMergeCalls.first?.designPlanConsent,
            RecordedDesignPlanConsent(
                proposalID: "prp_first",
                prURL: "https://github.com/spinyfin/mono/pull/99",
                reviewedHeadSHA: "sha-ready-1"
            )
        )
    }

    func testChangedPlanAfterConfirmationReloadsNewDisclosures() async throws {
        let card = makeReadyCardWithMerge()
        var first = makeWorkItem(for: card)
        first.designPlanSignoff = makeDesignPlanSignoff(proposalID: "prp_before")
        var refreshed = makeWorkItem(for: card)
        refreshed.designPlanSignoff = makeDesignPlanSignoff(
            proposalID: "prp_after",
            scopeDecisions: ["Decision S3: The replacement scope decision."]
        )
        let current = Mutex(first)
        let transport = StubBoardTransport(
            getWorkItem: { _ in current.withLock { $0 } },
            hasCapability: { _ in true },
            mergeWhenReady: { _ in
                Boss_Client_V1_MergeWhenReadyResponse.with {
                    $0.outcome = .refused
                    $0.refusalReason = .planApprovalRequired
                    $0.detail = "This merge request no longer matches the plan disclosures you reviewed; refresh Review and merge again."
                }
            }
        )
        let controller = MergeWhenReadyController(
            card: card,
            board: WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
        )
        controller.applyLoaded(workItem: first, hasCapability: true)
        controller.requestConfirmation()
        let pending = try XCTUnwrap(controller.pendingConfirmation)

        current.withLock { $0 = refreshed }
        await controller.confirmMerge(pending)

        XCTAssertEqual(controller.loadedWorkItem?.designPlanSignoff.proposalID, "prp_after")
        XCTAssertEqual(
            transport.recordedMergeCalls.first?.designPlanConsent?.proposalID,
            "prp_before"
        )
        guard case let .refused(message) = controller.feedbackBanner else {
            return XCTFail("Expected a refusal after the plan changed")
        }
        XCTAssertTrue(message.contains("no longer matches"))
    }

    func testDetailSectionOnlyShowsLongerExplanationBeyondHeadline() {
        XCTAssertFalse(
            MergeWhenReadyDetailSectionView.hasDetailBeyondHeadline(
                .inProgress(headline: "Merge requested", detail: "Merge requested")
            )
        )
        XCTAssertFalse(
            MergeWhenReadyDetailSectionView.hasDetailBeyondHeadline(
                .inProgress(headline: "Merge requested", detail: "   ")
            )
        )
        XCTAssertTrue(
            MergeWhenReadyDetailSectionView.hasDetailBeyondHeadline(
                .droppedOut(
                    headline: "Left merge queue: checks failed",
                    detail: "Removed after bazel-build-test failed; ready to retry."
                )
            )
        )
    }

    func testReloadRefetchesALeadingDocumentBeforeEnablingMerge() async throws {
        let documents = GatedDocuments()
        let board = WorkBoardViewModel(
            selectionStore: MemoryProductSelectionStore(),
            transport: StubBoardTransport(getWorkItemDocument: { _ in await documents.next() }))
        let oldCard = makeReadyCardWithMerge(merge: makeMerge(sha: "head-1"))
        let newCard = makeReadyCardWithMerge(merge: makeMerge(sha: "head-2"))
        let document = WorkItemDocumentLoader(board: board, workItemID: oldCard.rootID)
        let controller = MergeWhenReadyController(card: oldCard, board: board)

        let first = Task {
            await controller.applyLoaded(
                workItem: makeWorkItem(for: oldCard), hasCapability: true, after: document, lead: .document)
        }
        try await documents.waitForRequests(1)
        controller.requestConfirmation()
        XCTAssertNil(controller.pendingConfirmation, "nothing is on screen yet")
        await documents.reply("old document")
        await first.value
        controller.requestConfirmation()
        XCTAssertEqual(controller.pendingConfirmation?.expectedHeadSHA, "head-1")

        // Reload details after a push: the sheet unpins, then loads again.
        controller.applyLoaded(workItem: nil, hasCapability: true)
        guard case let .visible(unpinned) = controller.presentation else {
            return XCTFail("Expected a disabled merge button while details reload")
        }
        XCTAssertEqual(unpinned.button?.isEnabled, false)
        XCTAssertEqual(unpinned.button?.disabledReason, "Loading details…")
        let reload = Task {
            await controller.applyLoaded(
                workItem: makeWorkItem(for: newCard), hasCapability: true, after: document, lead: .document)
        }
        try await documents.waitForRequests(2)
        controller.requestConfirmation()
        XCTAssertNil(controller.pendingConfirmation, "the old document is still on screen")
        guard case let .visible(stillLoading) = controller.presentation else {
            return XCTFail("Expected a disabled merge button while the document reloads")
        }
        XCTAssertEqual(stillLoading.button?.isEnabled, false)
        XCTAssertEqual(stillLoading.button?.disabledReason, "Loading details…")
        await documents.reply("new document")
        await reload.value
        XCTAssertEqual(document.markdown, "new document")
        controller.requestConfirmation()
        XCTAssertEqual(controller.pendingConfirmation?.expectedHeadSHA, "head-2")
    }

    func testSheetLoadWaitsOutAnEarlierDocumentLoadAndReadsAgain() async throws {
        let documents = GatedDocuments()
        let board = WorkBoardViewModel(
            selectionStore: MemoryProductSelectionStore(),
            transport: StubBoardTransport(getWorkItemDocument: { _ in await documents.next() }))
        let card = makeReadyCardWithMerge(merge: makeMerge(sha: "head-2"))
        let document = WorkItemDocumentLoader(board: board, workItemID: card.rootID)
        let controller = MergeWhenReadyController(card: card, board: board)

        // The load a live move to Ready starts, possibly before the last push.
        let earlier = Task { await document.loadIfLeading(.document) }
        try await documents.waitForRequests(1)
        let sheetLoad = Task {
            await controller.applyLoaded(
                workItem: makeWorkItem(for: card), hasCapability: true, after: document, lead: .document)
        }
        await documents.reply("old document")
        try await documents.waitForRequests(2)
        controller.requestConfirmation()
        XCTAssertNil(controller.pendingConfirmation)
        await documents.reply("new document")
        await sheetLoad.value
        await earlier.value
        XCTAssertEqual(document.markdown, "new document")
        controller.requestConfirmation()
        XCTAssertEqual(controller.pendingConfirmation?.expectedHeadSHA, "head-2")
    }

    func testUnpinnedMergeableItemShowsLoadingNotRefusal() {
        let card = makeReadyCardWithMerge(merge: makeMerge(state: .none, canMerge: true, sha: "head-1"))
        let controller = MergeWhenReadyController(
            card: card,
            board: WorkBoardViewModel(
                selectionStore: MemoryProductSelectionStore(),
                transport: StubBoardTransport(hasCapability: { _ in true })
            )
        )
        controller.applyLoaded(workItem: nil, hasCapability: true)
        controller.observeStreamState()
        guard case let .visible(state) = controller.presentation else {
            return XCTFail("Expected a visible merge button while details load")
        }
        XCTAssertEqual(state.button?.isEnabled, false)
        XCTAssertEqual(state.button?.disabledReason, "Loading details…")
        XCTAssertNotEqual(
            state.button?.disabledReason,
            WorkPresentation.mergeRefusalFallback(.unspecified)
        )
        controller.requestConfirmation()
        XCTAssertNil(controller.pendingConfirmation)
    }

    func testFailedReloadAfterBackgroundHeadChangeKeepsPreviouslyLoadedPin() async throws {
        let initial = makeReadyCardWithMerge(
            rootID: "task-stale-pin",
            merge: makeMerge(state: .none, canMerge: true, sha: "head-a")
        )
        var refreshed = initial
        refreshed.merge.prHeadSha = "head-b"
        let refreshedCard = refreshed
        let fetchedItem = Mutex(makeWorkItem(for: initial))
        let transport = StubBoardTransport(
            subscribe: { _, deliver in
                for frame in snapshotFrames(cards: [refreshedCard]) {
                    guard await deliver(frame) else { return }
                }
                try await Task.sleep(for: .seconds(60))
            },
            getWorkItem: { _ in fetchedItem.withLock { $0 } },
            hasCapability: { _ in true }
        )
        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
        let detailModel = WorkItemDetailOwnerQuestionsModel(
            fetchWorkItem: { try await board.loadWorkItem(workItemID: initial.rootID) },
            liveSummaries: { [] },
            isStreamLiveAndCaughtUp: { true },
            isOwnerQuestionsEnabled: { true }
        )
        let controller = MergeWhenReadyController(card: initial, board: board)

        let first = await detailModel.load()
        XCTAssertNotNil(first)
        controller.applyLoaded(workItem: first, hasCapability: true)
        XCTAssertEqual(controller.lastLoadedWorkItem?.card.merge.prHeadSha, "head-a")

        fetchedItem.withLock { $0 = makeWorkItem(for: refreshedCard) }
        await detailModel.performRefreshNow()
        XCTAssertEqual(detailModel.workItem?.card.merge.prHeadSha, "head-b")
        XCTAssertEqual(controller.lastLoadedWorkItem?.card.merge.prHeadSha, "head-a")

        board.syncProducts([makeProduct("prod-a", "Alpha")])
        board.activate()
        let deadline = ContinuousClock.now + .seconds(2)
        while board.status != .live, ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(10))
        }
        controller.observeStreamState()

        // Reload details: unpin, then GetWorkItem fails. The live model is B,
        // but the guide on screen is still A's, so re-pin lastLoadedWorkItem.
        controller.applyLoaded(workItem: nil, hasCapability: true)
        XCTAssertEqual(detailModel.workItem?.card.merge.prHeadSha, "head-b")
        controller.applyLoaded(workItem: controller.lastLoadedWorkItem, hasCapability: true)
        controller.observeStreamState()

        XCTAssertTrue(controller.requiresDetailReload)
        controller.requestConfirmation()
        XCTAssertNil(controller.pendingConfirmation)
        guard case let .visible(presentation) = controller.presentation else {
            return XCTFail("Expected disabled merge button")
        }
        XCTAssertEqual(presentation.button?.isEnabled, false)
        XCTAssertTrue(presentation.button?.disabledReason?.contains("Reload") == true)
        board.stop()
    }
}

/// Holds each document request until the test replies to it.
private actor GatedDocuments {
    private var requests = 0
    private var waiting: [CheckedContinuation<String, Never>] = []

    func next() async -> String {
        requests += 1
        return await withCheckedContinuation { waiting.append($0) }
    }

    func reply(_ markdown: String) {
        waiting.removeFirst().resume(returning: markdown)
    }

    func waitForRequests(_ count: Int) async throws {
        let deadline = ContinuousClock.now + .seconds(2)
        while requests < count, ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(5))
        }
        XCTAssertEqual(requests, count)
    }
}
