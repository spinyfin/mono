import AppKit
import SwiftUI

/// Real panel boundaries and model updates, with no live engine or desktop input.
@MainActor
enum PanelLayoutComponentScene {
    private static var scenarios: [BossIdleScenario] = []

    static let scene = ComponentCaptureScene(
        name: "panel-layout",
        summary: "Long chat with markdown tables beside active Agents; prints layout attribution",
        defaultSize: CGSize(width: 1500, height: 900),
        states: ["idle", "streaming", "pointer"],
        prepareCapture: measure
    ) { context in
        scenarios.forEach { $0.close() }
        scenarios.removeAll()
        if context.arguments.contains("--compare") {
            return AnyView(HStack(spacing: 20) {
                VStack(spacing: 0) {
                    Text("Before — TimelineView clock").frame(height: 30)
                    panel(context, legacyClock: true).frame(width: 1500, height: 900)
                }
                VStack(spacing: 0) {
                    Text("After — status clock").frame(height: 30)
                    panel(context, legacyClock: false).frame(width: 1500, height: 900)
                }
            })
        }
        return panel(context, legacyClock: context.arguments.contains("--legacy-agent-clocks"))
    }

    private static func panel(_ context: ComponentCaptureContext, legacyClock: Bool) -> AnyView {
        let fixture = BossIdleScenario(hostWindow: false)
        scenarios.append(fixture)
        fixture.model.coordinatorChat.usesAgentStatusClock = !legacyClock
        fixture.model.setNavigationMode(.agents, refreshWorkOnEntry: false)
        fixture.model.isBossPanelCollapsed = false
        fixture.model.bossPanelWidth = 580
        var items = fixture.model.coordinatorChat.items
        for index in 0..<10 {
            let seq = UInt64(2_000 + index)
            items.append(CoordinatorChatItem(id: "table-\(index)", seq: seq, updatedSeq: seq, tsMs: 0,
                kind: .message(CoordinatorChatMessageItem(role: .coordinator,
                    text: CoordinatorChatPerformanceFixture.table, clientMessageId: nil, messageId: nil, sender: nil))))
        }
        for index in 0..<4 {
            let seq = UInt64(3_000 + index)
            items.append(CoordinatorChatItem(id: "active-agent-\(index)", seq: seq, updatedSeq: seq,
                tsMs: UInt64(Date().timeIntervalSince1970 * 1_000) - 120_000,
                kind: .agent(CoordinatorChatAgentItem(sessionId: "active-agent-\(index)",
                    name: "Review project \(index)", status: .running, parentSessionId: nil,
                    endedTsMs: nil, latestActivity: "Inspecting changes", launchMode: .background))))
        }
        if context.arguments.contains("--without-active-agents") {
            items.removeAll { $0.agent?.status == .running }
        }
        fixture.model.coordinatorChat.loadFixture(items: items)
        if context.arguments.contains("--static-stream") {
            fixture.model.coordinatorChat.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1",
                update: .delta(CoordinatorChatMessageDelta(itemId: "layout-stream", seq: 9_000,
                    offset: 0, text: "Waiting for the next streaming chunk."))))
        }
        let workspace = WorkersWorkspaceModel()
        var agents = WorkersDetailView(workspace: workspace,
            liveStates: fixture.model.liveWorkerStates, remotePanes: fixture.model.remotePaneViewer,
            isVisible: true, conversations: fixture.model.workerConversations)
        // Shows that worker updates reach rendered slots, not only the store.
        agents.onSlotRender = { _, _ in AppIdleMeasurement.active?.work["agents_slot_render", default: 0] += 1 }
        return AnyView(HStack(spacing: 0) {
            ParentSizedPanel(content: agents)
            Divider()
            HostedCoordinatorChatPanel(model: fixture.model.coordinatorChat).frame(width: 580)
        })
    }

    private static func measure(_ host: NSView, _ context: ComponentCaptureContext) throws {
        guard let scenario = scenarios.first, let window = host.window else {
            throw NSError(domain: "PanelLayoutFixtureMissing", code: 1)
        }
        window.acceptsMouseMovedEvents = true
        let phase = context.state ?? "idle"
        // Finish mounting before the interval. No forced layout inside it:
        // counts must come from AppKit, not a harness-driven display loop.
        RunLoop.current.run(until: Date().addingTimeInterval(2))
        if context.arguments.contains("--pause-following") {
            scenarios.forEach { $0.model.coordinatorChat.followState.pauseFollowing() }
        }
        let environment = AppIdleHostEnvironment.current()
        let sample = try context.arguments.first { $0.hasPrefix("--sample-output=") }.map {
            try BossCoordinatorChatPerformanceCapture.sample(path: String($0.dropFirst("--sample-output=".count)), seconds: 5)
        }
        let probe = try AppIdleMeasurement()
        var tickCPU: [Double] = []
        var tickLayouts: [Int] = []
        let staticStream = context.arguments.contains("--static-stream")
        var text = staticStream ? "Waiting for the next streaming chunk." : ""
        let ticks = phase == "pointer" ? 300 : 40
        let interval = 5.0 / Double(ticks)
        // Live worker state arrives every 200 ms, as in the idle replay.
        let updatesWorkers = !context.arguments.contains("--static-workers")
        var workerRevision = 0
        func publishWorkerUpdate() {
            guard updatesWorkers else { return }
            scenarios.forEach { $0.publishWorkerUpdate(revision: workerRevision) }
            workerRevision += 1
        }
        for index in 0..<ticks {
            let cpuBefore = try AppIdleMeasurement.cpuSeconds()
            let layoutsBefore = probe.work["window_layout", default: 0]
            if Int(Double(index + 1) * interval / 0.2) > Int(Double(index) * interval / 0.2) {
                publishWorkerUpdate()
            }
            if phase == "streaming", !staticStream {
                let chunk = "The **current evidence** supports the next step. "
                for fixture in scenarios {
                    fixture.model.coordinatorChat.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1",
                        update: .delta(CoordinatorChatMessageDelta(itemId: "layout-stream", seq: UInt64(10_000 + index),
                            offset: text.utf8.count, text: chunk))))
                }
                text += chunk
            } else if phase == "pointer" {
                let point = NSPoint(x: CGFloat(index % 100) / 100 * host.bounds.width,
                                    y: 100 + CGFloat(index % 17) * 35)
                guard let event = NSEvent.mouseEvent(with: .mouseMoved, location: point,
                    modifierFlags: [], timestamp: ProcessInfo.processInfo.systemUptime,
                    windowNumber: window.windowNumber, context: nil, eventNumber: index,
                    clickCount: 0, pressure: 0) else {
                    throw NSError(domain: "PanelLayoutPointerEvent", code: 1)
                }
                // The window is deliberately never ordered on the desktop.
                // Exercise AppKit's real view hit-test traversal explicitly,
                // then deliver motion to the hit view as well as the window.
                let target = host.hitTest(point)
                target?.mouseMoved(with: event)
                window.sendEvent(event)
            }
            RunLoop.current.run(until: Date().addingTimeInterval(interval))
            tickCPU.append((try AppIdleMeasurement.cpuSeconds() - cpuBefore) * 1_000)
            tickLayouts.append(probe.work["window_layout", default: 0] - layoutsBefore)
        }
        let result = try probe.finish()
        if let sample {
            while sample.isRunning { RunLoop.current.run(until: Date().addingTimeInterval(0.1)) }
            guard sample.terminationStatus == 0 else {
                throw NSError(domain: "PanelLayoutSampleFailed", code: Int(sample.terminationStatus))
            }
        }
        if updatesWorkers, result["agents_slot_render", default: 0] == 0 {
            throw NSError(domain: "PanelLayoutWorkerUpdatesNotRendered", code: 1)
        }
        if phase == "pointer", result["chat_hit_test_count", default: 0] == 0 {
            throw NSError(domain: "PanelLayoutPointerNotDelivered", code: 1)
        }
        // Symbolication can dwarf a short interval. Attribute in a separate
        // interval after CPU measurement, with a bounded stack histogram.
        let attribution = try AppIdleMeasurement()
        attribution.captureInvalidationStacks = true
        if phase == "streaming" {
            for fixture in scenarios {
                fixture.model.coordinatorChat.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1",
                    update: .delta(CoordinatorChatMessageDelta(itemId: "layout-stream", seq: 10_100,
                        offset: text.utf8.count, text: "Attribution sample."))))
            }
        }
        for _ in 0..<10 {
            publishWorkerUpdate()
            RunLoop.current.run(until: Date().addingTimeInterval(0.2))
        }
        let attributed = try attribution.finish()
        let record: [String: Any] = ["phase": phase, "arguments": context.arguments, "host": environment.host,
            "loadavg1": environment.loadAverage.0,
            "metrics": result, "attributionMetrics": attributed, "workerUpdates": workerRevision,
            "invalidationStacks": attribution.invalidationStacks,
            "tickCPUMs": tickCPU, "tickLayouts": tickLayouts,
            "transcriptItems": scenario.model.coordinatorChat.items.count,
            "workers": scenario.model.liveWorkerStates.byRunID.count]
        let data = try JSONSerialization.data(withJSONObject: record, options: [.sortedKeys])
        print("PANEL_LAYOUT_SAMPLE " + String(decoding: data, as: UTF8.self))
        fflush(stdout)
    }
}
