import BossClientKit
import BossClientProtocol
import Foundation
import GRPCCore
import Synchronization
import XCTest

@testable import BossIOS

final class ScreenshotTrackingTransport: BoardTransport, @unchecked Sendable {
    private let requestedIDsState = Mutex<[String]>([])
    private let fetchStarted = Mutex<CheckedContinuation<Void, Never>?>(nil)
    private let fetchGate = Mutex<CheckedContinuation<Void, Never>?>(nil)
    private var holdNextFetch = false
    var dataByID: [String: Data] = [:]
    var delay: Duration?

    func holdNextDataFetch() {
        holdNextFetch = true
    }

    func waitForHeldFetch() async {
        await withCheckedContinuation { continuation in
            fetchStarted.withLock { $0 = continuation }
        }
    }

    func releaseHeldFetch() {
        let continuation = fetchGate.withLock { value in
            let current = value
            value = nil
            return current
        }
        continuation?.resume()
    }

    @MainActor func navigator(
        productID: String,
        sections: [Boss_Client_V1_NavigatorSection]
    ) -> NavigatorStreamStore {
        NavigatorStreamStore(projection: NavigatorProjection()) { _, _ in
            try await Task.sleep(for: .seconds(3600))
        }
    }

    func getWorkItem(workItemID: String) async throws -> Boss_Client_V1_WorkItem {
        throw RPCError(code: .unimplemented, message: "not used")
    }

    func hasCapability(_ name: String) async -> Bool {
        name == BoardCapabilities.workItemScreenshots
    }

    func listWorkItemScreenshots(workItemID: String) async throws -> Boss_Client_V1_ListWorkItemScreenshotsResponse {
        Boss_Client_V1_ListWorkItemScreenshotsResponse()
    }

    func workItemScreenshotData(workItemID: String, screenshotID: String) async throws -> Data {
        requestedIDsState.withLock { $0.append(screenshotID) }
        if holdNextFetch {
            holdNextFetch = false
            await withCheckedContinuation { (continuation: CheckedContinuation<Void, Never>) in
                fetchGate.withLock { $0 = continuation }
                let started = fetchStarted.withLock { value in
                    let current = value
                    value = nil
                    return current
                }
                started?.resume()
            }
        }
        if let delay { try await Task.sleep(for: delay) }
        guard let data = dataByID[screenshotID] else {
            throw RPCError(code: .notFound, message: "missing")
        }
        return data
    }

    var requestedIDs: [String] {
        requestedIDsState.withLock { $0 }
    }
}

@MainActor
final class WorkScreenshotTests: XCTestCase {
    private func proto(
        _ id: String,
        caption: String,
        workItemID: String = "root",
        revisionSeq: UInt64? = nil,
        reclaimedAt: String? = nil
    ) -> Boss_Client_V1_WorkItemScreenshot {
        var screenshot = Boss_Client_V1_WorkItemScreenshot()
        screenshot.screenshotID = id
        screenshot.executionID = "exec"
        screenshot.workItemID = workItemID
        screenshot.caption = caption
        screenshot.mediaType = "png"
        screenshot.pixelWidth = 900
        screenshot.pixelHeight = 1600
        screenshot.byteLen = 1024
        screenshot.sourceName = "\(id).png"
        screenshot.createdAt = "1767225600"
        if let revisionSeq { screenshot.revisionSeq = revisionSeq }
        if let reclaimedAt { screenshot.reclaimedAt = reclaimedAt }
        return screenshot
    }

    private func screenshot(
        _ id: String,
        caption: String,
        workItemID: String = "root",
        revisionSeq: UInt64? = nil,
        reclaimedAt: String? = nil
    ) -> WorkScreenshot {
        WorkScreenshot(proto(
            id,
            caption: caption,
            workItemID: workItemID,
            revisionSeq: revisionSeq,
            reclaimedAt: reclaimedAt
        ))
    }

    func testOrderingMatchesMacAcrossRevisions() {
        let input = [
            screenshot("wide-after", caption: "Wide table, AFTER the fix", workItemID: "revision"),
            screenshot("narrow-after", caption: "Narrow table: after"),
            screenshot("other", caption: "Unrelated evidence"),
            screenshot("wide-before", caption: "wide table — before the fix"),
            screenshot("narrow-before", caption: "Narrow table: before"),
        ]
        XCTAssertEqual(
            WorkScreenshotOrdering.arrange(input).map(\.id),
            ["wide-before", "wide-after", "narrow-before", "narrow-after", "other"]
        )
    }

    func testAccessibilityLabelUsesSourceNameWhenCaptionIsEmpty() {
        XCTAssertEqual(
            screenshot("shot", caption: "  ", workItemID: "root").accessibilityLabel,
            "shot.png"
        )
    }

