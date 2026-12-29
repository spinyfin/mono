import BossClientKit
import BossClientProtocol
import Foundation
import GRPCCore
import Synchronization
import XCTest

@testable import BossIOS

private final class StubBoardTransport: BoardTransport, Sendable {
    private let requestedProducts = Mutex<[String]>([])
    private let requestedSections = Mutex<[[Boss_Client_V1_NavigatorSection]]>([])
    private let subscribeHandler: @Sendable (String, StreamStore<NavigatorProjection>.Deliver) async throws -> Void
    private let itemHandler: @Sendable (String) async throws -> Boss_Client_V1_WorkItem
    private let capabilityHandler: @Sendable (String) async -> Bool
    private let guideHandler: @Sendable (String, Bool) async throws -> Boss_Client_V1_GetReviewGuideResponse
    private let guideOpens = Mutex<[Bool]>([])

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
        }
    ) {
        self.subscribeHandler = subscribe
        self.itemHandler = getWorkItem
        self.capabilityHandler = hasCapability
        self.guideHandler = getReviewGuide
    }

    var recordedGuideOpens: [Bool] { guideOpens.withLock { $0 } }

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

    func hasCapability(_ name: String) async -> Bool {
        await capabilityHandler(name)
    }

    func getReviewGuide(workItemID: String, onOpen: Bool) async throws -> Boss_Client_V1_GetReviewGuideResponse {
        guideOpens.withLock { $0.append(onOpen) }
        return try await guideHandler(workItemID, onOpen)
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
    func testSyncProductsSelectsFirstAndFallsBackWhenRemoved() {
        let transport = StubBoardTransport()
        let board = WorkBoardViewModel(transport: transport)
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

        let board = WorkBoardViewModel(transport: transport)
        board.syncProducts([makeProduct("prod-a", "Alpha")])
        board.activate()

        try await waitUntil { board.status == .live }
        XCTAssertEqual(transport.products, ["prod-a"])
        XCTAssertEqual(transport.sections, [[.working, .ready]])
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
        let board = WorkBoardViewModel(transport: transport)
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
        let board = WorkBoardViewModel(transport: transport)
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
        let board = WorkBoardViewModel(transport: transport)
        let capable = await board.hasReviewGuideCapability()
        XCTAssertTrue(capable)
        let first = try await board.loadReviewGuide(workItemID: "task-1", onOpen: true)
        XCTAssertEqual(first.guide.versionID, "ver-1")
        let retry = try await board.loadReviewGuide(workItemID: "task-1", onOpen: false)
        XCTAssertEqual(retry.guide.versionID, "ver-1")
        XCTAssertEqual(transport.recordedGuideOpens, [true, false])

        let missingCapability = StubBoardTransport()
        let fallback = WorkBoardViewModel(transport: missingCapability)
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
        let loader = ReviewGuideLoader(board: WorkBoardViewModel(transport: transport), workItemID: "task-1")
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
        let loader = ReviewGuideLoader(board: WorkBoardViewModel(transport: transport), workItemID: "task-working")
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
        let loader = ReviewGuideLoader(board: WorkBoardViewModel(transport: transport), workItemID: "task-1")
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
