import AppKit
import os
import SwiftUI
import UpdateCore

/// The same full window and replay are used by Instruments and the CI guard.
/// No engine is launched, and outbound requests never leave this fixture.
@MainActor
final class BossIdleScenario {
    enum Surface: String, CaseIterable {
        case kanban, navigator, agents, coordinator
    }

    let model: ChatViewModel
    let window: NSWindow
    private let defaultsName = "BossIdle.\(UUID().uuidString)"
    private let workers: [WorkerLiveState]
    private let tasks: [WorkTask]
    private let doingSections: [String: DoingSection]
    private var publishedWorkers: [WorkerLiveState] = []

    init(compositor: Bool = false, hostWindow: Bool = true) {
        let defaults = UserDefaults(suiteName: defaultsName)!
        model = ChatViewModel(socketPath: "/tmp/boss-idle-\(UUID().uuidString).sock", defaults: defaults)
        model.engine.simulateConnectedForTesting = true
        model.isConnected = true
        model.selectedWorkProductID = "idle-product"
        model.setNavigationMode(.work, refreshWorkOnEntry: false)
        let product = WorkProduct(id: "idle-product", name: "Performance workspace", slug: "performance",
            description: "", repoRemoteURL: nil, status: "active", createdAt: "100", updatedAt: "100")
        let projects = (0..<10).map {
            WorkProject(id: "idle-project-\($0)", productID: product.id, name: "Project \($0)", slug: "project-\($0)",
                description: "", goal: "", status: "active", priority: "medium", createdAt: "100", updatedAt: "100")
        }
        let tasks = (0..<500).map { index in
            var task = WorkTask(id: "idle-task-\(index)", productID: product.id, projectID: projects[index % 10].id,
                kind: "task", name: "Verify project change \(index)", description: "Review the implementation and its evidence.",
                status: index < 50 ? "active" : "todo", priority: "medium", ordinal: index,
                prURL: nil, deletedAt: nil, createdAt: "100", updatedAt: "100")
            task.navigator = NavigatorProjection.parse([
                "version": 1, "root_task_id": task.id,
                "root": ["section": index < 50 ? "working" : "backlog", "sort_key": String(format: "%04d", index),
                    "default_detail": "activity", "reason": ["type": "active", "activity": "coding"],
                    "reason_label": "Working", "revisions": ["open": 0, "total": 0],
                    "activities": index < 50 ? [["execution_id": "idle-run-\(index)", "task_id": task.id]] : [],
                    "actions": [], "commands": []] as [String: Any]
            ])
            return task
        }
        let workers = (0..<50).map { index in
            WorkerLiveState(name: "Spock", slotId: index + 1, runId: "idle-run-\(index)", model: "gpt-6",
                shellPid: 0, lastEventAt: nil, currentTool: "Read", lastToolEndedAt: nil, activity: .working,
                liveStatus: "Inspecting project files", liveStatusAt: nil, recoveryStatus: nil, tmuxHosted: true,
                agentType: "coding",
                projectId: projects[index % 10].id, projectName: projects[index % 10].name,
                hostId: WorkerLiveState.localHostId, startedAt: "2026-12-14T12:00:00Z", pool: "main",
                workItemId: tasks[index].id,
                workItemName: tasks[index].name, productId: product.id,
                conversationFeed: compositor && index == 0)
        }
        let runtimes = tasks.prefix(50).enumerated().map { index, task in
            WorkTaskRuntime(workItemID: task.id, executionStatus: "running", runStatus: "running",
                executionID: workers[index].runId, dispatchRetryAt: nil, dispatchWaitReason: nil, dispatchWaitSince: nil)
        }
        self.tasks = tasks
        self.workers = workers
        let doingSections = Dictionary(uniqueKeysWithValues: tasks.prefix(50).map { ($0.id, DoingSection.coding) })
        self.doingSections = doingSections
        model.applyEventForTest(.productsList(products: [product]))
        model.applyEventForTest(.workTree(product: product, projects: projects, tasks: tasks, chores: [],
            taskRuntimes: runtimes, dependencies: [], ideas: []))
        model.applyEventForTest(.workerLiveStatesList(states: workers, doingSections: doingSections))
        if compositor { CompositorFixtureData.seed(model) }
        model.coordinatorChat.appSessionRegistered()
        model.coordinatorChat.loadFixture(items: CoordinatorChatPerformanceFixture.model(historyItems: 500).items)
        model.isBossPanelCollapsed = false
        model.bossPanelWidth = 420
        let rect = NSRect(x: 0, y: 0, width: 1500, height: 900)
        if compositor {
            window = CompositorTestWindow(contentRect: rect,
                styleMask: [.titled, .closable, .resizable], backing: .buffered, defer: false)
        } else {
            window = NSWindow(contentRect: rect,
                styleMask: [.titled, .closable, .resizable], backing: .buffered, defer: false)
        }
        window.isReleasedWhenClosed = false
        if hostWindow {
            window.contentView = AppIdleHostingView(rootView: ContentView(model: model)
                .environmentObject(model).environmentObject(UpdateModel.placeholder()))
            window.contentView?.layoutSubtreeIfNeeded()
        }
    }

