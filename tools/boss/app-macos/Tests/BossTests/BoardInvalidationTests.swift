import AppKit
import Combine
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class BoardInvalidationTests: XCTestCase {
    func testLiveStatusUpdatesDoNotRebuildUnchangedTooltipButtons() async throws {
        let updates = StatusRowUpdates()
        var evaluations: [WorkCardStatus.Kind: Int] = [:]
        let host = NSHostingView(rootView: StatusRowProbe(updates: updates) { kind in
            evaluations[kind, default: 0] += 1
        })
        host.frame = NSRect(x: 0, y: 0, width: 300, height: 100)
        host.layoutSubtreeIfNeeded()
        try await Task.sleep(for: .milliseconds(100))
        let initial = evaluations
        XCTAssertGreaterThan(initial[.ci, default: 0], 0)
        try await Task.sleep(for: .seconds(1))
        host.layoutSubtreeIfNeeded()
        XCTAssertEqual(evaluations, initial, "Idle tooltips must not rebuild")
        let start = ProcessInfo.processInfo.systemUptime
        for tick in 0..<10 {
            updates.statuses[1].summary = "Worker: update \(tick)"
            try await Task.sleep(for: .milliseconds(100))
            host.layoutSubtreeIfNeeded()
        }
        let seconds = ProcessInfo.processInfo.systemUptime - start
        let unchanged = evaluations[.ci, default: 0] - initial[.ci, default: 0]
        let changed = evaluations[.worker, default: 0] - initial[.worker, default: 0]
        print("TOOLTIP_BUTTONS updates=10 seconds=\(seconds) unchanged=\(unchanged) changed=\(changed)")
        XCTAssertEqual(unchanged, 0, "A live worker update must not rebuild the unchanged CI tooltip button")
        XCTAssertGreaterThanOrEqual(changed, 10, "The changed status must still render every update")
        let beforeCIChange = evaluations[.ci, default: 0]
        updates.statuses[0].summary = "CI: running"
        try await Task.sleep(for: .milliseconds(100))
        host.layoutSubtreeIfNeeded()
        XCTAssertGreaterThan(evaluations[.ci, default: 0], beforeCIChange,
            "The tooltip must update when its own status changes")
    }

    func testSharedModelUpdatesReachConsumersWithoutInvalidatingTheAppOwner() async throws {
        let model = makeModel()
        let counts = AppModelRenderCounts()
        let host = NSHostingView(rootView: AppModelOwnerProbe(models: BossAppModels(chat: model), counts: counts))
        host.frame = NSRect(x: 0, y: 0, width: 300, height: 100)
        host.layoutSubtreeIfNeeded()
        let roots = counts.ownerBodies
        XCTAssertGreaterThan(roots, 0)
        for tick in 0..<10 {
            model.workErrorMessage = "Notice \(tick)"
            try await Task.sleep(for: .milliseconds(20))
            host.layoutSubtreeIfNeeded()
            XCTAssertEqual(counts.notice, "Notice \(tick)", "Leaf observation must remain live")
        }
        XCTAssertEqual(counts.ownerBodies, roots, "Shared model updates must not invalidate the app owner")
    }

    func testUnchangedCardRetainsItsMountedViewAcrossBoardSnapshots() async throws {
        let model = makeModel()
        model.choresByProductID["product"]?[0].priority = "high"
        model.choresByProductID["product"]?[0].effortLevel = "medium"
        let first = try XCTUnwrap(model.choresByProductID["product"]?.first)
        let product = try XCTUnwrap(model.products.first)
        let host = NSHostingView(rootView: WorkBoardView(model: model, style: .classic))
        host.frame = NSRect(x: 0, y: 0, width: 1600, height: 800)
        host.layoutSubtreeIfNeeded()
        let original = try XCTUnwrap(model.boardDiagnostics.viewport(for: first.id))
        for tick in 0..<10 {
            var second = makeTask("second")
            second.name = "Second card update \(tick)"
            var rows = [first, second]
            // Change membership as well as a sibling's payload, so the board
            // really recomputes its layout while retaining the unchanged card.
            if tick.isMultiple(of: 2) { rows.append(makeTask("third")) }
            model.applyEventForTest(.workTree(product: product, projects: [], tasks: [], chores: rows,
                taskRuntimes: [], dependencies: [], ideas: []))
            model.presentationUpdates.flush()
            try await Task.sleep(for: .milliseconds(20))
            host.layoutSubtreeIfNeeded()
            XCTAssertTrue(model.boardDiagnostics.viewport(for: first.id) === original,
                "A sibling update must not replace the unchanged card's mounted AppKit view")
        }
    }

    func testUnrelatedUpdatesDoNotRebuildCardSnapshots() {
        let model = ChatViewModel(socketPath: "/tmp/boss-board-observation-\(UUID().uuidString).sock")
        let tasks = (0..<20).map { (index: Int) in
            WorkTask(id: "card-\(index)", productID: "product", projectID: nil,
                kind: "chore", name: "Card \(index)", description: "", status: "todo",
                priority: "medium", ordinal: index, prURL: nil, deletedAt: nil,
                createdAt: "", updatedAt: "")
        }
        model.choresByProductID = ["product": tasks]
        let host = NSHostingView(rootView: WorkBoardSectionItemsView(
            items: tasks, column: .backlog, boardStyle: .classic,
            model: model))
        host.frame = NSRect(x: 0, y: 0, width: 300, height: 6000)
        host.layoutSubtreeIfNeeded()
        let before = UIUpdateCounters.shared.currentCounts().cardSnapshotBuilds
        for index in 0..<10 {
            model.workErrorMessage = "Connection notice \(index)"
            model.presentationUpdates.flush()
            host.layoutSubtreeIfNeeded()
        }
        let builds = UIUpdateCounters.shared.currentCounts().cardSnapshotBuilds - before
        print("BOARD_INVALIDATION notices=10 cards=20 snapshot_builds=\(builds)")
        XCTAssertGreaterThan(before, 0, "The fixture must mount real cards")
        XCTAssertEqual(builds, 0)
    }

    func testOneTaskChangePublishesOnlyItsRowAndPreservesLayout() {
        let model = makeModel()
        let first = WorkCardRenderState(model: model, id: "first", column: .backlog, style: .classic)
        let second = WorkCardRenderState(model: model, id: "second", column: .backlog, style: .classic)
        let layout = WorkPresentationValue(updates: model.presentationUpdates) { WorkBoardLayout(model: model) }
        let sidebar = WorkPresentationValue(updates: model.presentationUpdates) { WorkSidebarSnapshot(model: model) }
        var rowChanges = [0, 0]
        var layoutChanges = 0
        var sidebarChanges = 0
        let subscriptions = [
            first.objectWillChange.sink { rowChanges[0] += 1 },
            second.objectWillChange.sink { rowChanges[1] += 1 },
            layout.objectWillChange.sink { layoutChanges += 1 },
            sidebar.objectWillChange.sink { sidebarChanges += 1 },
        ]
        model.choresByProductID["product"]?[0].name = "Renamed card"
        model.presentationUpdates.flush()
        XCTAssertEqual(rowChanges, [1, 0])
        XCTAssertEqual(layoutChanges, 0)
        XCTAssertEqual(sidebarChanges, 0)
        XCTAssertEqual(first.value?.task.name, "Renamed card")
        withExtendedLifetime(subscriptions) {}
    }

    func testBurstPublishesFinalValueOnceAndDoesNotLoseTrailingUpdate() {
        let model = makeModel()
        let row = WorkCardRenderState(model: model, id: "first", column: .backlog, style: .classic)
        var changes = 0
        let subscription = row.objectWillChange.sink { changes += 1 }
        for index in 0..<100 { model.choresByProductID["product"]?[0].name = "Name \(index)" }
        XCTAssertEqual(changes, 0)
        model.presentationUpdates.flush()
        XCTAssertEqual(changes, 1)
        XCTAssertEqual(row.value?.task.name, "Name 99")
        model.choresByProductID["product"]?[0].name = "Final name"
        model.presentationUpdates.flush()
        XCTAssertEqual(changes, 2)
        XCTAssertEqual(row.value?.task.name, "Final name")
        withExtendedLifetime(subscription) {}
    }

    func testFrameTimerDeliversTheFinalStateWithoutManualFlush() async {
        let model = makeModel()
        let row = WorkCardRenderState(model: model, id: "first", column: .backlog, style: .classic)
        let delivered = expectation(description: "Frame timer delivers last task state")
        let subscription = row.$value.dropFirst().sink { value in
            if value?.task.name == "Last value" { delivered.fulfill() }
        }
        model.choresByProductID["product"]?[0].name = "Intermediate value"
        model.choresByProductID["product"]?[0].name = "Last value"
        await fulfillment(of: [delivered], timeout: 5)
        XCTAssertEqual(row.value?.task.name, "Last value")
        withExtendedLifetime(subscription) {}
    }

    func testCountCacheChangesForTaskAndProjectParking() {
        let model = makeModel()
        XCTAssertEqual(model.unblockedChoreCount, 2)
        XCTAssertNotNil(model.cachedSidebarCounts)
        model.choresByProductID["product"]?[0].status = "blocked"
        model.choresByProductID["product"]?[0].blockedReason = "dependency"
        XCTAssertEqual(model.unblockedChoreCount, 1)
        XCTAssertEqual(model.blockedChoreCount, 1)
        let task = makeTask("project-task", projectID: "project")
        model.tasksByProjectID = ["project": [task]]
        var project = WorkProject(id: "project", productID: "product", name: "Project", slug: "project",
            description: "", goal: "", status: "active", priority: "medium", createdAt: "", updatedAt: "")
        model.projectsByProductID = ["product": [project]]
        XCTAssertEqual(model.unblockedTaskCount(forProjectID: project.id), 1)
        project.parkedAt = "100"
        model.projectsByProductID = ["product": [project]]
        XCTAssertEqual(model.unblockedTaskCount(forProjectID: project.id), 0)
        XCTAssertEqual(model.parkedTaskCount(forProjectID: project.id), 1)
        model.tasksByProjectID[project.id]?[0].status = "done"
        XCTAssertEqual(model.parkedTaskCount(forProjectID: project.id), 0)
    }

    func testSelectionAndGuideRequestReachRowsWithoutChangingLayout() {
        let model = makeModel()
        let row = WorkCardRenderState(model: model, id: "first", column: .backlog, style: .classic)
        model.selectedWorkCardID = "first"
        model.navigator.mode = .kanban
        model.presentationUpdates.flush()
        XCTAssertEqual(row.value?.snapshot.isSelected, true)
        model.retryingReviewGuideRootTaskIDs.insert("first")
        model.presentationUpdates.flush()
        XCTAssertEqual(row.value?.snapshot.reviewGuidePresentation?.kind, .generating)
        model.revisionComposerTaskID = "first"
        model.presentationUpdates.flush()
        XCTAssertEqual(row.value?.revisionComposerPresented, true)
        row.updateStyle(.minimal, model: model, id: "first", column: .backlog)
        XCTAssertEqual(row.value?.snapshot.boardStyle, .minimal)
        model.choresByProductID.removeAll()
        model.presentationUpdates.flush()
        XCTAssertNil(row.value)
    }

    func testTwentyWorkersOnlyRefreshTheChangedWorkerCard() {
        let model = makeModel()
        let tasks = (0..<20).map { index in
            var task = makeTask("worker-card-\(index)")
            task.status = "active"
            return task
        }
        model.choresByProductID = ["product": tasks]
        model.taskRuntimesByID = Dictionary(uniqueKeysWithValues: tasks.map {
            ($0.id, WorkTaskRuntime(workItemID: $0.id, executionStatus: "running", runStatus: "running",
                executionID: $0.id, dispatchRetryAt: nil, dispatchWaitReason: nil, dispatchWaitSince: nil))
        })
        func worker(index: Int, status: String) -> WorkerLiveState {
            WorkerLiveState(slotId: index + 1, runId: tasks[index].id, model: "fixture", shellPid: 0,
                lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil, activity: .working,
                liveStatus: status, liveStatusAt: nil, recoveryStatus: nil, tmuxHosted: true)
        }
        var workers = tasks.indices.map { worker(index: $0, status: "Working") }
        model.liveWorkerStates.update(states: workers)
        let rows = tasks.map { WorkCardRenderState(model: model, id: $0.id, column: .doing, style: .classic) }
        var layoutReads = 0
        var sidebarReads = 0
        let layout = WorkPresentationValue(updates: model.presentationUpdates) {
            layoutReads += 1
            return WorkBoardLayout(model: model)
        }
        let sidebar = WorkPresentationValue(updates: model.presentationUpdates) {
            sidebarReads += 1
            return WorkSidebarSnapshot(model: model)
        }
        var layoutChanges = 0
        var sidebarChanges = 0
        var rowChanges = 0
        let subscriptions = rows.map { $0.objectWillChange.sink { rowChanges += 1 } } + [
            layout.objectWillChange.sink { layoutChanges += 1 },
            sidebar.objectWillChange.sink { sidebarChanges += 1 },
        ]
        let before = UIUpdateCounters.shared.currentCounts().cardSnapshotBuilds
        for tick in 0..<100 {
            workers[0] = worker(index: 0, status: "Working step \(tick)")
            model.liveWorkerStates.update(states: workers)
            model.presentationUpdates.flush()
        }
        let builds = UIUpdateCounters.shared.currentCounts().cardSnapshotBuilds - before
        print("BOARD_WORKERS workers=20 ticks=100 snapshot_builds=\(builds) row_updates=\(rowChanges) layout_updates=\(layoutChanges) sidebar_updates=\(sidebarChanges)")
        XCTAssertEqual(builds, 100)
        XCTAssertEqual(rowChanges, 100)
        XCTAssertEqual(layoutChanges, 0)
        XCTAssertEqual(sidebarChanges, 0)
        XCTAssertEqual(layoutReads, 1, "Live-only ticks must not even rederive layout")
        XCTAssertEqual(sidebarReads, 1, "Live-only ticks must not even rederive sidebar")
        withExtendedLifetime(subscriptions) {}
    }

    func testEveryCardInputRepublishesItsRow() {
        let model = makeModel()
        let row = WorkCardRenderState(model: model, id: "first", column: .backlog, style: .classic)
        var changes = 0
        let subscription = row.objectWillChange.sink { changes += 1 }
        let mutations: [(String, () -> Void)] = [
            ("selectedWorkCardID", { model.selectedWorkCardID = "first" }),
            ("depFrontierHighlightIDs", { model.depFrontierHighlightIDs = ["first"] }),
            ("revealHighlightID", { model.revealHighlightID = "first" }),
            ("mergingWhenReadyIDs", { model.mergingWhenReadyIDs = ["first"] }),
            ("revisionComposerTaskID", { model.revisionComposerTaskID = "first" }),
        ]
        for (name, mutate) in mutations {
            let before = changes
            mutate()
            model.presentationUpdates.flush()
            XCTAssertEqual(changes, before + 1, "\(name) must republish the card row")
        }
        withExtendedLifetime(subscription) {}
    }

    private func makeModel() -> ChatViewModel {
        let model = ChatViewModel(socketPath: "/tmp/boss-board-observation-\(UUID().uuidString).sock")
        model.products = [WorkProduct(id: "product", name: "Product", slug: "product", description: "",
            repoRemoteURL: nil, status: "active", createdAt: "", updatedAt: "")]
        model.selectedWorkProductID = "product"
        model.choresByProductID = ["product": [makeTask("first"), makeTask("second")]]
        return model
    }

    private func makeTask(_ id: String, projectID: String? = nil) -> WorkTask {
        WorkTask(id: id, productID: "product", projectID: projectID, kind: "chore", name: id,
            description: "", status: "todo", priority: "medium", ordinal: nil,
            prURL: nil, deletedAt: nil, createdAt: "", updatedAt: "")
    }
}

