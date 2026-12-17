import XCTest
@testable import Boss

@MainActor
final class NavigatorDoneHistoryTests: XCTestCase {
    private func model(_ tasks: [WorkTask] = []) -> ChatViewModel {
        let model = NavigatorTestFixture.model(tasks)
        model.navigator.mode = .navigator
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        model.navigator.collapsedByScope[model.navigatorScopeKey] = []
        return model
    }

    func testNavigatorHistoryAndSearchKeepLiveBoardSelectionBounded() {
        let model = model()
        model.engine.doneRequests.pin("earlier", productID: "product", expanded: true)
        model.navigator.tab = .history
        model.updateDoneHistoryRequirement()
        let selection = model.engine.doneRequests.selection(productID: "product", requestID: "initial")
        XCTAssertFalse(selection.expanded.contains("earlier"))
        model.workSearchText = "a historical revision"
        model.updateDoneHistoryRequirement()
        let searched = model.engine.doneRequests.selection(productID: "product", requestID: "search")
        XCTAssertEqual(selection, searched)
        model.featureFlags = [FeatureFlag(name: "paged_done_history", description: "", category: "performance",
                                         defaultEnabled: true, enabled: false, capabilityPresent: nil)]
        model.updateDoneHistoryRequirement()
        XCTAssertTrue(model.engine.doneRequests.selection(productID: "product", requestID: "legacy").expanded.contains("earlier"))
        model.applyEventForTest(.disconnected)
    }

    func testOpenFamilyIsRefreshedWhenItLeavesTheLiveBoard() throws {
        var live = NavigatorTestFixture.task("root", section: "merging")
        live.status = "in_review"
        live.mergeQueueState = "queued"
        let model = model([live])
        model.selectNavigatorRoot(live.id)
        model.navigator.collapsedByScope[model.navigatorScopeKey] = [.landed]
        NavigatorTestFixture.snapshot(model, [])
        XCTAssertEqual(model.doneHistory.revealID, live.id)
        let request = try XCTUnwrap(model.doneHistory.requestID)
        let done = NavigatorTestFixture.task(live.id, section: "landed")
        model.receiveDoneHistory(WorkDoneHistoryPage(productID: "product", rootIDs: [done.id], tasks: [done],
                                                     runtimes: [], nextCursor: nil), requestID: request)
        XCTAssertEqual(model.navigatorSelectedTask?.status, "done")
        model.doneHistory.tasks = []
        model.doneHistory.rootIDs = []
        model.invalidateWorkCache(.boardLayout)
        model.reconcileNavigatorSelection()
        XCTAssertEqual(model.task(withID: done.id)?.status, "done")
        XCTAssertNil(model.doneHistory.requestID)
        model.applyEventForTest(.disconnected)
    }

    func testMissingSelectedFamilyDoesNotRepeatEmptyReveals() throws {
        let live = NavigatorTestFixture.task("root", section: "ready")
        let model = model([live])
        model.selectNavigatorRoot(live.id)
        NavigatorTestFixture.snapshot(model, [])
        let request = try XCTUnwrap(model.doneHistory.requestID)
        model.receiveDoneHistory(WorkDoneHistoryPage(productID: "product", rootIDs: [], tasks: [],
                                                     runtimes: [], nextCursor: nil), requestID: request)
        model.reconcileNavigatorSelection()
        XCTAssertNil(model.doneHistory.requestID)
        XCTAssertTrue(model.navigatorSelectionNotice?.contains("removed") == true)
        model.applyEventForTest(.disconnected)
    }

    func testPagingReplacesRowsAndRejectsSupersededResponses() throws {
        let model = model()
        model.ensureDoneHistoryLoaded()
        let firstRequest = try XCTUnwrap(model.doneHistory.requestID)
        let first = NavigatorTestFixture.task("first", section: "landed")
        let cursor = WorkDoneHistoryCursor(completedEpochS: 100, id: first.id)
        model.receiveDoneHistory(WorkDoneHistoryPage(productID: "product", rootIDs: [first.id], tasks: [first],
                                                     runtimes: [], nextCursor: cursor), requestID: firstRequest)
        XCTAssertEqual(model.navigatorSections.first { $0.section == .landed }?.rows.map(\.id), [first.id])
        model.pageDoneHistory(older: true)
        let secondRequest = try XCTUnwrap(model.doneHistory.requestID)
        let old = NavigatorTestFixture.task("old", section: "landed")
        model.receiveDoneHistory(WorkDoneHistoryPage(productID: "product", rootIDs: [old.id], tasks: [old],
                                                     runtimes: [], nextCursor: nil), requestID: secondRequest)
        model.receiveDoneHistory(WorkDoneHistoryPage(productID: "product", rootIDs: [first.id], tasks: [first],
                                                     runtimes: [], nextCursor: cursor), requestID: firstRequest)
        XCTAssertEqual(model.doneHistory.tasks.map(\.id), [old.id])
        XCTAssertNil(model.task(withID: first.id))
        XCTAssertEqual(model.task(withID: old.id)?.id, old.id)
        model.pageDoneHistory(older: false)
        XCTAssertNil(model.doneHistory.before)
        model.applyEventForTest(.disconnected)
        XCTAssertFalse(model.doneHistory.loading)
        XCTAssertNotNil(model.doneHistory.error)
    }

