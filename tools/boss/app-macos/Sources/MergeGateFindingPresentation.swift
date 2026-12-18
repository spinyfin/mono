import AppKit
import SwiftUI

/// Formatter for long merge-review findings: backtick spans in monospace that
/// wrap at identifier boundaries and never hyphenate.
enum MergeGateFindingPresentation {
    /// Builds an `NSAttributedString` for AppKit layout where backtick-delimited
    /// spans render in monospace, wrap at `/`, `_`, or `.` boundaries, and never
    /// hyphenate (`hyphenationFactor = 0`, empty `lineBreakStrategy`).
    static func nsAttributedString(
        for text: String,
        textStyle: Font.TextStyle,
        foregroundColor: NSColor = .labelColor
    ) -> NSAttributedString {
        let text = FriendlyDateProse.engine(text).text
        let baseFont = nsFont(for: textStyle)
        let codeFont = NSFont.monospacedSystemFont(ofSize: baseFont.pointSize, weight: .regular)
        let paragraphStyle = NSMutableParagraphStyle()
        paragraphStyle.hyphenationFactor = 0
        paragraphStyle.lineBreakMode = .byWordWrapping
        paragraphStyle.lineBreakStrategy = []

        let baseAttributes: [NSAttributedString.Key: Any] = [
            .font: baseFont,
            .foregroundColor: foregroundColor,
            .paragraphStyle: paragraphStyle,
        ]
        let codeAttributes: [NSAttributedString.Key: Any] = [
            .font: codeFont,
            .foregroundColor: foregroundColor,
            .paragraphStyle: paragraphStyle,
        ]

        let output = NSMutableAttributedString()
        var index = text.startIndex

        while index < text.endIndex {
            if let openTick = text[index...].firstIndex(of: "`") {
                if openTick > index {
                    output.append(NSAttributedString(string: String(text[index..<openTick]), attributes: baseAttributes))
                }
                let afterOpen = text.index(after: openTick)
                if afterOpen < text.endIndex, let closeTick = text[afterOpen...].firstIndex(of: "`") {
                    let rawCode = String(text[afterOpen..<closeTick])
                    let wrappableCode = insertBreakOpportunities(in: rawCode)
                    output.append(NSAttributedString(string: wrappableCode, attributes: codeAttributes))
                    index = text.index(after: closeTick)
                } else {
                    output.append(NSAttributedString(string: String(text[openTick...]), attributes: baseAttributes))
                    break
                }
            } else {
                output.append(NSAttributedString(string: String(text[index...]), attributes: baseAttributes))
                break
            }
        }

        return output
    }

    private static func nsFont(for textStyle: Font.TextStyle) -> NSFont {
        switch textStyle {
        case .largeTitle: return NSFont.preferredFont(forTextStyle: .largeTitle)
        case .title: return NSFont.preferredFont(forTextStyle: .title1)
        case .title2: return NSFont.preferredFont(forTextStyle: .title2)
        case .title3: return NSFont.preferredFont(forTextStyle: .title3)
        case .headline: return NSFont.preferredFont(forTextStyle: .headline)
        case .subheadline: return NSFont.preferredFont(forTextStyle: .subheadline)
        case .callout: return NSFont.preferredFont(forTextStyle: .callout)
        case .footnote: return NSFont.preferredFont(forTextStyle: .footnote)
        case .caption: return NSFont.preferredFont(forTextStyle: .caption1)
        case .caption2: return NSFont.preferredFont(forTextStyle: .caption2)
        default: return NSFont.preferredFont(forTextStyle: .body)
        }
    }

    /// Inserts zero-width spaces after `/`, `_`, and `.` inside code spans so
    /// line wrapping breaks at path and identifier boundaries rather than
    /// hyphenating or splitting mid-token.
    static func insertBreakOpportunities(in code: String) -> String {
        var result = ""
        result.reserveCapacity(code.count + 8)
        let chars = Array(code)
        for (idx, ch) in chars.enumerated() {
            result.append(ch)
            if (ch == "/" || ch == "_" || ch == ".") && idx + 1 < chars.count {
                result.append("\u{200B}")
            }
        }
        return result
    }

    /// Strips invisible break-opportunity characters so copied identifiers,
    /// file paths, and SHAs match the original text verbatim.
    static func stripBreakOpportunities(from text: String) -> String {
        text.replacingOccurrences(of: "\u{200B}", with: "")
    }
}

/// AppKit text view for merge-gate findings that honors
/// `NSParagraphStyle.hyphenationFactor = 0` at layout time and strips invisible
/// U+200B break opportunities when the user copies selected text.
final class MergeGateFindingNSTextView: NSTextView {
    static func makeReadOnly() -> MergeGateFindingNSTextView {
        let storage = NSTextStorage()
        let layoutManager = NSLayoutManager()
        let container = NSTextContainer(size: NSSize(width: 0, height: CGFloat.greatestFiniteMagnitude))
        container.lineFragmentPadding = 0
        container.widthTracksTextView = true
        layoutManager.addTextContainer(container)
        storage.addLayoutManager(layoutManager)

        let view = MergeGateFindingNSTextView(frame: .zero, textContainer: container)
        view.isEditable = false
        view.isSelectable = true
        view.drawsBackground = false
        view.textContainerInset = .zero
        view.isHorizontallyResizable = false
        view.isVerticallyResizable = false
        view.usesFindBar = false
        view.isAutomaticQuoteSubstitutionEnabled = false
        view.isAutomaticDashSubstitutionEnabled = false
        view.isAutomaticSpellingCorrectionEnabled = false
        return view
    }