    func testEarlierRevisionLabelsCompareAgainstCurrentRevision() {
        let rootShot = screenshot("root-shot", caption: "Original", workItemID: "root", revisionSeq: nil)
        let r1Shot = screenshot("r1-shot", caption: "R1", workItemID: "rev-1", revisionSeq: 1)
        let r2Shot = screenshot("r2-shot", caption: "R2", workItemID: "rev-2", revisionSeq: 2)

        // Original only (current revision = 0).
        XCTAssertFalse(rootShot.isFromEarlierRevision(currentRevisionSeq: 0))
        XCTAssertNil(rootShot.revisionLabel(currentRevisionSeq: 0))

        // Root plus current R1.
        XCTAssertTrue(rootShot.isFromEarlierRevision(currentRevisionSeq: 1))
        XCTAssertEqual(rootShot.revisionLabel(currentRevisionSeq: 1), "Earlier revision (original)")
        XCTAssertFalse(r1Shot.isFromEarlierRevision(currentRevisionSeq: 1))
        XCTAssertNil(r1Shot.revisionLabel(currentRevisionSeq: 1))

        // R1 plus current R2.
        XCTAssertTrue(r1Shot.isFromEarlierRevision(currentRevisionSeq: 2))
        XCTAssertEqual(r1Shot.revisionLabel(currentRevisionSeq: 2), "Earlier revision R1")
        XCTAssertFalse(r2Shot.isFromEarlierRevision(currentRevisionSeq: 2))
        XCTAssertNil(r2Shot.revisionLabel(currentRevisionSeq: 2))

        // Current revision (R2) has no screenshot: both root and R1 are earlier.
        XCTAssertTrue(rootShot.isFromEarlierRevision(currentRevisionSeq: 2))
        XCTAssertEqual(rootShot.revisionLabel(currentRevisionSeq: 2), "Earlier revision (original)")
        XCTAssertTrue(r1Shot.isFromEarlierRevision(currentRevisionSeq: 2))
        XCTAssertEqual(r1Shot.revisionLabel(currentRevisionSeq: 2), "Earlier revision R1")
    }

    func testOnlyStartedPreviewsFetchAndCancelStopsLoading() async throws {
        let transport = ScreenshotTrackingTransport()
        transport.dataByID["visible"] = Data(repeating: 1, count: 64 * 1024)
        transport.dataByID["offscreen"] = Data(repeating: 2, count: 64 * 1024)
        let cache = ScreenshotImageCache(totalCostLimit: 1024 * 1024, countLimit: 8)
        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport, screenshotCache: cache)
        let visible = WorkScreenshotImageModel(
            screenshot: screenshot("visible", caption: "Visible"),
            board: board
        )
        let offscreen = WorkScreenshotImageModel(
            screenshot: screenshot("offscreen", caption: "Offscreen"),
            board: board
        )

        visible.start()
        try await waitUntil { if case .loaded = visible.state { true } else { false } }
        XCTAssertEqual(transport.requestedIDs, ["visible"])
        XCTAssertFalse(transport.requestedIDs.contains("offscreen"))

        offscreen.start()
        try await waitUntil { if case .loaded = offscreen.state { true } else { false } }
        XCTAssertEqual(transport.requestedIDs, ["visible", "offscreen"])