private final class StatusRowUpdates: ObservableObject {
    @Published var statuses = [
        WorkCardStatus(id: .ci, tone: .good, symbol: "checkmark.circle", summary: "CI: passed"),
        WorkCardStatus(id: .worker, tone: .progress, symbol: "person", summary: "Worker: running"),
    ]
}

private struct StatusRowProbe: View {
    @ObservedObject var updates: StatusRowUpdates
    let didEvaluate: (WorkCardStatus.Kind) -> Void

    var body: some View {
        WorkBoardCardStatusRow(statuses: updates.statuses, didEvaluateStatus: didEvaluate)
    }
}

private final class AppModelRenderCounts {
    var ownerBodies = 0
    var notice: String?
}

private struct AppModelOwnerProbe: View {
    @ObservedObject var models: BossAppModels
    let counts: AppModelRenderCounts

    var body: some View {
        let _ = { counts.ownerBodies += 1 }()
        AppModelConsumerProbe(counts: counts).environmentObject(models.chat)
    }
}

private struct AppModelConsumerProbe: View {
    @EnvironmentObject private var model: ChatViewModel
    let counts: AppModelRenderCounts

    var body: some View {
        let _ = { counts.notice = model.workErrorMessage }()
        Text(model.workErrorMessage ?? "No notice")
    }
}

