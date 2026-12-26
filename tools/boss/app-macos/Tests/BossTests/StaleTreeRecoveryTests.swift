import XCTest
@testable import Boss

/// Recovery from stale snapshots that were dropped without an immediate
/// refetch (`coalesce_rejected_work_tree_refetch`).
@MainActor
final class StaleTreeRecoveryTests: XCTestCase {
    private var requests: [[String: Any]] = []
    private var treeRequests: [[String: Any]] { requests.filter { $0["type"] as? String == "get_work_tree" } }

    func testReplacementOwedToAFailedReadIsFetched() async throws {
        let model = makeModel()
        defer { tearDown(model) }
        rejectOneOfTwoReads(model)

        model.failBoardRead(requestID: "req-2")

        try await assertOneDeltaReplacement(model)
    }

    func testReplacementOwedToAnExpiredReadIsFetched() async throws {
        let model = makeModel()
        defer { tearDown(model) }
        rejectOneOfTwoReads(model)

        model.boardReadFences["product"]?.trees["req-2"] = .now - BoardReadFence.staleAfter - .seconds(1)
        XCTAssertTrue(model.settleOwedTreeReplacement(productID: "product"))

        try await assertOneDeltaReplacement(model)
    }

    func testStaleRejectionAfterAFailedReadStaysCoalesced() async throws {
        let model = makeModel()
        defer { tearDown(model) }
        model.noteWorkTreeRequested(productID: "product", requestID: "failed")
        model.failBoardRead(requestID: "failed")
        XCTAssertEqual(model.boardReadFences["product"]?.needsTree, true)
        model.noteWorkTreeRequested(productID: "product", requestID: "req-1")
        model.noteBoardRevision(10, productID: "product")
        requests.removeAll()

        XCTAssertFalse(model.acceptWorkTree(productID: "product", requestID: "req-1", revision: 7))

        XCTAssertTrue(treeRequests.isEmpty)
        try await assertOneDeltaReplacement(model)
    }

    func testSteadyWritesCannotKeepNewRowsOffTheBoard() {
        let model = makeModel()
        defer { tearDown(model) }
        deliver(model, rows: [row("edited", name: "old"), row("deleted")], requestID: "initial", revision: 1)
        model.applyEventForTest(.workItemUpdated(item: .chore(row("edited", name: "newer")), revision: 10))
        model.applyEventForTest(.workItemDeleted(id: "deleted"))
        let stale = [row("edited", name: "old"), row("deleted"), row("added")]

        deliver(model, rows: stale, requestID: "early", revision: 8)
        XCTAssertNil(model.task(withID: "added"), "Within the bound a stale snapshot is dropped")

        model.boardReadFences["product"]?.starvedSince = .now - BoardReadFence.starvationBound
        deliver(model, rows: stale, requestID: "late", revision: 9)

        XCTAssertEqual(model.task(withID: "added")?.name, "added")
        XCTAssertEqual(model.task(withID: "edited")?.name, "newer")
        XCTAssertNil(model.task(withID: "deleted"))
        XCTAssertEqual(model.boardReadFences["product"]?.revision, 10)
    }

    func testStarvedStaleApplyWithOtherReadInFlightStillOwesReplacement() async throws {
        let model = makeModel()
        defer { tearDown(model) }
        model.noteWorkTreeRequested(productID: "product", requestID: "req-1")
        model.noteWorkTreeRequested(productID: "product", requestID: "req-2")
        model.noteBoardRevision(10, productID: "product")
        model.boardReadFences["product"]?.starvedSince = .now - BoardReadFence.starvationBound
        requests.removeAll()

        XCTAssertTrue(model.acceptWorkTree(productID: "product", requestID: "req-1", revision: 9))
        XCTAssertEqual(model.boardReadFences["product"]?.owesReplacement, true)
        XCTAssertTrue(treeRequests.isEmpty)

        model.failBoardRead(requestID: "req-2")

        try await assertOneDeltaReplacement(model)
    }

