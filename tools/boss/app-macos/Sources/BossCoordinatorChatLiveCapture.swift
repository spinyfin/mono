import AppKit
import SwiftUI
import UpdateCore

/// Drives the production composer binding against an explicitly isolated engine.
/// No fixture events, forced document sizes, or synthetic scroll-to-bottom calls.
@MainActor
enum BossCoordinatorChatLiveCapture {
    static var enabled: Bool { BossRevealCapture.state == "coordinator-chat-live" }
    static let model = ChatViewModel(paths: BossEnginePaths.production())

    static func start(path: String, updateModel: UpdateModel) {
        guard enabled, ProcessInfo.processInfo.environment["BOSS_ENGINE_AUTOSTART"] == "0" else {
            fputs("live chat capture requires an isolated socket and BOSS_ENGINE_AUTOSTART=0\n", stderr)
            exit(1)
        }
        model.setNavigationMode(.work)
        model.isBossPanelCollapsed = false
        model.bossPanelWidth = 420
        let size = BossCaptureArgs.shared.captureSize ?? CGSize(width: 1060, height: 680)
        let window = NSWindow(contentRect: NSRect(origin: .zero, size: size),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.title = "Boss [agent capture]"
        window.contentView = NSHostingView(rootView: ContentView()
            .environmentObject(model).environmentObject(updateModel))
        let recorder = BossCoordinatorChatLiveTrace(model: model.coordinatorChat, window: window)
        Task { @MainActor in
            do {
                let prompts = try readPrompts()
                try await wait("initial coordinator reply", recorder: recorder) {
                    model.isAppSessionRegistered && model.attachedCoordinatorBackend == .chat
                        && model.coordinatorChat.connectionState.phase == .idle
                        && model.coordinatorChat.items.contains { if case .turnBoundary = $0.kind { true } else { false } }
                }
                recorder.record("ready")
                for (index, prompt) in prompts.enumerated() {
                    try await send(prompt, turn: index + 1, path: path, window: window, recorder: recorder)
                }
                try recorder.write(to: path + ".json")
                try BossWindowCapture.captureWindow(window, to: path)
                print("LIVE_CHAT_CAPTURE: completed \(prompts.count) real turns; trace=\(path).json")
                fflush(stdout)
                NSApp.terminate(nil)
            } catch {
                recorder.record("failed")
                try? recorder.write(to: path + ".json")
                try? BossWindowCapture.captureWindow(window, to: path)
                fputs("live chat capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }

    private static func readPrompts() throws -> [String] {
        guard let argument = CommandLine.arguments.first(where: { $0.hasPrefix("--capture-chat-prompts=") }) else {
            return [
                "This is an isolated chat scrolling check. Do not change files or work items. Without using tools, write twelve numbered paragraphs about a quiet garden, two sentences per paragraph. Finish with GARDEN END.",
                "For this isolated scrolling check, use the Read tool to read the first ten lines of CLAUDE.md in your current directory. Do not change anything. Then write eight numbered paragraphs about the seasons, two sentences each. Finish with SEASONS END.",
                "Without using tools or changing anything, write one paragraph of about 120 words about a calm lake. Finish with LAKE END."
            ]
        }
        let path = String(argument.dropFirst("--capture-chat-prompts=".count))
        let prompts = try JSONDecoder().decode([String].self, from: Data(contentsOf: URL(fileURLWithPath: path)))
        guard !prompts.isEmpty, prompts.allSatisfy({ !$0.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty }) else {
            throw Failure("prompt file must contain a nonempty JSON array of nonempty strings")
        }
        return prompts
    }

    private static func send(_ prompt: String, turn: Int, path: String, window: NSWindow,
                             recorder: BossCoordinatorChatLiveTrace) async throws {
        let chat = model.coordinatorChat
        let generation = chat.generation
        let afterSeq = chat.lastSeq
        chat.draft = prompt
        try requireSubmitted(chat.submitDraft(), turn: turn, reason: chat.sendUnavailableReason)
        recorder.record("send-\(turn)")
        var capturedStreaming = false
        try await wait("turn \(turn)", recorder: recorder) {
            if !capturedStreaming, let streaming = chat.streamingDisplay,
               streaming.activeTail.utf8.count + streaming.settledBlocks.reduce(0, { $0 + $1.markdown.utf8.count }) > 500 {
                recorder.record("streaming-\(turn)")
                try BossWindowCapture.captureWindow(window, to: stepPath(path, suffix: "turn-\(turn)-streaming"))
                capturedStreaming = true
            }
            guard chat.generation == generation else { throw Failure("coordinator generation changed during turn \(turn)") }
            return try chat.connectionState.phase == .idle && chat.outgoing.isEmpty
                && completedHumanTurn(chat.items, afterSeq: afterSeq)
        }
        recorder.record("turn-end-\(turn)")
        // Observe stable geometry after the real turn boundary, including a
        // shrink/regrow between display ticks. Never drive layout to settle it.
        var previous = recorder.geometry
        var stableSince = ContinuousClock.now
        try await wait("settled layout for turn \(turn)", recorder: recorder) {
            let next = recorder.geometry
            if next != previous {
                previous = next
                stableSince = .now
            }
            return next != nil && stableSince.duration(to: .now) >= .milliseconds(500)
        }
        recorder.record("settled-\(turn)")
        let settledGeometry = recorder.geometry
        try recorder.write(to: path + ".json")
        try BossWindowCapture.captureWindow(window, to: stepPath(path, suffix: "turn-\(turn)-ended"))
        guard let geometry = settledGeometry, geometry.isAtBottom else {
            throw Failure("turn \(turn) ended below the viewport: gap=\(settledGeometry?.bottomGap ?? -1)")
        }
        print("LIVE_CHAT_CAPTURE: turn=\(turn) seq=\(afterSeq + 1)...\(chat.lastSeq) gap=\(geometry.bottomGap) streaming=\(capturedStreaming)")
        fflush(stdout)
    }

    private static func wait(_ label: String, recorder: BossCoordinatorChatLiveTrace,
                             until predicate: () throws -> Bool) async throws {
        let deadline = ContinuousClock.now.advanced(by: .seconds(180))
        while true {
            recorder.observe()
            if let failure = model.coordinatorChat.failureReason { throw Failure(failure) }
            if model.coordinatorChat.connectionState.phase == .waitingForPermission {
                throw Failure("permission request requires an answer; capture does not grant permissions")
            }
            if try predicate() { return }
            guard ContinuousClock.now < deadline else { throw Failure("timed out waiting for \(label)") }
            try await Task.sleep(for: .milliseconds(16))
        }
    }

    private static func stepPath(_ path: String, suffix: String) -> String {
        URL(fileURLWithPath: path).deletingPathExtension().path + "-\(suffix).png"
    }

    /// Fails immediately when the composer refused the send, instead of
    /// waiting the turn timeout as if the prompt had gone out.
    static func requireSubmitted(_ submitted: Bool, turn: Int, reason: String?) throws {
        guard submitted else {
            throw Failure("could not send turn \(turn): \(reason ?? "composer refused the send")")
        }
    }

    static func completedHumanTurn(_ items: [CoordinatorChatItem], afterSeq: UInt64) throws -> Bool {
        for item in items where item.seq > afterSeq {
            guard case let .turnBoundary(boundary) = item.kind, boundary.origin == .human else { continue }
            if let error = boundary.error { throw Failure("coordinator turn failed: \(error)") }
            guard boundary.stopReason == "end_turn" else {
                throw Failure("unexpected stop reason: \(boundary.stopReason ?? "missing")")
            }
            return true
        }
        return false
    }

    private struct Failure: Error, CustomStringConvertible {
        var description: String
        init(_ description: String) { self.description = description }
    }
}
