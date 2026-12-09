import AppKit
import Darwin
import SwiftUI

/// Full-size handoff plus product guidance, a table, and a session's replies.
/// Shared by the quiet performance capture and hosted invalidation tests.
@MainActor
enum CoordinatorChatPerformanceFixture {
    static var brief: String {
        let bullet = "- Preserve the complete conversation and decisions when resuming work. Check the current project state, explain the evidence, and keep the owner informed about outstanding questions.\n"
        let handoff = ["Session note", "World state", "Decisions", "Open threads", "Do not"].map {
            "## \($0)\n\n" + String(repeating: bullet, count: 13) + "\n"
        }.joined()
        let guidance = (1...12).map {
            "## Product guidance \($0)\n\n" + String(repeating: bullet, count: 7)
                + "\n```sh\nbazel test //example:tests\n```\n\n"
        }.joined()
        return "# Coordinator session started\n\n" + handoff + guidance
    }

    static var table: String {
        "| Project | Owner | Status | Evidence | Next step | Notes |\n"
            + "| --- | --- | --- | --- | --- | --- |\n"
            + (1...10).map { "| Project \($0) | Team | Active | Tests pass | Review | Full content |\n" }.joined()
    }

    /// `historyItems` adds that many mixed rows (messages, tool calls,
    /// thoughts, turn ends) between the table and the final replies, to measure
    /// the cost of a long session.
    static func model(historyItems: Int = 0) -> CoordinatorChatModel {
        let model = CoordinatorChatModel(publishInterval: .zero)
        let replies = (1...50).map { "Reply \($0)\n\nThe project is progressing. **Evidence** and next steps remain visible in the full conversation." }
        let kinds = [message(.engine, brief), message(.coordinator, table)]
            + (0..<historyItems).map { historyKind($0) }
            + replies.map { message(.coordinator, $0) }
        let items = kinds.enumerated().map { index, kind in
            CoordinatorChatItem(id: "history-\(index)", seq: UInt64(index + 1), updatedSeq: UInt64(index + 1), tsMs: 0,
                kind: kind)
        }
        model.appSessionRegistered()
        model.loadFixture(items: items)
        return model
    }

    private static func message(_ role: CoordinatorChatMessageRole, _ text: String) -> CoordinatorChatItemKind {
        .message(CoordinatorChatMessageItem(role: role, text: text,
            clientMessageId: nil, messageId: nil, sender: nil))
    }

    private static func historyKind(_ index: Int) -> CoordinatorChatItemKind {
        if index % 25 == 24 {
            return .agent(CoordinatorChatAgentItem(sessionId: "agent-\(index)", name: "Check project \(index)",
                status: .completed, parentSessionId: nil, endedTsMs: 0, latestActivity: "Reported the result"))
        }
        switch index % 5 {
        case 0:
            return message(.operator, "Please check the state of project \(index) and report what is left.")
        case 1:
            return .toolCall(CoordinatorChatToolCallItem(toolCallId: "tool-\(index)", blockedByAutoMode: false,
                status: .completed, title: "bazel test //example:tests", toolKind: .execute,
                input: "bazel test //example:tests", nonExecutionKind: nil,
                output: String(repeating: "//example:tests PASSED\n", count: 20),
                parentToolCallId: nil, toolName: "Bash"))
        case 2:
            return message(.coordinator, "## Project \(index)\n\n- The **tests** pass on the current head.\n- Review is the next step.\n"
                + "- No questions are waiting on the owner.\n\n```sh\nbazel test //example:tests\n```\n")
        case 3:
            return .thought(CoordinatorChatThoughtItem(text: "Compare the project state with the recorded decisions."))
        default:
            return .turnBoundary(CoordinatorChatTurnBoundaryItem(agentInitiated: false, error: nil,
                origin: .human, stopReason: "end_turn"))
        }
    }

    static func textView(in view: NSView) -> CoordinatorChatComposerNSTextView? {
        if let text = view as? CoordinatorChatComposerNSTextView { return text }
        return view.subviews.lazy.compactMap { textView(in: $0) }.first
    }