@MainActor
final class LazyDoneSectionsTests: XCTestCase {
    private var saved: [String: Any] = [:]
    private let ids = ["today", "yesterday", "last-week", "earlier", "merging"]

    override func setUp() {
        super.setUp()
        for id in ids {
            let key = WorkBoardSectionCollapse.storageKey(sectionID: "done-\(id)")
            saved[key] = BossDefaults.store.object(forKey: key)
            BossDefaults.store.removeObject(forKey: key)
        }
    }

    override func tearDown() {
        for id in ids {
            let key = WorkBoardSectionCollapse.storageKey(sectionID: "done-\(id)")
            if let value = saved[key] { BossDefaults.store.set(value, forKey: key) }
            else { BossDefaults.store.removeObject(forKey: key) }
        }
        saved = [:]
        super.tearDown()
    }

    func testEveryCollapsedBucketFetchesOnExpandAndDropsOnCollapse() throws {
        let model = makeModel()
        var requests: [[String: Any]] = []
        model.engine.simulateConnectedForTesting = true
        model.engine.outboundRecorder = { requests.append($0) }
        defer { model.engine.outboundRecorder = nil }
        for bucket in ["last-week", "earlier", "merging"] {
            let defaultExpanded = bucket == "merging"
            let key = WorkBoardSectionCollapse.storageKey(sectionID: "done-\(bucket)")
            let previous = BossDefaults.store.object(forKey: key)
            defer {
                if let previous { BossDefaults.store.set(previous, forKey: key) }
                else { BossDefaults.store.removeObject(forKey: key) }
            }
            BossDefaults.store.set(!defaultExpanded, forKey: key)
            model.doneExpansionChanged(sectionID: "done-\(bucket)", expanded: true)
            let expanded = try XCTUnwrap(requests.last?["done_sections"] as? [String: Any])
            XCTAssertTrue((expanded["expanded_buckets"] as? [String] ?? []).contains(bucket))
            let row = task(bucket, stamp: "1")
            apply(model, rows: [row], metadata: metadata(bucket, count: 1, expanded: true))
            XCTAssertNotNil(model.task(withID: row.id))
            BossDefaults.store.set(defaultExpanded, forKey: key)
            model.doneExpansionChanged(sectionID: "done-\(bucket)", expanded: false)
            let collapsed = try XCTUnwrap(requests.last?["done_sections"] as? [String: Any])
            XCTAssertFalse((collapsed["expanded_buckets"] as? [String] ?? []).contains(bucket))
            apply(model, rows: [], metadata: metadata(bucket, count: 1))
            XCTAssertNil(model.task(withID: row.id))
            XCTAssertEqual(model.workSections(in: .done).first?.count, 1)
            XCTAssertTrue(model.workSections(in: .done).first?.items.isEmpty == true)
        }
    }

    func testCollapsedMergingCountsRespectBlockedAndParkedFilters() throws {
        let model = makeModel()
        var wire = summaryWire("merging", count: 5)
        wire["blocked_counts"] = ["chore_count": 2, "product_task_count": 1,
                                  "parked_product_count": 1, "parked_chore_count": 1]
        let summary = try XCTUnwrap(WorkDoneSummary(wire))
        model.showBlockedOnly = true
        XCTAssertEqual(model.visibleDoneCount(summary), 2)
        model.showParked = true
        XCTAssertEqual(model.visibleDoneCount(summary), 3)
        model.includeChores = false
        XCTAssertEqual(model.visibleDoneCount(summary), 1)
        model.showParked = false
        XCTAssertEqual(model.visibleDoneCount(summary), 1)
    }

    func testCollapsedMergingRetainsScopedQueueWarning() throws {
        let model = makeModel()
        var wire = summaryWire("merging", count: 1)
        wire["queue_notices"] = ["queued": ["chore": true, "parked": false,
                                          "section_order": 2, "queue_state": "paused"]]
        let summary = try XCTUnwrap(WorkDoneSummary(wire))
        apply(model, rows: [], metadata: WorkDoneMetadata(selection: WorkDoneSelection(), summaries: [summary]))
        XCTAssertEqual(model.workSections(in: .done).first?.queueBannerText, "Trunk queue paused")
        model.includeChores = false
        XCTAssertNil(model.visibleQueueBanner(summary))
        model.filterToChoresOnly = true
        XCTAssertEqual(model.visibleQueueBanner(summary), "Trunk queue paused")
    }

    func testCountOnlyDeltaDoesNotApplyOrRebucketCards() async throws {
        let model = makeModel()
        let client = EngineClient(socketPath: "/tmp/boss-done-decode-\(UUID().uuidString).sock")
        let initial = expectation(description: "initial tree")
        client.onEvent = { event in
            if case .workTree = event { model.applyEventForTest(event); initial.fulfill() }
        }
        let selection = WorkDoneSelection()
        _ = client.doneRequests.selection(productID: "product", requestID: "initial")
        let today = Int64(Date().timeIntervalSince1970)
        let tree: [String: Any] = [
            "product": productWire, "tasks": [], "chores": [taskWire("today", stamp: String(today))],
            "done_sections": [summaryWire("today", count: 1, expanded: true),
                              summaryWire("earlier", count: 2700), summaryWire("last-week", count: 125)],
            "dependency_refs": []
        ]
        model.noteWorkTreeRequested(productID: "product", requestID: "initial")
        try consume(client, requestID: "initial", update: ["product_id": "product", "sequence": 1, "changes": tree])
        await fulfillment(of: [initial], timeout: 3)
        _ = model.workSections(in: .done)
        let builds = model.doneSectionCache.rebuildCount
        let applies = UIUpdateCounters.shared.currentCounts().applyWorkTree
        let changed = expectation(description: "count delta")
        client.onEvent = { event in
            if case .workTree = event { model.applyEventForTest(event); changed.fulfill() }
        }
        _ = client.doneRequests.selection(productID: "product", requestID: "delta")
        model.noteWorkTreeRequested(productID: "product", requestID: "delta")
        model.workErrorMessage = "Transient error"
        try consume(client, requestID: "delta", update: [
            "product_id": "product", "sequence": 2, "base_sequence": 1,
            "changes": ["done_sections": ["upserts": [summaryWire("earlier", count: 2701), summaryWire("last-week", count: 124)]]]
        ])
        await fulfillment(of: [changed], timeout: 3)
        XCTAssertNil(model.workErrorMessage)
        let sections = model.workSections(in: .done)
        XCTAssertEqual(sections.first { $0.id == "done-earlier" }?.count, 2701)
        XCTAssertEqual(sections.first { $0.id == "done-last-week" }?.count, 124)
        XCTAssertEqual(model.task(withID: "today")?.name, "today")
        XCTAssertEqual(model.doneSectionCache.rebuildCount, builds)
        XCTAssertEqual(UIUpdateCounters.shared.currentCounts().applyWorkTree, applies)
        XCTAssertEqual(model.doneMetadataByProductID["product"]?.selection?.buckets, selection.buckets)
    }

    func testDependencyReferencesAndParkedSidebarCountsSurviveOmission() throws {
        let model = makeModel()
        let live = task("live", stamp: "1", status: "todo")
        var hidden = task("hidden", stamp: "1")
        hidden.name = "Historical prerequisite"
        var merging = summaryWire("merging", count: 5)
        merging["chore_count"] = 3
        merging["product_task_count"] = 2
        merging["parked_product_count"] = 3
        merging["parked_chore_count"] = 2
        let metadata = WorkDoneMetadata(selection: WorkDoneSelection(), summaries: [try XCTUnwrap(WorkDoneSummary(merging))], references: [hidden])
        model.applyEventForTest(.workTree(product: product, projects: [], tasks: [], chores: [live], taskRuntimes: [],
            dependencies: [WorkItemDependency(dependentID: live.id, prerequisiteID: hidden.id, relation: "blocks")],
            ideas: [], doneMetadata: metadata))
        XCTAssertEqual(model.dependencyPrereqs(for: live.id).first?.title, hidden.name)
        XCTAssertTrue(model.gatingPrereqs(for: live.id).isEmpty)
        XCTAssertNil(model.task(withID: hidden.id), "compact references must never masquerade as full cards")
        XCTAssertEqual(model.sidebarCounts.products["product"]?.parked, 3)
        XCTAssertEqual(model.visibleDoneCount(metadata.summaries[0]), 2)
        model.includeChores = false
        XCTAssertEqual(model.visibleDoneCount(metadata.summaries[0]), 1)
    }

