import AppKit
import SwiftUI

/// Presentational parser and formatter for long merge-gate findings so the
/// merge status popover shows a one-line gate headline, a short first-sentence
/// summary, and structured, non-hyphenated details behind a disclosure.
struct MergeGateFindingPresentation: Equatable {
    /// Inline summary cap shared by every gate-finding parse. Truncation
    /// is independent of stale-head labelling, which the engine owns.
    static let maxInlineSummaryChars = 120

    let headline: String
    let summary: String?
    let details: [String]

    static func parse(
        rawText: String,
        isReviewGate: Bool,
        defaultHeadline: String = "Merge blocked"
    ) -> Self {
        let trimmed = rawText.trimmingCharacters(in: .whitespacesAndNewlines)
        let (headline, body) = stripGatePrefix(trimmed, isReviewGate: isReviewGate, defaultHeadline: defaultHeadline)
        guard !body.isEmpty else {
            return Self(headline: headline, summary: nil, details: [])
        }

        let lines = structuredLines(from: body)
        guard let firstLine = lines.first else {
            return Self(headline: headline, summary: nil, details: [])
        }
        let isStructured = lines.contains(where: { sectionHeadings.contains($0) })

        let (firstSentence, remainderOfFirstLine, wasTruncated) = splitFirstSentence(firstLine)
        var detailLines: [String] = []
        if wasTruncated {
            detailLines.append(firstLine)
            detailLines.append(contentsOf: lines.dropFirst())
        } else {
            if let remainderOfFirstLine, !remainderOfFirstLine.isEmpty {
                if isStructured {
                    detailLines.append(remainderOfFirstLine)
                } else {
                    detailLines.append(contentsOf: structuredLines(from: remainderOfFirstLine))
                }
            }
            detailLines.append(contentsOf: lines.dropFirst())
        }

        return Self(headline: headline, summary: firstSentence, details: detailLines)
    }

    private static func stripGatePrefix(
        _ text: String,
        isReviewGate: Bool,
        defaultHeadline: String
    ) -> (String, String) {
        let prefixes = [
            "Review before merging again",
            "Review before merging",
        ]
        for prefix in prefixes where text.hasPrefix(prefix) {
            let afterPrefix = text.dropFirst(prefix.count)
            if afterPrefix.hasPrefix(":") {
                let rest = String(afterPrefix.dropFirst()).trimmingCharacters(in: .whitespacesAndNewlines)
                return ("Merge blocked: review needed", rest)
            }
            if afterPrefix.hasPrefix(" ("), let closeIdx = afterPrefix.firstIndex(of: ")") {
                let qualifier = String(afterPrefix[afterPrefix.index(afterPrefix.startIndex, offsetBy: 1)...closeIdx])
                let afterParen = afterPrefix[afterPrefix.index(after: closeIdx)...]
                if afterParen.hasPrefix(":") {
                    let rest = String(afterParen.dropFirst()).trimmingCharacters(in: .whitespacesAndNewlines)
                    return ("Merge blocked: review needed \(qualifier)", rest)
                }
            }
            if afterPrefix.isEmpty {
                return ("Merge blocked: review needed", "")
            }
        }
        let headline = isReviewGate ? "Merge blocked: review needed" : defaultHeadline
        return (headline, text)
    }

    /// Splits a finding into readable lines. Structured findings that already
    /// carry explicit section headings (`Differences:`, `Primary concern:`,
    /// `Files:`) are preserved verbatim; legacy one-line prose findings fall
    /// back to inline-structure and trailing-file-list splitting.
    static func structuredLines(from text: String) -> [String] {
        let rawLines = text
            .components(separatedBy: .newlines)
            .map { $0.trimmingCharacters(in: .whitespaces) }
            .filter { !$0.isEmpty }

        if rawLines.contains(where: { sectionHeadings.contains($0) }) {
            return rawLines
        }

        var result: [String] = []
        for line in rawLines {
            let (mainBody, trailingFiles) = extractTrailingFileList(from: line)
            result.append(contentsOf: splitInlineStructures(mainBody))
            if let trailingFiles {
                result.append("Files: \(trailingFiles)")
            }
        }
        return result
    }

