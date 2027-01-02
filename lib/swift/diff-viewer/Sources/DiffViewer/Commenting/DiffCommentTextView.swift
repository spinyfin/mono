import AppKit
import SwiftUI

/// A text view that grows with what is written in it. Command-Return sends,
/// and Command with a digit chooses an action.
@MainActor
final class DiffCommentNSTextView: NSTextView {
    var placeholder = "" {
        didSet { if placeholder != oldValue { needsDisplay = true } }
    }
    var placeholderColor = NSColor.placeholderTextColor
    var minimumLines = 1
    /// Tab leaves the field instead of being typed.
    var tabMovesFocus = true
    var onAttach: (() -> Void)?
    var onSubmit: (() -> Void)?
    /// Returns false when there is no action at that position.
    var onChooseAction: ((Int) -> Bool)?

    static func make() -> DiffCommentNSTextView {
        let storage = NSTextStorage()
        let layout = NSLayoutManager()
        storage.addLayoutManager(layout)
        let container = NSTextContainer(size: NSSize(width: 0, height: CGFloat.greatestFiniteMagnitude))
        container.widthTracksTextView = true
        container.lineFragmentPadding = 0
        layout.addTextContainer(container)
        let view = DiffCommentNSTextView(frame: .zero, textContainer: container)
        view.isRichText = false
        view.importsGraphics = false
        view.allowsUndo = true
        view.drawsBackground = false
        view.isVerticallyResizable = false
        view.isHorizontallyResizable = false
        view.textContainerInset = NSSize(width: 6, height: 5)
        return view
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        if window != nil { onAttach?() }
    }

    /// The height the text needs when the view is `width` wide.
    func height(forWidth width: CGFloat) -> CGFloat {
        let font = font ?? NSFont.systemFont(ofSize: NSFont.systemFontSize)
        let inset = textContainerInset
        let available = max(1, width - 2 * inset.width)
        // A last empty line still takes a line.
        let measured = string.isEmpty || string.hasSuffix("\n") ? string + " " : string
        let bounds = (measured as NSString).boundingRect(
            with: NSSize(width: available, height: CGFloat.greatestFiniteMagnitude),
            options: [.usesLineFragmentOrigin, .usesFontLeading], attributes: [.font: font])
        let line = layoutManager?.defaultLineHeight(for: font) ?? font.pointSize * 1.2
        return ceil(max(bounds.height, line * CGFloat(minimumLines))) + 2 * inset.height
    }

    override func draw(_ dirtyRect: NSRect) {
        super.draw(dirtyRect)
        guard string.isEmpty, !placeholder.isEmpty else { return }
        let font = font ?? NSFont.systemFont(ofSize: NSFont.systemFontSize)
        let origin = NSPoint(x: textContainerInset.width, y: textContainerInset.height)
        (placeholder as NSString).draw(at: origin, withAttributes: [
            .font: font, .foregroundColor: placeholderColor,
        ])
    }

    override func performKeyEquivalent(with event: NSEvent) -> Bool {
        guard event.type == .keyDown, window?.firstResponder === self,
              event.modifierFlags.intersection([.command, .shift, .option, .control]) == .command,
              let characters = event.charactersIgnoringModifiers
        else { return super.performKeyEquivalent(with: event) }
        if characters == "\r" {
            onSubmit?()
            return true
        }
        if let digit = Int(characters), digit >= 1, onChooseAction?(digit - 1) == true {
            return true
        }
        return super.performKeyEquivalent(with: event)
    }

    override func doCommand(by selector: Selector) {
        if tabMovesFocus, selector == #selector(insertTab(_:)) {
            window?.selectNextKeyView(nil)
        } else if selector == #selector(insertBacktab(_:)) {
            window?.selectPreviousKeyView(nil)
        } else {
            super.doCommand(by: selector)
        }
    }
}

/// One of a composer's two fields: its message, or its copy of the picked
/// lines.
struct DiffCommentTextField: NSViewRepresentable {
    enum Field {
        case message
        case lines
    }

    @ObservedObject var composer: DiffCommentComposer
    let field: Field
    let theme: DiffTheme
    let placeholder: String
    let label: String

    @MainActor
    final class Coordinator: NSObject, NSTextViewDelegate {
        var composer: DiffCommentComposer
        let field: Field