    func testRevealFetchesHistoryThenRetainsOnlyTargetBucketWithoutSavingPreference() throws {
        let model = makeModel()
        apply(model, rows: [], metadata: metadata("earlier", count: 1))
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        var requests: [[String: Any]] = []
        model.engine.outboundRecorder = { requests.append($0) }
        defer { model.applyEventForTest(.disconnected); model.engine.outboundRecorder = nil }
        XCTAssertEqual(model.revealWorkCard("old", productID: "product"), .deferred)
        XCTAssertFalse(
            requests.contains { req in
                guard req["type"] as? String == "get_work_tree",
                      let sel = req["done_sections"] as? [String: Any],
                      let expanded = sel["expanded_buckets"] as? [String] else { return false }
                return expanded.contains("earlier") || expanded.contains("last-week")
            },
            "reveal must not expand full history up front"
        )
        let patchReq = try XCTUnwrap(requests.first { $0["type"] as? String == "get_work_runtime_patch" })
        XCTAssertEqual(patchReq["item_ids"] as? [String], ["old"])
        let lookupID = try XCTUnwrap(model.revealLookup.requestID)
        let oldCard = task("old", stamp: "1")
        model.applyEventForTest(.workRuntimePatch(
            productId: "product",
            cards: [WorkRuntimePatchCard(item: .chore(oldCard), runtime: runtime("old"))],
            absent: [],
            isComplete: true,
            requestId: lookupID,
            revision: nil
        ))
        XCTAssertTrue(model.engine.doneRequests.isPinned("earlier", productID: "product"))
        XCTAssertFalse(WorkBoardSectionCollapse.isExpanded(sectionID: "done-earlier", defaultExpanded: false))
        XCTAssertEqual(model.workSections(in: .done).first?.expandedOverride, true)
        XCTAssertEqual(model.revealScrollTarget, "old")
        let next = model.engine.doneRequests.selection(productID: "product", requestID: "next")
        XCTAssertTrue(next.expanded.contains("earlier"))
        XCTAssertFalse(next.expanded.contains("last-week"))
    }

    func testSearchAndNavigatorPagingRestoreSelectiveReadsAndSupportLegacyRollback() {
        let model = makeModel()
        model.workSearchText = "12345"
        XCTAssertTrue(model.engine.doneRequests.selection(productID: "product", requestID: "search").expanded.contains("earlier"))
        var historical = task("historical", stamp: "1")
        historical.shortID = 12345
        apply(model, rows: [historical], metadata: metadata("earlier", count: 1, expanded: true))
        XCTAssertEqual(model.visibleWorkItems.map(\.id), [historical.id])
        model.workSearchText = ""
        XCTAssertFalse(model.engine.doneRequests.selection(productID: "product", requestID: "board").expanded.contains("earlier"))
        model.setWorkViewMode(.navigator)
        XCTAssertEqual(model.engine.doneRequests.selection(productID: "product", requestID: "paged-navigator").expanded, ["merging"])
        model.applyEventForTest(.featureFlagsList(flags: [
            FeatureFlag(name: "paged_done_history", description: "", category: "performance",
                        defaultEnabled: true, enabled: false, capabilityPresent: nil),
        ], experiments: []))
        XCTAssertTrue(model.engine.doneRequests.selection(productID: "product", requestID: "navigator").expanded.contains("earlier"))
        model.setWorkViewMode(.kanban)
        XCTAssertFalse(model.engine.doneRequests.selection(productID: "product", requestID: "kanban").expanded.contains("earlier"))
    }

    func testBoundariesAreContiguousAcrossDSTAndMatchWireAndClassification() throws {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = try XCTUnwrap(TimeZone(identifier: "America/Chicago"))
        calendar.firstWeekday = 1
        for stamp in ["2026-03-09T12:00:00Z", "2026-11-02T12:00:00Z"] {
            let now = try XCTUnwrap(WorkDoneSectionCache.parseDate(stamp))
            let selection = WorkDoneSelection(now: now, calendar: calendar)
            XCTAssertNil(selection.buckets.first?.end)
            XCTAssertNil(selection.buckets.last?.start)
            for (newer, older) in zip(selection.buckets, selection.buckets.dropFirst()) {
                XCTAssertEqual(newer.start, older.end)
                let boundary = try XCTUnwrap(newer.start)
                XCTAssertEqual(selection.bucket(for: boundary), newer.id)
                XCTAssertEqual(selection.bucket(for: boundary.addingTimeInterval(-1)), older.id)
                XCTAssertEqual(newer.wire["start_epoch_secs"] as? Int64, Int64(boundary.timeIntervalSince1970))
            }
            let yesterday = selection.buckets[1]
            XCTAssertNotEqual(yesterday.end!.timeIntervalSince(yesterday.start!), 86400)
        }
        for stamp in ["100", "1970-01-01T00:01:40Z", "1970-01-01 00:01:40.500", "1970-01-01T01:01:40.999+01:00"] {
            XCTAssertEqual(WorkDoneSectionCache.parseDate(stamp)?.timeIntervalSince1970, 100)
        }
    }

    func testLateExpansionResponseCannotUndoNewerCollapse() {
        let model = makeModel()
        model.engine.doneRequests.setFullHistory(true, productID: "product")
        let expanded = model.engine.doneRequests.selection(productID: "product", requestID: "expand")
        model.engine.doneRequests.setFullHistory(false, productID: "product")
        _ = model.engine.doneRequests.selection(productID: "product", requestID: "collapse")
        XCTAssertFalse(model.acceptDoneSelection(WorkDoneMetadata(selection: expanded), productID: "product"))
    }

    func testRenamingOneDoneCardDoesNotReclassifyOrResortUnchangedCards() {
        let cache = WorkDoneSectionCache()
        let selection = WorkDoneSelection()
        var rows = [task("old", stamp: "1"), task("new", stamp: "2")]
        _ = cache.sections(items: rows, selection: selection)
        let classified = cache.classificationCount, sorted = cache.sortCount
        rows[0].name = "Renamed"
        let sections = cache.sections(items: rows, selection: selection)
        XCTAssertEqual(cache.classificationCount, classified)
        XCTAssertEqual(cache.sortCount, sorted)
        XCTAssertEqual(sections.first?.items.last?.name, "Renamed")
        rows[0].completedAt = "3"
        XCTAssertEqual(cache.sections(items: rows, selection: selection).first?.items.first?.id, "old")
        XCTAssertEqual(cache.classificationCount, classified + 1)
        XCTAssertEqual(cache.sortCount, sorted + 1)
    }

    func testRepositoryHistoryResponseKeepsCardsOmitted() async throws {
        let model = makeModel()
        apply(model, rows: [], metadata: metadata("earlier", count: 1))
        let client = EngineClient(socketPath: "/tmp/boss-repos-\(UUID().uuidString).sock")
        let done = expectation(description: "repository history")
        client.onEvent = { event in
            if case .workTree = event { model.applyEventForTest(event); done.fulfill() }
        }
        _ = client.doneRequests.selection(productID: "product", requestID: "repos", repositoryHistory: true)
        var old = taskWire("old", stamp: "1")
        old["repo_remote_url"] = "git@example.com:org/historical.git"
        let data = try JSONSerialization.data(withJSONObject: ["request_id": "repos", "payload": [
            "type": "work_tree", "product": productWire, "chores": [old]
        ]])
        client.consumeLineForTesting(try XCTUnwrap(String(data: data, encoding: .utf8)))
        await fulfillment(of: [done], timeout: 3)
        XCTAssertNil(model.task(withID: "old"))
        XCTAssertEqual(model.knownReposForProduct("product"), ["git@example.com:org/historical.git"])
        XCTAssertEqual(model.recentRepoURLs(forProduct: "product"), ["git@example.com:org/historical.git"])
        XCTAssertEqual(model.workSections(in: .done).first?.count, 1)
    }

