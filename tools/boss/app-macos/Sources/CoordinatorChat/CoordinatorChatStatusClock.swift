import AppKit
import Combine
import SwiftUI

@MainActor
enum CoordinatorChatClockPolicy {
    static let featureFlag = "coordinator_chat_agent_status_clock"
    // One connection for every mounted status, so their updates share a
    // run-loop turn. Autoconnect disconnects when the last subscriber leaves.
    static let ticks = Timer.publish(every: 1, on: .main, in: .common).autoconnect().share()
}

private struct CoordinatorChatAgentStatusClockKey: EnvironmentKey {
    static let defaultValue = true
}

extension EnvironmentValues {
    var coordinatorChatAgentStatusClock: Bool {
        get { self[CoordinatorChatAgentStatusClockKey.self] }
        set { self[CoordinatorChatAgentStatusClockKey.self] = newValue }
    }
}

/// Update elapsed-time text at one-second deadlines without registering a
/// TimelineView animation deadline on the transcript's hosting graph.
/// SwiftUI cancels the subscription when the status leaves the view hierarchy.
struct CoordinatorChatStatusClock<Content: View>: View {
    @State private var date = Date()
    let content: (Date) -> Content

    var body: some View {
        content(date)
            .task {
                date = .now
                // Deliver synchronously so every label changes in one run-loop
                // turn. An async iterator per row can split the layout updates.
                let subscription = CoordinatorChatClockPolicy.ticks.sink { next in
                    date = next
                    AppIdleMeasurement.active?.work["chat_agent_clock_tick", default: 0] += 1
                }
                // Keep the subscription scoped to this SwiftUI task. Cancelling
                // an AsyncStream iterator ends it even without an emitted value.
                let (lifetime, continuation) = AsyncStream<Void>.makeStream()
                defer {
                    subscription.cancel()
                    continuation.finish()
                }
                for await _ in lifetime {}
            }
    }
}

/// Single-line `NSTextField` clock label for running agent cards so one-second
/// elapsed-time updates mutate `stringValue` in place without marking the
/// enclosing chat `NSHostingView` dirty for layout.
struct CoordinatorChatStatusClockLabel: NSViewRepresentable {
    let text: (Date) -> String

    func makeCoordinator() -> Coordinator {
        Coordinator(text: text)
    }

    func makeNSView(context: Context) -> Label {
        context.coordinator.install()
    }

    func updateNSView(_ nsView: Label, context: Context) {
        context.coordinator.text = text
        context.coordinator.refresh()
    }

    static func dismantleNSView(_ nsView: Label, coordinator: Coordinator) {
        coordinator.tearDown()
    }

    func sizeThatFits(_ proposal: ProposedViewSize, nsView: Label, context: Context) -> CGSize? {
        let width = proposal.width ?? nsView.fittingSize.width
        return CGSize(width: max(width, 1), height: Label.lineHeight)
    }

    @MainActor
    final class Coordinator {
        let label = Label()
        var text: (Date) -> String
        private var date = Date()
        private var subscription: AnyCancellable?

        init(text: @escaping (Date) -> String) {
            self.text = text
        }

        func install() -> Label {
            date = .now
            label.stringValue = text(date)
            label.onWindowChanged = { [weak self] hasWindow in
                if hasWindow {
                    self?.startSubscriptionIfNeeded()
                } else {
                    self?.stopSubscription()
                }
            }
            if label.window != nil {
                startSubscriptionIfNeeded()
            }
            return label
        }

        func refresh() {
            label.stringValue = text(date)
            if label.window != nil {
                startSubscriptionIfNeeded()
            }
        }

        private func startSubscriptionIfNeeded() {
            guard subscription == nil else { return }
            date = .now
            label.stringValue = text(date)
            subscription = CoordinatorChatClockPolicy.ticks.sink { [weak self] next in
                guard let self else { return }
                self.date = next
                AppIdleMeasurement.active?.work["chat_agent_clock_tick", default: 0] += 1
                self.label.stringValue = self.text(next)
            }
        }

        private func stopSubscription() {
            subscription?.cancel()
            subscription = nil
        }

        func tearDown() {
            stopSubscription()
            label.onWindowChanged = nil
        }
    }

    final class Label: NSTextField {
        private static let labelFont = NSFont.monospacedDigitSystemFont(
            ofSize: NSFont.preferredFont(forTextStyle: .caption1).pointSize,
            weight: .regular
        )
        static let lineHeight: CGFloat = ceil(labelFont.ascender - labelFont.descender + labelFont.leading)
        var onWindowChanged: ((Bool) -> Void)?

        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            onWindowChanged?(window != nil)
        }

        override init(frame frameRect: NSRect) {
            super.init(frame: frameRect)
            isEditable = false
            isSelectable = false
            isBordered = false
            drawsBackground = false
            font = Self.labelFont
            textColor = .secondaryLabelColor
            lineBreakMode = .byTruncatingTail
            usesSingleLineMode = true
            cell?.truncatesLastVisibleLine = true
        }

        required init?(coder: NSCoder) { nil }

        override var intrinsicContentSize: NSSize {
            NSSize(width: NSView.noIntrinsicMetric, height: Self.lineHeight)
        }

        override func invalidateIntrinsicContentSize() {}
    }
}
