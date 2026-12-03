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