    func testSelectingAnOmittedPrerequisiteFetchesAndRevealsIt() throws {
        let model = makeModel()
        let hidden = task("hidden", stamp: "1")
        var data = metadata("earlier", count: 1)
        data.references = [hidden]
        apply(model, rows: [], metadata: data)
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        var requests: [[String: Any]] = []
        model.engine.outboundRecorder = { requests.append($0) }
        defer { model.applyEventForTest(.disconnected); model.engine.outboundRecorder = nil }
        model.selectWorkCard(hidden.id)
        XCTAssertEqual(model.pendingRevealScrollID, hidden.id)
        let patchReq = try XCTUnwrap(requests.first { $0["type"] as? String == "get_work_runtime_patch" })
        XCTAssertEqual(patchReq["item_ids"] as? [String], [hidden.id])
        let lookupID = try XCTUnwrap(model.revealLookup.requestID)
        model.applyEventForTest(.workRuntimePatch(
            productId: "product",
            cards: [WorkRuntimePatchCard(item: .chore(hidden), runtime: runtime(hidden.id))],
            absent: [],
            isComplete: true,
            requestId: lookupID,
            revision: nil
        ))
        XCTAssertEqual(model.revealScrollTarget, hidden.id)
        XCTAssertTrue(model.engine.doneRequests.isPinned("earlier", productID: "product"))
    }

    func testHiddenRuntimeInvalidationAndMutationDoNotReinsertCards() {
        let model = makeModel()
        apply(model, rows: [], metadata: metadata("earlier", count: 1))
        model.engine.simulateConnectedForTesting = true
        var requests: [[String: Any]] = []
        model.engine.outboundRecorder = { requests.append($0) }
        defer { model.applyEventForTest(.disconnected); model.engine.outboundRecorder = nil }
        model.requestRuntimePatch(productID: "product", itemIDs: ["hidden"])
        XCTAssertTrue(requests.isEmpty)
        model.handleUpdatedWorkItem(.chore(task("hidden", stamp: "1")))
        XCTAssertNil(model.task(withID: "hidden"))
    }

    func testMissingRevealTargetDoesNotLeaveFullHistoryEnabled() throws {
        let model = makeModel()
        apply(model, rows: [], metadata: metadata("earlier", count: 0))
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        defer { model.applyEventForTest(.disconnected) }
        var result: EngineRevealResult?
        model.revealWorkCard("missing", productID: "product") { result = $0 }
        XCTAssertFalse(model.engine.doneRequests.selection(productID: "product", requestID: "during").expanded.contains("earlier"))
        let lookupID = try XCTUnwrap(model.revealLookup.requestID)
        model.applyEventForTest(.workRuntimePatch(
            productId: "product",
            cards: [],
            absent: ["missing"],
            isComplete: true,
            requestId: lookupID,
            revision: nil
        ))
        guard case .failure(.internalFailure(let reason)) = result else {
            return XCTFail("missing target must fail fast once runtime patch confirms absence")
        }
        XCTAssertTrue(reason.contains("deleted or archived"))
        XCTAssertTrue(model.doneRevealTargets.isEmpty)
        XCTAssertTrue(model.revealHistoryProducts.isEmpty)
        XCTAssertFalse(model.engine.doneRequests.selection(productID: "product", requestID: "after").expanded.contains("earlier"))
    }

    func testRejectedTreeThenCountOnlyDeltaForcesFullRefetchWithoutDroppingRows() async throws {
        let model = makeModel()
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        var requests: [[String: Any]] = []
        model.engine.outboundRecorder = { requests.append($0) }
        defer { model.applyEventForTest(.disconnected); model.engine.outboundRecorder = nil }

        // Advance the revision fence so sequence 1 (revision 1) is rejected by acceptWorkTree.
        model.noteBoardRevision(5, productID: "product")
        let client = EngineClient(socketPath: "/tmp/boss-reject-delta-\(UUID().uuidString).sock")
        let firstReply = expectation(description: "rejected snapshot")
        client.onEvent = { event in
            if case .workTree = event { model.applyEventForTest(event); firstReply.fulfill() }
        }
        _ = client.doneRequests.selection(productID: "product", requestID: "stale")
        model.noteWorkTreeRequested(productID: "product", requestID: "stale")
        let today = Int64(Date().timeIntervalSince1970)
        let tree: [String: Any] = [
            "product": productWire, "tasks": [], "chores": [taskWire("today", stamp: String(today))],
            "done_sections": [summaryWire("today", count: 1, expanded: true), summaryWire("earlier", count: 10)],
            "dependency_refs": []
        ]
        let staleData = try JSONSerialization.data(withJSONObject: [
            "request_id": "stale", "revision": 1,
            "payload": ["type": "work_tree_update", "update": ["product_id": "product", "sequence": 1, "changes": tree]]
        ])
        client.consumeLineForTesting(try XCTUnwrap(String(data: staleData, encoding: .utf8)))
        await fulfillment(of: [firstReply], timeout: 3)
        XCTAssertNil(model.task(withID: "today"))
        let settled = await model.waitForRefetchBurstsForTest()
        XCTAssertTrue(settled)
        XCTAssertTrue(requests.contains { $0["type"] as? String == "get_work_tree" && ($0["delta"] as? Bool) == true })
        XCTAssertFalse(requests.contains { $0["type"] as? String == "get_work_tree" && ($0["delta"] as? Bool) == false })

        // Now deliver an empty delta based on the rejected sequence 1 with a fresh revision.
        requests.removeAll()
        let secondReply = expectation(description: "empty delta on unapplied base")
        client.onEvent = { event in
            if case .workTree = event { model.applyEventForTest(event); secondReply.fulfill() }
        }
        _ = client.doneRequests.selection(productID: "product", requestID: "delta")
        model.noteWorkTreeRequested(productID: "product", requestID: "delta")
        let deltaData = try JSONSerialization.data(withJSONObject: [
            "request_id": "delta", "revision": 5,
            "payload": ["type": "work_tree_update", "update": [
                "product_id": "product", "sequence": 2, "base_sequence": 1, "changes": [:]
            ]]
        ])
        client.consumeLineForTesting(try XCTUnwrap(String(data: deltaData, encoding: .utf8)))
        await fulfillment(of: [secondReply], timeout: 3)
        XCTAssertFalse(model.boardLoad.isLoaded("product"), "Must not mark cold-start loaded on unapplied base")
        XCTAssertTrue(requests.contains { $0["type"] as? String == "get_work_tree" && ($0["delta"] as? Bool) == false })
    }

    func testStaleRejectedTreesDoNotAmplifyDeltaFalseRefetchStorm() async throws {
        // Default ON: stale rejected snapshots with another read in flight
        // must not fire immediate delta=false reloads; when the last read is
        // rejected, recovery coalesces into a single delta=true request.
        let model = makeModel()
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        var requests: [[String: Any]] = []
        model.engine.outboundRecorder = { requests.append($0) }
        defer { model.applyEventForTest(.disconnected); model.engine.outboundRecorder = nil }

        model.noteWorkTreeRequested(productID: "product", requestID: "req-1")
        model.noteWorkTreeRequested(productID: "product", requestID: "req-2")
        model.noteWorkTreeRequested(productID: "product", requestID: "req-3")
        // Concurrent work_item_updated advances fence.revision past all three reads.
        model.noteBoardRevision(10, productID: "product")
        requests.removeAll()

        XCTAssertFalse(model.acceptWorkTree(productID: "product", requestID: "req-1", revision: 7))
        XCTAssertFalse(model.acceptWorkTree(productID: "product", requestID: "req-2", revision: 8))
        XCTAssertTrue(requests.isEmpty, "Must not enqueue replacement fetches while reads remain in flight")
        XCTAssertFalse(model.acceptWorkTree(productID: "product", requestID: "req-3", revision: 9))
        XCTAssertTrue(requests.isEmpty, "Replacement fetch must be coalesced instead of immediate delta=false")

        let settled = await model.waitForRefetchBurstsForTest()
        XCTAssertTrue(settled)
        let treeRequests = requests.filter { $0["type"] as? String == "get_work_tree" }
        XCTAssertEqual(treeRequests.count, 1)
        XCTAssertEqual(treeRequests.first?["delta"] as? Bool, true)

        // With the kill switch OFF, the legacy immediate delta=false refetch returns.
        model.featureFlags = [
            FeatureFlag(
                name: ChatViewModel.coalesceRejectedWorkTreeRefetchFlag,
                description: "test",
                category: "board",
                defaultEnabled: true,
                enabled: false,
                capabilityPresent: true
            ),
        ]
        requests.removeAll()
        model.noteWorkTreeRequested(productID: "product", requestID: "req-4")
        model.noteWorkTreeRequested(productID: "product", requestID: "req-5")
        XCTAssertFalse(model.acceptWorkTree(productID: "product", requestID: "req-4", revision: 9))
        let legacyRequests = requests.filter { $0["type"] as? String == "get_work_tree" }
        XCTAssertEqual(legacyRequests.count, 1)
        XCTAssertEqual(legacyRequests.first?["delta"] as? Bool, false)
    }

