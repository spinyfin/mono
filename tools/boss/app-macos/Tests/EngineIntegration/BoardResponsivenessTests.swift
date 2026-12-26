import EngineFixtureReadiness
import AppKit
import Combine
import SwiftUI
import ThrownErrorReporting
import UpdateCore
import XCTest
@testable import Boss

/// Drive the real engine and decoder, with 50 running execution records and
/// 2,673 old done cards in an expanded Done > Earlier section, with no external
/// agents. AppKit stays offscreen and uses the real chat composer.
@MainActor
final class BoardResponsivenessTests: XCTestCase {
    nonisolated static let doneEarlierCardCount = 2_673

    func testInputDuringSnapshotStream() async {
        // The body closes its window as it unwinds, so XCTest must not be left
        // to pick which error to report: see `reportingThrownError`.
        await reportingThrownError { try await inputDuringSnapshotStream() }
    }

    private func inputDuringSnapshotStream() async throws {
        // Installed first, so that every run that stops short reports status=fail.
        let stageProbe = BoardApplyStageProbe(observedItemIDs: Set((0..<50).map { "task_card-\($0)" })) { description in
            guard description.hasPrefix("Observation ") else { return nil }
            return Int(description.dropFirst("Observation ".count))
        }
        let failuresBefore = testRun?.failureCount ?? 0
        var succeeded = false
        var stageFailureReason: String?
        defer { print(stageProbe.formatSummaryLine(passed: succeeded, failureReason: stageFailureReason)) }

        let earlierKey = WorkBoardSectionCollapse.storageKey(sectionID: "done-earlier")
        let probeKey = "BoardResponsiveness.inputProbe"
        let priorProbe = BossDefaults.store.object(forKey: probeKey)
        defer {
            if let priorProbe { BossDefaults.store.set(priorProbe, forKey: probeKey) }
            else { BossDefaults.store.removeObject(forKey: probeKey) }
        }
        let priorEarlier = BossDefaults.store.object(forKey: earlierKey)
        BossDefaults.store.set(true, forKey: earlierKey)
        defer {
            if let priorEarlier {
                BossDefaults.store.set(priorEarlier, forKey: earlierKey)
            } else {
                BossDefaults.store.removeObject(forKey: earlierKey)
            }
        }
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
        for index in 0..<Self.doneEarlierCardCount {
            seed += """
                INSERT INTO tasks(id,product_id,project_id,kind,name,description,status,autostart,created_at,updated_at,completed_at)
                VALUES ('task_done-\(index)','load','project-\(index % 10)','project_task','Done Card \(index)','','done',0,'2025-01-01T00:00:00Z','2025-01-01T00:00:00Z','2025-01-01T00:00:00Z');
                """
        }
        try fixture.sql(seed)
        model.engine.sendGetWorkTree(productId: "load", flow: .manualRefresh)
        try await wait("cards") {
            model.task(withID: "task_card-499") != nil
                && model.task(withID: "task_done-\(Self.doneEarlierCardCount - 1)") != nil
        }
        let doneEarlier = model.workSections(in: .done).first { $0.id == "done-earlier" }
        XCTAssertEqual(doneEarlier?.items.count, Self.doneEarlierCardCount)
        XCTAssertTrue(WorkBoardSectionCollapse.isExpanded(sectionID: "done-earlier", defaultExpanded: false))
        model.coordinatorChat.loadFixture(items: BoardLoadProducer.transcript())
        // Capture this before constructing the host: the first mounted board
        // layout may happen during NSHostingView initialization.
        let layoutBuildsBeforeMount = UIUpdateCounters.shared.currentCounts().boardLayoutBuilds
        let host = NSHostingView(rootView: ContentView(model: model).environmentObject(model).environmentObject(UpdateModel.placeholder()))
        host.frame = NSRect(x: 0, y: 0, width: 1700, height: 900)
        let window = NSWindow(contentRect: host.frame, styleMask: [.titled, .closable, .resizable], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = host
        defer { window.close() }
        host.layoutSubtreeIfNeeded()
        model.isBossPanelCollapsed = true
        try await wait("chat collapsed") {
            !descendants(host).contains { ($0 as? NSTextView)?.isEditable == true }
        }
        model.isBossPanelCollapsed = false
        try await wait("chat expanded") {
            descendants(host).contains { ($0 as? NSTextView)?.isEditable == true }
        }
        try await waitForBoardToSettle(model, productID: "load", layoutBuildsBeforeMount: layoutBuildsBeforeMount)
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
        let windowUpdates = WindowPresentationUpdates(model: model)
        var windowPublishes = 0
        let windowSubscription = windowUpdates.objectWillChange.sink { windowPublishes += 1 }
        defer { windowSubscription.cancel() }
        var errorObservations: [(uptime: TimeInterval, message: String)] = []
        let errorSubscription = model.$workErrorMessage.compactMap { $0 }.sink {
            errorObservations.append((ProcessInfo.processInfo.systemUptime, $0))
        }
        defer { errorSubscription.cancel() }
        // waitForBoardToSettle above, not a fixed sleep, decides when setup is
        // done. Start the baseline only after mounted layout and outstanding
        // board reads have been quiet, so setup cannot be billed to the stream.
        let baselineUptime = ProcessInfo.processInfo.systemUptime
        let before = UIUpdateCounters.shared.currentCounts()
        let baselineSequence = model.boardDiagnostics.entries.last?.sequence ?? 0
        // Retain the whole measured stream in the existing recorder, including
        // early rebuilds followed by hundreds of row updates. Production stays bounded at 256.
        model.boardDiagnostics.retainEvents(upTo: 4096)
        defer {
            let counts = UIUpdateCounters.shared.currentCounts()
            print(boardRebuildDiagnostic(model.boardDiagnostics, since: baselineSequence, at: baselineUptime,
                sections: counts.workSectionBuilds - before.workSectionBuilds,
                layouts: counts.boardLayoutBuilds - before.boardLayoutBuilds))
        }
        // Deliver a delayed toolbar binding write after the measurement baseline.
        model.workSearchText = ""
        let cpuStart = try mainCPUSeconds()
        let wallStart = DispatchTime.now().uptimeNanoseconds

        model.engine.applyStageProbe = stageProbe
        stageProbe.start()
        defer { model.engine.applyStageProbe = nil }

        // Producers run off-main so a busy UI cannot slow the offered load or
        // hide queueing delay in the input probe. Every input must be delivered.
        var latencies: [Double] = []
        let mainClock = ThreadCPUClock.current()
        let producer = BoardLoadProducer(engine: model.engine, sampleAtSend: { mainClock.nanos() }) { sent, cpuAtSend in
            let inputStart = DispatchTime.now().uptimeNanoseconds
            let cpuAtStart = mainClock.nanos()
            stageProbe.beginMainStage("input", now: inputStart)
            // Persist unrelated UI state while typing: board-style defaults
            // observation must not introduce a second window invalidation path.
            BossDefaults.store.set(input.string.count, forKey: probeKey)
            input.insertText("x", replacementRange: NSRange(location: NSNotFound, length: 0))
            host.layoutSubtreeIfNeeded()
            let inputEnd = DispatchTime.now().uptimeNanoseconds
            stageProbe.endMainStage(now: inputEnd)
            stageProbe.recordInputProbe(
                sentNanos: sent, startNanos: inputStart, endNanos: inputEnd,
                waitCPUNanos: cpuAtStart >= cpuAtSend ? cpuAtStart - cpuAtSend : 0)
            latencies.append(Double(inputEnd - sent) / 1_000_000)
        }
        producer.start()
        try await Task.sleep(for: .seconds(12))
        let tick = await producer.stop()
        do {
            try await wait("all mutation replies", detail: { ": newest update applied is \(newestAppliedUpdate(model)) of \(tick)" }) {
                BoardLoadProducer.hasAppliedAllEvents(tick, model: model)
            }
        } catch {
            stageFailureReason = error.localizedDescription
            throw error
        }
        try await Task.sleep(for: .milliseconds(200))
        let cpuSeconds = try mainCPUSeconds() - cpuStart
        let wallSeconds = Double(DispatchTime.now().uptimeNanoseconds - wallStart) / 1_000_000_000
        XCTAssertGreaterThan(latencies.count, 100)
        XCTAssertEqual(input.string.count, latencies.count)
        let after = UIUpdateCounters.shared.currentCounts()
        let sectionBuilds = after.workSectionBuilds - before.workSectionBuilds
        let layoutBuilds = after.boardLayoutBuilds - before.boardLayoutBuilds
        let cardSnapshots = after.cardSnapshotBuilds - before.cardSnapshotBuilds
        let windowBodies = after.windowBodyEvaluations - before.windowBodyEvaluations
        let sorted = latencies.sorted()
        let errorsAfterBaseline = errorObservations.filter { $0.uptime >= baselineUptime }.map(\.message)
        let rebuildCauses = boardRebuildDiagnostic(model.boardDiagnostics, since: baselineSequence, at: baselineUptime,
            sections: sectionBuilds, layouts: layoutBuilds)
        print("BOARD_LOAD done_earlier=\(Self.doneEarlierCardCount) mutations=\(tick) engine_events=\(after.engineEventsMainActor - before.engineEventsMainActor) inputs=\(sorted.count) publications=\(publications) window_publishes=\(windowPublishes) window_triggers=\(windowUpdates.recentTriggers) window_bodies=\(windowBodies) sections=\(sectionBuilds) layouts=\(layoutBuilds) card_snapshots=\(cardSnapshots) main_cpu_pct=\(100 * cpuSeconds / wallSeconds) p50_ms=\(sorted[sorted.count / 2]) p95_ms=\(sorted[sorted.count * 95 / 100]) max_ms=\(sorted.last!)")
        print("BOARD_LOAD_ERRORS all=\(errorObservations.map(\.message)) during_stream=\(errorsAfterBaseline)")
        XCTAssertEqual(
            sectionBuilds, 0,
            "payload updates must not rebuild board sections; board events since baseline: \(rebuildCauses)"
        )
        XCTAssertEqual(
            layoutBuilds, 0,
            "payload updates must not rebuild board layout; board events since baseline: \(rebuildCauses)"
        )
        XCTAssertTrue(
            windowUpdates.recentTriggers.allSatisfy { $0 == "workErrorMessage" },
            "unexpected WindowPresentationUpdates triggers during board/chat load: \(windowUpdates.recentTriggers)"
        )
        XCTAssertLessThanOrEqual(windowPublishes, 10, "board updates and chat typing must not invalidate WindowPresentationUpdates")
        XCTAssertLessThanOrEqual(
            windowBodies,
            UInt64(windowPublishes + 2),
            "WindowContentView body evaluations must stay bounded by WindowPresentationUpdates"
        )
        XCTAssertLessThanOrEqual(
            cardSnapshots,
            UInt64(tick * 2),
            "expanded Done Earlier cards must not be re-snapshotted on live updates"
        )
        XCTAssertEqual(model.task(withID: "task_card-499")?.name, "Card 499")
        succeeded = (testRun?.failureCount ?? 0) == failuresBefore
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

    /// The highest-numbered stream update the model shows: the stream's last once every reply is in.
    private func newestAppliedUpdate(_ model: ChatViewModel) -> Int {
        (0..<50).compactMap { model.task(withID: "task_card-\($0)")?.description.split(separator: " ").last }
            .compactMap { Int($0) }.max() ?? 0
    }

    private func wait(_ label: String, detail: () -> String = { "" }, _ predicate: () -> Bool) async throws {
        let deadline = Date().addingTimeInterval(30)
        while !predicate(), Date() < deadline { try await Task.sleep(for: .milliseconds(20)) }
        guard predicate() else { throw NSError(domain: "BoardLoad-" + label + detail(), code: 1) }
    }

    private func descendants(_ view: NSView) -> [NSView] {
        [view] + view.subviews.flatMap(descendants)
    }

    /// The zero-rebuild budget measures the stream, so setup has to be finished
    /// first. "Finished" is a state, not an elapsed time: the mounted board has
    /// built its layout, no board read or coalesced refetch is outstanding, and
    /// none of the setup's counters moved for a quiet second. On a loaded host
    /// any of these can land after a fixed sleep and be billed to the stream.
    private func waitForBoardToSettle(
        _ model: ChatViewModel,
        productID: String,
        layoutBuildsBeforeMount: UInt64
    ) async throws {
        let clock = ContinuousClock()
        let deadline = clock.now + .seconds(60)
        var last = UIUpdateCounters.shared.currentCounts()
        var quietSince = clock.now
        while clock.now < deadline {
            try await Task.sleep(for: .milliseconds(50))
            let counts = UIUpdateCounters.shared.currentCounts()
            let readsIdle = model.boardReadFences[productID].map {
                $0.trees.isEmpty && $0.patchRequestID == nil && !$0.needsTree && $0.queuedPatchItemIDs.isEmpty
            } ?? true
            let settled = counts.boardLayoutBuilds > layoutBuildsBeforeMount
                && readsIdle
                && model.pendingRefetchBursts.isEmpty
                && model.pendingWorkTreeRefetchTasks.isEmpty
                && counts.workSectionBuilds == last.workSectionBuilds
                && counts.boardLayoutBuilds == last.boardLayoutBuilds
                && counts.applyWorkTree == last.applyWorkTree
            last = counts
            if !settled {
                quietSince = clock.now
            } else if quietSince.duration(to: clock.now) >= .seconds(1) {
                return
            }
        }
        throw NSError(domain: "BoardLoad-settle", code: 1, userInfo: [
            NSLocalizedDescriptionKey: "board did not settle: layouts \(last.boardLayoutBuilds) "
                + "(before mount \(layoutBuildsBeforeMount)), fence "
                + "\(String(describing: model.boardReadFences[productID])), "
                + "bursts \(model.pendingRefetchBursts.keys.sorted()), "
                + "refetch tasks \(model.pendingWorkTreeRefetchTasks.keys.sorted())",
        ])
    }
}

/// One line even when the stream throws before reaching its rebuild assertions.
@MainActor
private func boardRebuildDiagnostic(
    _ trace: BoardDiagnostics, since sequence: Int, at baseline: TimeInterval,
    sections: UInt64, layouts: UInt64
) -> String {
    let events = trace.entries.filter {
        $0.sequence > sequence && ["invalidate", "section-build", "layout-build"].contains($0.event)
    }.map { entry -> [String: String] in
        var fields = entry.fields
        fields["event"] = entry.event
        fields["sequence"] = String(entry.sequence)
        fields["ms"] = String(format: "%.3f", (entry.uptime - baseline) * 1000)
        if let uptime = fields.removeValue(forKey: "trigger_uptime").flatMap(Double.init) {
            fields["trigger_ms"] = String(format: "%.3f", (uptime - baseline) * 1000)
        }
        return fields
    }
    let report: [String: Any] = [
        "sections": sections, "layouts": layouts, "events": events,
        "history_truncated": (trace.entries.first?.sequence ?? 0) > sequence + 1,
    ]
    let json = (try? JSONSerialization.data(withJSONObject: report, options: [.sortedKeys]))
        .map { String(decoding: $0, as: UTF8.self) } ?? "{}"
    return "BOARD_REBUILD_DIAG \(json)"
}

/// Work budgets complement elapsed time: they fail deterministically even on
/// a fast CI host, and distinguish a cheap unchanged value from rebuilding it.
@MainActor
final class BoardEventBudgetTests: XCTestCase {
    func testRepeatedSearchWritesDoNotRebuildAndChangedSearchStillFilters() {
        let (model, product, tasks) = fixture()
        model.applyEventForTest(tree(product, tasks))
        let layout = WorkPresentationValue(updates: model.presentationUpdates) { WorkBoardLayout(model: model) }
        model.presentationUpdates.flush()
        let initial = UIUpdateCounters.shared.currentCounts()
        for query in ["", "Card 499"] {
            if model.workSearchText != query {
                model.workSearchText = query
                model.presentationUpdates.flush()
            }
            let before = UIUpdateCounters.shared.currentCounts()
            // SwiftUI can deliver the same toolbar binding value after setup.
            model.workSearchText = query
            model.presentationUpdates.flush()
            let after = UIUpdateCounters.shared.currentCounts()
            XCTAssertEqual(after.workSectionBuilds, before.workSectionBuilds)
            XCTAssertEqual(after.boardLayoutBuilds, before.boardLayoutBuilds)
        }
        XCTAssertEqual(model.visibleWorkItems.map(\.id), [tasks.last!.id])
        XCTAssertGreaterThan(UIUpdateCounters.shared.currentCounts().boardLayoutBuilds, initial.boardLayoutBuilds)
        model.workSearchText = ""
        model.presentationUpdates.flush()
        XCTAssertEqual(Set(model.visibleWorkItems.map(\.id)), Set(tasks.map(\.id)))
        withExtendedLifetime(layout) {}
    }

    func testRebuildDiagnosticRetainsTriggerAfterRowTraffic() throws {
        let trace = BoardDiagnostics(capacity: 3)
        trace.recordInvalidation(keys: "1", source: "delayed-search-write", affectsLayout: true)
        let cause = try XCTUnwrap(trace.entries.last)
        let baseline = cause.uptime + 1
        for _ in 0..<4 { trace.record("item-apply") }
        trace.recordRebuild("layout-build")
        trace.recordRebuild("section-build", ["column": "doing"])
        let line = boardRebuildDiagnostic(trace, since: cause.sequence, at: baseline, sections: 1, layouts: 1)
        XCTAssertTrue(line.hasPrefix("BOARD_REBUILD_DIAG "))
        XCTAssertFalse(line.contains("\n"))
        let data = Data(line.dropFirst("BOARD_REBUILD_DIAG ".count).utf8)
        let report = try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [String: Any])
        XCTAssertEqual(report["sections"] as? Int, 1)
        XCTAssertEqual(report["layouts"] as? Int, 1)
        XCTAssertEqual(report["history_truncated"] as? Bool, true)
        let events = try XCTUnwrap(report["events"] as? [[String: String]])
        XCTAssertEqual(events.map { $0["event"] }, ["layout-build", "section-build"])
        for event in events {
            XCTAssertEqual(event["trigger"], "delayed-search-write")
            XCTAssertEqual(event["trigger_sequence"], String(cause.sequence))
            XCTAssertEqual(event["trigger_ms"], "-1000.000")
            XCTAssertNotNil(event["ms"].flatMap(Double.init))
            XCTAssertNil(event["trigger_uptime"])
        }
    }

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
        let cpuStart = Self.threadCPUSeconds()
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
        let cpuMsPerEvent = (Self.threadCPUSeconds() - cpuStart) * 1000 / 500
        let after = UIUpdateCounters.shared.currentCounts()
        let sorted = elapsed.sorted()
        print("BOARD_BUDGET runtime_events=500 tree=\(after.applyWorkTree - before.applyWorkTree) sections=\(after.workSectionBuilds - before.workSectionBuilds) layouts=\(after.boardLayoutBuilds - before.boardLayoutBuilds) cards=\(after.cardSnapshotBuilds - before.cardSnapshotBuilds) mean_ms=\(elapsed.reduce(0,+) / 500) p95_ms=\(sorted[475]) cpu_ms=\(cpuMsPerEvent)")
        XCTAssertEqual(after.applyWorkTree - before.applyWorkTree, 0)
        XCTAssertEqual(after.workSectionBuilds - before.workSectionBuilds, 0)
        XCTAssertEqual(after.boardLayoutBuilds - before.boardLayoutBuilds, 0)
        XCTAssertLessThanOrEqual(after.cardSnapshotBuilds - before.cardSnapshotBuilds, 500)
        XCTAssertEqual(windowPublishes, 0, "runtime changes must not invalidate the window")
        model.updateBoardLoad { $0.noteProgress("load", BoardLoadProgress(engineElapsedMs: 1), started: true) }
        model.updateBoardLoad { $0.noteSnapshot("load") }
        XCTAssertEqual(windowPublishes, 0, "refresh progress must stay local to the loading indicator")
        model.isBossPanelCollapsed.toggle()
        XCTAssertEqual(windowPublishes, 1, "window controls must remain live")
        withExtendedLifetime((layout, rows, windowSubscription)) {}
    }

