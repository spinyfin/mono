import AppKit
import os
import SwiftUI
import UpdateCore

/// Offscreen test window that never orders onto the desktop while supporting
/// real AppKit key/main/application activation transitions for `NSHostingView`.
final class IdleTestWindow: NSWindow {
    private(set) var simulatedActive = false

    override func order(_ place: NSWindow.OrderingMode, relativeTo otherWin: Int) {
        guard place == .out else { return }
        super.order(place, relativeTo: otherWin)
    }

    override func orderFront(_ sender: Any?) {}
    override func orderFrontRegardless() {}
    override func makeKeyAndOrderFront(_ sender: Any?) {}

    override var canBecomeKey: Bool { true }
    override var canBecomeMain: Bool { true }
    override var isKeyWindow: Bool { simulatedActive }
    override var isMainWindow: Bool { simulatedActive }

    func setWindowActive(_ active: Bool, preservingFirstResponder responder: NSResponder? = nil) {
        guard simulatedActive != active else {
            if active, let responder, firstResponder !== responder {
                _ = makeFirstResponder(responder)
            }
            return
        }
        let sawKeyNotification = OSAllocatedUnfairLock(initialState: false)
        let sawMainNotification = OSAllocatedUnfairLock(initialState: false)
        let keyName = active ? NSWindow.didBecomeKeyNotification : NSWindow.didResignKeyNotification
        let mainName = active ? NSWindow.didBecomeMainNotification : NSWindow.didResignMainNotification
        let keyToken = NotificationCenter.default.addObserver(forName: keyName, object: self, queue: nil) { _ in
            sawKeyNotification.withLock { $0 = true }
        }
        let mainToken = NotificationCenter.default.addObserver(forName: mainName, object: self, queue: nil) { _ in
            sawMainNotification.withLock { $0 = true }
        }
        defer {
            NotificationCenter.default.removeObserver(keyToken)
            NotificationCenter.default.removeObserver(mainToken)
        }

        if active {
            NotificationCenter.default.post(name: NSApplication.willBecomeActiveNotification, object: NSApp)
            simulatedActive = true
            becomeMain()
            if !sawMainNotification.withLock({ $0 }) {
                NotificationCenter.default.post(name: mainName, object: self)
            }
            becomeKey()
            if !sawKeyNotification.withLock({ $0 }) {
                NotificationCenter.default.post(name: keyName, object: self)
            }
            if let responder, firstResponder !== responder {
                _ = makeFirstResponder(responder)
            }
            NotificationCenter.default.post(name: NSApplication.didBecomeActiveNotification, object: NSApp)
        } else {
            NotificationCenter.default.post(name: NSApplication.willResignActiveNotification, object: NSApp)
            simulatedActive = false
            resignKey()
            if !sawKeyNotification.withLock({ $0 }) {
                NotificationCenter.default.post(name: keyName, object: self)
            }
            resignMain()
            if !sawMainNotification.withLock({ $0 }) {
                NotificationCenter.default.post(name: mainName, object: self)
            }
            NotificationCenter.default.post(name: NSApplication.didResignActiveNotification, object: NSApp)
        }
    }
}

struct AppIdleChatEventSample: Sendable {
    let name: String
    let result: [String: Double]

    var chatLayouts: Double { result["chat_layout_count", default: 0] }
    var chatLayoutMaxMs: Double { result["chat_layout_max_ms", default: 0] }
    var chatLayoutMaxCpuMs: Double { result["chat_layout_max_cpu_ms", default: 0] }
    var windowLayouts: Double { result["window_layout", default: 0] }
    var scrollInLayout: Double { result["chat_scroll_in_layout", default: 0] }
    var cpuMs: Double { (result["main_cpu_percent"] ?? 0) * (result["seconds"] ?? 0) * 10 }