        let freshCache = ScreenshotImageCache(totalCostLimit: 1024, countLimit: 2)
        let freshBoard = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport, screenshotCache: freshCache)
        let cancelledShot = screenshot("cancelled", caption: "Cancelled")
        let cancelled = WorkScreenshotImageModel(
            screenshot: cancelledShot,
            board: freshBoard
        )
        transport.dataByID["cancelled"] = Data(repeating: 3, count: 32)
        transport.holdNextDataFetch()
        cancelled.start()
        await transport.waitForHeldFetch()
        cancelled.cancel()
        transport.releaseHeldFetch()
        await Task.yield()
        try await waitUntil { cancelled.state == .loading || cancelled.state == .idle }
        if case .loaded = cancelled.state {
            XCTFail("Cancelled screenshot model must never reach .loaded")
        }
        XCTAssertNil(freshCache.data(for: cancelledShot.cacheKey))
    }

    func testNinetySixFullSizeImagesStayBoundedWhileScrolling() async throws {
        let transport = ScreenshotTrackingTransport()
        let fullSizeImage = Data(repeating: 9, count: 8 * 1024 * 1024)
        for index in 0..<96 {
            transport.dataByID["large-\(index)"] = fullSizeImage
        }
        let cache = ScreenshotImageCache(totalCostLimit: 64 * 1024 * 1024, countLimit: 96)
        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport, screenshotCache: cache)

        var models: [WorkScreenshotImageModel] = []
        for index in 0..<96 {
            let model = WorkScreenshotImageModel(
                screenshot: screenshot("large-\(index)", caption: "Large evidence"),
                board: board
            )
            models.append(model)
            model.start()
            try await waitUntil {
                if case .loaded = model.state { true } else { false }
            }
            model.cancel()
        }

        // Keep all models alive and verify inactive ones retain no full image bytes.
        for model in models {
            if case .loaded = model.state {
                XCTFail("Inactive screenshot model must release loaded bytes on cancel")
            }
        }
        XCTAssertEqual(transport.requestedIDs.count, 96)
        XCTAssertLessThan(cache.storedCount, 96)
        XCTAssertLessThanOrEqual(cache.storedCount, 32)
    }

    func testInFlightFetchAfterCacheClearDoesNotRefillCache() async throws {
        let transport = ScreenshotTrackingTransport()
        let shot = screenshot("in-flight", caption: "In flight")
        transport.dataByID["in-flight"] = Data(repeating: 5, count: 64)
        let cache = ScreenshotImageCache(totalCostLimit: 1024 * 1024, countLimit: 8)
        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport, screenshotCache: cache)

        transport.holdNextDataFetch()
        let fetchTask = Task {
            try await board.loadScreenshotData(for: shot)
        }
        await transport.waitForHeldFetch()
        board.clearScreenshotCache()
        transport.releaseHeldFetch()

        do {
            _ = try await fetchTask.value
            XCTFail("Expected in-flight fetch invalidated by clearScreenshotCache to throw")
        } catch is CancellationError {
            // Expected.
        }
        XCTAssertNil(cache.data(for: shot.cacheKey))
    }

    func testImageStreamAssemblyRejectsIncompleteAndReassemblesChunks() throws {
        var short = ImageStreamAssembly()
        try short.append(offset: 0, data: Data("abc".utf8), declaredLength: 6, eof: true)
        XCTAssertThrowsError(try short.image())

        var gap = ImageStreamAssembly()
        XCTAssertThrowsError(try gap.append(offset: 2, data: Data("abc".utf8), declaredLength: 5, eof: false))

        var whole = ImageStreamAssembly()
        try whole.append(offset: 0, data: Data("abc".utf8), declaredLength: 6, eof: false)
        try whole.append(offset: 3, data: Data("def".utf8), declaredLength: nil, eof: true)
        XCTAssertEqual(try whole.image(), Data("abcdef".utf8))
    }

    func testOlderEngineWithoutScreenshotCapabilityDisablesTheFeature() async {
        let transport = FixtureBoardTransport(
            capabilities: [BoardCapabilities.reviewGuide],
            screenshotMode: .many
        )
        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)

        let available = await board.hasWorkItemScreenshotsCapability()

        XCTAssertFalse(available)
    }

    func testLargeImageCacheStaysWithinItsCostLimit() {
        let cache = ScreenshotImageCache(totalCostLimit: 256 * 1024, countLimit: 96)
        let blob = Data(repeating: 7, count: 64 * 1024)
        cache.insert(blob, for: "first")
        XCTAssertEqual(cache.data(for: "first"), blob)
        for index in 0..<96 {
            cache.insert(blob, for: "shot-\(index)")
        }
        XCTAssertLessThan(cache.storedCount, 96)
        XCTAssertLessThanOrEqual(cache.storedCount, 16)
    }

    func testUnpairClearsSharedScreenshotCache() {
        let key = "unpair-test-\(UUID().uuidString)"
        ScreenshotImageCache.shared.insert(Data(repeating: 4, count: 128), for: key)
        XCTAssertNotNil(ScreenshotImageCache.shared.data(for: key))
        let shared = ShareableScreenshot(data: Data(repeating: 8, count: 64), mediaType: "png")
        XCTAssertNotNil(shared)
        if let shared {
            XCTAssertTrue(FileManager.default.fileExists(atPath: shared.url.path))
        }

        let model = SimulatorCapture(scene: .tabsReady).makeModel()
        model.start()
        model.unpair()
        XCTAssertNil(ScreenshotImageCache.shared.data(for: key))
        if let shared {
            XCTAssertFalse(FileManager.default.fileExists(atPath: shared.url.path))
        }
    }

    func testShareableScreenshotCleanupRemovesSingleFile() throws {
        let first = try XCTUnwrap(ShareableScreenshot(data: Data(repeating: 1, count: 32), mediaType: "png"))
        let second = try XCTUnwrap(ShareableScreenshot(data: Data(repeating: 2, count: 32), mediaType: "jpeg"))
        XCTAssertTrue(FileManager.default.fileExists(atPath: first.url.path))
        XCTAssertTrue(FileManager.default.fileExists(atPath: second.url.path))
        first.cleanup()
        XCTAssertFalse(FileManager.default.fileExists(atPath: first.url.path))
        XCTAssertTrue(FileManager.default.fileExists(atPath: second.url.path))
        ShareableScreenshot.clearTemporaryDirectory()
        XCTAssertFalse(FileManager.default.fileExists(atPath: second.url.path))
    }

    private func waitUntil(
        timeout: Duration = .seconds(2),
        _ condition: @MainActor () -> Bool
    ) async throws {
        let deadline = ContinuousClock.now + timeout
        while !condition(), ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(10))
        }
        XCTAssertTrue(condition())
    }
}