    static func scroll(_ scroll: NSScrollView, delta: Int32) throws {
        guard let cg = CGEvent(scrollWheelEvent2Source: nil, units: .pixel, wheelCount: 1,
                               wheel1: delta, wheel2: 0, wheel3: 0),
              let event = NSEvent(cgEvent: cg) else {
            throw NSError(domain: "CoordinatorChatPerformanceCapture", code: 1)
        }
        scroll.scrollWheel(with: event)
    }
}

/// `--capture-reveal-state=coordinator-chat-performance` exercises the real
/// panel in an offscreen window, without sending input to the user's desktop.
/// Samples, idle RSS, and per-edit layout latencies are saved beside the PNG.
@MainActor
enum BossCoordinatorChatPerformanceCapture {
    struct MainThreadSampleCounts: Equatable {
        var total: Int
        var idle: Int
        var busyPercent: Double {
            guard total > 0 else { return 0 }
            return (1000.0 * Double(total - idle) / Double(total)).rounded() / 10.0
        }
    }

    static func start(path: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        let historyPrefix = "--capture-history-items="
        let historyItems = CommandLine.arguments
            .first { $0.hasPrefix(historyPrefix) }
            .flatMap { Int($0.dropFirst(historyPrefix.count)) } ?? 0
        let model = CoordinatorChatPerformanceFixture.model(historyItems: historyItems)
        let probe = CoordinatorChatRenderProbe()
        let openStart = ProcessInfo.processInfo.systemUptime
        let host = NSHostingView(rootView: CoordinatorChatPanel(model: model)
            .environment(\.coordinatorChatRenderProbe, probe).frame(width: 480, height: 720))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 480, height: 720),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.contentView = host
        host.layoutSubtreeIfNeeded()
        let firstLayoutMs = (ProcessInfo.processInfo.systemUptime - openStart) * 1000
        Task { @MainActor in
            do {
                let openMs = try await settledMilliseconds(host, since: openStart)
                let rssAfterOpen = residentBytes()
                guard let scroll = CoordinatorChatFollowFixture.findScroll(in: host),
                      let editor = CoordinatorChatPerformanceFixture.textView(in: host) else {
                    throw NSError(domain: "CoordinatorChatPerformanceCapture", code: 2)
                }
                let documentHeight = scroll.documentView?.frame.height ?? 0
                let streamingLatencies = try await streamReply(into: model, host: host)
                try await Task.sleep(for: .seconds(1))
                let scrolling = try sample(path: path + ".scroll.sample.txt")
                let scrollStart = ProcessInfo.processInfo.systemUptime
                // Reach and traverse the oversized first card, including its
                // headings, long lists, and code, before returning to the tail.
                for _ in 0..<100 {
                    try CoordinatorChatPerformanceFixture.scroll(scroll, delta: 600)
                    host.layoutSubtreeIfNeeded()
                    try await Task.sleep(for: .milliseconds(100))
                }
                let scrollLoopSeconds = ProcessInfo.processInfo.systemUptime - scrollStart
                try await finish(scrolling)
                // A long history is taller than the wheel sequence covers.
                // Finish at the oversized oldest card before the screenshot.
                if historyItems > 0 {
                    // Heights of unrealized rows are estimates, so one jump can
                    // stop short of the top once they are measured.
                    for _ in 0..<100 {
                        try CoordinatorChatPerformanceFixture.scroll(scroll, delta: 10_000_000)
                        try await Task.sleep(for: .milliseconds(200))
                        host.layoutSubtreeIfNeeded()
                        if scroll.documentVisibleRect.minY <= 0 { break }
                    }
                    try await Task.sleep(for: .seconds(2))
                    host.layoutSubtreeIfNeeded()
                }
                let offsetAtCapture = scroll.documentVisibleRect.minY
                try BossWindowCapture.captureWindow(window, to: path)
                let typeAtHandoff = CommandLine.arguments.contains("--capture-type-at-handoff")
                if !typeAtHandoff {
                    if historyItems > 0 {
                        try CoordinatorChatPerformanceFixture.scroll(scroll, delta: -10_000_000)
                    }
                    for _ in 0..<100 {
                        try CoordinatorChatPerformanceFixture.scroll(scroll, delta: -600)
                        host.layoutSubtreeIfNeeded()
                        try await Task.sleep(for: .milliseconds(10))
                    }
                }
                // After the scroll sequence, wait one second with no input,
                // then sample idle main-thread CPU and RSS.
                try await Task.sleep(for: .seconds(1))
                let rssBeforeIdle = residentBytes()
                let idleSampling = try sample(path: path + ".idle.sample.txt", seconds: 5)
                try await Task.sleep(for: .seconds(5))
                try await finish(idleSampling)
                let rssAfterIdle = residentBytes()
                guard let idleBusy = mainThreadSample(fromFile: path + ".idle.sample.txt") else {
                    throw NSError(domain: "CoordinatorChatPerformanceCapture", code: 3)
                }
                let typing = try sample(path: path + ".typing.sample.txt")
                var latencies: [Double] = []
                let messagesBefore = probe.messageEvaluations
                let panelsBefore = probe.panelEvaluations
                for _ in 0..<50 {
                    let start = ProcessInfo.processInfo.systemUptime
                    editor.insertText("x", replacementRange: NSRange(location: NSNotFound, length: 0))
                    host.layoutSubtreeIfNeeded()
                    // Include queued SwiftUI updates through the next runloop turn.
                    await Task.yield()
                    host.layoutSubtreeIfNeeded()
                    latencies.append((ProcessInfo.processInfo.systemUptime - start) * 1000)
                    try await Task.sleep(for: .milliseconds(200))
                }
                try await finish(typing)
                var result: [String: Any] = [
                    "briefBytes": CoordinatorChatPerformanceFixture.brief.utf8.count,
                    "keystrokes": latencies.count, "latencyMilliseconds": latencies,
                    "messageEvaluationsDuringTyping": probe.messageEvaluations - messagesBefore,
                    "panelEvaluationsDuringTyping": probe.panelEvaluations - panelsBefore,
                    "draftCharacters": model.draft.count,
                    "typeAtHandoff": typeAtHandoff,
                    "idleSeconds": 5,
                    "idleMainThreadBusyPercent": idleBusy.busyPercent,
                    "idleMainThreadSamples": idleBusy.total,
                    "idleMainThreadIdleSamples": idleBusy.idle,
                    "residentBytesBeforeIdle": rssBeforeIdle,
                    "residentBytesAfterIdle": rssAfterIdle,
                    "transcriptItems": model.transcriptItems.count,
                    "firstLayoutMilliseconds": firstLayoutMs,
                    "openSettledMilliseconds": openMs,
                    "residentBytesAfterOpen": rssAfterOpen,
                    "documentHeightAfterOpen": documentHeight,
                    "streamingLatencyMilliseconds": streamingLatencies,
                    "scrollLoopSeconds": scrollLoopSeconds,
                    "scrollOffsetAtCapture": offsetAtCapture,
                ]
                if let scrollBusy = mainThreadSample(fromFile: path + ".scroll.sample.txt") {
                    result["scrollMainThreadBusyPercent"] = scrollBusy.busyPercent
                    result["scrollMainThreadSamples"] = scrollBusy.total
                    result["scrollMainThreadIdleSamples"] = scrollBusy.idle
                }
                if let typingBusy = mainThreadSample(fromFile: path + ".typing.sample.txt") {
                    result["typingMainThreadBusyPercent"] = typingBusy.busyPercent
                    result["typingMainThreadSamples"] = typingBusy.total
                    result["typingMainThreadIdleSamples"] = typingBusy.idle
                }
                try JSONSerialization.data(withJSONObject: result, options: [.prettyPrinted, .sortedKeys])
                    .write(to: URL(fileURLWithPath: path + ".json"))
                NSApp.terminate(nil)
            } catch {
                fputs("coordinator performance capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }

    /// Time from `start` until the transcript's height last changed, once it
    /// has held for half a second.
    private static func settledMilliseconds(_ host: NSView, since start: TimeInterval) async throws -> Double {
        var height: CGFloat = -1
        var changedAt = start
        repeat {
            host.layoutSubtreeIfNeeded()
            let next = CoordinatorChatFollowFixture.findScroll(in: host)?.documentView?.frame.height ?? 0
            let now = ProcessInfo.processInfo.systemUptime
            if next != height {
                height = next
                changedAt = now
            } else if now - changedAt >= 0.5 {
                break
            }
            try await Task.sleep(for: .milliseconds(10))
        } while ProcessInfo.processInfo.systemUptime - start < 120
        return (changedAt - start) * 1000
    }

    /// Streams a 40-delta reply at the tail and completes it, returning the
    /// time each publish took to get through layout.
    private static func streamReply(into model: CoordinatorChatModel, host: NSView) async throws -> [Double] {
        let itemId = "streamed-reply"
        let chunk = "The **current** evidence still supports the next step for this project.\n\n"
        var text = ""
        var latencies: [Double] = []
        for index in 0..<40 {
            let start = ProcessInfo.processInfo.systemUptime
            model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .delta(
                CoordinatorChatMessageDelta(itemId: itemId, seq: UInt64(10_000 + index),
                    offset: text.utf8.count, text: chunk))))
            text += chunk
            host.layoutSubtreeIfNeeded()
            await Task.yield()
            host.layoutSubtreeIfNeeded()
            latencies.append((ProcessInfo.processInfo.systemUptime - start) * 1000)
            try await Task.sleep(for: .milliseconds(125))
        }
        model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .item(
            CoordinatorChatItem(id: itemId, seq: 10_000, updatedSeq: 10_040, tsMs: 0,
                kind: .message(CoordinatorChatMessageItem(role: .coordinator, text: text,
                    clientMessageId: nil, messageId: nil, sender: nil))))))
        return latencies
    }

    private static func sample(path: String, seconds: Int = 10) throws -> Process {
        let process = Process()
        process.executableURL = URL(fileURLWithPath: "/usr/bin/sample")
        process.arguments = [
            String(ProcessInfo.processInfo.processIdentifier), String(seconds), "1", "-file", path,
        ]
        try process.run()
        return process
    }

    private static func finish(_ process: Process) async throws {
        while process.isRunning { try await Task.sleep(for: .milliseconds(100)) }
        guard process.terminationStatus == 0 else {
            throw NSError(domain: "CoordinatorChatPerformanceSample", code: Int(process.terminationStatus))
        }
    }

    private static func residentBytes() -> Int {
        var info = mach_task_basic_info()
        var count = mach_msg_type_number_t(
            MemoryLayout<mach_task_basic_info>.size / MemoryLayout<natural_t>.size
        )
        let kr = withUnsafeMutablePointer(to: &info) { pointer in
            pointer.withMemoryRebound(to: integer_t.self, capacity: Int(count)) {
                task_info(mach_task_self_, task_flavor_t(MACH_TASK_BASIC_INFO), $0, &count)
            }
        }
        guard kr == KERN_SUCCESS else { return 0 }
        return Int(info.resident_size)
    }

    static func mainThreadSample(fromFile path: String) -> MainThreadSampleCounts? {
        guard let text = try? String(contentsOfFile: path, encoding: .utf8) else { return nil }
        return mainThreadSample(from: text)
    }

    /// Busy samples are main-thread hits outside `__CFRunLoopServiceMachPort`.
    static func mainThreadSample(from text: String) -> MainThreadSampleCounts? {
        let lines = text.split(separator: "\n", omittingEmptySubsequences: false)
        var index = 0
        while index < lines.count {
            let line = String(lines[index])
            if isMainThreadHeader(line), let total = leadingCount(line) {
                var idle = 0
                index += 1
                while index < lines.count {
                    let child = String(lines[index])
                    if isThreadHeader(child) { break }
                    if child.contains("__CFRunLoopServiceMachPort"),
                       let count = leadingCount(child) {
                        idle = max(idle, count)
                    }
                    index += 1
                }
                return MainThreadSampleCounts(total: total, idle: min(idle, total))
            }
            index += 1
        }
        return nil
    }

    private static let treeChars = Set(" +!|:")

    private static func strippedSampleLine(_ line: String) -> String {
        String(line.drop(while: { treeChars.contains($0) }))
    }

    private static func isThreadHeader(_ line: String) -> Bool {
        let stripped = strippedSampleLine(line)
        guard let first = stripped.first, first.isNumber else { return false }
        let rest = stripped.drop(while: { $0.isNumber }).drop(while: { $0 == " " })
        return rest.hasPrefix("Thread_")
    }

    private static func isMainThreadHeader(_ line: String) -> Bool {
        isThreadHeader(line)
            && (line.contains("com.apple.main-thread") || line.contains(": Main Thread"))
    }

    private static func leadingCount(_ line: String) -> Int? {
        Int(strippedSampleLine(line).prefix(while: { $0.isNumber }))
    }
}
