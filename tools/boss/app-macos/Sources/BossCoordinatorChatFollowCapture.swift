import AppKit
import SwiftUI

/// Replays a send and growing reply in a quiet, isolated capture window.
/// The pauses pace fixture events; scrolling itself uses only the panel's
/// production layout and input handling.
@MainActor
enum BossCoordinatorChatFollowCapture {
    static func start(path: String, scrollUp: Bool) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        let fixture = CoordinatorChatFollowFixture()
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 420, height: 620),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.title = "Boss [agent capture]"
        let host = NSHostingView(rootView: CoordinatorChatPanel(model: fixture.model).frame(width: 420, height: 620))
        window.contentView = host
        Task { @MainActor in
            do {
                try await Task.sleep(for: .milliseconds(250))
                fixture.send()
                for _ in 0..<4 {
                    try await Task.sleep(for: .milliseconds(200))
                    fixture.stream()
                }
                try await Task.sleep(for: .milliseconds(250))
                if scrollUp { try CoordinatorChatFollowFixture.scrollUp(in: host) }
                try await Task.sleep(for: .milliseconds(250))
                fixture.stream()
                fixture.finish()
                try await Task.sleep(for: .seconds(BossCaptureArgs.shared.captureAfter))
                try BossWindowCapture.captureWindow(window, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("coordinator follow capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }
}

@MainActor
final class CoordinatorChatFollowFixture {
    let model = CoordinatorChatModel(publishInterval: .zero)
    private var seq: UInt64 = 100
    private var reply = ""

    init(historyCount: Int = 20) {
        let history = (1...historyCount).map { index in
            CoordinatorChatItem(id: "history-\(index)", seq: UInt64(index), updatedSeq: UInt64(index), tsMs: 0,
                kind: .message(CoordinatorChatMessageItem(
                    role: .coordinator, text: "Earlier reply \(index)\n\nMore conversation history.",
                    clientMessageId: nil, messageId: nil, sender: nil
                )))
        }
        seq = UInt64(historyCount) + 100
        model.appSessionRegistered()
        model.loadFixture(items: history)
        model.sendMessage = { _, _, _, _ in "fixture-send" }
        var sendCount = 0
        model.makeClientMessageId = {
            sendCount += 1
            return "fixture-client-\(sendCount)"
        }
        model.draft = "This is a test.\nPlease stream a reply,\ncheck the project files,\nand summarize the result."
    }

    func send() {
        model.submitDraft()
        item(id: "operator", kind: .message(CoordinatorChatMessageItem(
            role: .operator, text: "This is a test.", clientMessageId: "fixture-client-1", messageId: nil, sender: nil
        )))
    }

    func stream() {
        let delta = "Reply paragraph: the transcript should follow this new content while pinned.\n\n"
        seq += 1
        model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .delta(
            CoordinatorChatMessageDelta(itemId: "reply", seq: seq, offset: reply.utf8.count, text: delta)
        )))
        reply += delta
    }

    func finish() {
        item(id: "reply", kind: .message(CoordinatorChatMessageItem(
            role: .coordinator, text: reply, clientMessageId: nil, messageId: nil, sender: nil
        )))
        item(id: "tool", kind: .toolCall(CoordinatorChatToolCallItem(
            toolCallId: "tool", blockedByAutoMode: false, status: .completed, title: "Read project files",
            toolKind: .read, input: nil, nonExecutionKind: nil, output: "Done", parentToolCallId: nil, toolName: "Read"
        )))
        item(id: "summary", kind: .message(CoordinatorChatMessageItem(
            role: .coordinator, text: "Reply complete. The latest content is visible.",
            clientMessageId: nil, messageId: nil, sender: nil
        )))
        item(id: "end", kind: .turnBoundary(CoordinatorChatTurnBoundaryItem(
            agentInitiated: false, error: nil, origin: .human, stopReason: "end_turn"
        )))
    }

    private func item(id: String, kind: CoordinatorChatItemKind) {
        seq += 1
        model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .item(
            CoordinatorChatItem(id: id, seq: seq, updatedSeq: seq, tsMs: 0, kind: kind)
        )))
    }

    static func findScroll(in view: NSView) -> NSScrollView? {
        if let scroll = view as? NSScrollView { return scroll }
        return view.subviews.lazy.compactMap { findScroll(in: $0) }.first
    }

    static func scrollUp(in view: NSView) throws {
        try scroll(in: view, pixels: 300)
    }

    static func scroll(in view: NSView, pixels: Int32, phase: Int64 = 0, momentum: Int64 = 0) throws {
        guard let scroll = findScroll(in: view),
              let cgEvent = CGEvent(scrollWheelEvent2Source: nil, units: .pixel, wheelCount: 1,
                                    wheel1: pixels, wheel2: 0, wheel3: 0) else {
            throw NSError(domain: "CoordinatorChatFollowCapture", code: 1)
        }
        cgEvent.setIntegerValueField(.scrollWheelEventScrollPhase, value: phase)
        cgEvent.setIntegerValueField(.scrollWheelEventMomentumPhase, value: momentum)
        guard let event = NSEvent(cgEvent: cgEvent) else {
            throw NSError(domain: "CoordinatorChatFollowCapture", code: 2)
        }
        scroll.scrollWheel(with: event)
    }
}
