import AppKit
import SwiftUI
import UpdateCore

/// Quiet real-window load probe. Use only with a private seeded engine and
/// --capture-reveal-state=board-load --capture-to <path>. The engine must hold
/// product `load`, 500 active/todo cards (50 synthetic running executions) and
/// optionally old done cards in Done > Earlier (pass
/// `--board-load-expand-done-earlier` to expand that section). No agent or
/// terminal is launched.
@MainActor
enum BossBoardLoadCapture {
    private static var window: NSWindow?

    static func start(path: String, updateModel: UpdateModel) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        let expandDoneEarlier = CommandLine.arguments.contains("--board-load-expand-done-earlier")
        BossDefaults.store.set(
            expandDoneEarlier,
            forKey: WorkBoardSectionCollapse.storageKey(sectionID: "done-earlier")
        )
        let defaults = UserDefaults(suiteName: "BoardLoadCapture.\(UUID().uuidString)")!
        let model = ChatViewModel(paths: BossEnginePaths.production(), defaults: defaults)
        model.selectedWorkProductID = "load"
        model.setNavigationMode(.work, refreshWorkOnEntry: false)
        model.engine.start()
        Task {
            do {
                let deadline = Date().addingTimeInterval(60)
                while model.task(withID: "task_card-499") == nil, Date() < deadline {
                    try await Task.sleep(for: .milliseconds(100))
                }
                guard model.task(withID: "task_card-499") != nil else {
                    throw NSError(domain: "BoardLoadMissingSeed", code: 1)
                }
                let doneEarlierCount = model.workSections(in: .done)
                    .first { $0.id == "done-earlier" }?.items.count ?? 0
                if expandDoneEarlier && doneEarlierCount == 0 {
                    throw NSError(domain: "BoardLoadMissingDoneEarlierSeed", code: 1)
                }
                let host = NSHostingView(rootView: ContentView().environmentObject(model).environmentObject(updateModel))
                let frame = NSRect(x: 0, y: 0, width: 1700, height: 900)
                let captureWindow = NSWindow(contentRect: frame, styleMask: [.titled, .closable, .resizable], backing: .buffered, defer: false)
                captureWindow.title = "Boss [agent capture]"
                captureWindow.contentView = host
                window = captureWindow
                try await Task.sleep(for: .seconds(2))
                model.coordinatorChat.loadFixture(items: BoardLoadProducer.transcript())
                model.isBossPanelCollapsed = false
                try await Task.sleep(for: .milliseconds(200))
                host.layoutSubtreeIfNeeded()
                guard let input = descendants(host).compactMap({ $0 as? NSTextView }).first(where: { $0.isEditable }) else {
                    try BossWindowCapture.captureWindow(captureWindow, to: path)
                    throw NSError(domain: "BoardLoadMissingComposer", code: 1)
                }
                // Disable linguistic services in this synthetic input probe.
                input.isAutomaticTextCompletionEnabled = false
                input.isContinuousSpellCheckingEnabled = false
                let sample = Process()
                sample.executableURL = URL(fileURLWithPath: "/usr/bin/sample")
                sample.arguments = [String(ProcessInfo.processInfo.processIdentifier), "10", "1", "-file", path + ".sample.txt"]
                sample.standardOutput = FileHandle.nullDevice
                sample.standardError = FileHandle.nullDevice
                try sample.run()
                let scrollRequested = CommandLine.arguments.contains("--board-load-scroll")
                let scroller = descendants(host).compactMap { $0 as? NSScrollView }
                    .filter { $0.bounds.height > 200 && ($0.documentView?.frame.height ?? 0) > $0.bounds.height }
                    .max { $0.convert(.zero, to: nil).x < $1.convert(.zero, to: nil).x }
                guard !scrollRequested || scroller != nil else {
                    throw NSError(domain: "BoardLoadMissingTranscriptScroll", code: 1)
                }
                var scrolls = 0
                var latencies: [Double] = []
                let producer = BoardLoadProducer(engine: model.engine) { sent, _ in
                    input.insertText("x", replacementRange: NSRange(location: NSNotFound, length: 0))
                    if scrollRequested, let scroller, let document = scroller.documentView {
                        let clip = scroller.contentView
                        let direction: CGFloat = latencies.count / 10 % 2 == 0 ? -1 : 1
                        let y = min(max(0, clip.bounds.minY + direction * 40), max(0, document.frame.height - clip.bounds.height))
                        if y != clip.bounds.minY { scrolls += 1 }
                        clip.scroll(to: NSPoint(x: clip.bounds.minX, y: y))
                        scroller.reflectScrolledClipView(clip)
                    }
                    host.layoutSubtreeIfNeeded()
                    latencies.append(Double(DispatchTime.now().uptimeNanoseconds - sent) / 1_000_000)
                }
                let before = UIUpdateCounters.shared.currentCounts()
                producer.start()
                try await Task.sleep(for: .seconds(12))
                let tick = await producer.stop()
                let appliedDeadline = Date().addingTimeInterval(30)
                while !BoardLoadProducer.hasAppliedAllEvents(tick, model: model), Date() < appliedDeadline {
                    try await Task.sleep(for: .milliseconds(50))
                }
                guard BoardLoadProducer.hasAppliedAllEvents(tick, model: model) else {
                    throw NSError(domain: "BoardLoadMissingMutationReplies", code: 1)
                }
                try await Task.sleep(for: .milliseconds(200))
                while sample.isRunning { try await Task.sleep(for: .milliseconds(50)) }
                guard sample.terminationStatus == 0, !latencies.isEmpty, input.string.count == latencies.count else {
                    throw NSError(domain: "BoardLoadIncompleteProbe", code: 1)
                }
                guard input.window === captureWindow, !scrollRequested || scrolls > 0 else {
                    throw NSError(domain: "BoardLoadDetachedInputOrScroll", code: 1)
                }
                let sorted = latencies.sorted()
                let after = UIUpdateCounters.shared.currentCounts()
                let result: [String: Any] = ["mutations": tick,
                    "engine_events": after.engineEventsMainActor - before.engineEventsMainActor,
                    "tree_applies": after.applyWorkTree - before.applyWorkTree,
                    "section_builds": after.workSectionBuilds - before.workSectionBuilds,
                    "layout_builds": after.boardLayoutBuilds - before.boardLayoutBuilds,
                    "card_snapshot_builds": after.cardSnapshotBuilds - before.cardSnapshotBuilds,
                    "window_body_evaluations": after.windowBodyEvaluations - before.windowBodyEvaluations,
                    "done_earlier_expanded": expandDoneEarlier,
                    "done_earlier_count": doneEarlierCount,
                    "inputs": sorted.count, "scrolls": scrolls,
                    "p50_ms": sorted[sorted.count / 2], "p95_ms": sorted[sorted.count * 95 / 100], "max_ms": sorted.last!]
                try JSONSerialization.data(withJSONObject: result, options: [.prettyPrinted, .sortedKeys])
                    .write(to: URL(fileURLWithPath: path + ".latency.json"))
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                model.engine.stop()
                NSApp.terminate(nil)
            } catch {
                fputs("board load capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }

    private static func descendants(_ view: NSView) -> [NSView] {
        [view] + view.subviews.flatMap(descendants)
    }
}


/// Off-main producer shared by the isolated capture and CI load test. Keeping
/// timer closures outside an actor prevents the offered load from following UI
/// scheduling, and makes input queueing delay part of the measurement.
final class BoardLoadProducer: @unchecked Sendable {
    private let queue = DispatchQueue(label: "board-load-producer")
    private let events: DispatchSourceTimer
    private let probes: DispatchSourceTimer
    private var tick = 0

    /// `input` receives the time the probe was sent and `sampleAtSend`'s value
    /// from that same moment.
    init(
        engine: EngineClient,
        sampleAtSend: @escaping @Sendable () -> UInt64 = { 0 },
        input: @escaping @MainActor (_ sent: UInt64, _ sample: UInt64) -> Void
    ) {
        events = DispatchSource.makeTimerSource(queue: queue)
        probes = DispatchSource.makeTimerSource(queue: queue)
        events.schedule(deadline: .now(), repeating: .milliseconds(50))
        events.setEventHandler { [weak self] in
            guard let self else { return }
            tick += 1
            engine.sendLine(["type": "update_work_item", "id": "task_card-\(tick % 50)",
                             "patch": ["description": "Observation \(tick)"]])
            if tick % 10 == 0 { engine.sendGetWorkTree(productId: "load", flow: .manualRefresh) }
        }
        probes.schedule(deadline: .now(), repeating: .milliseconds(100))
        probes.setEventHandler {
            let sent = DispatchTime.now().uptimeNanoseconds
            let sample = sampleAtSend()
            DispatchQueue.main.async { input(sent, sample) }
        }
    }

    static func transcript() -> [CoordinatorChatItem] {
        (0..<100).map { index in
            CoordinatorChatItem(id: "load-message-\(index)", seq: UInt64(index), updatedSeq: UInt64(index),
                tsMs: UInt64(index), kind: .message(CoordinatorChatMessageItem(
                    role: .coordinator, text: "Worker update \(index). The implementation is ready for review. Build and test results are available.",
                    clientMessageId: nil, messageId: "load-message-\(index)", sender: nil)))
        }
    }

    @MainActor
    static func hasAppliedAllEvents(_ tick: Int, model: ChatViewModel) -> Bool {
        guard tick >= 50 else { return false }
        return (0..<50).allSatisfy { worker in
            let lastTick = tick - (tick - worker + 50) % 50
            return model.task(withID: "task_card-\(worker)")?.description == "Observation \(lastTick)"
        }
    }

    func start() {
        events.resume()
        probes.resume()
    }

    func stop() async -> Int {
        events.cancel()
        probes.cancel()
        return await withCheckedContinuation { continuation in
            queue.async { continuation.resume(returning: self.tick) }
        }
    }
}
