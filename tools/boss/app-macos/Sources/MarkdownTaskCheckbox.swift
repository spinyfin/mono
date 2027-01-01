import AppKit
import SwiftUI

/// A request to tick or untick the item on `line` of `seenSource`.
typealias MarkdownTaskToggleHandler =
    @MainActor @Sendable (_ line: Int, _ checked: Bool, _ seenSource: String) -> Void

/// Ticks or unticks the checklist item on `line` of the description being shown.
struct MarkdownTaskToggle: Sendable {
    let perform: @MainActor @Sendable (_ line: Int, _ checked: Bool) -> Void
}

extension EnvironmentValues {
    /// Set only where the Markdown on screen can be changed; without it the
    /// checkboxes show their state and do not respond.
    @Entry var markdownTaskToggle: MarkdownTaskToggle?
    /// Inside a ticked checklist item.
    @Entry var markdownTaskDone = false
}

/// Dims the text of a ticked item, leaving it readable.
struct MarkdownTaskDoneStyle: ViewModifier {
    static let opacity = 0.6
    @Environment(\.markdownTaskDone) private var done

    func body(content: Content) -> some View {
        content.opacity(done ? Self.opacity : 1)
    }
}

/// The box that stands in for a checklist item's bullet.
struct MarkdownTaskCheckbox: View {
    let task: MarkdownTask
    @Environment(\.markdownTaskToggle) private var toggle

    var body: some View {
        MarkdownTaskCheckboxButton(checked: task.checked, label: task.label, action: action)
            .fixedSize()
    }

    private var action: (@MainActor () -> Void)? {
        guard let line = task.line, let toggle else { return nil }
        let checked = !task.checked
        return { toggle.perform(line, checked) }
    }
}

/// A real `NSButton` checkbox, for keyboard focus and VoiceOver, and because it
/// is reachable through the view tree.
private struct MarkdownTaskCheckboxButton: NSViewRepresentable {
    static let identifier = "markdown-task-checkbox"

    var checked: Bool
    var label: String
    var action: (@MainActor () -> Void)?

    func makeCoordinator() -> Coordinator { Coordinator() }

    func makeNSView(context: Context) -> NSButton {
        let button = NSButton(
            checkboxWithTitle: "", target: context.coordinator,
            action: #selector(Coordinator.clicked(_:)))
        button.focusRingType = .default
        button.setContentHuggingPriority(.required, for: .horizontal)
        button.setContentHuggingPriority(.required, for: .vertical)
        button.setAccessibilityIdentifier(Self.identifier)
        return button
    }

    func updateNSView(_ button: NSButton, context: Context) {
        context.coordinator.checked = checked
        context.coordinator.action = action
        button.state = checked ? .on : .off
        button.isEnabled = action != nil
        // VoiceOver reads the cell, not the control, so both carry the name.
        button.setAccessibilityLabel(label)
        button.cell?.setAccessibilityLabel(label)
    }

    func sizeThatFits(_ proposal: ProposedViewSize, nsView: NSButton, context: Context) -> CGSize? {
        nsView.intrinsicContentSize
    }

    @MainActor
    final class Coordinator: NSObject {
        var checked = false
        var action: (@MainActor () -> Void)?

        @objc func clicked(_ sender: NSButton) {
            // The box changes when the description does, never before it: a
            // refused tick must not leave a box that claims otherwise.
            sender.state = checked ? .on : .off
            action?()
        }
    }
}