    var line: String {
        func f(_ value: Double) -> String { String(format: "%.2f", value) }
        return [
            "APPIDLE_CHAT_EVENT",
            "event=\(name)",
            "chat_layouts=\(Int(chatLayouts))",
            "chat_layout_max_ms=\(f(chatLayoutMaxMs))",
            "chat_layout_max_cpu_ms=\(f(chatLayoutMaxCpuMs))",
            "chat_scroll_in_layout=\(Int(scrollInLayout))",
            "window_layouts=\(Int(windowLayouts))",
            "main_cpu_ms=\(f(cpuMs))",
        ].joined(separator: " ")
    }
}

/// The same full window and replay are used by Instruments and the CI guard.
/// No engine is launched, and outbound requests never leave this fixture.
@MainActor
final class BossIdleScenario {
    enum Surface: String, CaseIterable {
        case kanban, navigator, agents, coordinator
    }

    let model: ChatViewModel
    let window: NSWindow
    private let idleWindow: IdleTestWindow
    private let defaultsName = "BossIdle.\(UUID().uuidString)"
    private let workers: [WorkerLiveState]
    private let tasks: [WorkTask]
    private let doingSections: [String: DoingSection]
    private var publishedWorkers: [WorkerLiveState] = []
    private var nextChatSeq: UInt64 = 5_000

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
        let chatItems = Self.makeLongChatTranscript()
        nextChatSeq = (chatItems.map(\.updatedSeq).max() ?? 1_000) + 100
        model.coordinatorChat.loadFixture(items: chatItems)
        model.isBossPanelCollapsed = false
        model.bossPanelWidth = 420
        let rect = NSRect(x: 0, y: 0, width: 1500, height: 900)
        let testWindow = IdleTestWindow(contentRect: rect,
            styleMask: [.titled, .closable, .resizable], backing: .buffered, defer: false)
        idleWindow = testWindow
        window = testWindow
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
        let sent = await producer?.stop() ?? (batches: 0, events: 0)
        // Drain outstanding events before recording counters; do not force a
        // layout pass or insert per-frame work while measuring natural idleness.
        try await waitForReplay {
            UIUpdateCounters.shared.currentCounts().engineEventsMainActor - deliveredBefore == UInt64(sent.events)
        }
        var result = try probe.finish()
        result["offered_batches"] = Double(sent.batches)
        result["local_workers"] = Double(model.liveWorkerStates.byRunID.values.filter(\.isLocalMember).count)
        signposter.endInterval("surface", state)
        return result
    }

    /// Measures per-event chat layout passes and longest single `layout()` for
    /// real changing chat events and window deactivation/activation transitions.
    func measureChatLayoutEvents() async throws -> [AppIdleChatEventSample] {
        guard let host = window.contentView,
              let input = CoordinatorChatPerformanceFixture.textView(in: host), input.isEditable,
              model.isConnected, model.coordinatorChat.isConnected else {
            throw NSError(domain: "IdleReplayMissingComposer", code: 1)
        }
        seedActiveBackgroundAgentsIfNeeded()
        idleWindow.setWindowActive(true, preservingFirstResponder: input)
        host.layoutSubtreeIfNeeded()
        try await Task.sleep(for: .milliseconds(400))

        let streamID = "single-event-stream"
        let streamIntro = "## Live Layout Diagnostics\n\nInspecting mounted transcript segments while background agents report progress.\n\n"
        model.engine.emitForTesting(.coordinatorChatTopicEvent(CoordinatorChatTopicEvent(
            generation: "fixture-gen-1",
            update: .delta(CoordinatorChatMessageDelta(
                itemId: streamID, seq: allocateChatSeq(), offset: 0, text: streamIntro
            ))
        )))
        try await Task.sleep(for: .milliseconds(350))

        let streamDeltaChunk = Self.markdownTableSection(tag: "delta") + "\n" + Self.fencedCodeSection(tag: "delta")
        let progressEvents = makeBackgroundAgentProgressEvents(step: 900)
        let newLargeItem = CoordinatorChatItem(
            id: "single-event-large-reply",
            seq: allocateChatSeq(),
            updatedSeq: allocateChatSeq(),
            tsMs: Self.baseTimestampMs + 90_000,
            kind: .message(CoordinatorChatMessageItem(
                role: .coordinator,
                text: Self.largeMarkdownMessage(index: 900),
                clientMessageId: nil,
                messageId: nil,
                sender: nil
            ))
        )

        let steps: [(String, @MainActor () -> Void)] = [
            ("stream_delta", {
                self.model.engine.emitForTesting(.coordinatorChatTopicEvent(CoordinatorChatTopicEvent(
                    generation: "fixture-gen-1",
                    update: .delta(CoordinatorChatMessageDelta(
                        itemId: streamID,
                        seq: self.allocateChatSeq(),
                        offset: streamIntro.utf8.count,
                        text: streamDeltaChunk
                    ))
                )))
            }),
            ("agent_progress", {
                for event in progressEvents {
                    self.model.engine.emitForTesting(event)
                }
            }),
            ("new_large_item", {
                self.model.engine.emitForTesting(.coordinatorChatTopicEvent(CoordinatorChatTopicEvent(
                    generation: "fixture-gen-1",
                    update: .item(newLargeItem)
                )))
            }),
            ("window_deactivate", {
                self.idleWindow.setWindowActive(false)
            }),
            ("window_activate", {
                self.idleWindow.setWindowActive(true, preservingFirstResponder: input)
            }),
        ]

        var samples: [AppIdleChatEventSample] = []
        for (name, action) in steps {
            let probe = try AppIdleMeasurement()
            action()
            try await Task.sleep(for: .milliseconds(400))
            let sample = AppIdleChatEventSample(name: name, result: try probe.finish())
            print(sample.line)
            fflush(stdout)
            samples.append(sample)
        }
        return samples
    }

    /// `forceQueued` is the reproduction case for a key that arrives together
    /// with replayed traffic: the batch is emitted on the main thread as the key
    /// is queued, and the key is inserted only after that batch has been
    /// delivered and laid out. `scheduleMs` is then the wait behind both.
    func measureTyping(seconds: Double = 5, forceQueued: Bool = false) async throws -> AppIdleTypingSample {
        guard let host = window.contentView,
              let input = CoordinatorChatPerformanceFixture.textView(in: host), input.isEditable,
              model.isConnected, model.coordinatorChat.isConnected else {
            throw NSError(domain: "IdleReplayMissingComposer", code: 1)
        }
        seedActiveBackgroundAgentsIfNeeded()
        input.isAutomaticTextCompletionEnabled = false
        input.isContinuousSpellCheckingEnabled = false
        idleWindow.setWindowActive(true, preservingFirstResponder: input)
        host.layoutSubtreeIfNeeded()
        try await Task.sleep(for: .milliseconds(300))

        let initial = input.string
        let deliveredBefore = UIUpdateCounters.shared.currentCounts().engineEventsMainActor
        var latencies: [Double] = []
        var scheduleMs: [Double] = []
        var scheduleCpuMs: [Double] = []
        var workMs: [Double] = []
        var workCpuMs: [Double] = []
        var insertMs: [Double] = []
        var layoutMs: [Double] = []
        var chatLayoutsPerEvent: [Int] = []
        var chatLayoutMaxMsPerEvent: [Double] = []
        let watchdog = AppIdleTypingWatchdog()
        defer { _ = watchdog.finish() }
        let probe = try AppIdleMeasurement()
        var recordedLayoutPassCursor = 0
        let mainThread = AppIdleThreadCPU()
        let applyActivationCycle: @MainActor (Int) -> Void = { [weak self] batchIndex in
            guard let self else { return }
            switch batchIndex {
            case 10:
                self.idleWindow.setWindowActive(false)
            case 11:
                self.idleWindow.setWindowActive(true, preservingFirstResponder: input)
            default:
                break
            }
        }
        let insert: @MainActor (Int, UInt64, UInt64, Double?) -> Void = { _, _, sent, cpuSent in
            let started = DispatchTime.now().uptimeNanoseconds
            let cpuBefore = try? mainThread.seconds()
            let timing = watchdog.measure(key: latencies.count) {
                input.insertText("x", replacementRange: NSRange(location: NSNotFound, length: 0))
            } layout: {
                host.layoutSubtreeIfNeeded()
            }
            let cpuAfter = try? mainThread.seconds()
            let ended = DispatchTime.now().uptimeNanoseconds
            let slice = probe.chatLayoutSlice(since: recordedLayoutPassCursor)
            recordedLayoutPassCursor = probe.chatLayoutPassesMs.count
            chatLayoutsPerEvent.append(slice.passes)
            chatLayoutMaxMsPerEvent.append(slice.maxMs)
            insertMs.append(timing.insertMs)
            layoutMs.append(timing.layoutMs)
            scheduleMs.append(Double(started - sent) / 1_000_000)
            workMs.append(Double(ended - started) / 1_000_000)
            scheduleCpuMs.append(AppIdleThreadCPU.milliseconds(from: cpuSent, to: cpuBefore))
            workCpuMs.append(AppIdleThreadCPU.milliseconds(from: cpuBefore, to: cpuAfter))
            latencies.append(Double(ended - sent) / 1_000_000)
        }
        let insertBehindBatch: @MainActor (Int, UInt64, UInt64, Double?) -> Void = { batchIndex, expectedEvents, sent, cpuSent in
            Self.whenDelivered(deliveredBefore + expectedEvents) {
                host.layoutSubtreeIfNeeded()
                insert(batchIndex, expectedEvents, sent, cpuSent)
            }
        }
        let producer = BossIdleReplay(
            engine: model.engine,
            batches: typingEventBatches(),
            mainThread: mainThread,
            emitOnMain: forceQueued,
            beforeInput: applyActivationCycle,
            input: forceQueued ? insertBehindBatch : insert
        )
        producer.start()
        try await Task.sleep(for: .seconds(seconds))
        let offered = await producer.stop()
        try await waitForReplay(timeout: .seconds(15)) {
            latencies.count == offered.batches
                && UIUpdateCounters.shared.currentCounts().engineEventsMainActor - deliveredBefore == UInt64(offered.events)
        }
        idleWindow.setWindowActive(true, preservingFirstResponder: input)
        let trailingSlice = probe.chatLayoutSlice(since: recordedLayoutPassCursor)
        if trailingSlice.passes > 0, !chatLayoutsPerEvent.isEmpty {
            let last = chatLayoutsPerEvent.count - 1
            chatLayoutsPerEvent[last] += trailingSlice.passes
            chatLayoutMaxMsPerEvent[last] = max(chatLayoutMaxMsPerEvent[last], trailingSlice.maxMs)
        }
        let measured = try probe.finish()
        let environment = AppIdleHostEnvironment.current()
        guard latencies.count == offered.batches,
              input.string == initial + String(repeating: "x", count: offered.batches),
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
            chatLayouts: Int(measured["chat_layout_count"] ?? 0),
            chatLayoutMaxMs: measured["chat_layout_max_ms"] ?? 0,
            chatLayoutMaxCpuMs: measured["chat_layout_max_cpu_ms"] ?? 0,
            chatLayoutsPerEvent: chatLayoutsPerEvent,
            chatLayoutMaxMsPerEvent: chatLayoutMaxMsPerEvent,
            counters: measured
        )
        print(sample.line)
        fflush(stdout)
        return sample
    }

    private func replay(changing: Bool, mainThread: AppIdleThreadCPU? = nil, emitOnMain: Bool = false,
                        input: (@MainActor (Int, UInt64, UInt64, Double?) -> Void)? = nil) -> BossIdleReplay {
        BossIdleReplay(engine: model.engine, batches: eventBatches(changing: changing), mainThread: mainThread,
            emitOnMain: emitOnMain, beforeInput: nil, input: input)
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

    private func waitForReplay(timeout: Duration = .seconds(1), _ delivered: () -> Bool) async throws {
        let deadline = ContinuousClock.now + timeout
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

    private static let baseTimestampMs: UInt64 = 1_798_750_000_000
    private static let backgroundAgentIDs = ["idle-bg-agent-0", "idle-bg-agent-1"]
    private var backgroundAgentCreationSeqs: [String: UInt64] = [:]

    private func allocateChatSeq() -> UInt64 {
        nextChatSeq += 1
        return nextChatSeq
    }

    private func seedActiveBackgroundAgentsIfNeeded() {
        guard backgroundAgentCreationSeqs.isEmpty else { return }
        for (offset, agentID) in Self.backgroundAgentIDs.enumerated() {
            let seq = allocateChatSeq()
            backgroundAgentCreationSeqs[agentID] = seq
            let agentItem = CoordinatorChatItem(
                id: agentID,
                seq: seq,
                updatedSeq: seq,
                tsMs: Self.baseTimestampMs - UInt64((offset + 1) * 90_000),
                kind: .agent(CoordinatorChatAgentItem(
                    sessionId: agentID,
                    name: "Background investigator \(offset + 1)",
                    status: .running,
                    parentSessionId: nil,
                    endedTsMs: nil,
                    latestActivity: "Starting target verification",
                    launchMode: .background
                ))
            )
            model.coordinatorChat.apply(CoordinatorChatTopicEvent(
                generation: "fixture-gen-1",
                update: .item(agentItem)
            ))
        }
    }

    private func makeBackgroundAgentProgressEvents(step: Int) -> [EngineEvent] {
        let agentIndex = step % Self.backgroundAgentIDs.count
        let agentID = Self.backgroundAgentIDs[agentIndex]
        let createdSeq = backgroundAgentCreationSeqs[agentID] ?? allocateChatSeq()
        let agentUpdatedSeq = allocateChatSeq()
        let toolSlot = step / 2
        let toolID = "\(agentID)-tool-\(toolSlot)"
        let toolCreatedSeq = UInt64(40_000 + toolSlot * 2 + agentIndex)
        let toolUpdatedSeq = allocateChatSeq()
        let isCompletingTool = step % 2 == 1

        let updatedAgent = CoordinatorChatItem(
            id: agentID,
            seq: createdSeq,
            updatedSeq: agentUpdatedSeq,
            tsMs: Self.baseTimestampMs - UInt64((agentIndex + 1) * 90_000),
            kind: .agent(CoordinatorChatAgentItem(
                sessionId: agentID,
                name: "Background investigator \(agentIndex + 1)",
                status: .running,
                parentSessionId: nil,
                endedTsMs: nil,
                latestActivity: "Checking layout shard \(step) (\(isCompletingTool ? "completed" : "running"))",
                launchMode: .background
            ))
        )
        let childTool = CoordinatorChatItem(
            id: toolID,
            seq: toolCreatedSeq,
            updatedSeq: toolUpdatedSeq,
            tsMs: Self.baseTimestampMs + UInt64(step * 200),
            kind: .toolCall(CoordinatorChatToolCallItem(
                toolCallId: toolID,
                blockedByAutoMode: false,
                status: isCompletingTool ? .completed : .inProgress,
                title: "bazel test //tools/boss/app-macos:shard_\(toolSlot)",
                toolKind: .execute,
                input: #"{"command":"bazel test //tools/boss/app-macos:shard_\#(toolSlot)"}"#,
                nonExecutionKind: nil,
                output: isCompletingTool ? "//tools/boss/app-macos:shard_\(toolSlot) PASSED in 4.2s\n" : "Compiling Swift module...\n",
                parentToolCallId: nil,
                toolName: "Bash",
                agentSessionId: agentID
            ))
        )
        return [
            .coordinatorChatTopicEvent(CoordinatorChatTopicEvent(
                generation: "fixture-gen-1",
                update: .item(updatedAgent)
            )),
            .coordinatorChatTopicEvent(CoordinatorChatTopicEvent(
                generation: "fixture-gen-1",
                update: .item(childTool)
            )),
        ]
    }

    /// Replayed traffic during typing: live worker & task updates alongside
    /// changing chat traffic (in-place background-agent progress, streaming
    /// markdown text with tables and code blocks, and new transcript items).
    private func typingEventBatches() -> [[EngineEvent]] {
        seedActiveBackgroundAgentsIfNeeded()
        var streamBuffers: [Int: String] = [:]
        var streamStartSeqs: [Int: UInt64] = [:]

        return (0..<100).map { index -> [EngineEvent] in
            var live = workers
            live[index % live.count] = Self.updated(
                live[index % live.count],
                tool: index.isMultiple(of: 2) ? "Read" : "Bash",
                activity: .working,
                status: "Inspecting project update \(index)"
            )
            var task = tasks[index % 50]
            task.description = "Review typing traffic result \(index)"
            task.updatedAt = String(1_797_292_800 + index)

            var events: [EngineEvent] = [
                .workerLiveStatesList(states: live, doingSections: doingSections),
                .workItemUpdated(item: .task(task)),
            ]
            events += makeBackgroundAgentProgressEvents(step: index)

            let turn = index / 5
            let phase = index % 5
            let streamID = "typing-stream-\(turn)"

            switch phase {
            case 0:
                let itemSeq = allocateChatSeq()
                let newItem: CoordinatorChatItem
                if turn.isMultiple(of: 2) {
                    newItem = CoordinatorChatItem(
                        id: "typing-op-\(turn)",
                        seq: itemSeq,
                        updatedSeq: itemSeq,
                        tsMs: Self.baseTimestampMs + UInt64(index * 200),
                        kind: .message(CoordinatorChatMessageItem(
                            role: .operator,
                            text: "Check layout counters, table rendering, and scroll position for turn \(turn).",
                            clientMessageId: nil,
                            messageId: nil,
                            sender: nil
                        ))
                    )
                } else {
                    newItem = CoordinatorChatItem(
                        id: "typing-report-\(turn)",
                        seq: itemSeq,
                        updatedSeq: itemSeq,
                        tsMs: Self.baseTimestampMs + UInt64(index * 200),
                        kind: .message(CoordinatorChatMessageItem(
                            role: .coordinator,
                            text: Self.largeMarkdownMessage(index: 500 + turn),
                            clientMessageId: nil,
                            messageId: nil,
                            sender: nil
                        ))
                    )
                }
                let startChunk = "## Turn \(turn) Verification\n\n"
                    + "- Measuring main-thread layout passes and scroll reconciliation while typing.\n"
                    + "- Confirming background agents continue updating their active tool calls in place.\n\n"
                let deltaSeq = allocateChatSeq()
                streamStartSeqs[turn] = deltaSeq
                streamBuffers[turn] = startChunk
                events.append(.coordinatorChatTopicEvent(CoordinatorChatTopicEvent(
                    generation: "fixture-gen-1",
                    update: .item(newItem)
                )))
                events.append(.coordinatorChatTopicEvent(CoordinatorChatTopicEvent(
                    generation: "fixture-gen-1",
                    update: .delta(CoordinatorChatMessageDelta(
                        itemId: streamID,
                        seq: deltaSeq,
                        offset: 0,
                        text: startChunk
                    ))
                )))

            case 1:
                let chunk = Self.proseSection(tag: "stream-\(turn)-a") + "\n"
                let current = streamBuffers[turn] ?? ""
                streamBuffers[turn] = current + chunk
                events.append(.coordinatorChatTopicEvent(CoordinatorChatTopicEvent(
                    generation: "fixture-gen-1",
                    update: .delta(CoordinatorChatMessageDelta(
                        itemId: streamID,
                        seq: allocateChatSeq(),
                        offset: current.utf8.count,
                        text: chunk
                    ))
                )))

            case 2:
                let chunk = Self.markdownTableSection(tag: "stream-\(turn)") + "\n"
                let current = streamBuffers[turn] ?? ""
                streamBuffers[turn] = current + chunk
                events.append(.coordinatorChatTopicEvent(CoordinatorChatTopicEvent(
                    generation: "fixture-gen-1",
                    update: .delta(CoordinatorChatMessageDelta(
                        itemId: streamID,
                        seq: allocateChatSeq(),
                        offset: current.utf8.count,
                        text: chunk
                    ))
                )))

            case 3:
                let chunk = Self.fencedCodeSection(tag: "stream-\(turn)") + "\n" + Self.proseSection(tag: "stream-\(turn)-b")
                let current = streamBuffers[turn] ?? ""
                streamBuffers[turn] = current + chunk
                events.append(.coordinatorChatTopicEvent(CoordinatorChatTopicEvent(
                    generation: "fixture-gen-1",
                    update: .delta(CoordinatorChatMessageDelta(
                        itemId: streamID,
                        seq: allocateChatSeq(),
                        offset: current.utf8.count,
                        text: chunk
                    ))
                )))

            default:
                let finalBody = streamBuffers[turn] ?? Self.largeMarkdownMessage(index: 700 + turn)
                let startSeq = streamStartSeqs[turn] ?? allocateChatSeq()
                let doneSeq = allocateChatSeq()
                let completed = CoordinatorChatItem(
                    id: streamID,
                    seq: startSeq,
                    updatedSeq: doneSeq,
                    tsMs: Self.baseTimestampMs + UInt64(index * 200),
                    kind: .message(CoordinatorChatMessageItem(
                        role: .coordinator,
                        text: finalBody,
                        clientMessageId: nil,
                        messageId: nil,
                        sender: nil
                    ))
                )
                let boundarySeq = allocateChatSeq()
                let boundary = CoordinatorChatItem(
                    id: "typing-boundary-\(turn)",
                    seq: boundarySeq,
                    updatedSeq: boundarySeq,
                    tsMs: Self.baseTimestampMs + UInt64(index * 200 + 10),
                    kind: .turnBoundary(CoordinatorChatTurnBoundaryItem(
                        agentInitiated: false,
                        error: nil,
                        origin: .human,
                        stopReason: "end_turn"
                    ))
                )
                events.append(.coordinatorChatTopicEvent(CoordinatorChatTopicEvent(
                    generation: "fixture-gen-1",
                    update: .item(completed)
                )))
                events.append(.coordinatorChatTopicEvent(CoordinatorChatTopicEvent(
                    generation: "fixture-gen-1",
                    update: .item(boundary)
                )))
            }
            return events
        }
    }

    /// Long transcript with 550+ items including 30 expanded >4 KB markdown
    /// replies containing tables and fenced code blocks.
    static func makeLongChatTranscript() -> [CoordinatorChatItem] {
        var base = CoordinatorChatPerformanceFixture.model(historyItems: 500).items
        var result: [CoordinatorChatItem] = []
        result.reserveCapacity(base.count + 30)
        var seq: UInt64 = 0
        for (index, item) in base.enumerated() {
            seq += 1
            result.append(CoordinatorChatItem(
                id: item.id,
                seq: seq,
                updatedSeq: seq,
                tsMs: baseTimestampMs - 3_600_000 + seq * 1_000,
                kind: item.kind
            ))
            // Insert 30 expanded >4 KB coordinator messages (prose + table +
            // code blocks) across both earlier history and the visible tail.
            if index >= 18 && (index - 18).isMultiple(of: 18) && result.count - index <= 30 {
                let largeIndex = (index - 18) / 18
                seq += 1
                result.append(CoordinatorChatItem(
                    id: "large-markdown-\(largeIndex)",
                    seq: seq,
                    updatedSeq: seq,
                    tsMs: baseTimestampMs - 3_600_000 + seq * 1_000,
                    kind: .message(CoordinatorChatMessageItem(
                        role: .coordinator,
                        text: largeMarkdownMessage(index: largeIndex),
                        clientMessageId: nil,
                        messageId: nil,
                        sender: nil
                    ))
                ))
            }
        }
        base.removeAll()
        return result
    }

    /// Builds a ~6.2 KB (< 16 KB / < 300-line collapse threshold, > 4 KB mount
    /// threshold) markdown message with wrapped prose, a table, and code fences.
    static func largeMarkdownMessage(index: Int) -> String {
        let header = "## Detailed Investigation Report \(index)\n\n"
        let proseA = proseSection(tag: "report-\(index)-overview")
        let table = markdownTableSection(tag: "report-\(index)")
        let code = fencedCodeSection(tag: "report-\(index)")
        let proseB = proseSection(tag: "report-\(index)-verification")
        let proseC = proseSection(tag: "report-\(index)-next")
        return [header, proseA, table, code, proseB, proseC].joined(separator: "\n")
    }

    private static func proseSection(tag: String) -> String {
        (1...4).map { paragraph in
            "- **Finding \(paragraph) (`\(tag)`)**: Verified main-thread layout scheduling, scroll clip-view reconciliation, and lazy segment invalidation behavior across multi-kilobyte markdown rows so keystroke delivery remains responsive while background work streams updates."
        }.joined(separator: "\n") + "\n"
    }

    private static func markdownTableSection(tag: String) -> String {
        var lines = [
            "| Surface | Scenario | Main CPU | Layout Passes | Max Layout | Verdict |",
            "| --- | --- | --- | --- | --- | --- |",
        ]
        for row in 1...12 {
            lines.append("| `chat-\(tag)-\(row)` | Active stream + agents | `\(12 + row) ms` | `\(1 + row % 2)` | `\(8 + row) ms` | Within budget |")
        }
        return lines.joined(separator: "\n") + "\n"
    }

    private static func fencedCodeSection(tag: String) -> String {
        """
        ```swift
        @MainActor
        func reconcileScrollAfterLayout_\(tag.replacingOccurrences(of: "-", with: "_"))(scroll: NSScrollView, document: NSView) {
            let viewportHeight = scroll.contentView.bounds.height
            let maxOffset = max(0, document.frame.height + scroll.contentInsets.bottom - viewportHeight)
            guard abs(maxOffset - scroll.contentView.bounds.origin.y) >= 0.5 else { return }
            scroll.contentView.scroll(to: NSPoint(x: 0, y: maxOffset))
            scroll.reflectScrolledClipView(scroll.contentView)
        }
        ```

        ```sh
        bazel test //tools/boss/app-macos:AppIdleTests //tools/boss/app-macos:BossTestsCoordinatorChatFollow
        ```
        """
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
    private var sentBatches = 0
    private var sentEvents = 0

    init(engine: EngineClient, batches: [[EngineEvent]], mainThread: AppIdleThreadCPU?,
         emitOnMain: Bool, beforeInput: (@MainActor (Int) -> Void)?,
         input: (@MainActor (Int, UInt64, UInt64, Double?) -> Void)?) {
        timer = DispatchSource.makeTimerSource(queue: queue)
        timer.schedule(deadline: .now(), repeating: .milliseconds(200))
        timer.setEventHandler { [weak self] in
            guard let self else { return }
            let batchIndex = sentBatches
            let batch = batches[batchIndex % batches.count]
            sentBatches += 1
            sentEvents += batch.count
            let expectedEvents = UInt64(sentEvents)
            let cpuSent = try? mainThread?.seconds()
            if emitOnMain, let input {
                DispatchQueue.main.async {
                    for event in batch { engine.emitForTesting(event) }
                    beforeInput?(batchIndex)
                    input(batchIndex, expectedEvents, DispatchTime.now().uptimeNanoseconds, cpuSent)
                }
                return
            }
            for event in batch { engine.emitForTesting(event) }
            if let beforeInput {
                DispatchQueue.main.async { beforeInput(batchIndex) }
            }
            if let input {
                let timestamp = DispatchTime.now().uptimeNanoseconds
                DispatchQueue.main.async { input(batchIndex, expectedEvents, timestamp, cpuSent) }
            }
        }
    }

    func start() { timer.resume() }
    func stop() async -> (batches: Int, events: Int) {
        timer.cancel()
        return await withCheckedContinuation { continuation in
            queue.async { continuation.resume(returning: (self.sentBatches, self.sentEvents)) }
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
