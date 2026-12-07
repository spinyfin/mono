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

    static func model() -> CoordinatorChatModel {
        let model = CoordinatorChatModel(publishInterval: .zero)
        let texts = [brief, table] + (1...50).map { "Reply \($0)\n\nThe project is progressing. **Evidence** and next steps remain visible in the full conversation." }
        let items = texts.enumerated().map { index, text in
            CoordinatorChatItem(id: "history-\(index)", seq: UInt64(index + 1), updatedSeq: UInt64(index + 1), tsMs: 0,
                kind: .message(CoordinatorChatMessageItem(role: index == 0 ? .engine : .coordinator,
                    text: text, clientMessageId: nil, messageId: nil, sender: nil)))
        }
        model.appSessionRegistered()
        model.loadFixture(items: items)
        return model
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
        let model = CoordinatorChatPerformanceFixture.model()
        let probe = CoordinatorChatRenderProbe()
        let host = NSHostingView(rootView: CoordinatorChatPanel(model: model)
            .environment(\.coordinatorChatRenderProbe, probe).frame(width: 480, height: 720))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 480, height: 720),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.contentView = host
        Task { @MainActor in
            do {
                try await Task.sleep(for: .seconds(1))
                host.layoutSubtreeIfNeeded()
                guard let scroll = CoordinatorChatFollowFixture.findScroll(in: host),
                      let editor = CoordinatorChatPerformanceFixture.textView(in: host) else {
                    throw NSError(domain: "CoordinatorChatPerformanceCapture", code: 2)
                }
                let scrolling = try sample(path: path + ".scroll.sample.txt")
                // Reach and traverse the oversized first card, including its
                // headings, long lists, and code, before returning to the tail.
                for _ in 0..<100 {
                    try CoordinatorChatPerformanceFixture.scroll(scroll, delta: 600)
                    host.layoutSubtreeIfNeeded()
                    try await Task.sleep(for: .milliseconds(100))
                }
                try await finish(scrolling)
                try BossWindowCapture.captureWindow(window, to: path)
                let typeAtHandoff = CommandLine.arguments.contains("--capture-type-at-handoff")
                if !typeAtHandoff {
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
