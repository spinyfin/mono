import BossClientKit
import BossClientProtocol
import Darwin
import Foundation
import GRPCCore
import Synchronization
import XCTest

@testable import BossIOS

final class ScreenshotTrackingTransport: BoardTransport, @unchecked Sendable {
    private struct HeldFetchState: Sendable {
        var requestedIDs: [String] = []
        var holdNextFetch = false
        var pendingArrivals = 0
        var startedWaiters: [CheckedContinuation<Void, Never>] = []
        var gates: [CheckedContinuation<Void, Never>] = []
    }

    private let heldFetch = Mutex<HeldFetchState>(HeldFetchState())
    var dataByID: [String: Data] = [:]
    var dataErrors: [String: RPCError] = [:]
    var dataProvider: ((String) -> Data)?
    var delay: Duration?
    var capabilities: Set<String> = [BoardCapabilities.workItemScreenshots]
    var listResponse: Boss_Client_V1_ListWorkItemScreenshotsResponse?
    var listError: RPCError?
    var listCallCount = 0

    func holdNextDataFetch() {
        heldFetch.withLock { $0.holdNextFetch = true }
    }

    func waitForHeldFetch() async {
        await withCheckedContinuation { (continuation: CheckedContinuation<Void, Never>) in
            let alreadyArrived = heldFetch.withLock { state -> Bool in
                if state.pendingArrivals > 0 {
                    state.pendingArrivals -= 1
                    return true
                }
                state.startedWaiters.append(continuation)
                return false
            }
            if alreadyArrived {
                continuation.resume()
            }
        }
    }

    func releaseHeldFetch() {
        let continuation = heldFetch.withLock { state -> CheckedContinuation<Void, Never>? in
            guard !state.gates.isEmpty else { return nil }
            return state.gates.removeFirst()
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
        capabilities.contains(name)
    }

    func listWorkItemScreenshots(workItemID: String) async throws -> Boss_Client_V1_ListWorkItemScreenshotsResponse {
        listCallCount += 1
        if let listError { throw listError }
        return listResponse ?? Boss_Client_V1_ListWorkItemScreenshotsResponse()
    }

    func workItemScreenshotData(workItemID: String, screenshotID: String) async throws -> Data {
        let shouldHold = heldFetch.withLock { state -> Bool in
            state.requestedIDs.append(screenshotID)
            if state.holdNextFetch {
                state.holdNextFetch = false
                return true
            }
            return false
        }
        if shouldHold {
            await withCheckedContinuation { (continuation: CheckedContinuation<Void, Never>) in
                let waiter = heldFetch.withLock { state -> CheckedContinuation<Void, Never>? in
                    state.gates.append(continuation)
                    if state.startedWaiters.isEmpty {
                        state.pendingArrivals += 1
                        return nil
                    }
                    return state.startedWaiters.removeFirst()
                }
                waiter?.resume()
            }
        }
        if let delay { try await Task.sleep(for: delay) }
        if let error = dataErrors[screenshotID] { throw error }
        guard let data = dataByID[screenshotID] ?? dataProvider?(screenshotID) else {
            throw RPCError(code: .notFound, message: "missing")
        }
        return data
    }

    var requestedIDs: [String] {
        heldFetch.withLock { $0.requestedIDs }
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
        let cancelledTask = try XCTUnwrap(cancelled.cancel())
        transport.releaseHeldFetch()
        await cancelledTask.value
        if case .loaded = cancelled.state {
            XCTFail("Cancelled screenshot model must never reach .loaded")
        }
        XCTAssertNil(freshCache.data(for: cancelledShot.cacheKey))
    }

    func testSupersededFetchDoesNotDropReplacementHandle() async throws {
        let transport = ScreenshotTrackingTransport()
        let shot = screenshot("restarted", caption: "Restarted")
        transport.dataByID["restarted"] = Data(repeating: 4, count: 32)
        let cache = ScreenshotImageCache(totalCostLimit: 1024, countLimit: 2)
        let board = WorkBoardViewModel(
            selectionStore: MemoryProductSelectionStore(),
            transport: transport,
            screenshotCache: cache
        )
        let model = WorkScreenshotImageModel(screenshot: shot, board: board)

        transport.holdNextDataFetch()
        model.start()
        await transport.waitForHeldFetch()
        let first = try XCTUnwrap(model.cancel())
        transport.holdNextDataFetch()
        model.start()
        await transport.waitForHeldFetch()
        transport.releaseHeldFetch()
        await first.value
        let second = try XCTUnwrap(model.cancel())
        transport.releaseHeldFetch()
        await second.value
        if case .loaded = model.state {
            XCTFail("Replacement fetch cancelled after the first task finished must not reach .loaded")
        }
        XCTAssertNil(cache.data(for: shot.cacheKey))
    }

    func testNinetySixFullSizeImagesStayBoundedWhileScrolling() async throws {
        let transport = ScreenshotTrackingTransport()
        let fullSizeBytes = 8 * 1024 * 1024
        transport.dataProvider = { screenshotID in
            let index = Int(screenshotID.split(separator: "-").last ?? "") ?? 0
            return Data(repeating: UInt8(truncatingIfNeeded: index &+ 1), count: fullSizeBytes)
        }
        let cache = ScreenshotImageCache(totalCostLimit: 64 * 1024 * 1024, countLimit: 96)
        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport, screenshotCache: cache)

        let baseline = try Self.physicalFootprintBytes()
        var peak = baseline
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
            peak = max(peak, try Self.physicalFootprintBytes())
            let cancelledTask = model.cancel()
            await cancelledTask?.value
            peak = max(peak, try Self.physicalFootprintBytes())
        }