    func testUnattributedWaitWinsDominantInputStage() {
        let probe = BoardApplyStageProbe(observedItemIDs: []) { _ in nil }
        probe.start()
        let start: UInt64 = 1_000_000_000
        let stageStart = start + 10_000_000
        let stageEnd = stageStart + 4_000_000
        let end = start + 300_000_000
        probe.beginMainStage("apply:work_tree", now: stageStart)
        probe.endMainStage(now: stageEnd)
        probe.recordInputProbe(sentNanos: start, startNanos: end, endNanos: end + 1_000_000, waitCPUNanos: 0)
        let summary = probe.formatSummaryLine(passed: true)
        XCTAssertTrue(summary.contains("slowest_input_stage=unattributed"), summary)
        XCTAssertTrue(summary.contains("unattributed=296.0"), summary)
        XCTAssertTrue(summary.contains("apply:work_tree=4.0"), summary)
    }

    func testKillSwitchLeavesStaleSnapshotsOut() {
        let model = makeModel()
        defer { tearDown(model) }
        model.featureFlags = [
            FeatureFlag(name: ChatViewModel.coalesceRejectedWorkTreeRefetchFlag, description: "test",
                        category: "board", defaultEnabled: true, enabled: false, capabilityPresent: true),
        ]
        model.noteBoardRevision(10, productID: "product")
        model.boardReadFences["product"]?.starvedSince = .now - BoardReadFence.starvationBound

        deliver(model, rows: [row("added")], requestID: "req-1", revision: 9)

        XCTAssertNil(model.task(withID: "added"))
    }

    private func rejectOneOfTwoReads(_ model: ChatViewModel) {
        model.noteWorkTreeRequested(productID: "product", requestID: "req-1")
        model.noteWorkTreeRequested(productID: "product", requestID: "req-2")
        model.noteBoardRevision(10, productID: "product")
        requests.removeAll()
        XCTAssertFalse(model.acceptWorkTree(productID: "product", requestID: "req-1", revision: 7))
        XCTAssertTrue(treeRequests.isEmpty)
    }

    private func assertOneDeltaReplacement(_ model: ChatViewModel) async throws {
        let settled = await model.waitForRefetchBurstsForTest()
        XCTAssertTrue(settled)
        XCTAssertEqual(treeRequests.count, 1)
        XCTAssertEqual(treeRequests.first?["delta"] as? Bool, true)
    }

    private var product: WorkProduct {
        WorkProduct(id: "product", name: "Fixture", slug: "fixture", description: "", repoRemoteURL: nil,
                    status: "active", createdAt: "1", updatedAt: "1")
    }

    private func row(_ id: String, name: String? = nil) -> WorkTask {
        WorkTask(id: id, productID: "product", projectID: nil, kind: "chore", name: name ?? id, description: "",
                 status: "todo", priority: "medium", ordinal: nil, prURL: nil, deletedAt: nil,
                 createdAt: "1", updatedAt: "1")
    }

    private func deliver(_ model: ChatViewModel, rows: [WorkTask], requestID: String, revision: UInt64) {
        model.noteWorkTreeRequested(productID: "product", requestID: requestID)
        model.applyEventForTest(.workTree(
            product: product, projects: [], tasks: [], chores: rows, taskRuntimes: [], dependencies: [],
            ideas: [], requestId: requestID, revision: revision))
    }

    private func makeModel() -> ChatViewModel {
        let model = ChatViewModel(socketPath: "/tmp/boss-stale-tree-\(UUID().uuidString).sock")
        model.products = [product]
        model.selectedWorkProductID = "product"
        model.navigator.mode = .kanban
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        model.engine.outboundRecorder = { [weak self] in self?.requests.append($0) }
        return model
    }

    private func tearDown(_ model: ChatViewModel) {
        model.applyEventForTest(.disconnected)
        model.engine.outboundRecorder = nil
    }
}