    func show(_ surface: Surface) async throws {
        for task in tasks.prefix(50) { model.applyEventForTest(.workItemUpdated(item: .task(task))) }
        model.applyEventForTest(.workerLiveStatesList(states: workers, doingSections: doingSections))
        model.setNavigationMode(surface == .agents ? .agents : .work, refreshWorkOnEntry: false)
        model.setWorkViewMode(surface == .navigator ? .navigator : .kanban)
        model.isBossPanelCollapsed = surface != .coordinator
        if surface == .navigator { model.selectNavigatorRoot(tasks[0].id) }
        try await Task.sleep(for: .seconds(3))
        guard model.liveWorkerStates.byRunID.values.filter(\.isLocalMember).count == workers.count else {
            throw NSError(domain: "IdleReplayMissingLocalWorkers", code: 1)
        }
        guard model.navigatorSnapshot.sections.flatMap(\.rows).filter({
            NavigatorRowPresentation.isWorkerActive(row: $0, liveStates: model.liveWorkerStates.byRunID)
        }).count == workers.count else {
            throw NSError(domain: "IdleReplayMissingActiveIndicators", code: 1)
        }
    }

    func measure(_ surface: Surface, changing: Bool?, seconds: Double = 5) async throws -> [String: Double] {
        guard model.isConnected, model.coordinatorChat.isConnected else {
            throw NSError(domain: "IdleReplayDisconnected", code: 1)
        }
        let producer = changing.map { replay(changing: $0) }
        let probe = try AppIdleMeasurement()
        let deliveredBefore = UIUpdateCounters.shared.currentCounts().engineEventsMainActor
        let signposter = OSSignposter(subsystem: "com.boss.app", category: "PointsOfInterest")
        let state = signposter.beginInterval("surface", "\(surface.rawValue, privacy: .public) changing=\(String(describing: changing), privacy: .public)")
        producer?.start()
        try await Task.sleep(for: .seconds(seconds))
        let sent = await producer?.stop() ?? 0
        // Drain outstanding events before recording counters; do not force a
        // layout pass or insert per-frame work while measuring natural idleness.
        try await waitForReplay {
            UIUpdateCounters.shared.currentCounts().engineEventsMainActor - deliveredBefore == sent * 3
        }
        var result = try probe.finish()
        result["offered_batches"] = Double(sent)
        result["local_workers"] = Double(model.liveWorkerStates.byRunID.values.filter(\.isLocalMember).count)
        signposter.endInterval("surface", state)
        return result
    }

