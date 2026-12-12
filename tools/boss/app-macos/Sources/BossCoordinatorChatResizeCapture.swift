import AppKit
import SwiftUI

@MainActor
enum CoordinatorChatResizeFixture {
    static let sizes = [CGSize(width: 420, height: 620), CGSize(width: 800, height: 620),
                        CGSize(width: 300, height: 620), CGSize(width: 420, height: 300),
                        CGSize(width: 420, height: 900), CGSize(width: 420, height: 620)]

    static func model() -> CoordinatorChatModel {
        let model = CoordinatorChatModel(publishInterval: .zero)
        model.appSessionRegistered()
        model.loadFixture(items: (1...300).map { index in
            CoordinatorChatItem(id: "history-\(index)", seq: UInt64(index), updatedSeq: UInt64(index), tsMs: 0,
                kind: .message(CoordinatorChatMessageItem(
                    role: index.isMultiple(of: 2) ? .coordinator : .operator,
                    text: "Message \(index)\n\n" + String(repeating: "Conversation text with wrapping and a longer explanation. ", count: index % 12 + 1),
                    clientMessageId: nil, messageId: nil, sender: nil
                )))
        })
        return model
    }
}

/// Reflow a long idle conversation without delivering another transcript item.
@MainActor
enum BossCoordinatorChatResizeCapture {
    static func start(path: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        let model = CoordinatorChatResizeFixture.model()
        let host = NSHostingView(rootView: CoordinatorChatPanel(model: model).preferredColorScheme(.light))
        host.sizingOptions = []
        let window = NSWindow(contentRect: NSRect(origin: .zero, size: CoordinatorChatResizeFixture.sizes[0]),
                              styleMask: [.titled, .resizable], backing: .buffered, defer: false)
        window.contentView = host
        window.appearance = NSAppearance(named: .aqua)
        // Match a panel mounted during its parent's synchronous layout pass.
        host.layoutSubtreeIfNeeded()
        Task { @MainActor in
            do {
                for (index, size) in CoordinatorChatResizeFixture.sizes.enumerated() {
                    window.setContentSize(size)
                    try await Task.sleep(for: .seconds(1))
                    host.layoutSubtreeIfNeeded()
                    if let scroll = CoordinatorChatFollowFixture.findScroll(in: host) {
                        print("resize \(size): visible=\(scroll.documentVisibleRect) document=\(String(describing: scroll.documentView?.frame))")
                    }
                    try BossWindowCapture.captureWindow(window, to: path + ".\(index).png")
                }
                try BossWindowCapture.captureWindow(window, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("coordinator resize capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }
}