        init(composer: DiffCommentComposer, field: Field) {
            self.composer = composer
            self.field = field
        }

        var text: String {
            get { field == .message ? composer.message : composer.linesText }
            set {
                switch field {
                case .message: if composer.message != newValue { composer.message = newValue }
                case .lines: if composer.linesText != newValue { composer.linesText = newValue }
                }
            }
        }

        func textDidChange(_ notification: Notification) {
            guard let view = notification.object as? DiffCommentNSTextView else { return }
            text = view.string
            view.needsDisplay = true
            view.invalidateIntrinsicContentSize()
        }

        /// Moves the keyboard into the field when the composer has asked and
        /// nothing has answered yet. A view that is not in a window, such as
        /// one built only to be measured, leaves the request for the real one.
        func serveFocus(_ view: DiffCommentNSTextView) {
            guard field == .message, composer.focusRequest != composer.focusServed,
                  view.window != nil else { return }
            composer.focusServed = composer.focusRequest
            DispatchQueue.main.async { [weak view] in
                guard let view, let window = view.window, !view.isHiddenOrHasHiddenAncestor else { return }
                if window.firstResponder !== view { window.makeFirstResponder(view) }
                view.scrollToVisible(view.bounds.insetBy(dx: 0, dy: -24))
            }
        }
    }

    func makeCoordinator() -> Coordinator {
        Coordinator(composer: composer, field: field)
    }

    func makeNSView(context: Context) -> DiffCommentNSTextView {
        let view = DiffCommentNSTextView.make()
        let coordinator = context.coordinator
        view.delegate = coordinator
        view.string = coordinator.text
        view.minimumLines = field == .message ? 2 : 1
        view.tabMovesFocus = field == .message
        if field == .lines {
            view.isAutomaticQuoteSubstitutionEnabled = false
            view.isAutomaticDashSubstitutionEnabled = false
            view.isAutomaticTextReplacementEnabled = false
            view.isAutomaticSpellingCorrectionEnabled = false
            view.isContinuousSpellCheckingEnabled = false
        }
        view.onAttach = { [weak view, weak coordinator] in
            guard let view else { return }
            coordinator?.serveFocus(view)
        }
        view.onSubmit = { [weak coordinator] in coordinator?.composer.submit() }
        view.onChooseAction = { [weak coordinator] index in
            guard let composer = coordinator?.composer, composer.actions.indices.contains(index),
                  !composer.isSubmitting else { return false }
            composer.actionID = composer.actions[index].id
            return true
        }
        apply(to: view)
        return view
    }

    func updateNSView(_ view: DiffCommentNSTextView, context: Context) {
        let composerChanged = context.coordinator.composer !== composer
        context.coordinator.composer = composer
        if composerChanged || view.string != context.coordinator.text {
            view.undoManager?.removeAllActions(withTarget: view)
            let selection = view.selectedRange()
            view.string = context.coordinator.text
            let length = (view.string as NSString).length
            view.setSelectedRange(NSRange(location: min(selection.location, length), length: 0))
            view.invalidateIntrinsicContentSize()
        }
        apply(to: view)
        context.coordinator.serveFocus(view)
    }

    func sizeThatFits(_ proposal: ProposedViewSize, nsView: DiffCommentNSTextView, context: Context) -> CGSize? {
        let proposed = proposal.width ?? 0
        let width = proposed.isFinite && proposed > 0 ? proposed : 240
        return CGSize(width: width, height: nsView.height(forWidth: width))
    }

    private func apply(to view: DiffCommentNSTextView) {
        let font = field == .message
            ? NSFont.systemFont(ofSize: theme.fontSize + 1)
            : NSFont.monospacedSystemFont(ofSize: theme.fontSize, weight: .regular)
        if view.font != font { view.font = font }
        if view.textColor != theme.text { view.textColor = theme.text }
        view.insertionPointColor = theme.text
        view.placeholderColor = theme.secondaryText.withAlphaComponent(0.75)
        view.placeholder = placeholder
        let editable = !composer.isSubmitting
        if view.isEditable != editable { view.isEditable = editable }
        view.setAccessibilityLabel(label)
        view.setAccessibilityPlaceholderValue(placeholder)
    }
}