    /// `forceQueued` is the reproduction case for a key that arrives together
    /// with replayed traffic: the batch is emitted on the main thread as the key
    /// is queued, and the key is inserted only after that batch has been
    /// delivered and laid out. `scheduleMs` is then the wait behind both.
    ///
    /// `extraKeyWork` runs on the main thread inside each key's measured insert,
    /// so a test can show that added work or blocking is counted.
    func measureTyping(seconds: Double = 5, forceQueued: Bool = false,
                       extraKeyWork: (@MainActor (_ key: Int) -> Void)? = nil) async throws -> AppIdleTypingSample {
        guard let host = window.contentView,
              let input = CoordinatorChatPerformanceFixture.textView(in: host), input.isEditable,
              model.isConnected, model.coordinatorChat.isConnected else {
            throw NSError(domain: "IdleReplayMissingComposer", code: 1)
        }
        input.isAutomaticTextCompletionEnabled = false
        input.isContinuousSpellCheckingEnabled = false
        let initial = input.string
        let deliveredBefore = UIUpdateCounters.shared.currentCounts().engineEventsMainActor
        var latencies: [Double] = []
        var scheduleMs: [Double] = []
        var scheduleCpuMs: [Double] = []
        var workMs: [Double] = []
        var workCpuMs: [Double] = []
        var insertMs: [Double] = []
        var layoutMs: [Double] = []
        var priorities: [Int] = []
        let watchdog = AppIdleTypingWatchdog()
        defer { _ = watchdog.finish() }
        let probe = try AppIdleMeasurement()
        let mainThread = AppIdleThreadCPU()
        let insert: @MainActor (UInt64, Double?) -> Void = { sent, cpuSent in
            let started = DispatchTime.now().uptimeNanoseconds
            let cpuBefore = try? mainThread.seconds()
            let timing = watchdog.measure(key: latencies.count) {
                extraKeyWork?(latencies.count)
                input.insertText("x", replacementRange: NSRange(location: NSNotFound, length: 0))
            } layout: {
                host.layoutSubtreeIfNeeded()
            }
            let cpuAfter = try? mainThread.seconds()
            let ended = DispatchTime.now().uptimeNanoseconds
            priorities.append(mainThread.priority())
            insertMs.append(timing.insertMs)
            layoutMs.append(timing.layoutMs)
            scheduleMs.append(Double(started - sent) / 1_000_000)
            workMs.append(Double(ended - started) / 1_000_000)
            scheduleCpuMs.append(AppIdleThreadCPU.milliseconds(from: cpuSent, to: cpuBefore))
            workCpuMs.append(AppIdleThreadCPU.milliseconds(from: cpuBefore, to: cpuAfter))
            latencies.append(Double(ended - sent) / 1_000_000)
        }
        var queuedKeys: UInt64 = 0
        let insertBehindBatch: @MainActor (UInt64, Double?) -> Void = { sent, cpuSent in
            queuedKeys += 1
            Self.whenDelivered(deliveredBefore + queuedKeys * 3) {
                host.layoutSubtreeIfNeeded()
                insert(sent, cpuSent)
            }
        }
        let producer = replay(changing: true, mainThread: mainThread, emitOnMain: forceQueued,
                              input: forceQueued ? insertBehindBatch : insert)
        producer.start()
        try await Task.sleep(for: .seconds(seconds))
        let offered = await producer.stop()
        try await waitForReplay {
            latencies.count == offered
                && UIUpdateCounters.shared.currentCounts().engineEventsMainActor - deliveredBefore == offered * 3
        }
        let measured = try probe.finish()
        let environment = AppIdleHostEnvironment.current()
        guard latencies.count == offered, input.string == initial + String(repeating: "x", count: offered),
              model.coordinatorChat.draft == input.string else {
            throw NSError(domain: "IdleReplayLostInput", code: 1)
        }
        let wall = measured["seconds"] ?? 0
        let cpuPercent = measured["main_cpu_percent"] ?? 0
        let sample = AppIdleTypingSample(
            latenciesMs: latencies,
            scheduleMs: scheduleMs,
            scheduleCpuMs: scheduleCpuMs,
            workMs: workMs,
            workCpuMs: workCpuMs,
            insertMs: insertMs,
            layoutMs: layoutMs,
            stalls: watchdog.finish(),
            mainCPUMs: cpuPercent / 100 * wall * 1000,
            wallMs: wall * 1000,
            replayedEvents: Int(measured["engine_events"] ?? 0),
            host: environment.host,
            processors: environment.processors,
            loadAverage: environment.loadAverage,
            mainPriorityMin: priorities.min() ?? -1
        )
        print(sample.line)
        fflush(stdout)
        return sample
    }

    private func replay(changing: Bool, mainThread: AppIdleThreadCPU? = nil, emitOnMain: Bool = false,
                        input: (@MainActor (UInt64, Double?) -> Void)? = nil) -> BossIdleReplay {
        BossIdleReplay(engine: model.engine, batches: eventBatches(changing: changing), mainThread: mainThread,
            emitOnMain: emitOnMain, input: input)
    }

    /// Re-queues on the main thread until `count` events have been delivered,
    /// because a long drain yields part way through a batch.
    private static func whenDelivered(_ count: UInt64, _ body: @escaping @MainActor () -> Void) {
        DispatchQueue.main.async {
            guard UIUpdateCounters.shared.currentCounts().engineEventsMainActor >= count else {
                return whenDelivered(count, body)
            }
            body()
        }
    }

    private func waitForReplay(_ delivered: () -> Bool) async throws {
        let deadline = ContinuousClock.now + .seconds(1)
        while !delivered() {
            guard ContinuousClock.now < deadline else {
                throw NSError(domain: "IdleReplayDidNotDrain", code: 1)
            }
            // The production drain can yield between events. Wait for actual
            // delivery, including the final partial batch, before measuring.
            try await Task.sleep(for: .milliseconds(1))
        }
    }

