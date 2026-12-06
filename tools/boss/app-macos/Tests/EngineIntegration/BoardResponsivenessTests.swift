import AppKit
import Combine
import SwiftUI
import UpdateCore
import XCTest
@testable import Boss

/// Drive the real engine and decoder, with 50 running execution records but no
/// external agents. AppKit stays offscreen and uses the real chat composer.
@MainActor
final class BoardResponsivenessTests: XCTestCase {
    func testInputDuringSnapshotStream() async throws {
        let fixture = try NavigatorEngineFixture()
        defer { fixture.printRelevantEngineLog(); fixture.stop() }
        try fixture.sql("""
            INSERT INTO products(id,name,slug,status,created_at,updated_at,auto_pr_maintenance_enabled)
            VALUES ('load','Board load','board-load','active','100','100',0);
            """)
        let defaults = UserDefaults(suiteName: "BoardLoad.\(UUID().uuidString)")!
        let model = ChatViewModel(socketPath: fixture.socket, defaults: defaults)
        model.selectedWorkProductID = "load"
        model.setNavigationMode(.work, refreshWorkOnEntry: false)
        model.engine.start()
        defer { model.engine.stop() }
        try await wait("product") { model.products.contains { $0.id == "load" } }
        var seed = ""
        for index in 0..<10 {
            seed += """
                INSERT INTO projects(id,product_id,name,slug,description,goal,status,priority,created_at,updated_at)
                VALUES ('project-\(index)','load','Project \(index)','project-\(index)','','','active','medium','100','100');
                """
        }
        for index in 0..<500 {
            seed += """
                INSERT INTO tasks(id,product_id,project_id,kind,name,description,status,autostart,created_at,updated_at)
                VALUES ('task_card-\(index)','load','project-\(index % 10)','project_task','Card \(index)','','\(index < 50 ? "active" : "todo")',0,'100','100');
                """
            if index < 50 {
                seed += """
                    INSERT INTO work_executions(id,work_item_id,kind,status,repo_remote_url,created_at)
                    VALUES ('worker-\(index)','task_card-\(index)','task_implementation','running','','100');
                    INSERT INTO work_runs(id,execution_id,agent_id,status,created_at)
                    VALUES ('run-\(index)','worker-\(index)','fixture','active','100');
                    """
            }
        }
        try fixture.sql(seed)
        model.engine.sendGetWorkTree(productId: "load", flow: .manualRefresh)
        try await wait("cards") { model.task(withID: "task_card-499") != nil }
        model.coordinatorChat.loadFixture(items: BoardLoadProducer.transcript())
        let host = NSHostingView(rootView: ContentView().environmentObject(model).environmentObject(UpdateModel.placeholder()))
        host.frame = NSRect(x: 0, y: 0, width: 1700, height: 900)
        let window = NSWindow(contentRect: host.frame, styleMask: [.titled, .closable, .resizable], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = host
        defer { window.close() }
        host.layoutSubtreeIfNeeded()
        try await Task.sleep(for: .seconds(1))
        model.isBossPanelCollapsed = true
        try await wait("chat collapsed") {
            !descendants(host).contains { ($0 as? NSTextView)?.isEditable == true }
        }
        model.isBossPanelCollapsed = false
        try await wait("chat expanded") {
            descendants(host).contains { ($0 as? NSTextView)?.isEditable == true }
        }
        print("BOARD_LOAD_PHASE host laid out")
        let input = try XCTUnwrap(descendants(host).compactMap { $0 as? NSTextView }.first { $0.isEditable })
        XCTAssertGreaterThan(input.bounds.width, 100)
        XCTAssertGreaterThan(input.bounds.height, 10)
        XCTAssertTrue(host.bounds.intersects(input.convert(input.bounds, to: host)))
        XCTAssertTrue(window.makeFirstResponder(input))
        input.isAutomaticTextCompletionEnabled = false
        input.isContinuousSpellCheckingEnabled = false
        var publications = 0
        let subscription = model.objectWillChange.sink { publications += 1 }
        defer { subscription.cancel() }
        let before = UIUpdateCounters.shared.currentCounts()
        let cpuStart = try mainCPUSeconds()
        let wallStart = DispatchTime.now().uptimeNanoseconds

        // Producers run off-main so a busy UI cannot slow the offered load or
        // hide queueing delay in the input probe. Every input must be delivered.
        var latencies: [Double] = []
        let producer = BoardLoadProducer(engine: model.engine) { sent in
            input.insertText("x", replacementRange: NSRange(location: NSNotFound, length: 0))
            host.layoutSubtreeIfNeeded()
            latencies.append(Double(DispatchTime.now().uptimeNanoseconds - sent) / 1_000_000)
        }
        producer.start()
        try await Task.sleep(for: .seconds(12))
        let tick = await producer.stop()
        try await wait("all mutation replies") { BoardLoadProducer.hasAppliedAllEvents(tick, model: model) }
        try await Task.sleep(for: .milliseconds(200))
        let cpuSeconds = try mainCPUSeconds() - cpuStart
        let wallSeconds = Double(DispatchTime.now().uptimeNanoseconds - wallStart) / 1_000_000_000
        XCTAssertGreaterThan(latencies.count, 100)
        XCTAssertEqual(input.string.count, latencies.count)
        let after = UIUpdateCounters.shared.currentCounts()
        let sorted = latencies.sorted()
        print("BOARD_LOAD mutations=\(tick) engine_events=\(after.engineEventsMainActor - before.engineEventsMainActor) inputs=\(sorted.count) publications=\(publications) main_cpu_pct=\(100 * cpuSeconds / wallSeconds) p50_ms=\(sorted[sorted.count / 2]) p95_ms=\(sorted[sorted.count * 95 / 100]) max_ms=\(sorted.last!)")
        XCTAssertEqual(model.task(withID: "task_card-499")?.name, "Card 499")
    }

    private func mainCPUSeconds() throws -> Double {
        let thread = mach_thread_self()
        defer { mach_port_deallocate(mach_task_self_, thread) }
        var info = thread_basic_info()
        var count = mach_msg_type_number_t(MemoryLayout<thread_basic_info>.size / MemoryLayout<integer_t>.size)
        let result = withUnsafeMutablePointer(to: &info) { pointer in
            pointer.withMemoryRebound(to: integer_t.self, capacity: Int(count)) {
                thread_info(thread, thread_flavor_t(THREAD_BASIC_INFO), $0, &count)
            }
        }
        guard result == KERN_SUCCESS else { throw NSError(domain: "MainThreadCPU", code: Int(result)) }
        return Double(info.user_time.seconds + info.system_time.seconds)
            + Double(info.user_time.microseconds + info.system_time.microseconds) / 1_000_000
    }

    private func wait(_ label: String, _ predicate: () -> Bool) async throws {
        let deadline = Date().addingTimeInterval(30)
        while !predicate(), Date() < deadline { try await Task.sleep(for: .milliseconds(20)) }
        guard predicate() else { throw NSError(domain: "BoardLoad-" + label, code: 1) }
    }

    private func descendants(_ view: NSView) -> [NSView] {
        [view] + view.subviews.flatMap(descendants)
    }
}

/// Work budgets complement elapsed time: they fail deterministically even on
/// a fast CI host, and distinguish a cheap unchanged value from rebuilding it.
@MainActor
final class BoardEventBudgetTests: XCTestCase {
    func testFiftyWorkerRuntimeStreamDoesNotRebuildBoard() {
        let (model, product, tasks) = fixture()
        model.applyEventForTest(tree(product, tasks))
        let layout = WorkPresentationValue(updates: model.presentationUpdates) { WorkBoardLayout(model: model) }
        let rows = tasks.prefix(50).map { WorkCardRenderState(model: model, id: $0.id, column: .doing, style: .classic) }
        model.presentationUpdates.flush()
        let window = WindowPresentationUpdates(model: model)
        var windowPublishes = 0
        let windowSubscription = window.objectWillChange.sink { windowPublishes += 1 }
        let before = UIUpdateCounters.shared.currentCounts()
        var elapsed: [Double] = []
        for tick in 0..<500 {
            var task = tasks[tick % 50]
            task.ciRequiredState = (tick / 50) % 2 == 0 ? "pending" : "success"
            let runtime = WorkTaskRuntime(workItemID: task.id, executionStatus: "running", runStatus: "running",
                executionID: "worker-\(tick % 50)", dispatchRetryAt: String(tick), dispatchWaitReason: nil, dispatchWaitSince: nil)
            model.boardReadFences["load"] = BoardReadFence(patchRequestID: "patch-\(tick)")
            let start = DispatchTime.now().uptimeNanoseconds
            model.applyEventForTest(.workRuntimePatch(productId: "load", cards: [WorkRuntimePatchCard(item: .task(task), runtime: runtime)],
                absent: [], isComplete: true, requestId: "patch-\(tick)", revision: UInt64(tick)))
            model.presentationUpdates.flush()
            elapsed.append(Double(DispatchTime.now().uptimeNanoseconds - start) / 1_000_000)
            XCTAssertEqual(model.taskRuntime(for: task.id), runtime)
            XCTAssertEqual(model.task(withID: task.id)?.ciRequiredState, task.ciRequiredState)
        }
        let after = UIUpdateCounters.shared.currentCounts()
        let sorted = elapsed.sorted()
        print("BOARD_BUDGET runtime_events=500 tree=\(after.applyWorkTree - before.applyWorkTree) sections=\(after.workSectionBuilds - before.workSectionBuilds) layouts=\(after.boardLayoutBuilds - before.boardLayoutBuilds) cards=\(after.cardSnapshotBuilds - before.cardSnapshotBuilds) mean_ms=\(elapsed.reduce(0,+) / 500) p95_ms=\(sorted[475])")
        XCTAssertEqual(after.applyWorkTree - before.applyWorkTree, 0)
        XCTAssertEqual(after.workSectionBuilds - before.workSectionBuilds, 0)
        XCTAssertEqual(after.boardLayoutBuilds - before.boardLayoutBuilds, 0)
        XCTAssertLessThanOrEqual(after.cardSnapshotBuilds - before.cardSnapshotBuilds, 500)
        XCTAssertLessThan(elapsed.reduce(0,+) / 500, 2, "runtime event + presentation must average under 2 ms")
        XCTAssertLessThan(sorted[475], 8, "95% of runtime applies must fit half a 60 Hz frame")
        XCTAssertEqual(windowPublishes, 0, "runtime changes must not invalidate the window")
        model.updateBoardLoad { $0.noteProgress("load", BoardLoadProgress(engineElapsedMs: 1), started: true) }
        model.updateBoardLoad { $0.noteSnapshot("load") }
        XCTAssertEqual(windowPublishes, 0, "refresh progress must stay local to the loading indicator")
        model.isBossPanelCollapsed.toggle()
        XCTAssertEqual(windowPublishes, 1, "window controls must remain live")
        withExtendedLifetime((layout, rows, windowSubscription)) {}
    }

