import AppKit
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
/// Samples and per-edit layout latencies are saved beside the PNG.
@MainActor
enum BossCoordinatorChatPerformanceCapture {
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
                try await Task.sleep(for: .milliseconds(500))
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
                let result: [String: Any] = [
                    "briefBytes": CoordinatorChatPerformanceFixture.brief.utf8.count,
                    "keystrokes": latencies.count, "latencyMilliseconds": latencies,
                    "messageEvaluationsDuringTyping": probe.messageEvaluations - messagesBefore,
                    "panelEvaluationsDuringTyping": probe.panelEvaluations - panelsBefore,
                    "draftCharacters": model.draft.count,
                    "typeAtHandoff": typeAtHandoff,
                ]
                try JSONSerialization.data(withJSONObject: result, options: [.prettyPrinted, .sortedKeys])
                    .write(to: URL(fileURLWithPath: path + ".json"))
                NSApp.terminate(nil)
            } catch {
                fputs("coordinator performance capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }

    private static func sample(path: String) throws -> Process {
        let process = Process()
        process.executableURL = URL(fileURLWithPath: "/usr/bin/sample")
        process.arguments = [String(ProcessInfo.processInfo.processIdentifier), "10", "1", "-file", path]
        try process.run()
        return process
    }

    private static func finish(_ process: Process) async throws {
        while process.isRunning { try await Task.sleep(for: .milliseconds(100)) }
        guard process.terminationStatus == 0 else {
            throw NSError(domain: "CoordinatorChatPerformanceSample", code: Int(process.terminationStatus))
        }
    }
}