    /// `alongside` runs inside each event's window, right after the event is
    /// delivered, so a test can place unrelated app work there deliberately.
    func measureSingleUpdates(revision: Int = 1, alongside: () -> Void = {}) async throws -> [[String: Double]] {
        // Let the preceding stream's final presentation transaction settle
        // before attributing work to a single new event.
        try await Task.sleep(for: .milliseconds(400))
        let events = eventBatches(changing: true, revision: revision)[0]
        var results: [[String: Double]] = []
        for event in events {
            let probe = try AppIdleMeasurement()
            model.engine.emitForTesting(event)
            alongside()
            try await Task.sleep(for: .milliseconds(400))
            results.append(try probe.finish())
        }
        return results
    }

    /// One engine-shaped live-state publication, for scenes that drive their
    /// own run loop. Each revision changes one worker's status, tool and
    /// activity; every fifth also drops a worker, which the next one restores.
    func publishWorkerUpdate(revision: Int) {
        if publishedWorkers.isEmpty { publishedWorkers = workers }
        let index = revision % publishedWorkers.count
        publishedWorkers[index] = Self.updated(publishedWorkers[index],
            tool: revision.isMultiple(of: 2) ? "Bash" : "Edit",
            activity: revision.isMultiple(of: 3) ? .waitingForInput : .working,
            status: "Inspecting project update \(revision)")
        var states = publishedWorkers
        if revision % 5 == 4 { states.remove(at: index) }
        model.applyEventForTest(.workerLiveStatesList(states: states, doingSections: doingSections))
    }

    private static func updated(_ worker: WorkerLiveState, tool: String, activity: WorkerActivity,
                                status: String) -> WorkerLiveState {
        WorkerLiveState(name: worker.name, slotId: worker.slotId,
            runId: worker.runId, model: worker.model, shellPid: 0, lastEventAt: nil, currentTool: tool,
            lastToolEndedAt: nil, activity: activity, liveStatus: status,
            liveStatusAt: nil, recoveryStatus: nil, tmuxHosted: true, agentType: worker.agentType,
            projectId: worker.projectId, projectName: worker.projectName, hostId: worker.hostId,
            startedAt: worker.startedAt, pool: worker.pool, workItemId: worker.workItemId,
            workItemName: worker.workItemName, productId: worker.productId)
    }

    private func eventBatches(changing: Bool, revision: Int = 0) -> [[EngineEvent]] {
        (0..<100).map { index -> [EngineEvent] in
            var live = workers
            if changing {
                live[index % live.count] = Self.updated(live[index % live.count], tool: "Read",
                    activity: .working, status: "Inspecting project update \(revision):\(index)")
            }
            var task = tasks[index % 50]
            if changing {
                task.description = "Review result \(revision):\(index)"
                task.updatedAt = String(1797292800 + revision * 100 + index)
            }
            return [.workerLiveStatesList(states: live, doingSections: doingSections),
                .workItemUpdated(item: .task(task)),
                .coordinatorChatTopicEvent(CoordinatorChatTopicEvent(generation: "fixture-gen-1",
                    update: .state(model.coordinatorChat.connectionState)))]
        }
    }

    /// Sparse and failure states use the same real card and navigator views,
    /// after performance sampling so changing the fixture cannot skew it.
    func captureStatusVariants(path: String) async throws {
        let product = model.products[0]
        let projects = model.projectsByProductID[product.id] ?? []
        model.isBossPanelCollapsed = true
        window.setContentSize(NSSize(width: 900, height: 550))
        for variant in ["single", "empty", "failure"] {
            var task = tasks[0]
            let failed = variant == "failure"
            if failed {
                task.dispatchFailedReason = "spawn_failed"
                task.dispatchFailedError = "The worker could not start."
                task.navigator = NavigatorProjection.parse([
                    "version": 1, "root_task_id": task.id,
                    "root": ["section": "needs_attention", "sort_key": "0000", "default_detail": "activity",
                        "reason": ["type": "dispatch_failed"], "reason_label": "Worker could not start",
                        "revisions": ["open": 0, "total": 0], "activities": [], "actions": [], "commands": []] as [String: Any]
                ])
            }
            let shown = variant == "empty" ? [] : [task]
            let live = variant == "single" ? [workers[0]] : []
            let runtimes = live.map { worker in
                WorkTaskRuntime(workItemID: task.id, executionStatus: "running", runStatus: "running",
                    executionID: worker.runId, dispatchRetryAt: nil, dispatchWaitReason: nil, dispatchWaitSince: nil)
            }
            model.navigator.selectedRootID = nil
            model.selectedWorkCardID = nil
            model.applyEventForTest(.workTree(product: product, projects: projects, tasks: shown, chores: [],
                taskRuntimes: runtimes, dependencies: [], ideas: []))
            model.applyEventForTest(.workerLiveStatesList(states: live, doingSections: live.isEmpty ? [:] : [task.id: .coding]))
            for surface in [Surface.kanban, .navigator] {
                model.setWorkViewMode(surface == .navigator ? .navigator : .kanban)
                try await Task.sleep(for: .milliseconds(500))
                try BossWindowCapture.captureWindow(window, to: path + "-\(surface.rawValue)-\(variant).png")
            }
        }
    }