    func testCollapsedMergingRuntimeInvalidationRefreshesQueueWarning() async throws {
        let model = makeModel()
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        model.refetchCoalescingPolicy = RefetchCoalescingPolicy(window: .zero, maxWait: .zero)
        let key = WorkBoardSectionCollapse.storageKey(sectionID: "done-merging")
        let previousCollapse = BossDefaults.store.object(forKey: key)
        BossDefaults.store.set(true, forKey: key) // collapsed (defaultExpanded is true)
        var requests: [[String: Any]] = []
        model.engine.outboundRecorder = { requests.append($0) }
        defer {
            if let previousCollapse { BossDefaults.store.set(previousCollapse, forKey: key) }
            else { BossDefaults.store.removeObject(forKey: key) }
            model.applyEventForTest(.disconnected)
            model.engine.outboundRecorder = nil
        }

        let client = EngineClient(socketPath: "/tmp/boss-merging-warning-\(UUID().uuidString).sock")
        let initial = expectation(description: "initial collapsed merging")
        client.onEvent = { event in
            if case .workTree = event { model.applyEventForTest(event); initial.fulfill() }
        }
        _ = client.doneRequests.selection(productID: "product", requestID: "init")
        model.noteWorkTreeRequested(productID: "product", requestID: "init")
        try consume(client, requestID: "init", update: [
            "product_id": "product", "sequence": 1,
            "changes": [
                "product": productWire, "tasks": [], "chores": [],
                "done_sections": [summaryWire("merging", count: 1, expanded: false)],
                "dependency_refs": []
            ]
        ])
        await fulfillment(of: [initial], timeout: 3)
        XCTAssertNil(model.workSections(in: .done).first?.queueBannerText)

        // Runtime invalidation for an omitted card while Merging is collapsed triggers selective tree read.
        model.requestRuntimePatch(productID: "product", itemIDs: ["hidden-merging"])
        try await Task.sleep(for: .milliseconds(50))
        let treeReq = try XCTUnwrap(requests.last { $0["type"] as? String == "get_work_tree" })
        let expandedBuckets = (treeReq["done_sections"] as? [String: Any])?["expanded_buckets"] as? [String] ?? []
        XCTAssertFalse(expandedBuckets.contains("merging"))

        // Engine responds with updated queue_notices (paused) in done_sections.
        var pausedSummary = summaryWire("merging", count: 1, expanded: false)
        pausedSummary["queue_notices"] = ["hidden-merging": ["chore": true, "parked": false, "section_order": 1, "queue_state": "paused"]]
        let paused = expectation(description: "paused delta")
        client.onEvent = { event in
            if case .workTree = event { model.applyEventForTest(event); paused.fulfill() }
        }
        let pausedID = try XCTUnwrap(model.boardReadFences["product"]?.trees.keys.first)
        _ = client.doneRequests.selection(productID: "product", requestID: pausedID)
        try consume(client, requestID: pausedID, update: [
            "product_id": "product", "sequence": 2, "base_sequence": 1,
            "changes": ["done_sections": ["upserts": [pausedSummary]]]
        ])
        await fulfillment(of: [paused], timeout: 3)
        XCTAssertEqual(model.workSections(in: .done).first?.queueBannerText, "Trunk queue paused")
        XCTAssertNil(model.task(withID: "hidden-merging"))

        // Queue resumes: runtime invalidation triggers selective tree read and clears banner.
        requests.removeAll()
        model.requestRuntimePatch(productID: "product", itemIDs: ["hidden-merging"])
        try await Task.sleep(for: .milliseconds(50))
        XCTAssertTrue(requests.contains { $0["type"] as? String == "get_work_tree" })
        let resumed = expectation(description: "resumed delta")
        client.onEvent = { event in
            if case .workTree = event { model.applyEventForTest(event); resumed.fulfill() }
        }
        let resumedID = try XCTUnwrap(model.boardReadFences["product"]?.trees.keys.first)
        _ = client.doneRequests.selection(productID: "product", requestID: resumedID)
        try consume(client, requestID: resumedID, update: [
            "product_id": "product", "sequence": 3, "base_sequence": 2,
            "changes": ["done_sections": ["upserts": [summaryWire("merging", count: 1, expanded: false)]]]
        ])
        await fulfillment(of: [resumed], timeout: 3)
        XCTAssertNil(model.workSections(in: .done).first?.queueBannerText)
    }

    func testRevealingLoadedCardDoesNotFetchFullHistoryAndPinsDoneBucket() throws {
        let model = makeModel()
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        let activeCard = task("active-card", stamp: "1", status: "active")
        let doneCard = task("done-card", stamp: "1", status: "done")
        apply(model, rows: [activeCard, doneCard], metadata: metadata("earlier", count: 1, expanded: true))
        var requests: [[String: Any]] = []
        model.engine.outboundRecorder = { requests.append($0) }
        defer { model.applyEventForTest(.disconnected); model.engine.outboundRecorder = nil }

        XCTAssertEqual(model.revealWorkCard(activeCard.id, productID: "product"), .revealed(cardID: activeCard.id))
        XCTAssertTrue(model.doneRevealTargets.isEmpty)
        XCTAssertTrue(model.revealHistoryProducts.isEmpty)
        let activeReq = try XCTUnwrap(requests.last { $0["type"] as? String == "get_work_tree" })
        let activeExpanded = (activeReq["done_sections"] as? [String: Any])?["expanded_buckets"] as? [String] ?? []
        XCTAssertFalse(activeExpanded.contains("earlier"))
        XCTAssertFalse(activeExpanded.contains("last-week"))

        requests.removeAll()
        XCTAssertEqual(model.revealWorkCard(doneCard.id, productID: "product"), .revealed(cardID: doneCard.id))
        XCTAssertTrue(model.doneRevealTargets.isEmpty)
        XCTAssertTrue(model.revealHistoryProducts.isEmpty)
        XCTAssertTrue(model.engine.doneRequests.isPinned("earlier", productID: "product"))
        let doneReq = try XCTUnwrap(requests.last { $0["type"] as? String == "get_work_tree" })
        let doneExpanded = (doneReq["done_sections"] as? [String: Any])?["expanded_buckets"] as? [String] ?? []
        XCTAssertTrue(doneExpanded.contains("earlier"))
        XCTAssertFalse(doneExpanded.contains("last-week"))
    }

