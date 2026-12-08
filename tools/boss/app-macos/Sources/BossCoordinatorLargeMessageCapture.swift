import AppKit
import SwiftUI

@MainActor
enum CoordinatorLargeMessageFixture {
    // Keep the end marker in every shape so quiet captures show the full tail.
    static let text = "# Coordinator session started\n\n" + (1...640).map {
        "## Product guidance \($0)\n\nPreserve the complete conversation and decisions when resuming work. Check the current project state, explain the evidence, and keep the owner informed about outstanding questions.\n\n"
    }.joined() + "END OF COMPLETE HANDOFF"

    static let paragraph = String(repeating: "Preserve the complete conversation and decisions when resuming work. ", count: 2000)
        + "END OF COMPLETE HANDOFF"

    static let code = "```text\n" + String(repeating: "Preserve the complete conversation and decisions when resuming work.\n", count: 2000)
        + "END OF COMPLETE HANDOFF\n```"

    static func model() -> CoordinatorChatModel {
        let model = CoordinatorChatModel()
        model.loadFixture(items: [CoordinatorChatItem(
            id: "large-brief", seq: 1, updatedSeq: 1, tsMs: 0,
            kind: .message(CoordinatorChatMessageItem(role: .engine, text: "Waiting for session handoff",
                clientMessageId: nil, messageId: nil, sender: nil)))])
        return model
    }

    static func deliver(_ text: String, to model: CoordinatorChatModel) {
        model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .item(
            CoordinatorChatItem(id: "arriving-brief", seq: 2, updatedSeq: 2, tsMs: 0,
                kind: .message(CoordinatorChatMessageItem(role: .engine, text: text,
                    clientMessageId: nil, messageId: nil, sender: nil))))))
    }
}

@MainActor
enum BossCoordinatorLargeMessageCapture {
    static func start(path: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        let model = CoordinatorLargeMessageFixture.model()
        let host = NSHostingView(rootView: CoordinatorChatPanel(model: model).frame(width: 480, height: 720))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 480, height: 720),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.contentView = host
        Task { @MainActor in
            do {
                try await Task.sleep(for: .milliseconds(250))
                let text: String
                if CommandLine.arguments.contains("--capture-large-shape=paragraph") {
                    text = CoordinatorLargeMessageFixture.paragraph
                } else if CommandLine.arguments.contains("--capture-large-shape=code") {
                    text = CoordinatorLargeMessageFixture.code
                } else {
                    text = CoordinatorLargeMessageFixture.text
                }
                CoordinatorLargeMessageFixture.deliver(text, to: model)
                try await Task.sleep(for: .seconds(BossCaptureArgs.shared.captureAfter))
                host.layoutSubtreeIfNeeded()
                try BossWindowCapture.captureWindow(window, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("large coordinator message capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }
}