    func close() {
        model.engine.stop()
        window.contentView = nil
        window.close()
        UserDefaults.standard.removePersistentDomain(forName: defaultsName)
    }
}

/// Offered traffic stays independent of main-thread scheduling, just like the
/// production socket. Each 200 ms batch models live-state, task, and chat state.
private final class BossIdleReplay: @unchecked Sendable {
    private let queue = DispatchQueue(label: "boss-idle-replay")
    private let timer: DispatchSourceTimer
    private var sent = 0

    init(engine: EngineClient, batches: [[EngineEvent]], mainThread: AppIdleThreadCPU?,
         emitOnMain: Bool, input: (@MainActor (UInt64, Double?) -> Void)?) {
        timer = DispatchSource.makeTimerSource(queue: queue)
        timer.schedule(deadline: .now(), repeating: .milliseconds(200))
        timer.setEventHandler { [weak self] in
            guard let self else { return }
            let batch = batches[sent % batches.count]
            sent += 1
            let cpuSent = try? mainThread?.seconds()
            if emitOnMain, let input {
                DispatchQueue.main.async {
                    for event in batch { engine.emitForTesting(event) }
                    input(DispatchTime.now().uptimeNanoseconds, cpuSent)
                }
                return
            }
            for event in batch { engine.emitForTesting(event) }
            if let input {
                let timestamp = DispatchTime.now().uptimeNanoseconds
                DispatchQueue.main.async { input(timestamp, cpuSent) }
            }
        }
    }

    func start() { timer.resume() }
    func stop() async -> Int {
        timer.cancel()
        return await withCheckedContinuation { continuation in
            queue.async { continuation.resume(returning: self.sent) }
        }
    }
}

@MainActor
enum BossIdleCapture {
    static func start(path: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        UIUpdateCounters.shared.stop()
        let stalls = MainThreadStallMonitor(log: StallLog(directory: nil))
        Task { @MainActor in
            defer { stalls.stop() }
            do {
                // Allow a profiler to attach to the directly launched PID.
                // LaunchServices can resolve an executable to an installed
                // bundle with the same identity, so profiling must use attach.
                try await Task.sleep(for: .seconds(BossCaptureArgs.shared.captureAfter))
                // Construct the graph after Instruments has enabled tracing.
                let scenario = BossIdleScenario()
                defer { scenario.close() }
                // The SwiftUI app scene also creates an unseeded launch window.
                // Only the fixture window is under test; remove the unrelated
                // loading graph before sampling. Its client is replay-only too.
                for other in NSApp.windows where other !== scenario.window {
                    other.contentView = nil
                }
                stalls.start()
                var results: [String: [String: Double]] = [:]
                for surface in BossIdleScenario.Surface.allCases {
                    try await scenario.show(surface)
                    for (phase, changing) in [("quiet", nil), ("unchanged", false), ("updates", true)] as [(String, Bool?)] {
                        let key = "\(surface.rawValue)-\(phase)"
                        let began = Date()
                        results[key] = try await scenario.measure(surface, changing: changing)
                        let recorded = stalls.log.recent(since: began)
                        results[key]?["stalls"] = Double(recorded.count)
                        results[key]?["stall_max_ms"] = recorded.map(\.durationMs).max() ?? 0
                        print("IDLE_PERF \(key) \(results[key]!)")
                        fflush(stdout)
                        try JSONEncoder().encode(results).write(to: URL(fileURLWithPath: path + ".json"))
                    }
                    try BossWindowCapture.captureWindow(scenario.window, to: path + "-\(surface.rawValue).png")
                }
                let typing = try await scenario.measureTyping()
                results["coordinator-typing"] = typing.metrics
                results["stalls"] = ["count": Double(stalls.log.snapshot().count),
                    "max_ms": stalls.log.snapshot().map(\.durationMs).max() ?? 0]
                try JSONEncoder().encode(results).write(to: URL(fileURLWithPath: path + ".json"))
                try await scenario.captureStatusVariants(path: path)
                NSApp.terminate(nil)
            } catch {
                fputs("idle capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }
}