    func testRepeatedSnapshotsPublishOnlyChanges() {
        let (model, product, tasks) = fixture()
        let event = tree(product, tasks)
        model.applyEventForTest(event)
        let layout = WorkPresentationValue(updates: model.presentationUpdates) { WorkBoardLayout(model: model) }
        model.presentationUpdates.flush()
        let before = UIUpdateCounters.shared.currentCounts()
        var publishes = 0
        let subscription = model.objectWillChange.sink { publishes += 1 }
        for _ in 0..<20 {
            model.applyEventForTest(event)
            model.presentationUpdates.flush()
        }
        let after = UIUpdateCounters.shared.currentCounts()
        print("BOARD_BUDGET snapshots=20 publishes=\(publishes) sections=\(after.workSectionBuilds - before.workSectionBuilds) layouts=\(after.boardLayoutBuilds - before.boardLayoutBuilds)")
        XCTAssertLessThanOrEqual(publishes, 20, "unchanged trees must not republish every task bucket")
        XCTAssertEqual(after.workSectionBuilds - before.workSectionBuilds, 0)
        XCTAssertEqual(after.boardLayoutBuilds - before.boardLayoutBuilds, 0)
        XCTAssertEqual(model.task(withID: "task_card-499"), tasks.last)
        withExtendedLifetime((layout, subscription)) {}
    }

