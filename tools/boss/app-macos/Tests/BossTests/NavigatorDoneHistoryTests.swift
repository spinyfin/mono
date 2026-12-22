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
        XCTAssertNil(model.doneHistory.revealID)
        XCTAssertNil(model.doneHistory.requestID)
        let request = try XCTUnwrap(model.doneFamilyRefresh.requestID)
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
        model.setNavigatorSection(.landed, expanded: true)
        XCTAssertNotNil(model.doneHistory.requestID)
        XCTAssertNil(model.doneHistory.revealID)
        XCTAssertNil(model.doneHistory.before)
        model.applyEventForTest(.disconnected)
    }

    func testDepartedSelectedFamilyRefreshPreservesLoadedPagePosition() throws {
        let live = NavigatorTestFixture.task("root", section: "merging")
        let model = model([live])
        let other = NavigatorTestFixture.task("older", section: "landed")
        let cursor = WorkDoneHistoryCursor(completedEpochS: 100, id: "newer")
        model.doneHistory = WorkDoneHistoryState(scope: model.doneHistoryScope, tasks: [other],
            rootIDs: [other.id], before: cursor, previous: [nil], loaded: true)
        model.selectNavigatorRoot(live.id)
        NavigatorTestFixture.snapshot(model, [])
        let request = try XCTUnwrap(model.doneFamilyRefresh.requestID)
        let done = NavigatorTestFixture.task(live.id, section: "landed")
        model.receiveDoneHistory(page([done], root: done.id), requestID: request)
        XCTAssertEqual(model.doneHistory.before, cursor)
        XCTAssertEqual(model.doneHistory.rootIDs, [other.id])
        XCTAssertEqual(model.doneHistory.previous.count, 1)
        XCTAssertNil(model.doneHistory.revealID)
        XCTAssertEqual(model.navigatorSelectedTask?.id, live.id)
        model.applyEventForTest(.disconnected)
    }

    func testMissingSelectedFamilyDoesNotRepeatEmptyReveals() throws {
        let live = NavigatorTestFixture.task("root", section: "ready")
        let model = model([live])
        model.selectNavigatorRoot(live.id)
        NavigatorTestFixture.snapshot(model, [])
        let request = try XCTUnwrap(model.doneFamilyRefresh.requestID)
        model.receiveDoneHistory(WorkDoneHistoryPage(productID: "product", rootIDs: [], tasks: [],
                                                     runtimes: [], nextCursor: nil), requestID: request)
        model.reconcileNavigatorSelection()
        XCTAssertNil(model.doneFamilyRefresh.requestID)
        XCTAssertTrue(model.navigatorSelectionNotice?.contains("removed") == true)
        model.applyEventForTest(.disconnected)
    }

    func testIncrementalSearchSupersedesLateReplyAndLoadsLatestQuery() async throws {
        let model = model()
        var searches: [String] = []
        model.engine.outboundRecorder = { message in
            if message["type"] as? String == "get_done_history",
               let query = message["query"] as? [String: Any], let search = query["search"] as? String {
                searches.append(search)
            }
        }
        model.workSearchText = "n"
        try await Task.sleep(for: .milliseconds(350))
        let first = try XCTUnwrap(model.doneHistory.requestID)
        model.workSearchText = "ne"
        model.receiveDoneHistory(page([NavigatorTestFixture.task("n-only", section: "landed")], root: "n-only"), requestID: first)
        XCTAssertFalse(model.doneHistory.loading)
        try await Task.sleep(for: .milliseconds(350))
        XCTAssertEqual(searches, ["n", "ne"])
        let second = try XCTUnwrap(model.doneHistory.requestID)
        XCTAssertNotEqual(first, second)
        model.receiveDoneHistory(page([], root: "n-only"), requestID: first)
        XCTAssertEqual(model.doneHistory.requestID, second)
        var match = NavigatorTestFixture.task("needle", section: "landed")
        match.name = "needle"
        model.receiveDoneHistory(page([match], root: match.id), requestID: second)
        XCTAssertFalse(model.doneHistory.loading)
        XCTAssertEqual(model.navigatorSections.first { $0.section == .landed }?.rows.map(\.id), [match.id])
        model.engine.outboundRecorder = nil
        model.applyEventForTest(.disconnected)
    }

    func testPageReplyPreservesSelectedFamilyRuntimeAndDropsOtherOldRuntime() throws {
        let model = model()
        let root = NavigatorTestFixture.task("root", section: "landed")
        let revision = NavigatorTestFixture.task("revision", section: "landed", rootID: root.id)
        let other = NavigatorTestFixture.task("other", section: "landed")
        model.doneHistory = WorkDoneHistoryState(scope: model.doneHistoryScope,
            tasks: [root, revision, other], rootIDs: [root.id, other.id],
            nextCursor: WorkDoneHistoryCursor(completedEpochS: 100, id: other.id), loaded: true)
        for task in [root, revision, other] {
            model.doneHistoryRuntimes[task.id] = WorkTaskRuntime(workItemID: task.id,
                executionStatus: "completed", runStatus: nil, executionID: "attempt",
                dispatchWaitReason: nil, dispatchWaitSince: nil)
        }
        model.selectNavigatorRoot(root.id)
        let retained = model.taskRuntime(for: revision.id)
        model.pageDoneHistory(older: true)
        let request = try XCTUnwrap(model.doneHistory.requestID)
        model.receiveDoneHistory(page([], root: root.id), requestID: request)
        XCTAssertEqual(model.taskRuntime(for: revision.id), retained)
        XCTAssertNotNil(model.taskRuntime(for: root.id))
        XCTAssertNil(model.taskRuntime(for: other.id))
        model.applyEventForTest(.disconnected)
    }

    func testRevealOfOpenTaskInAnotherProductPreservesRecentHistory() {
        let open = NavigatorTestFixture.task("open", section: "ready")
        let model = model([open])
        model.selectedWorkProductID = "different-product"
        _ = model.revealWorkCard(open.id, productID: open.productID)
        XCTAssertNil(model.doneHistory.revealID)
        model.applyEventForTest(.disconnected)
    }

    func testUnknownRevealReplacesHistoryPageOnlyForCompletedFamily() throws {
        for section in ["working", "landed"] {
            let model = model()
            let other = NavigatorTestFixture.task("older", section: "landed")
            let cursor = WorkDoneHistoryCursor(completedEpochS: 100, id: "newer")
            model.doneHistory = WorkDoneHistoryState(scope: model.doneHistoryScope, tasks: [other],
                rootIDs: [other.id], before: cursor, previous: [nil], loaded: true)
            let target = NavigatorTestFixture.task("unknown", section: section)
            XCTAssertEqual(model.revealWorkCard(target.id, productID: target.productID), .deferred)
            let request = try XCTUnwrap(model.doneHistoryReveal.requestID)
            XCTAssertEqual(model.doneHistory.before, cursor)
            XCTAssertEqual(model.doneHistory.rootIDs, [other.id])
            model.receiveDoneHistory(page([target], root: target.id), requestID: request)
            if section == "landed" {
                XCTAssertEqual(model.doneHistory.revealID, target.id)
                XCTAssertEqual(model.doneHistory.rootIDs, [target.id])
            } else {
                XCTAssertNil(model.doneHistory.revealID)
                XCTAssertEqual(model.doneHistory.before, cursor)
                XCTAssertEqual(model.doneHistory.rootIDs, [other.id])
                XCTAssertEqual(model.pendingRevealScrollID, target.id)
            }
            model.applyEventForTest(.disconnected)
        }
    }

    func testUnknownOpenRevisionUnderCompletedRootDoesNotReplaceHistoryPage() throws {
        let model = model()
        let other = NavigatorTestFixture.task("older", section: "landed")
        model.doneHistory = WorkDoneHistoryState(scope: model.doneHistoryScope, tasks: [other],
            rootIDs: [other.id], loaded: true)
        let root = NavigatorTestFixture.task("completed-root", section: "landed")
        let revision = NavigatorTestFixture.task("unknown-revision", section: "working", rootID: root.id)
        _ = model.revealWorkCard(revision.id, productID: revision.productID)
        let request = try XCTUnwrap(model.doneHistoryReveal.requestID)
        model.receiveDoneHistory(page([root, revision], root: root.id), requestID: request)
        XCTAssertNil(model.doneHistory.revealID)
        XCTAssertEqual(model.doneHistory.rootIDs, [other.id])
        XCTAssertEqual(model.pendingRevealScrollID, revision.id)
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
        XCTAssertEqual(model.doneHistory.before, cursor)
        model.applyEventForTest(.disconnected)
        XCTAssertFalse(model.doneHistory.loading)
        XCTAssertNotNil(model.doneHistory.error)
    }

    func testSearchMatchingOnlyARevisionCarriesTheMatchingAsk() async throws {
        let model = model()
        model.workSearchText = "flux capacitor"
        try await Task.sleep(for: .milliseconds(350))
        let request = try XCTUnwrap(model.doneHistory.requestID)
        let root = NavigatorTestFixture.task("root", section: "landed")
        var revision = NavigatorTestFixture.task("revision", section: "landed", rootID: root.id)
        revision.description = "Repair the flux capacitor"
        let shortIDMatch = NavigatorTestFixture.task("engine-only", section: "landed")
        model.receiveDoneHistory(WorkDoneHistoryPage(productID: "product", rootIDs: [root.id, shortIDMatch.id],
            tasks: [root, revision, shortIDMatch], runtimes: [], nextCursor: nil), requestID: request)
        let rows = try XCTUnwrap(model.navigatorSections.first { $0.section == .landed }?.rows)
        XCTAssertEqual(rows.first { $0.id == root.id }?.matchingAskID, revision.id)
        XCTAssertNotNil(rows.first { $0.id == shortIDMatch.id })
        model.applyEventForTest(.disconnected)
    }

    func testRetryingAFailedPageMoveKeepsThePosition() throws {
        let model = model()
        let cursor = WorkDoneHistoryCursor(completedEpochS: 100, id: "first")
        let first = NavigatorTestFixture.task("first", section: "landed")
        model.doneHistory = WorkDoneHistoryState(scope: model.doneHistoryScope, tasks: [first],
            rootIDs: [first.id], nextCursor: cursor, loaded: true)
        for older in [true, false] {
            let start = (model.doneHistory.before, model.doneHistory.previous)
            for _ in 0..<2 {
                model.pageDoneHistory(older: older)
                model.receiveDoneHistoryError("failed", requestID: try XCTUnwrap(model.doneHistory.requestID))
                XCTAssertEqual(model.doneHistory.before, start.0)
                XCTAssertEqual(model.doneHistory.previous, start.1)
            }
            model.retryDoneHistory()
            model.receiveDoneHistory(WorkDoneHistoryPage(productID: "product", rootIDs: [first.id], tasks: [first],
                runtimes: [], nextCursor: cursor), requestID: try XCTUnwrap(model.doneHistory.requestID))
            XCTAssertEqual(model.doneHistory.before, older ? cursor : nil)
            XCTAssertEqual(model.doneHistory.previous.count, older ? 1 : 0)
        }
        model.applyEventForTest(.disconnected)
    }

    func testHistoryOnlyCardIsNotTreatedAsOnTheBoard() {
        let model = model()
        let root = NavigatorTestFixture.task("root", section: "landed")
        model.doneHistory = WorkDoneHistoryState(scope: model.doneHistoryScope,
            tasks: [root], rootIDs: [root.id], loaded: true)
        model.selectNavigatorRoot(root.id)
        XCTAssertNotNil(model.task(withID: root.id))
        XCTAssertNil(model.boardTask(withID: root.id))
        var requests: [String] = []
        model.engine.outboundRecorder = { requests.append($0["type"] as? String ?? "") }
        model.handleDirectRuntimePatch(productID: "product", cards: [], absent: [root.id],
                                       isComplete: true, revision: nil)
        XCTAssertFalse(requests.contains("get_work_tree"))
        model.engine.outboundRecorder = nil
        model.applyEventForTest(.disconnected)
    }

    func testLeavingPagedModeForgetsLoadedHistory() {
        for leaveByFlag in [false, true] {
            let model = model()
            let root = NavigatorTestFixture.task("root", section: "landed")
            model.doneHistory = WorkDoneHistoryState(scope: model.doneHistoryScope,
                tasks: [root], rootIDs: [root.id], loaded: true)
            model.selectNavigatorRoot(root.id)
            if leaveByFlag {
                model.featureFlags = [FeatureFlag(name: "paged_done_history", description: "", category: "performance",
                                                 defaultEnabled: true, enabled: false, capabilityPresent: nil)]
                model.applyEventForTest(.featureFlagSet(name: "paged_done_history", enabled: false))
            } else {
                model.setWorkViewMode(.kanban)
            }
            XCTAssertTrue(model.doneHistory.tasks.isEmpty)
            XCTAssertTrue(model.retainedDoneHistoryFamily.isEmpty)
            XCTAssertNil(model.task(withID: root.id))
            model.applyEventForTest(.disconnected)
        }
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

    func testKanbanRevealWaitsForAPagedOnlyTask() throws {
        let model = model()
        let root = NavigatorTestFixture.task("historical", section: "landed")
        model.doneHistory = WorkDoneHistoryState(scope: model.doneHistoryScope,
            tasks: [root], rootIDs: [root.id], loaded: true)
        model.navigator.mode = .kanban
        let result = model.revealWorkCard(root.id, productID: root.productID)
        XCTAssertEqual(result, .deferred)
        XCTAssertEqual(model.pendingRevealScrollID, root.id)
        XCTAssertFalse(
            model.engine.doneRequests.selection(productID: "product", requestID: "reveal").expanded.contains("earlier"),
            "Kanban reveal must use a targeted runtime patch rather than full history"
        )
        let lookupID = try XCTUnwrap(model.revealLookup.requestID)
        if let treeReqID = model.boardReadFences["product"]?.trees.keys.first {
            model.applyEventForTest(.workTree(
                product: model.products[0], projects: [], tasks: [], chores: [], taskRuntimes: [],
                dependencies: [], ideas: [], requestId: treeReqID,
                doneMetadata: WorkDoneMetadata(selection: model.engine.doneRequests.current(productID: "product"))
            ))
        }
        model.applyEventForTest(.workRuntimePatch(
            productId: "product",
            cards: [WorkRuntimePatchCard(
                item: .chore(root),
                runtime: WorkTaskRuntime(workItemID: root.id, executionStatus: nil, runStatus: nil,
                                         executionID: nil, dispatchWaitReason: nil, dispatchWaitSince: nil)
            )],
            absent: [],
            isComplete: true,
            requestId: lookupID,
            revision: nil
        ))
        XCTAssertEqual(model.revealScrollTarget, root.id)
        XCTAssertTrue(model.engine.doneRequests.isPinned("earlier", productID: "product"))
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

    func testCompletedRootOfAVisibleRevisionStaysListedOffPageWithLandedCollapsed() {
        var root = NavigatorTestFixture.task("root", section: "needs_attention")
        root.status = "done"
        root.blockedReason = nil
        root.operatorQuestion = nil
        let revision = NavigatorTestFixture.task("revision", section: "needs_attention", rootID: root.id)
        let model = model([root, revision])
        model.navigator.collapsedByScope[model.navigatorScopeKey] = [.landed]
        model.updateDoneHistoryRequirement()
        XCTAssertTrue(model.engine.doneRequests.selection(productID: "product", requestID: "live").visibleRevisionRoots)
        let newer = NavigatorTestFixture.task("newer", section: "landed")
        model.doneHistory = WorkDoneHistoryState(scope: model.doneHistoryScope,
            tasks: [newer], rootIDs: [newer.id], loaded: true)
        model.invalidateWorkCache(.boardLayout)
        XCTAssertEqual(model.navigatorSections.first { $0.section == .needsAttention }?.rows.map(\.id), [root.id])
        model.applyEventForTest(.disconnected)
    }

    private func page(_ tasks: [WorkTask], root: String) -> WorkDoneHistoryPage {
        WorkDoneHistoryPage(productID: "product", rootIDs: tasks.isEmpty ? [] : [root], tasks: tasks,
                            runtimes: [], nextCursor: nil)
    }

    /// A completed family selected from a page the user has since left.
    private func modelWithPagedAwaySelection(collapsed: Bool) -> (ChatViewModel, WorkTask) {
        let model = model()
        let root = NavigatorTestFixture.task("root", section: "landed")
        model.doneHistory = WorkDoneHistoryState(scope: model.doneHistoryScope,
            tasks: [root], rootIDs: [root.id], loaded: true)
        model.selectNavigatorRoot(root.id)
        let other = NavigatorTestFixture.task("other", section: "landed")
        model.doneHistory.tasks = [other]
        model.doneHistory.rootIDs = [other.id]
        model.doneHistory.before = WorkDoneHistoryCursor(completedEpochS: 100, id: "newer")
        if collapsed { model.navigator.collapsedByScope[model.navigatorScopeKey] = [.landed] }
        model.invalidateWorkCache(.boardLayout)
        return (model, root)
    }

    func testSelectedFamilyPicksUpEditsAndArchiveWithoutMovingThePage() throws {
        for collapsed in [false, true] {
            let (model, root) = modelWithPagedAwaySelection(collapsed: collapsed)
            let before = model.doneHistory.before

            model.refreshDoneHistory()
            var edited = root
            edited.description = "Edited elsewhere"
            let editRequest = try XCTUnwrap(model.doneFamilyRefresh.requestID)
            model.receiveDoneHistory(page([edited], root: root.id), requestID: editRequest)
            XCTAssertEqual(model.navigatorSelectedTask?.description, "Edited elsewhere")
            XCTAssertNil(model.navigatorSelectionNotice?.range(of: "removed"))

            model.refreshDoneHistory()
            let archiveRequest = try XCTUnwrap(model.doneFamilyRefresh.requestID)
            model.receiveDoneHistory(page([], root: root.id), requestID: archiveRequest)
            XCTAssertNil(model.task(withID: root.id))
            XCTAssertTrue(model.navigatorSelectionNotice?.contains("removed") == true)
            XCTAssertEqual(model.doneHistory.before, before)
            XCTAssertNil(model.doneHistory.revealID)
            XCTAssertEqual(model.doneHistory.rootIDs, ["other"])
            model.applyEventForTest(.disconnected)
        }
    }

    func testRuntimeInvalidationRefetchesOnlyForLoadedCompletedCards() {
        let (model, root) = modelWithPagedAwaySelection(collapsed: true)
        func invalidate(_ ids: [String], _ invalidationClass: InvalidationClass) {
            model.applyEventForTest(.workInvalidated(topic: "work.product.product", productId: "product",
                itemIds: ids, invalidationClass: invalidationClass, reason: nil))
        }
        invalidate(["unrelated"], .runtime)
        XCTAssertNil(model.doneFamilyRefresh.requestID)
        XCTAssertFalse(model.doneHistory.refreshPending)
        invalidate([root.id], .runtime)
        XCTAssertNotNil(model.doneFamilyRefresh.requestID)
        XCTAssertTrue(model.doneHistory.refreshPending)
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