    private static func extractTrailingFileList(from line: String) -> (String, String?) {
        guard line.hasSuffix(")"), let openIdx = line.lastIndex(of: "("), openIdx > line.startIndex else {
            return (line, nil)
        }
        let beforeParen = line[..<openIdx]
        guard beforeParen.last?.isWhitespace == true else {
            return (line, nil)
        }
        let innerStart = line.index(after: openIdx)
        let innerEnd = line.index(before: line.endIndex)
        let inner = String(line[innerStart..<innerEnd]).trimmingCharacters(in: .whitespaces)
        guard !inner.isEmpty else { return (line, nil) }

        let parts = inner.split(separator: ",").map { $0.trimmingCharacters(in: .whitespaces) }
        let looksLikeFiles = !parts.isEmpty && parts.allSatisfy { part in
            !part.isEmpty && !part.contains(" ") && (part.contains("/") || part.contains("."))
        }
        guard looksLikeFiles else { return (line, nil) }
        let trimmedMain = String(beforeParen).trimmingCharacters(in: .whitespaces)
        return (trimmedMain, parts.joined(separator: ", "))
    }

    private static func splitInlineStructures(_ line: String) -> [String] {
        var chunks: [String] = []
        var current = ""
        var inBackticks = false
        let chars = Array(line)
        var i = 0

        func flushCurrent() {
            let trimmed = current.trimmingCharacters(in: .whitespaces)
            if !trimmed.isEmpty {
                chunks.append(trimmed)
            }
            current = ""
        }

        while i < chars.count {
            let c = chars[i]
            if c == "`" {
                inBackticks.toggle()
                current.append(c)
                i += 1
                continue
            }

            if !inBackticks && c.isWhitespace {
                let nextIdx = i + 1
                if nextIdx < chars.count {
                    // Break before inline parenthesized list item: ` (1) `, ` (2) `, ...
                    if let parenItemLen = matchParenthesizedNumber(chars, from: nextIdx),
                       !current.trimmingCharacters(in: .whitespaces).isEmpty {
                        flushCurrent()
                        current.append(contentsOf: chars[nextIdx..<(nextIdx + parenItemLen)])
                        i = nextIdx + parenItemLen
                        continue
                    }

                    // Break before inline numbered item after sentence punctuation: `. 1. `, `: 1. `, `; 1. `
                    let prevNonSpace = current.last { !$0.isWhitespace }
                    if let prev = prevNonSpace, ".!:;)".contains(prev),
                       let dotItemLen = matchNumberedDot(chars, from: nextIdx) {
                        flushCurrent()
                        current.append(contentsOf: chars[nextIdx..<(nextIdx + dotItemLen)])
                        i = nextIdx + dotItemLen
                        continue
                    }

                    // Break before `Missing tests:` / `Missing test:` after sentence punctuation.
                    if let prev = prevNonSpace, ".!;".contains(prev),
                       matchesPrefix(chars, from: nextIdx, prefix: "Missing test") {
                        flushCurrent()
                        i = nextIdx
                        continue
                    }

                    // Break before inline bullet `; - ` or `: - ` or `. - `
                    if let prev = prevNonSpace, ".;:".contains(prev),
                       nextIdx + 1 < chars.count, chars[nextIdx] == "-", chars[nextIdx + 1].isWhitespace {
                        flushCurrent()
                        current.append("- ")
                        i = nextIdx + 2
                        continue
                    }
                }
            }

            current.append(c)
            i += 1
        }
        flushCurrent()
        return chunks
    }

    private static func matchParenthesizedNumber(_ chars: [Character], from idx: Int) -> Int? {
        guard chars[idx] == "(" else { return nil }
        var j = idx + 1
        var digits = 0
        while j < chars.count && chars[j].isNumber && digits < 2 {
            digits += 1
            j += 1
        }
        guard digits > 0, j + 1 < chars.count, chars[j] == ")", chars[j + 1].isWhitespace else {
            return nil
        }
        return (j + 2) - idx
    }

    private static func matchNumberedDot(_ chars: [Character], from idx: Int) -> Int? {
        var j = idx
        var digits = 0
        while j < chars.count && chars[j].isNumber && digits < 2 {
            digits += 1
            j += 1
        }
        guard digits > 0, j + 1 < chars.count, chars[j] == ".", chars[j + 1].isWhitespace else {
            return nil
        }
        return (j + 2) - idx
    }