    func testPayloadCacheStaysFreshAndStructuralChangesStillRebuild() {
        let (model, product, tasks) = fixture()
        model.applyEventForTest(tree(product, tasks))
        let layout = WorkPresentationValue(updates: model.presentationUpdates) { WorkBoardLayout(model: model) }
        let row = WorkCardRenderState(model: model, id: tasks[0].id, column: .doing, style: .classic)
        model.presentationUpdates.flush()
        let before = UIUpdateCounters.shared.currentCounts()
        var updated = tasks[0]
        updated.description = "Fresh details"
        updated.updatedAt = "200"
        model.applyEventForTest(.workItemUpdated(item: .task(updated)))
        model.presentationUpdates.flush()
        XCTAssertEqual(row.value?.task.description, "Fresh details")
        XCTAssertEqual(model.workItems(in: .doing).first { $0.id == updated.id }, updated)
        XCTAssertEqual(model.workSections(in: .doing).flatMap(\.items).first { $0.id == updated.id }, updated)
        XCTAssertEqual(UIUpdateCounters.shared.currentCounts().boardLayoutBuilds, before.boardLayoutBuilds)
        updated.status = "todo"
        model.applyEventForTest(.workItemUpdated(item: .task(updated)))
        model.presentationUpdates.flush()
        XCTAssertFalse(model.workItems(in: .doing).contains { $0.id == updated.id })
        XCTAssertTrue(model.workItems(in: .backlog).contains { $0.id == updated.id })
        XCTAssertGreaterThan(UIUpdateCounters.shared.currentCounts().boardLayoutBuilds, before.boardLayoutBuilds)
        model.workSearchText = "needle"
        _ = WorkBoardLayout(model: model)
        updated.description = "needle"
        model.applyEventForTest(.workItemUpdated(item: .task(updated)))
        model.presentationUpdates.flush()
        XCTAssertEqual(model.visibleWorkItems.map(\.id), [updated.id])
        withExtendedLifetime((layout, row)) {}
    }

