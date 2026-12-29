import BossClientKit
import BossClientProtocol
import Foundation
import GRPCCore
import Synchronization
import XCTest

@testable import BossIOS

final class ScreenshotTrackingTransport: BoardTransport, @unchecked Sendable {
    private let requestedIDsState = Mutex<[String]>([])
    var dataByID: [String: Data] = [:]
    var delay: Duration?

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

        transport.delay = .seconds(5)
        let freshCache = ScreenshotImageCache(totalCostLimit: 1024, countLimit: 2)
        let freshBoard = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport, screenshotCache: freshCache)
        let cancelled = WorkScreenshotImageModel(
            screenshot: screenshot("cancelled", caption: "Cancelled"),
            board: freshBoard
        )
        transport.dataByID["cancelled"] = Data(repeating: 3, count: 32)
        cancelled.start()
        try await Task.sleep(for: .milliseconds(50))
        cancelled.cancel()
        try await Task.sleep(for: .milliseconds(100))
        XCTAssertNil(freshCache.data(for: "cancelled"))
    }

    func testNinetySixFullSizeImagesStayBoundedWhileScrolling() async throws {
        let transport = ScreenshotTrackingTransport()
        let fullSizeImage = Data(repeating: 9, count: 8 * 1024 * 1024)
        for index in 0..<96 {
            transport.dataByID["large-\(index)"] = fullSizeImage
        }
        let cache = ScreenshotImageCache(totalCostLimit: 64 * 1024 * 1024, countLimit: 96)
        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport, screenshotCache: cache)

        for index in 0..<96 {
            let model = WorkScreenshotImageModel(
                screenshot: screenshot("large-\(index)", caption: "Large evidence"),
                board: board
            )
            model.start()
            try await waitUntil {
                if case .loaded = model.state { true } else { false }
            }
            model.cancel()
        }

        XCTAssertEqual(transport.requestedIDs.count, 96)
        XCTAssertLessThan(cache.storedCount, 96)
        XCTAssertLessThanOrEqual(cache.storedCount, 32)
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

        let model = SimulatorCapture(scene: .tabsReady).makeModel()
        model.start()
        model.unpair()
        XCTAssertNil(ScreenshotImageCache.shared.data(for: key))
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