import AppKit
import SwiftUI
import Textual

/// The real chat panel with transcript text selected, before and after the
/// first key is typed.
@MainActor
enum CoordinatorChatSelectionQuoteComponentScene {
    static let scene = ComponentCaptureScene(
        name: "coordinator-chat-selection-quote",
        summary: "Typing with transcript text selected quotes it into the composer",
        defaultSize: CGSize(width: 520, height: 520),
        states: ["selected", "typed", "typed-existing", "multiline-selected", "multiline-typed"]
    ) { context in
        let state = context.state ?? "selected"
        let multiline = state.hasPrefix("multiline")
        let reply = multiline
            ? "Two changes are waiting on you:\n\n1. The **retry backoff** fix\n2. The [release notes](https://example.com) update\n\nBoth have green checks."
            : "The **retry backoff** fix is ready to merge."
        let model = CoordinatorChatModel()
        model.loadFixture(items: [
            message("ask", 1, .operator, "What needs my attention?"),
            message("reply", 2, .coordinator, reply),
        ])
        if state == "typed-existing" {
            model.draft = "Please check this before lunch."
        }
        return AnyView(
            CoordinatorChatPanel(model: model)
                .background(SelectionDriver(replyPrefix: String(reply.prefix(3)), types: state.contains("typed")))
        )
    }

    private static func message(
        _ id: String, _ seq: UInt64, _ role: CoordinatorChatMessageRole, _ text: String
    ) -> CoordinatorChatItem {
        CoordinatorChatItem(
            id: id, seq: seq, updatedSeq: seq, tsMs: 1_700_000_000_000,
            kind: .message(CoordinatorChatMessageItem(
                role: role, text: text, clientMessageId: nil, messageId: nil, sender: nil
            ))
        )
    }
}

/// Selects the reply once it has laid out and, for the typed states, presses a
/// key the way the app delivers one.
private struct SelectionDriver: NSViewRepresentable {
    let replyPrefix: String
    let types: Bool

    func makeNSView(context: Context) -> NSView {
        let view = NSView()
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.2) { [weak view] in
            MainActor.assumeIsolated {
                if let view { drive(from: view) }
            }
        }
        return view
    }

    func updateNSView(_ nsView: NSView, context: Context) {}

    private func drive(from view: NSView) {
        guard let window = view.window, let content = window.contentView else { return }
        let hosts = CoordinatorChatSelectionQuoteView.descendants(of: content, as: (any TextualSelectionHost).self)
        for host in hosts {
            host.selectAll(nil)
            if host.selectedPlainText?.hasPrefix(replyPrefix) == true {
                window.makeFirstResponder(host)
                break
            }
            host.clearSelection()
        }
        guard types, let event = NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: [], timestamp: 0,
            windowNumber: window.windowNumber, context: nil, characters: "Y",
            charactersIgnoringModifiers: "y", isARepeat: false, keyCode: 16
        ) else { return }
        // The capture window is never key, so deliver the press by hand.
        CoordinatorChatSelectionQuoteView.descendants(of: content, as: CoordinatorChatSelectionQuoteView.self)
            .first?.quoteSelection(before: event)
        window.firstResponder?.keyDown(with: event)
    }
}