    func testCrossProductRevealRefreshesCachedReviewCardFromFullHistory() throws {
        let model = makeModel()
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        apply(model, rows: [task("target", stamp: "1", status: "in_review")], metadata: metadata("earlier", count: 0))
        let other = WorkProduct(id: "other", name: "Other", slug: "other", description: "", repoRemoteURL: nil,
                                status: "active", createdAt: "1", updatedAt: "1")
        model.products.append(other)
        model.selectWorkProduct(other.id)
        XCTAssertEqual(model.task(withID: "target")?.status, "in_review", "the off-screen cache is stale")
        var requests: [[String: Any]] = []
        model.engine.outboundRecorder = { requests.append($0) }
        defer { model.applyEventForTest(.disconnected); model.engine.outboundRecorder = nil }

        // A selective read was already in flight while the cached card completed.
        var staleSelection = WorkDoneSelection()
        staleSelection.expanded.insert("last-week")
        var result: EngineRevealResult?
        XCTAssertEqual(model.revealWorkCard("target", productID: "product") { result = $0 }, .deferred)
        let treeReq = try XCTUnwrap(requests.last { $0["type"] as? String == "get_work_tree" })
        let expanded = try XCTUnwrap((treeReq["done_sections"] as? [String: Any])?["expanded_buckets"] as? [String])
        XCTAssertFalse(expanded.contains("earlier"), "cross-product reveal must stay selective")
        XCTAssertFalse(expanded.contains("last-week"), "cross-product reveal must not expand full history")
        let patchReq = try XCTUnwrap(requests.last { $0["type"] as? String == "get_work_runtime_patch" })
        XCTAssertEqual(patchReq["item_ids"] as? [String], ["target"])
        let treeRequestID = try XCTUnwrap(model.boardReadFences["product"]?.trees.keys.first)
        let lookupID = try XCTUnwrap(model.revealLookup.requestID)

        model.applyEventForTest(.workTree(product: product, projects: [], tasks: [], chores: [], taskRuntimes: [],
                                         dependencies: [], ideas: [], doneMetadata: WorkDoneMetadata(
                                            selection: staleSelection, summaries: [WorkDoneSummary(summaryWire("earlier", count: 1))!]
                                         )))
        XCTAssertEqual(model.pendingRevealScrollID, "target", "the mismatched stale tree must not settle the reveal")
        XCTAssertNil(result)

        var selectiveMeta = metadata("earlier", count: 1, expanded: false)
        selectiveMeta.selection = model.engine.doneRequests.current(productID: "product")
        model.applyEventForTest(.workTree(product: product, projects: [], tasks: [], chores: [], taskRuntimes: [],
                                         dependencies: [], ideas: [], requestId: treeRequestID, doneMetadata: selectiveMeta))
        XCTAssertEqual(model.pendingRevealScrollID, "target", "selective tree omits earlier; wait for targeted patch")

        model.applyEventForTest(.workRuntimePatch(
            productId: "product",
            cards: [WorkRuntimePatchCard(item: .chore(task("target", stamp: "1")), runtime: runtime("target"))],
            absent: [],
            isComplete: true,
            requestId: lookupID,
            revision: nil
        ))
        XCTAssertEqual(model.task(withID: "target")?.status, "done")
        XCTAssertEqual(model.revealScrollTarget, "target")
        XCTAssertTrue(model.engine.doneRequests.isPinned("earlier", productID: "product"))
        model.confirmReveal(cardID: "target", generation: model.revealGeneration)
        guard case .success = result else { return XCTFail("the refreshed Done card must be revealed") }
    }

    func testRepositoryHistoryGetterHasNoSideEffectsAndSurvivesApply() throws {
        let model = makeModel()
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        apply(model, rows: [], metadata: metadata("earlier", count: 1))
        var requests: [[String: Any]] = []
        model.engine.outboundRecorder = { requests.append($0) }
        defer { model.applyEventForTest(.disconnected); model.engine.outboundRecorder = nil }

        // Getters must never send RPCs (including for unknown products).
        XCTAssertTrue(model.knownReposForProduct("unknown-product").isEmpty)
        XCTAssertTrue(model.knownReposForProduct("product").isEmpty)
        XCTAssertTrue(model.recentRepoURLs(forProduct: "product").isEmpty)
        XCTAssertTrue(requests.isEmpty)

        // Explicit trigger fetches once.
        model.loadRepositoryHistoryIfNeeded(productID: "product")
        XCTAssertEqual(requests.count, 1)
        model.repositoryHistoryByProductID["product"] = ["git@example.com:org/historical.git"]

        // Tree apply must not invalidate cached repository history.
        apply(model, rows: [task("live", stamp: "10", status: "todo")], metadata: metadata("earlier", count: 1))
        XCTAssertEqual(model.knownReposForProduct("product"), ["git@example.com:org/historical.git"])
        model.loadRepositoryHistoryIfNeeded(productID: "product")
        XCTAssertEqual(requests.count, 1)

        // lazyDoneSections must not trigger boundary refetch; explicit trigger does.
        let yesterday = Date().addingTimeInterval(-86400 * 2)
        let staleSelection = WorkDoneSelection(now: yesterday)
        apply(model, rows: [], metadata: WorkDoneMetadata(selection: staleSelection, summaries: []))
        _ = model.workSections(in: .done)
        XCTAssertNil(model.pendingWorkTreeRefetchTasks["product"])
        model.refreshDoneBoundariesIfNeeded()
        XCTAssertNotNil(model.pendingWorkTreeRefetchTasks["product"])
    }

    func testProducedTaskRevealNotFoundMarksTaskMissingAndShowsClearMessage() throws {
        let model = makeModel()
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        var sentRequestID: String?
        model.engine.outboundRecorder = { payload in
            if payload["type"] as? String == "reveal_work_item" {
                sentRequestID = model.producedTaskRevealRequestByID.keys.first
            }
        }
        defer { model.applyEventForTest(.disconnected); model.engine.outboundRecorder = nil }

        model.openProducedTask(id: "deleted-task")
        let requestID = try XCTUnwrap(sentRequestID ?? model.producedTaskRevealRequestByID.keys.first)
        model.applyEventForTest(.workError(message: "reveal_work_item: no work item found for id: deleted-task", requestId: requestID))
        XCTAssertTrue(model.missingProducedTaskIDs.contains("deleted-task"))
        XCTAssertEqual(model.workErrorMessage, "This task no longer exists.")
    }

    private var product: WorkProduct {
        WorkProduct(id: "product", name: "Fixture", slug: "fixture", description: "", repoRemoteURL: nil,
                    status: "active", createdAt: "1", updatedAt: "1")
    }
    private var productWire: [String: Any] {
        ["id": "product", "name": "Fixture", "slug": "fixture", "description": "", "status": "active", "created_at": "1", "updated_at": "1"]
    }
    private func task(_ id: String, stamp: String, status: String = "done") -> WorkTask {
        WorkTask(id: id, productID: "product", projectID: nil, kind: "chore", name: id, description: "",
                 status: status, priority: "medium", ordinal: nil, prURL: nil, deletedAt: nil, createdAt: stamp, updatedAt: stamp)
    }
    private func runtime(_ id: String) -> WorkTaskRuntime {
        WorkTaskRuntime(workItemID: id, executionStatus: nil, runStatus: nil, executionID: nil,
                        dispatchWaitReason: nil, dispatchWaitSince: nil)
    }
    private func taskWire(_ id: String, stamp: String) -> [String: Any] {
        ["id": id, "product_id": "product", "kind": "chore", "name": id, "description": "", "status": "done", "created_at": stamp, "updated_at": stamp]
    }
    private func summaryWire(_ id: String, count: Int, expanded: Bool = false) -> [String: Any] {
        ["id": id, "expanded": expanded, "total_count": count, "chore_count": count]
    }
    private func metadata(_ id: String, count: Int, expanded: Bool = false) -> WorkDoneMetadata {
        WorkDoneMetadata(selection: WorkDoneSelection(), summaries: [WorkDoneSummary(summaryWire(id, count: count, expanded: expanded))!])
    }
    private func apply(_ model: ChatViewModel, rows: [WorkTask], metadata: WorkDoneMetadata) {
        var metadata = metadata
        metadata.selection = model.engine.doneRequests.current(productID: "product") ?? metadata.selection
        model.applyEventForTest(.workTree(product: product, projects: [], tasks: [], chores: rows, taskRuntimes: [],
                                         dependencies: [], ideas: [], doneMetadata: metadata))
    }
    private func makeModel() -> ChatViewModel {
        let model = ChatViewModel(socketPath: "/tmp/boss-lazy-done-\(UUID().uuidString).sock")
        model.products = [product]
        model.selectedWorkProductID = "product"
        model.navigator.mode = .kanban
        return model
    }
    private func consume(_ client: EngineClient, requestID: String, update: [String: Any]) throws {
        let data = try JSONSerialization.data(withJSONObject: ["request_id": requestID, "payload": ["type": "work_tree_update", "update": update]])
        client.consumeLineForTesting(try XCTUnwrap(String(data: data, encoding: .utf8)))
    }
}