    func testSnapshotPayloadChangeAndRemovalUpdateOnlyRequiredState() {
        let (model, product, tasks) = fixture()
        model.applyEventForTest(tree(product, tasks))
        let layout = WorkPresentationValue(updates: model.presentationUpdates) { WorkBoardLayout(model: model) }
        let row = WorkCardRenderState(model: model, id: tasks[0].id, column: .doing, style: .classic)
        model.presentationUpdates.flush()
        let before = UIUpdateCounters.shared.currentCounts()
        var next = tasks
        next[0].description = "Snapshot payload"
        model.applyEventForTest(tree(product, next))
        model.presentationUpdates.flush()
        XCTAssertEqual(row.value?.task, next[0])
        XCTAssertEqual(UIUpdateCounters.shared.currentCounts().boardLayoutBuilds, before.boardLayoutBuilds)
        next.removeFirst()
        model.applyEventForTest(tree(product, next))
        model.presentationUpdates.flush()
        XCTAssertNil(row.value)
        XCTAssertNil(model.task(withID: tasks[0].id))
        XCTAssertGreaterThan(UIUpdateCounters.shared.currentCounts().boardLayoutBuilds, before.boardLayoutBuilds)
        withExtendedLifetime((layout, row)) {}
    }

    func testRevisionPayloadKeepsParentRollupCurrentWithoutLayoutBuild() {
        let (model, product, tasks) = fixture()
        var revision = WorkTask(id: "revision", productID: "load", projectID: nil, kind: "revision",
            name: "Revision", description: "", status: "in_review", priority: "medium", ordinal: 1,
            prURL: nil, deletedAt: nil, createdAt: "100", updatedAt: "100")
        revision.parentTaskId = tasks[0].id
        revision.boardFoldedRevision = true
        model.applyEventForTest(tree(product, tasks + [revision]))
        let layout = WorkPresentationValue(updates: model.presentationUpdates) { WorkBoardLayout(model: model) }
        XCTAssertEqual(model.inReviewRevisions(forParentTaskID: tasks[0].id), [revision])
        model.presentationUpdates.flush()
        let before = UIUpdateCounters.shared.currentCounts()
        revision.ciRequiredState = "success"
        model.applyEventForTest(.workItemUpdated(item: .task(revision)))
        model.presentationUpdates.flush()
        XCTAssertEqual(model.inReviewRevisions(forParentTaskID: tasks[0].id), [revision])
        XCTAssertEqual(model.task(withID: revision.id), revision)
        XCTAssertEqual(UIUpdateCounters.shared.currentCounts().boardLayoutBuilds, before.boardLayoutBuilds)
        withExtendedLifetime(layout) {}
    }

    private func fixture() -> (ChatViewModel, WorkProduct, [WorkTask]) {
        let model = ChatViewModel(socketPath: "/tmp/boss-load-\(UUID().uuidString).sock")
        model.selectedWorkProductID = "load"
        let product = WorkProduct(id: "load", name: "Load", slug: "load", description: "", repoRemoteURL: nil,
            status: "active", createdAt: "100", updatedAt: "100")
        let tasks = (0..<500).map { index in
            WorkTask(id: "task_card-\(index)", productID: "load", projectID: nil, kind: "task", name: "Card \(index)",
                description: "", status: index < 50 ? "active" : "todo", priority: "medium", ordinal: index,
                prURL: nil, deletedAt: nil, createdAt: "100", updatedAt: "100")
        }
        return (model, product, tasks)
    }

    private func tree(_ product: WorkProduct, _ tasks: [WorkTask]) -> EngineEvent {
        .workTree(product: product, projects: [], tasks: tasks, chores: [], taskRuntimes: [], dependencies: [], ideas: [])
    }
}