    func testSelectedFamilyRemainsReadableAfterPagingAway() {
        let model = model()
        let root = NavigatorTestFixture.task("root", section: "landed")
        let revision = NavigatorTestFixture.task("revision", section: "landed", rootID: root.id)
        model.doneHistory = WorkDoneHistoryState(scope: model.doneHistoryScope,
            tasks: [root, revision], rootIDs: [root.id], loaded: true)
        model.selectNavigatorRoot(root.id)
        model.doneHistory.tasks = []
        model.doneHistory.rootIDs = []
        model.invalidateWorkCache(.boardLayout)
        XCTAssertEqual(model.navigatorSelectedTask?.id, root.id)
        XCTAssertEqual(Set(model.navigatorFamily(of: root).map(\.id)), Set([root.id, revision.id]))
        XCTAssertEqual(model.task(withID: revision.id)?.description, revision.description)
        XCTAssertTrue(model.navigatorSections.first { $0.section == .landed }?.rows.isEmpty == true)
        model.applyEventForTest(.disconnected)
    }

    func testKanbanRevealWaitsForAPagedOnlyTask() {
        let model = model()
        let root = NavigatorTestFixture.task("historical", section: "landed")
        model.doneHistory = WorkDoneHistoryState(scope: model.doneHistoryScope,
            tasks: [root], rootIDs: [root.id], loaded: true)
        model.navigator.mode = .kanban
        let result = model.revealWorkCard(root.id, productID: root.productID)
        XCTAssertEqual(result, .deferred)
        XCTAssertEqual(model.pendingRevealScrollID, root.id)
        XCTAssertTrue(model.engine.doneRequests.selection(productID: "product", requestID: "reveal").expanded.contains("earlier"))
        model.applyEventForTest(.disconnected)
    }

    func testCollapsedHistoryRemembersInvalidationsUntilExpanded() {
        let model = model()
        model.doneHistory = WorkDoneHistoryState(scope: model.doneHistoryScope, loaded: true)
        model.navigator.collapsedByScope[model.navigatorScopeKey] = [.landed]
        model.ensureDoneHistoryLoaded(refresh: true)
        XCTAssertNil(model.doneHistory.requestID)
        XCTAssertTrue(model.doneHistory.refreshPending)
        model.setNavigatorSection(.landed, expanded: true)
        XCTAssertNotNil(model.doneHistory.requestID)
        model.applyEventForTest(.disconnected)
    }

    func testDeletedHistoryFamilyIsRemovedFromThePageAndRetainedLookups() {
        let model = model()
        let root = NavigatorTestFixture.task("root", section: "landed")
        let revision = NavigatorTestFixture.task("revision", section: "landed", rootID: root.id)
        model.doneHistory = WorkDoneHistoryState(scope: model.doneHistoryScope,
            tasks: [root, revision], rootIDs: [root.id], loaded: true)
        model.selectNavigatorRoot(root.id)
        model.applyEventForTest(.workItemDeleted(id: root.id))
        XCTAssertTrue(model.doneHistory.tasks.isEmpty)
        XCTAssertNil(model.task(withID: root.id))
        XCTAssertNil(model.task(withID: revision.id))
        XCTAssertTrue(model.navigatorSelectionNotice?.contains("removed") == true)
        model.applyEventForTest(.disconnected)
    }

    func testRepositoryChoicesUseDedicatedQuery() {
        let model = model()
        var requests: [[String: Any]] = []
        model.engine.outboundRecorder = { requests.append($0) }
        model.loadRepositoryHistoryIfNeeded(productID: "product")
        XCTAssertTrue(requests.contains { $0["type"] as? String == "get_work_repository_urls" })
        XCTAssertFalse(requests.contains { $0["type"] as? String == "get_work_tree" })
        model.applyEventForTest(.workRepositoryURLs(productID: "product", urls: ["https://example.com/old"]))
        XCTAssertEqual(model.repositoryHistoryByProductID["product"], ["https://example.com/old"])
        model.engine.outboundRecorder = nil
        model.applyEventForTest(.disconnected)
    }
}