/// The same 2,700-row distribution as selective_done_board_measurement_test.
/// Keep the former bucketing algorithm below as the measurement control.
@MainActor
final class LazyDoneMeasurementTests: XCTestCase {
    func testCollapsedAndExpandedApplyAndInvalidationTimings() throws {
        let now = try XCTUnwrap(WorkDoneSectionCache.parseDate("2026-04-08T12:00:00Z"))
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = TimeZone(secondsFromGMT: 0)!
        calendar.firstWeekday = 1
        let selection = WorkDoneSelection(now: now, calendar: calendar, expanded: ["today", "merging"])
        let groups: [(String, Int, String)] = [
            ("today", 15, "2026-04-08T08:00:00Z"), ("yesterday", 20, "2026-04-07T15:00:00Z"),
            ("weekday-2", 40, "2026-04-06T15:00:00Z"), ("last-week", 125, "2026-04-01T15:00:00Z"),
            ("earlier", 2500, "2026-02-15T15:00:00Z")
        ]
        let all = groups.flatMap { group in (0..<group.1).map { row("\(group.0)-\($0)", stamp: group.2) } }
        let recent = Array(all.prefix(15))
        let summaries = groups.map { group in
            WorkDoneSummary(["id": group.0, "expanded": group.0 == "today", "total_count": group.1, "chore_count": group.1])!
        }
        let product = WorkProduct(id: "measurement", name: "Measurement", slug: "measurement", description: "",
                                  repoRemoteURL: nil, status: "active", createdAt: "1", updatedAt: "1")
        let model = ChatViewModel(socketPath: "/tmp/boss-done-measurement-\(UUID().uuidString).sock")
        model.selectedWorkProductID = product.id
        model.products = [product]
        model.navigator.mode = .kanban
        func apply(_ rows: [WorkTask]) {
            model.applyWorkTree(product: product, projects: [], tasks: [], chores: rows, taskRuntimes: [],
                dependencies: [], ideas: [], attentionItems: [], attentionGroups: [], attentionMembers: [])
        }
        func median(_ count: Int = 20, _ action: () -> Void) -> Double {
            var times: [Double] = []
            action()
            for _ in 0..<count {
                let start = ContinuousClock.now
                action()
                let elapsed = start.duration(to: .now).components
                times.append(Double(elapsed.seconds) * 1000 + Double(elapsed.attoseconds) / 1e15)
            }
            return times.sorted()[count / 2]
        }
        let beforeApply = median { apply(all) }
        let beforeInvalidation = median {
            model.invalidateWorkCache()
            model.cachedSectionsByColumn[.done] = LegacyDoneMeasurement.doneSections(items: model.workItems(in: .done).sorted(by: boardTaskSort), now: now, calendar: calendar)
            _ = WorkBoardLayout(model: model)
        }
        model.applyDoneMetadata(WorkDoneMetadata(selection: selection, summaries: summaries), productID: product.id)
        let collapsedApply = median { apply(recent) }
        let collapsedInvalidation = median {
            model.invalidateWorkCache()
            _ = WorkBoardLayout(model: model)
        }
        XCTAssertEqual(model.workSections(in: .done).first { $0.id == "done-earlier" }?.count, 2500)
        XCTAssertEqual(model.workSections(in: .done).first { $0.id == "done-last-week" }?.count, 125)
        var expanded = selection
        expanded.expanded = Set(expanded.buckets.map(\.id) + ["merging"])
        model.applyDoneMetadata(WorkDoneMetadata(selection: expanded), productID: product.id)
        let expandedApply = median { apply(all) }
        let expandedInvalidation = median {
            model.invalidateWorkCache()
            _ = WorkBoardLayout(model: model)
        }
        XCTAssertEqual(model.workSections(in: .done).reduce(0) { $0 + $1.items.count }, 2700)
        print("LAZY_DONE_MEASUREMENT runs=20 rows=2700 before_apply_ms=\(beforeApply) before_invalidation_ms=\(beforeInvalidation) collapsed_apply_ms=\(collapsedApply) collapsed_invalidation_ms=\(collapsedInvalidation) expanded_apply_ms=\(expandedApply) expanded_invalidation_ms=\(expandedInvalidation)")
    }

    private func row(_ id: String, stamp: String) -> WorkTask {
        WorkTask(id: id, productID: "measurement", projectID: nil, kind: "chore", name: id,
                 description: String(repeating: "Implementation notes and acceptance criteria. ", count: 14),
                 status: "done", priority: "medium", ordinal: nil, prURL: nil, deletedAt: nil,
                 createdAt: stamp, updatedAt: stamp, completedAt: stamp)
    }
}

@MainActor
private enum LegacyDoneMeasurement {
    static func doneSections(
        items: [WorkTask],
        now: Date = Date(),
        calendar: Calendar = .current
    ) -> [WorkBoardSection] {
        let isoFractional = ISO8601DateFormatter()
        isoFractional.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        let isoPlain = ISO8601DateFormatter()
        isoPlain.formatOptions = [.withInternetDateTime]

        let nowDay = calendar.startOfDay(for: now)
        guard let yesterdayDay = calendar.date(byAdding: .day, value: -1, to: nowDay) else {
            return [WorkBoardSection(id: "done-all", title: "Done", items: items, groupKey: .completed)]
        }
        let weekday = calendar.component(.weekday, from: nowDay)
        let firstWeekday = calendar.firstWeekday
        let daysSinceStartOfWeek = (weekday - firstWeekday + 7) % 7
        guard let startOfWeek = calendar.date(byAdding: .day, value: -daysSinceStartOfWeek, to: nowDay),
              let startOfLastWeek = calendar.date(byAdding: .day, value: -7, to: startOfWeek)
        else {
            return [WorkBoardSection(id: "done-all", title: "Done", items: items, groupKey: .completed)]
        }

        let weekdayFormatter = DateFormatter()
        weekdayFormatter.locale = .current
        weekdayFormatter.dateFormat = "EEEE"

        struct BucketSpec {
            let id: String
            let title: String
            let defaultExpanded: Bool
        }

        var bucketOrder: [BucketSpec] = [
            BucketSpec(id: "today", title: "Today", defaultExpanded: true),
            BucketSpec(id: "yesterday", title: "Yesterday", defaultExpanded: false),
        ]
        if daysSinceStartOfWeek >= 2 {
            for daysAgo in 2...daysSinceStartOfWeek {
                if let date = calendar.date(byAdding: .day, value: -daysAgo, to: nowDay) {
                    bucketOrder.append(
                        BucketSpec(
                            id: "weekday-\(daysAgo)",
                            title: weekdayFormatter.string(from: date),
                            defaultExpanded: false
                        )
                    )
                }
            }
        }
        bucketOrder.append(BucketSpec(id: "last-week", title: "Last Week", defaultExpanded: false))
        bucketOrder.append(BucketSpec(id: "earlier", title: "Earlier", defaultExpanded: false))

        var buckets: [String: [WorkTask]] = [:]
        for task in items {
            let bucketID = bucketID(
                for: task,
                nowDay: nowDay,
                yesterdayDay: yesterdayDay,
                startOfWeek: startOfWeek,
                startOfLastWeek: startOfLastWeek,
                calendar: calendar,
                isoFormatters: [isoFractional, isoPlain]
            )
            buckets[bucketID, default: []].append(task)
        }

        return bucketOrder.compactMap { spec -> WorkBoardSection? in
            guard let tasks = buckets[spec.id], !tasks.isEmpty else { return nil }
            let sorted = tasks.sorted { ($0.completedAt ?? $0.updatedAt) > ($1.completedAt ?? $1.updatedAt) }
            return WorkBoardSection(
                id: "done-\(spec.id)",
                title: spec.title,
                items: sorted,
                isCollapsible: true,
                defaultExpanded: spec.defaultExpanded,
                groupKey: .completed
            )
        }
    }

    private static func bucketID(
        for task: WorkTask,
        nowDay: Date,
        yesterdayDay: Date,
        startOfWeek: Date,
        startOfLastWeek: Date,
        calendar: Calendar,
        isoFormatters: [ISO8601DateFormatter]
    ) -> String {
        guard let parsed = ChatViewModel.parseUpdatedAt(task.completedAt ?? task.updatedAt, isoFormatters: isoFormatters) else {
            return "earlier"
        }
        let day = calendar.startOfDay(for: parsed)
        if day >= nowDay {
            return "today"
        }
        if day >= yesterdayDay {
            return "yesterday"
        }
        if day >= startOfWeek {
            let delta = calendar.dateComponents([.day], from: day, to: nowDay).day ?? 0
            return "weekday-\(delta)"
        }
        if day >= startOfLastWeek {
            return "last-week"
        }
        return "earlier"
    }

}