    func testExpandedDoneEarlierMatchesCollapsedBudgetAndSkipsDoneSnapshots() {
        let earlierKey = WorkBoardSectionCollapse.storageKey(sectionID: "done-earlier")
        let priorEarlier = BossDefaults.store.object(forKey: earlierKey)
        defer {
            if let priorEarlier {
                BossDefaults.store.set(priorEarlier, forKey: earlierKey)
            } else {
                BossDefaults.store.removeObject(forKey: earlierKey)
            }
        }

        struct RunMetrics: Equatable {
            let applyWorkTree: UInt64
            let workSectionBuilds: UInt64
            let boardLayoutBuilds: UInt64
            let cardSnapshotBuilds: UInt64
            let windowPublishes: Int
        }

        func run(expandDoneEarlier: Bool, mountDoingRows: Bool) -> (RunMetrics, Double) {
            BossDefaults.store.set(expandDoneEarlier, forKey: earlierKey)
            let (model, product, liveTasks, doneTasks) = fixtureWithDoneEarlier()
            model.applyEventForTest(tree(product, liveTasks + doneTasks))
            let earlierSection = model.workSections(in: .done).first { $0.id == "done-earlier" }
            XCTAssertEqual(earlierSection?.items.count, doneTasks.count)
            XCTAssertEqual(
                WorkBoardSectionCollapse.isExpanded(sectionID: "done-earlier", defaultExpanded: false),
                expandDoneEarlier
            )
            let layout = WorkPresentationValue(updates: model.presentationUpdates) { WorkBoardLayout(model: model) }
            let doingRows = mountDoingRows
                ? liveTasks.prefix(50).map { WorkCardRenderState(model: model, id: $0.id, column: .doing, style: .classic) }
                : []
            let doneRows = expandDoneEarlier
                ? doneTasks.map { WorkCardRenderState(model: model, id: $0.id, column: .done, style: .classic) }
                : []
            model.presentationUpdates.flush()
            let window = WindowPresentationUpdates(model: model)
            var windowPublishes = 0
            let windowSubscription = window.objectWillChange.sink { windowPublishes += 1 }
            let before = UIUpdateCounters.shared.currentCounts()
            let cpuStart = Self.threadCPUSeconds()
            for tick in 0..<500 {
                var task = liveTasks[tick % 50]
                task.ciRequiredState = (tick / 50) % 2 == 0 ? "pending" : "success"
                let runtime = WorkTaskRuntime(workItemID: task.id, executionStatus: "running", runStatus: "running",
                    executionID: "worker-\(tick % 50)", dispatchRetryAt: String(tick), dispatchWaitReason: nil, dispatchWaitSince: nil)
                model.boardReadFences["load"] = BoardReadFence(patchRequestID: "patch-\(tick)")
                model.applyEventForTest(.workRuntimePatch(productId: "load", cards: [WorkRuntimePatchCard(item: .task(task), runtime: runtime)],
                    absent: [], isComplete: true, requestId: "patch-\(tick)", revision: UInt64(tick)))
                if tick % 50 == 0 {
                    let phase = tick / 50
                    var doingSections: [String: DoingSection] = [:]
                    var queuedDispatch: [String: QueuedDispatch] = [:]
                    for index in 0..<50 {
                        let id = liveTasks[index].id
                        if index == phase % 50 {
                            doingSections[id] = .queued
                            queuedDispatch[id] = QueuedDispatch(pool: .main, position: 1, nextUp: true)
                        } else {
                            doingSections[id] = .coding
                        }
                    }
                    model.applyEventForTest(.workerLiveStatesList(
                        states: [],
                        doingSections: doingSections,
                        queuedDispatch: queuedDispatch,
                        requestID: nil
                    ))
                }
                model.presentationUpdates.flush()
            }
            model.presentationUpdates.noteClockTick()
            model.presentationUpdates.flush()
            let cpuSeconds = Self.threadCPUSeconds() - cpuStart
            let after = UIUpdateCounters.shared.currentCounts()
            let metrics = RunMetrics(
                applyWorkTree: after.applyWorkTree - before.applyWorkTree,
                workSectionBuilds: after.workSectionBuilds - before.workSectionBuilds,
                boardLayoutBuilds: after.boardLayoutBuilds - before.boardLayoutBuilds,
                cardSnapshotBuilds: after.cardSnapshotBuilds - before.cardSnapshotBuilds,
                windowPublishes: windowPublishes
            )
            withExtendedLifetime((layout, doingRows, doneRows, windowSubscription)) {}
            return (metrics, cpuSeconds)
        }

        let (collapsed, collapsedCPU) = run(expandDoneEarlier: false, mountDoingRows: true)
        let (expanded, expandedCPU) = run(expandDoneEarlier: true, mountDoingRows: true)
        let (doneOnly, _) = run(expandDoneEarlier: true, mountDoingRows: false)
        print("BOARD_BUDGET_DONE_EARLIER done_cards=\(BoardResponsivenessTests.doneEarlierCardCount) collapsed_sections=\(collapsed.workSectionBuilds) expanded_sections=\(expanded.workSectionBuilds) collapsed_layouts=\(collapsed.boardLayoutBuilds) expanded_layouts=\(expanded.boardLayoutBuilds) collapsed_cards=\(collapsed.cardSnapshotBuilds) expanded_cards=\(expanded.cardSnapshotBuilds) done_only_cards=\(doneOnly.cardSnapshotBuilds) collapsed_cpu_ms=\(collapsedCPU * 1000) expanded_cpu_ms=\(expandedCPU * 1000)")
        XCTAssertEqual(collapsed.applyWorkTree, 0)
        XCTAssertEqual(expanded.applyWorkTree, collapsed.applyWorkTree)
        XCTAssertEqual(expanded.workSectionBuilds, collapsed.workSectionBuilds)
        XCTAssertEqual(expanded.boardLayoutBuilds, collapsed.boardLayoutBuilds)
        XCTAssertEqual(expanded.cardSnapshotBuilds, collapsed.cardSnapshotBuilds)
        XCTAssertEqual(doneOnly.cardSnapshotBuilds, 0, "done-column cards must never be re-snapshotted on live updates, doing-section transitions, queued-dispatch transitions, or clock ticks")
        XCTAssertEqual(collapsed.windowPublishes, 0)
        XCTAssertEqual(expanded.windowPublishes, 0)
    }

