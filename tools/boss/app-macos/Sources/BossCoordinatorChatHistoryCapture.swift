import AppKit
import SwiftUI
import UpdateCore

/// Replay coordinator topic updates through the full app's nested chat host.
@MainActor
enum BossCoordinatorChatHistoryCapture {
    static func start(path: String, updateModel: UpdateModel) {
        guard BossEnginePaths.isIsolatedInstance,
              ProcessInfo.processInfo.environment["BOSS_ENGINE_AUTOSTART"] == "0" else { return }
        let model = ChatViewModel(paths: BossEnginePaths.production())
        model.setNavigationMode(.work)
        model.isBossPanelCollapsed = false
        model.bossPanelWidth = 420
        let chat = model.coordinatorChat
        chat.appSessionRegistered()
        var history = CoordinatorChatPerformanceFixture.model(historyItems: 500).items
        if let image = BossCoordinatorChatCapture.writeFixturePNG(),
           let stored = CoordinatorChatImagePaths.fileURL(generation: "fixture-gen-1", relativePath: "images/history.png") {
            do {
                try FileManager.default.createDirectory(at: stored.deletingLastPathComponent(), withIntermediateDirectories: true)
                try Data(contentsOf: image).write(to: stored)
            } catch {
                fputs("history image fixture failed: \(error)\n", stderr)
                exit(1)
            }
            for index in 0..<3 {
                let sequence = UInt64(8_000 + index)
                history.append(CoordinatorChatItem(id: "image-\(index)", seq: sequence, updatedSeq: sequence,
                    tsMs: 0, kind: .message(CoordinatorChatMessageItem(role: .operator,
                        text: "Project screenshot \(index)", clientMessageId: nil, messageId: nil, sender: nil,
                        images: [CoordinatorChatMessageImage(path: "images/history.png", mimeType: "image/png",
                            filename: "history.png", byteLen: 1200, pixelWidth: 80, pixelHeight: 48)]))))
            }
        }
        chat.loadFixture(items: history)
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1060, height: 720),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.contentView = NSHostingView(rootView: ContentView()
            .environmentObject(model).environmentObject(updateModel))
        let recorder = BossCoordinatorChatLiveTrace(model: chat, window: window)
        Task { @MainActor in
            do {
                try await Task.sleep(for: .seconds(3))
                recorder.observe()
                guard let scroll = findMarker(window.contentView)?.enclosingScrollView else {
                    throw NSError(domain: "ChatHistoryCapture", code: 1)
                }
                if CommandLine.arguments.contains("--capture-background-stability") {
                    try await BossCoordinatorChatBackgroundStabilityCapture.run(
                        model: chat, scroll: scroll, recorder: recorder, path: path) {
                            try BossWindowCapture.captureWindow(window, to: $0)
                        }
                    NSApp.terminate(nil)
                    return
                }
                var text = ""
                var reading: CGFloat?
                for index in 0..<40 {
                    let sequence = UInt64(10_000 + index * 2)
                    let agent = CoordinatorChatAgentItem(sessionId: "background", name: "Inspect build results",
                        status: .running, parentSessionId: nil, endedTsMs: nil,
                        latestActivity: "Inspect command \(index)", launchMode: .background)
                    chat.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .item(
                        CoordinatorChatItem(id: "background", seq: 9_000, updatedSeq: sequence,
                            tsMs: UInt64(Date().timeIntervalSince1970 * 1000) - 60_000, kind: .agent(agent)))))
                    let delta = "Streaming assistant paragraph \(index). The project checks are running.\n\n"
                    chat.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .delta(
                        CoordinatorChatMessageDelta(itemId: "reply", seq: sequence + 1,
                            offset: text.utf8.count, text: delta))))
                    text += delta
                    if (5..<15).contains(index) {
                        recorder.record("before-wheel-\(index)")
                        try CoordinatorChatPerformanceFixture.scroll(scroll, delta: 100)
                        recorder.record("after-wheel-\(index)")
                    }
                    try await Task.sleep(for: .milliseconds(200))
                    recorder.observe()
                    if [4, 14, 39].contains(index) {
                        let shot = URL(fileURLWithPath: path).deletingPathExtension().path + "-\(index).png"
                        try BossWindowCapture.captureWindow(window, to: shot)
                    }
                    if index == 14 { reading = scroll.documentVisibleRect.minY }
                }
                chat.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .item(
                    CoordinatorChatItem(id: "appended", seq: 11_000, updatedSeq: 11_000, tsMs: 0,
                        kind: .message(CoordinatorChatMessageItem(role: .coordinator,
                            text: "A newly appended message must leave the history reader in place.",
                            clientMessageId: nil, messageId: nil, sender: nil))))))
                try await Task.sleep(for: .milliseconds(500))
                recorder.observe()
                try recorder.write(to: path + ".json")
                try BossWindowCapture.captureWindow(window, to: path)
                print("HISTORY_CAPTURE reading=\(reading ?? -1) final=\(String(describing: recorder.geometry))")
                fflush(stdout)
                NSApp.terminate(nil)
            } catch {
                fputs("history capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }

    private static func findMarker(_ view: NSView?) -> CoordinatorChatScrollLayoutCapture.Marker? {
        guard let view else { return nil }
        if let marker = view as? CoordinatorChatScrollLayoutCapture.Marker { return marker }
        return view.subviews.lazy.compactMap { findMarker($0) }.first
    }
}
