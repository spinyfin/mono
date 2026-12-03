import AppKit

/// SwiftUI can ask for a size before updating the native view, and can probe
/// several widths before placing it. Measure the current draft in an independent
/// TextKit layout so neither stale native text nor a speculative width can
/// change the editor's layout (including its selection and marked text).
@MainActor
final class CoordinatorChatComposerMeasurement {
    private let storage = NSTextStorage()
    private let layout = NSLayoutManager()
    private let container = NSTextContainer()

    init() {
        storage.addLayoutManager(layout)
        layout.addTextContainer(container)
        container.widthTracksTextView = false
    }

    func size(for text: String, width: CGFloat) -> CGSize {
        if storage.string != text {
            storage.setAttributedString(NSAttributedString(
                string: text,
                attributes: [.font: NSFont.systemFont(ofSize: 13)]
            ))
        }
        container.containerSize = NSSize(
            width: max(width - CoordinatorChatComposerTextView.horizontalInset * 2, 1),
            height: .greatestFiniteMagnitude
        )
        layout.ensureLayout(for: container)
        // A trailing newline has no glyphs but still needs a line for the caret.
        let bottom = max(layout.usedRect(for: container).maxY, layout.extraLineFragmentRect.maxY)
        let contentHeight = ceil(bottom + CoordinatorChatComposerTextView.verticalInset * 2)
        return CGSize(
            width: width,
            height: min(max(contentHeight, CoordinatorChatComposerTextView.minimumHeight),
                        CoordinatorChatComposerTextView.maximumHeight)
        )
    }
}