    func testEveryWindowInputBumpsGeneration() {
        let (model, product, tasks) = fixture()
        let window = WindowPresentationUpdates(model: model)
        var last = window.generation
        func assertBumps(_ label: String, _ mutate: () -> Void) {
            mutate()
            XCTAssertGreaterThan(window.generation, last, "\(label) must bump WindowPresentationUpdates.generation")
            last = window.generation
        }
        func assertSilent(_ label: String, _ mutate: () -> Void) {
            mutate()
            XCTAssertEqual(window.generation, last, "\(label) must NOT bump WindowPresentationUpdates.generation")
        }

        assertBumps("navigationMode") { model.navigationMode = model.navigationMode == .work ? .agents : .work }
        assertBumps("isConnected") { model.isConnected.toggle() }
        assertBumps("isWorkSidebarHidden") { model.isWorkSidebarHidden.toggle() }
        assertBumps("isAutomationsSidebarHidden") { model.isAutomationsSidebarHidden.toggle() }
        assertBumps("workSearchText") { model.workSearchText = "needle" }
        assertBumps("selectedWorkProductID") { model.selectedWorkProductID = "other" }
        assertBumps("selectedProjectFilterIDs") { model.selectedProjectFilterIDs = ["p1"] }
        XCTAssertTrue(model.products.isEmpty)
        assertBumps("product list loading") {
            model.productListLoad = .loading(requestID: "initial", since: Date())
        }
        assertBumps("product list failed while empty") {
            model.productListLoad = .failed(message: "database is locked")
        }
        assertBumps("product list retry while empty") {
            model.productListLoad = .loading(requestID: "retry", since: Date())
        }
        assertBumps("product list loaded empty") { model.productListLoad = .loaded }
        XCTAssertTrue(model.products.isEmpty)
        assertSilent("unchanged product list state") { model.productListLoad = .loaded }
        assertBumps("products") { model.products = [product] }
        let project = WorkProject(id: "proj-1", productID: product.id, name: "P1", slug: "p1", description: "",
            goal: "", status: "active", priority: "medium", createdAt: "100", updatedAt: "100")
        assertBumps("projectsByProductID") { model.projectsByProductID = [product.id: [project]] }
        assertBumps("boardLoad first arrival") { model.updateBoardLoad { $0.noteSnapshot(product.id) } }
        assertSilent("boardLoad progress") {
            model.updateBoardLoad { $0.noteProgress(product.id, BoardLoadProgress(engineElapsedMs: 5), started: true) }
        }
        assertBumps("plannerInspectorProjectID") { model.plannerInspectorProjectID = project.id }
        assertBumps("editorialControlsProductID") { model.editorialControlsProductID = product.id }
        assertBumps("pendingParkRequest") { model.pendingParkRequest = ParkRequest(id: "t1", name: "Task", isProject: false) }
        assertBumps("pendingPauseOverrideConfirmation") {
            model.pendingPauseOverrideConfirmation = ChatViewModel.PauseOverrideConfirmation(
                taskID: "t1", taskName: "Task", column: .doing, group: nil,
                pauseReason: "paused", pausedSinceEpochS: nil, informationalBlockers: [])
        }
        assertBumps("coordinatorModelRecreateConfirmation") {
            model.coordinatorModelRecreateConfirmation = CoordinatorModelRecreateConfirmation(
                currentModel: "a", requestedModel: "b", expectedSpawnToken: "tok")
        }
        assertBumps("showConnectionLostBanner") { model.showConnectionLostBanner.toggle() }
        assertBumps("engineSupervisionState") { model.setEngineSupervisionStateForTest(.restarting(attempt: 1, retryAfter: 1)) }
        assertBumps("engineHealthIssues") {
            model.engineHealthIssues = [EngineHealthIssue(kind: "k", severity: "warning", title: "T", body: "B")]
        }
        assertBumps("disconnectedActionNotice") { model.disconnectedActionNotice = "offline" }
        assertBumps("hasUnsentActions") { model.hasUnsentActions.toggle() }
        assertBumps("workErrorMessage") { model.workErrorMessage = "boom" }
        assertBumps("isRestartingEngine") { model.setIsRestartingEngineForTest(true) }
        assertBumps("isBossPanelCollapsed") { model.isBossPanelCollapsed.toggle() }
        assertBumps("bossPanelWidth") { model.bossPanelWidth += 40 }
        assertBumps("coordinatorUpdateAvailable") { model.coordinatorUpdateAvailable = "2.0" }
        assertBumps("coordinatorAdapterUpdateAvailable") { model.coordinatorAdapterUpdateAvailable = "2.1" }
        assertBumps("attachedCoordinatorBackend") { model.attachedCoordinatorBackend = .chat }
        assertBumps("navigator.mode") { model.navigator.mode = .navigator }
        assertBumps("pendingWorkCreateRequest") { model.pendingWorkCreateRequest = WorkCreateRequest(kind: .product) }
        assertBumps("pendingWorkEditRequest") { model.pendingWorkEditRequest = WorkEditRequest(item: .task(tasks[0])) }
        let critical = CriticalPriorityRequest([
            "id": "req-1", "ask": "Need help",
            "items": [["id": "t1", "name": "Task"]], "expires_at": Date().timeIntervalSince1970 + 60
        ])!
        assertBumps("criticalPriorityRequests") { model.criticalPriorityRequests = [critical] }
        assertBumps("engineSettings") {
            model.engineSettings = [EngineSetting(key: "k", description: "d", defaultEnabled: false, enabled: true)]
        }
        assertBumps("featureFlags") {
            model.featureFlags = [FeatureFlag(name: "f", description: "d", category: "c", defaultEnabled: false, enabled: true, capabilityPresent: true)]
        }

        // Row payloads and runtime dictionaries must never invalidate the window.
        assertSilent("tasksByProjectID") { model.tasksByProjectID = [project.id: [tasks[0]]] }
        assertSilent("taskRuntimesByID") {
            model.taskRuntimesByID = [tasks[0].id: WorkTaskRuntime(workItemID: tasks[0].id, executionStatus: "running",
                runStatus: "running", executionID: "w1", dispatchRetryAt: nil, dispatchWaitReason: nil, dispatchWaitSince: nil)]
        }
        assertSilent("doingSectionsByID") { model.doingSectionsByID = [tasks[0].id: .coding] }
        assertSilent("queuedDispatchByID") {
            model.queuedDispatchByID = [tasks[0].id: QueuedDispatch(pool: .main, position: 1, nextUp: true)]
        }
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

    func testUnchangedProductAndProjectListsDoNotRebuildBoard() {
        let (model, product, tasks) = fixture()
        let project = WorkProject(id: "proj-1", productID: product.id, name: "P1", slug: "p1", description: "",
            goal: "", status: "active", priority: "medium", createdAt: "100", updatedAt: "100")
        model.applyEventForTest(tree(product, tasks))
        model.applyEventForTest(.productsList(products: [product]))
        model.applyEventForTest(.projectsList(productId: product.id, projects: [project]))
        let layout = WorkPresentationValue(updates: model.presentationUpdates) { WorkBoardLayout(model: model) }
        model.presentationUpdates.flush()
        let before = UIUpdateCounters.shared.currentCounts()
        for _ in 0..<5 {
            model.applyEventForTest(.productsList(products: [product]))
            model.applyEventForTest(.projectsList(productId: product.id, projects: [project]))
            model.presentationUpdates.flush()
        }
        let after = UIUpdateCounters.shared.currentCounts()
        XCTAssertEqual(after.workSectionBuilds - before.workSectionBuilds, 0,
            "an unchanged product or project list must not rebuild sections")
        XCTAssertEqual(after.boardLayoutBuilds - before.boardLayoutBuilds, 0,
            "an unchanged product or project list must not rebuild the layout")

        var renamedProduct = product
        renamedProduct.name = "Renamed"
        model.applyEventForTest(.productsList(products: [renamedProduct]))
        model.presentationUpdates.flush()
        XCTAssertEqual(model.products, [renamedProduct])
        let afterProductChange = UIUpdateCounters.shared.currentCounts()
        XCTAssertGreaterThan(afterProductChange.boardLayoutBuilds, before.boardLayoutBuilds,
            "a changed product list must still rebuild the layout")

        var renamedProject = project
        renamedProject.name = "Renamed"
        model.applyEventForTest(.projectsList(productId: product.id, projects: [renamedProject]))
        model.presentationUpdates.flush()
        XCTAssertEqual(model.projectsByProductID[product.id], [renamedProject])
        XCTAssertGreaterThan(UIUpdateCounters.shared.currentCounts().boardLayoutBuilds,
            afterProductChange.boardLayoutBuilds, "a changed project list must still rebuild the layout")
        withExtendedLifetime(layout) {}
    }

    func testWorkErrorPublicationsDoNotRebuildBoard() {
        let (model, product, tasks) = fixture()
        model.applyEventForTest(tree(product, tasks))
        let layout = WorkPresentationValue(updates: model.presentationUpdates) { WorkBoardLayout(model: model) }
        let window = WindowPresentationUpdates(model: model)
        model.presentationUpdates.flush()
        let before = UIUpdateCounters.shared.currentCounts()
        for index in 0..<7 {
            model.workErrorMessage = "critical-priority request failure \(index)"
            model.presentationUpdates.flush()
        }
        let after = UIUpdateCounters.shared.currentCounts()
        XCTAssertEqual(window.recentTriggers, Array(repeating: "workErrorMessage", count: 7))
        XCTAssertEqual(after.workSectionBuilds - before.workSectionBuilds, 0,
            "chrome error banners must not rebuild board sections")
        XCTAssertEqual(after.boardLayoutBuilds - before.boardLayoutBuilds, 0,
            "chrome error banners must not rebuild board layout")
        withExtendedLifetime((layout, window)) {}
    }

    func testPayloadCacheStaysFreshAndStructuralChangesStillRebuild() {
        let (model, product, tasks) = fixture()
        model.applyEventForTest(tree(product, tasks))
        let layout = WorkPresentationValue(updates: model.presentationUpdates) { WorkBoardLayout(model: model) }
        let row = WorkCardRenderState(model: model, id: tasks[0].id, column: .doing, style: .classic)
        model.presentationUpdates.flush()
        let before = UIUpdateCounters.shared.currentCounts()
        let closedCard = row.value
        var updated = tasks[0]
        updated.description = "Fresh details"
        updated.updatedAt = "200"
        model.applyEventForTest(.workItemUpdated(item: .task(updated)))
        model.presentationUpdates.flush()
        XCTAssertEqual(row.value, closedCard, "A closed card must not publish undisplayed brief changes")
        XCTAssertEqual(model.workItems(in: .doing).first { $0.id == updated.id }, updated)
        XCTAssertEqual(model.workSections(in: .doing).flatMap(\.items).first { $0.id == updated.id }, updated)
        XCTAssertEqual(UIUpdateCounters.shared.currentCounts().boardLayoutBuilds, before.boardLayoutBuilds)
        model.selectWorkCard(updated.id)
        model.presentationUpdates.flush()
        XCTAssertEqual(row.value?.task, updated, "Opening the popover must load the complete fresh task")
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
        let closedCard = row.value
        var next = tasks
        next[0].description = "Snapshot payload"
        model.applyEventForTest(tree(product, next))
        model.presentationUpdates.flush()
        XCTAssertEqual(row.value, closedCard, "Snapshot prose changes must not invalidate a closed card")
        XCTAssertEqual(model.task(withID: next[0].id), next[0])
        XCTAssertEqual(UIUpdateCounters.shared.currentCounts().boardLayoutBuilds, before.boardLayoutBuilds)
        model.selectWorkCard(next[0].id)
        model.presentationUpdates.flush()
        XCTAssertEqual(row.value?.task, next[0], "Opening the popover must use the latest snapshot payload")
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
        let defaults = UserDefaults(suiteName: "BoardBudget.\(UUID().uuidString)")!
        let model = ChatViewModel(socketPath: "/tmp/boss-load-\(UUID().uuidString).sock", defaults: defaults)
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

    private func fixtureWithDoneEarlier(
        doneCount: Int = BoardResponsivenessTests.doneEarlierCardCount
    ) -> (ChatViewModel, WorkProduct, [WorkTask], [WorkTask]) {
        let (model, product, liveTasks) = fixture()
        let doneTasks = (0..<doneCount).map { index in
            WorkTask(id: "task_done-\(index)", productID: "load", projectID: nil, kind: "task", name: "Done Card \(index)",
                description: "", status: "done", priority: "medium", ordinal: index,
                prURL: nil, deletedAt: nil, createdAt: "2025-01-01T00:00:00Z",
                updatedAt: "2025-01-01T00:00:00Z", completedAt: "2025-01-01T00:00:00Z")
        }
        return (model, product, liveTasks, doneTasks)
    }

    private func tree(_ product: WorkProduct, _ tasks: [WorkTask]) -> EngineEvent {
        .workTree(product: product, projects: [], tasks: tasks, chores: [], taskRuntimes: [], dependencies: [], ideas: [])
    }

    private static func threadCPUSeconds() -> Double {
        let thread = mach_thread_self()
        defer { mach_port_deallocate(mach_task_self_, thread) }
        var info = thread_basic_info()
        var count = mach_msg_type_number_t(MemoryLayout<thread_basic_info>.size / MemoryLayout<integer_t>.size)
        let result = withUnsafeMutablePointer(to: &info) { pointer in
            pointer.withMemoryRebound(to: integer_t.self, capacity: Int(count)) {
                thread_info(thread, thread_flavor_t(THREAD_BASIC_INFO), $0, &count)
            }
        }
        guard result == KERN_SUCCESS else { return 0 }
        return Double(info.user_time.seconds + info.system_time.seconds)
            + Double(info.user_time.microseconds + info.system_time.microseconds) / 1_000_000
    }
}