    private static func matchesPrefix(_ chars: [Character], from idx: Int, prefix: String) -> Bool {
        let target = Array(prefix)
        guard idx + target.count <= chars.count else { return false }
        for offset in 0..<target.count {
            if chars[idx + offset] != target[offset] { return false }
        }
        return true
    }

    /// Extracts the first sentence outside backtick spans. If no sentence boundary
    /// is found within `maxInlineSummaryChars`, truncates cleanly at a word
    /// boundary so the inline summary stays concise and never becomes a wall of text.
    static func splitFirstSentence(_ line: String) -> (sentence: String, remainder: String?, truncated: Bool) {
        let maxInlineChars = maxInlineSummaryChars
        let chars = Array(line)
        var inBackticks = false
        var i = 0
        while i < chars.count {
            let c = chars[i]
            if c == "`" {
                inBackticks.toggle()
                i += 1
                continue
            }
            if !inBackticks && (c == "." || c == "!" || c == "?") {
                let isEndOfString = i + 1 == chars.count
                let followedBySpace = !isEndOfString && chars[i + 1].isWhitespace
                if isEndOfString || followedBySpace {
                    if !isListMarkerOrAbbreviation(chars, punctuationIndex: i) {
                        let sentence = String(chars[...i]).trimmingCharacters(in: .whitespaces)
                        let remainder = isEndOfString
                            ? nil
                            : String(chars[(i + 1)...]).trimmingCharacters(in: .whitespaces)
                        if sentence.count <= maxInlineChars {
                            return (sentence, remainder?.isEmpty == true ? nil : remainder, false)
                        }
                        break
                    }
                }
            }
            i += 1
        }

        if line.count <= maxInlineChars {
            return (line, nil, false)
        }

        let limit = line.index(line.startIndex, offsetBy: min(100, line.count))
        let prefix = line[..<limit]
        let cutIdx = prefix.lastIndex(where: { $0.isWhitespace }) ?? limit
        let truncated = String(line[..<cutIdx]).trimmingCharacters(in: .whitespaces) + "…"
        return (truncated, nil, true)
    }

    private static func isListMarkerOrAbbreviation(_ chars: [Character], punctuationIndex idx: Int) -> Bool {
        guard chars[idx] == "." else { return false }
        // List marker at start of line, e.g. `1. Foo`
        if idx > 0 && idx <= 2 && chars[0..<idx].allSatisfy({ $0.isNumber }) {
            return true
        }
        // Decimal number like `1.5`
        if idx > 0 && idx + 1 < chars.count && chars[idx - 1].isNumber && chars[idx + 1].isNumber {
            return true
        }
        // Common abbreviations like `e.g.` or `i.e.`
        let tail = String(chars[max(0, idx - 3)...idx]).lowercased()
        return tail == "e.g." || tail == "i.e."
    }

    enum LineKind: Equatable {
        case heading
        case bullet
        case body
    }

    static let sectionHeadings: Set<String> = [
        "Differences:",
        "Primary concern:",
        "Files:",
    ]

    static func lineKind(for line: String) -> LineKind {
        if sectionHeadings.contains(line) { return .heading }
        if line.hasPrefix("- ") { return .bullet }
        if isNumberedItem(line) { return .bullet }
        return .body
    }

    static func bulletText(_ line: String) -> String {
        if line.hasPrefix("- ") {
            return String(line.dropFirst(2))
        }
        return line
    }

    private static func isNumberedItem(_ line: String) -> Bool {
        guard line.hasPrefix("("), let close = line.firstIndex(of: ")") else { return false }
        let inner = line[line.index(after: line.startIndex)..<close]
        return !inner.isEmpty && inner.allSatisfy(\.isNumber)
    }

    /// Builds an `AttributedString` for a `<approved> → <decided>` SHA
    /// comparison row where both SHAs render in monospace and the arrow renders
    /// in the base proportional font.
    static func shaComparisonAttributedString(
        for comparison: WorkMergeIntent.ShaComparison,
        textStyle: Font.TextStyle = .caption
    ) -> AttributedString {
        var approved = AttributedString(comparison.approved)
        approved.font = Font.system(textStyle, design: .monospaced)
        var arrow = AttributedString(" → ")
        arrow.font = Font.system(textStyle)
        var decided = AttributedString(comparison.decided)
        decided.font = Font.system(textStyle, design: .monospaced)

        var output = AttributedString()
        output.append(approved)
        output.append(arrow)
        output.append(decided)
        return output
    }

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