        // Keep all models alive and verify inactive ones retain no full image bytes.
        for model in models {
            if case .loaded = model.state {
                XCTFail("Inactive screenshot model must release loaded bytes on cancel")
            }
        }
        XCTAssertEqual(transport.requestedIDs.count, 96)
        XCTAssertLessThan(cache.storedCount, 96)
        let retainedCount = cache.storedCount
        let retainedMiB = retainedCount * 8
        let afterScroll = try Self.physicalFootprintBytes()
        XCTAssertLessThanOrEqual(
            retainedCount,
            32,
            "After scrolling 96 full-size 8 MiB screenshots (768 MiB if all retained), cache kept \(retainedCount) images (~\(retainedMiB) MiB) under the 64 MiB cost / 96-count limit"
        )
        print(
            String(
                format: "Full-size scroll memory (phys_footprint): baseline %.1f MiB, peak %.1f MiB, after scrolling %.1f MiB with %d cached entries",
                Self.mebibytes(baseline),
                Self.mebibytes(peak),
                Self.mebibytes(afterScroll),
                retainedCount
            )
        )
    }

    private static func physicalFootprintBytes() throws -> UInt64 {
        var info = task_vm_info_data_t()
        var count = mach_msg_type_number_t(
            MemoryLayout<task_vm_info_data_t>.size / MemoryLayout<natural_t>.size
        )
        let result = withUnsafeMutablePointer(to: &info) { pointer in
            pointer.withMemoryRebound(to: integer_t.self, capacity: Int(count)) { rebound in
                task_info(mach_task_self_, task_flavor_t(TASK_VM_INFO), rebound, &count)
            }
        }
        guard result == KERN_SUCCESS else {
            throw NSError(domain: "WorkScreenshotTests.physicalFootprint", code: Int(result))
        }
        return UInt64(info.phys_footprint)
    }

    private static func mebibytes(_ bytes: UInt64) -> Double {
        Double(bytes) / 1_048_576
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

    func testFailedPreconditionRefreshesAndShowsRemovedState() async throws {
        let transport = ScreenshotTrackingTransport()
        let retained = proto(
            "retained",
            caption: "Retained",
            reclaimedAt: "1767225600"
        )
        var list = Boss_Client_V1_ListWorkItemScreenshotsResponse()
        list.rootID = "root"
        list.screenshots = [retained]
        transport.listResponse = list
        transport.dataErrors["retained"] = RPCError(
            code: .failedPrecondition,
            message: "screenshot was removed by retention"
        )
        let board = WorkBoardViewModel(
            selectionStore: MemoryProductSelectionStore(),
            transport: transport
        )
        let model = WorkScreenshotImageModel(
            screenshot: screenshot("retained", caption: "Retained"),
            board: board
        )

        model.start()
        try await waitUntil {
            if case .removed("1767225600") = model.state { return true }
            return false
        }
        XCTAssertEqual(transport.listCallCount, 1)
    }

    func testFailedPreconditionWithoutTombstoneStaysRetryableFailure() async throws {
        let transport = ScreenshotTrackingTransport()
        transport.listResponse = Boss_Client_V1_ListWorkItemScreenshotsResponse()
        transport.dataErrors["unconfirmed"] = RPCError(
            code: .failedPrecondition,
            message: "the board runtime is not configured"
        )
        let board = WorkBoardViewModel(
            selectionStore: MemoryProductSelectionStore(),
            transport: transport
        )
        let model = WorkScreenshotImageModel(
            screenshot: screenshot("unconfirmed", caption: "Unconfirmed"),
            board: board
        )

        model.start()
        try await waitUntil {
            if case .failed = model.state { return true }
            return false
        }
        XCTAssertEqual(transport.listCallCount, 1)
    }

    func testOlderEngineWithoutScreenshotCapabilityDisablesTheFeature() async throws {
        let transport = ScreenshotTrackingTransport()
        transport.capabilities = [BoardCapabilities.reviewGuide]
        transport.listResponse = Boss_Client_V1_ListWorkItemScreenshotsResponse()
        let board = WorkBoardViewModel(
            selectionStore: MemoryProductSelectionStore(),
            transport: transport
        )

        let available = await board.hasWorkItemScreenshotsCapability()
        let list = try await board.loadScreenshotsIfAvailable(
            workItemID: "root",
            screenshotsAvailable: true,
            hasCapability: available
        )

        XCTAssertFalse(available)
        XCTAssertNil(list)
        XCTAssertEqual(transport.listCallCount, 0)
        XCTAssertEqual(
            WorkPresentation.screenshotLoadDecision(
                hasCapability: available,
                screenshotsAvailable: true
            ),
            .hidden
        )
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

    func testShareSessionCleansUpAfterItemBindingIsNilled() throws {
        let session = ScreenshotShareSession()
        let shared = try XCTUnwrap(ShareableScreenshot(data: Data(repeating: 9, count: 32), mediaType: "png"))
        XCTAssertTrue(FileManager.default.fileExists(atPath: shared.url.path))
        session.present(shared)
        var shareItem: ShareableScreenshot? = shared
        shareItem = nil
        XCTAssertNil(shareItem)
        session.cleanupPresentedFile()
        XCTAssertFalse(FileManager.default.fileExists(atPath: shared.url.path))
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