    /// Target pasteboard for `copy(_:)`. Overridden in tests with a unique
    /// pasteboard so unit tests never mutate the user's general clipboard.
    var copyPasteboard: NSPasteboard = .general

    override var writablePasteboardTypes: [NSPasteboard.PasteboardType] {
        [.string]
    }

    override func copy(_ sender: Any?) {
        _ = writeSelection(to: copyPasteboard, types: writablePasteboardTypes)
    }

    override func writeSelection(
        to pboard: NSPasteboard,
        types: [NSPasteboard.PasteboardType]
    ) -> Bool {
        guard types.contains(.string) else { return false }
        let cleaned = selectedPlainTextForCopy()
        guard !cleaned.isEmpty else { return false }
        pboard.clearContents()
        return writeSelection(to: pboard, type: .string)
    }

    override func writeSelection(
        to pboard: NSPasteboard,
        type: NSPasteboard.PasteboardType
    ) -> Bool {
        guard type == .string else { return false }
        let cleaned = selectedPlainTextForCopy()
        guard !cleaned.isEmpty else { return false }
        return pboard.setString(cleaned, forType: .string)
    }

    /// Returns the currently selected text with U+200B break opportunities
    /// removed so pasted identifiers and paths match source verbatim.
    func selectedPlainTextForCopy() -> String {
        let source = string as NSString
        let chunks = selectedRanges.compactMap { value -> String? in
            let range = value.rangeValue
            guard range.length > 0, NSMaxRange(range) <= source.length else { return nil }
            return source.substring(with: range)
        }
        return MergeGateFindingPresentation.stripBreakOpportunities(from: chunks.joined(separator: "\n"))
    }

    func updateContent(text: String, textStyle: Font.TextStyle, foregroundColor: NSColor) {
        let attributed = MergeGateFindingPresentation.nsAttributedString(
            for: text,
            textStyle: textStyle,
            foregroundColor: foregroundColor
        )
        if textStorage?.isEqual(to: attributed) != true {
            textStorage?.setAttributedString(attributed)
        }
        let prose = FriendlyDateProse.engine(text)
        toolTip = prose.help.isEmpty ? prose.text : prose.text + "\n" + prose.help
    }

    func measuredSize(forWidth width: CGFloat) -> CGSize {
        guard let container = textContainer, let layoutManager else {
            return CGSize(width: width, height: 1)
        }
        let targetWidth = width.isFinite && width > 0 ? width : CGFloat.greatestFiniteMagnitude
        container.containerSize = NSSize(width: targetWidth, height: CGFloat.greatestFiniteMagnitude)
        layoutManager.ensureLayout(for: container)
        let used = layoutManager.usedRect(for: container)
        let resolvedWidth = targetWidth.isFinite ? targetWidth : ceil(used.width)
        return CGSize(width: max(resolvedWidth, 1), height: max(ceil(used.height), 1))
    }

    /// Returns the actual rendered line strings produced by `NSLayoutManager`
    /// at the given width (used by layout-level tests to verify wrapping and
    /// confirm no hyphenation occurs).
    func laidOutLines(forWidth width: CGFloat) -> [String] {
        guard let container = textContainer, let layoutManager else { return [] }
        container.containerSize = NSSize(width: width, height: CGFloat.greatestFiniteMagnitude)
        layoutManager.ensureLayout(for: container)
        let glyphRange = layoutManager.glyphRange(for: container)
        let nsString = string as NSString
        var lines: [String] = []
        layoutManager.enumerateLineFragments(forGlyphRange: glyphRange) { _, _, _, lineGlyphRange, _ in
            let charRange = layoutManager.characterRange(forGlyphRange: lineGlyphRange, actualGlyphRange: nil)
            lines.append(nsString.substring(with: charRange))
        }
        return lines
    }
}

/// Renders finding text with monospace backtick spans via AppKit `NSTextView`
/// so hyphenation is truly disabled and copied identifiers contain no U+200B.
struct MergeGateFindingText: NSViewRepresentable {
    let text: String
    var textStyle: Font.TextStyle = .callout
    var foregroundColor: NSColor = .labelColor

    init(_ text: String, textStyle: Font.TextStyle = .callout, foregroundColor: NSColor = .labelColor) {
        self.text = text
        self.textStyle = textStyle
        self.foregroundColor = foregroundColor
    }

    func makeNSView(context: Context) -> MergeGateFindingNSTextView {
        let view = MergeGateFindingNSTextView.makeReadOnly()
        view.updateContent(text: text, textStyle: textStyle, foregroundColor: foregroundColor)
        return view
    }

    func updateNSView(_ nsView: MergeGateFindingNSTextView, context: Context) {
        nsView.updateContent(text: text, textStyle: textStyle, foregroundColor: foregroundColor)
    }

    func sizeThatFits(
        _ proposal: ProposedViewSize,
        nsView: MergeGateFindingNSTextView,
        context: Context
    ) -> CGSize? {
        nsView.updateContent(text: text, textStyle: textStyle, foregroundColor: foregroundColor)
        let width = proposal.width ?? CGFloat.greatestFiniteMagnitude
        return nsView.measuredSize(forWidth: width)
    }
}
