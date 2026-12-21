import AppKit
import DiffModel

/// A line as drawn: cut at `maximumLength` UTF-16 units, with the model's UTF-8
/// offsets mapped to what CoreText counts.
package struct LineText {
    package static let maximumLength = 4_096
    package static let tabColumns = 4
    package static let truncatedBadge = "⋯ line truncated"
    package static let noFinalNewlineBadge = "no newline at end of file"

    package let string: String
    package let isTruncated: Bool

    package init(_ bytes: ArraySlice<UInt8>) {
        let full = String(decoding: bytes, as: UTF8.self)
        guard full.utf16.count > Self.maximumLength else {
            string = full
            isTruncated = false
            return
        }
        // Never cut a character in two.
        let text = full as NSString
        string = text.substring(to: text.rangeOfComposedCharacterSequence(at: Self.maximumLength).location)
        isTruncated = true
    }

    /// UTF-16 ranges in `string` for UTF-8 ranges of the whole line, clipped to
    /// what is shown.
    package func utf16Ranges(_ utf8Ranges: [Range<Int>]) -> [Range<Int>] {
        let utf8 = string.utf8
        let count = utf8.count
        return utf8Ranges.compactMap { range in
            guard range.lowerBound < count else { return nil }
            let lower = utf8.index(utf8.startIndex, offsetBy: range.lowerBound)
            let upper = utf8.index(utf8.startIndex, offsetBy: min(range.upperBound, count))
            let start = string.utf16.distance(from: string.startIndex, to: lower)
            return start..<(start + string.utf16.distance(from: lower, to: upper))
        }
    }

    /// Syntax colours as UTF-16 ranges of `string`, for spans in UTF-8 offsets
    /// of the whole line, clipped to what is shown.
    package func colored(_ spans: [SyntaxSpan]) -> [(range: Range<Int>, color: SyntaxColor)] {
        var scalars = string.unicodeScalars.makeIterator()
        var utf8 = 0
        var utf16 = 0
        func advance(to offset: Int) {
            while utf8 < offset, let scalar = scalars.next() {
                utf8 += UTF8.width(scalar)
                utf16 += UTF16.width(scalar)
            }
        }
        return spans.sorted { $0.start < $1.start }.compactMap { span in
            advance(to: Int(span.start))
            let start = utf16
            advance(to: Int(span.start) + Int(span.length))
            return utf16 > start ? (start..<utf16, span.color) : nil
        }
    }

    /// Marks a run with its `SyntaxColor`, which is resolved when it is drawn.
    static let syntaxColorKey = "DiffViewerSyntaxColor"

    /// Lays out and draws every printable ASCII character, then discards the
    /// result. The first text a process draws loads fonts and rasterises
    /// glyphs, which is better paid off the main thread before there is a
    /// document to show.
    static func warmUp(fontSize: CGFloat) {
        guard let space = CGColorSpace(name: CGColorSpace.sRGB),
              let context = CGContext(data: nil, width: 1600, height: 80, bitsPerComponent: 8, bytesPerRow: 0,
                                      space: space, bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)
        else { return }
        context.scaleBy(x: 2, y: 2)
        let metrics = DiffMetrics(fontSize: fontSize)
        let printable = String(decoding: UInt8(32)...126, as: UTF8.self)
        for (row, font) in [metrics.font, metrics.boldFont].enumerated() {
            context.textPosition = CGPoint(x: 0, y: 10 + CGFloat(row) * 20)
            CTLineDraw(layOut(printable, font: font, tabInterval: metrics.tabInterval), context)
        }
    }

    /// A line that takes its colour from the context, so a cached line survives
    /// an appearance change.
    static func layOut(_ string: String, font: NSFont, tabInterval: CGFloat? = nil,
                       colors: [(range: Range<Int>, color: SyntaxColor)] = []) -> CTLine {
        CTLineCreateWithAttributedString(attributed(string, font: font, tabInterval: tabInterval, colors: colors))
    }

    static func attributed(_ string: String, font: NSFont, tabInterval: CGFloat? = nil,
                           colors: [(range: Range<Int>, color: SyntaxColor)] = []) -> NSAttributedString {
        var attributes: [NSAttributedString.Key: Any] = [
            .font: font,
            NSAttributedString.Key(kCTForegroundColorFromContextAttributeName as String): true,
        ]
        if let tabInterval {
            let style = NSMutableParagraphStyle()
            style.tabStops = []
            style.defaultTabInterval = tabInterval
            attributes[.paragraphStyle] = style
        }
        let text = NSMutableAttributedString(string: string, attributes: attributes)
        for (range, color) in colors {
            text.addAttribute(NSAttributedString.Key(syntaxColorKey), value: NSNumber(value: color.rawValue),
                              range: NSRange(range))
        }
        return text
    }

    /// One visual line of a possibly wrapped source line. `range` is UTF-16 in
    /// the source string; Core Text string indices on `line` use the same space.
    package struct Fragment {
        package let line: CTLine
        package let range: Range<Int>
        package let width: CGFloat
    }

    /// Soft-wraps `string` into visual lines that fit `width`. A word that does
    /// not fit is broken at a grapheme cluster so the line stays in column.
    package static func wrap(_ string: String, font: NSFont, tabInterval: CGFloat, width: CGFloat,
                     colors: [(range: Range<Int>, color: SyntaxColor)] = []) -> [Fragment] {
        let attributed = attributed(string, font: font, tabInterval: tabInterval, colors: colors)
        let length = attributed.length
        guard length > 0, width.isFinite, width > 0 else {
            let line = CTLineCreateWithAttributedString(attributed)
            return [Fragment(line: line, range: 0..<length,
                             width: CGFloat(CTLineGetTypographicBounds(line, nil, nil, nil)))]
        }
        let typesetter = CTTypesetterCreateWithAttributedString(attributed)
        var start = 0
        var fragments: [Fragment] = []
        fragments.reserveCapacity(8)
        while start < length {
            var count = CTTypesetterSuggestLineBreak(typesetter, start, Double(width))
            if count <= 0 { count = 1 }
            var line = CTTypesetterCreateLine(typesetter, CFRange(location: start, length: count))
            var lineWidth = CGFloat(CTLineGetTypographicBounds(line, nil, nil, nil))
            let visibleWidth = lineWidth - CGFloat(CTLineGetTrailingWhitespaceWidth(line))
            if visibleWidth > width + 0.5 {
                count = max(1, CTTypesetterSuggestClusterBreak(typesetter, start, Double(width)))
                line = CTTypesetterCreateLine(typesetter, CFRange(location: start, length: count))
                lineWidth = CGFloat(CTLineGetTypographicBounds(line, nil, nil, nil))
            }
            fragments.append(Fragment(line: line, range: start..<(start + count), width: lineWidth))
            start += count
        }
        return fragments
    }

    package static func wrapCount(_ string: String, font: NSFont, tabInterval: CGFloat, width: CGFloat) -> Int {
        guard !string.isEmpty, width.isFinite, width > 0 else { return 1 }
        let attributed = attributed(string, font: font, tabInterval: tabInterval)
        let length = attributed.length
        guard length > 0 else { return 1 }
        let typesetter = CTTypesetterCreateWithAttributedString(attributed)
        var start = 0
        var lines = 0
        while start < length {
            var count = CTTypesetterSuggestLineBreak(typesetter, start, Double(width))
            if count <= 0 { count = 1 }
            if count > 1 {
                let cluster = max(1, CTTypesetterSuggestClusterBreak(typesetter, start, Double(width)))
                if cluster < count {
                    let line = CTTypesetterCreateLine(typesetter, CFRange(location: start, length: count))
                    let lineWidth = CGFloat(CTLineGetTypographicBounds(line, nil, nil, nil))
                    let visibleWidth = lineWidth - CGFloat(CTLineGetTrailingWhitespaceWidth(line))
                    if visibleWidth > width + 0.5 {
                        count = cluster
                    }
                }
            }
            lines += 1
            start += count
        }
        return max(1, lines)
    }

    static func badgeWidth(_ text: String, font: NSFont) -> CGFloat {
        CGFloat(CTLineGetTypographicBounds(layOut(text, font: font), nil, nil, nil)) + 8
    }

    /// Extra visual lines needed after the last wrapped fragment for end-of-line
    /// badges that do not fit beside it.
    static func extraBadgeLines(lastFragmentWidth: CGFloat, badgeWidths: [CGFloat],
                                advance: CGFloat, availableWidth: CGFloat) -> Int {
        guard !badgeWidths.isEmpty, availableWidth.isFinite, availableWidth > 0 else { return 0 }
        var extraLines = 0
        var cursor = lastFragmentWidth
        for badgeWidth in badgeWidths {
            if cursor > 0, cursor + advance + badgeWidth > availableWidth + 0.5 {
                extraLines += 1
                cursor = badgeWidth
            } else if cursor > 0 {
                cursor += advance + badgeWidth
            } else {
                cursor = badgeWidth
            }
        }
        return extraLines
    }

    /// Fast check for printable ASCII lines that certainly fit on one visual
    /// line without decoding or invoking Core Text.
    static func fitsSingleLineASCII(_ bytes: ArraySlice<UInt8>, advance: CGFloat, width: CGFloat) -> Bool {
        guard bytes.count <= maximumLength, width.isFinite, width > 0 else { return false }
        guard CGFloat(bytes.count) * advance * 1.05 <= width else { return false }
        for byte in bytes {
            if byte < 0x20 || byte > 0x7E { return false }
        }
        return true
    }

    /// `.md` and `.markdown`, using the new path, or the old one when that is gone.
    package static func wrapsMarkdown(_ file: DiffFile) -> Bool {
        wrapsMarkdown(path: file.id.newPath ?? file.id.oldPath)
    }

    package static func wrapsMarkdown(path: String?) -> Bool {
        guard let path else { return false }
        let name = path.split(separator: "/").last.map(String.init) ?? path
        guard let dot = name.lastIndex(of: ".") else { return false }
        let ext = name[name.index(after: dot)...].lowercased()
        return ext == "md" || ext == "markdown"
    }
}

struct LaidOutLine {
    let text: LineText
    let fragments: [LineText.Fragment]
    let width: CGFloat
    /// The row's offset in the document, used to drop lines that scrolled away.
    let top: CGFloat
    /// Whether any run carries a syntax colour.
    let isColored: Bool
    /// Soft-wrapped inside the column, so it does not scroll sideways.
    let wraps: Bool
}

/// Laid-out lines near the viewport.
@MainActor
final class LineCache {
    /// A side-by-side row holds a line for each of its columns.
    private struct Key: Hashable {
        let row: DiffRowPosition
        let side: DiffSide?
    }

    private var lines: [Key: LaidOutLine] = [:]

    var count: Int { lines.count }
    /// Lines laid out since the cache was made: the work a cache miss costs.
    private(set) var misses = 0

    func line(at position: DiffRowPosition, side: DiffSide?, top: CGFloat, metrics: DiffMetrics,
              wrapWidth: CGFloat?, bytes: () -> ArraySlice<UInt8>, spans: () -> [SyntaxSpan]) -> LaidOutLine {
        let key = Key(row: position, side: side)
        if let cached = lines[key] { return cached }
        misses += 1
        let text = LineText(bytes())
        let colors = SyntaxProfile.measure("attributes.ranges") { text.colored(spans()) }
        let wraps = wrapWidth != nil
        let fragments = SyntaxProfile.measure("attributes.layout") {
            if let wrapWidth {
                return LineText.wrap(text.string, font: metrics.font, tabInterval: metrics.tabInterval,
                                     width: wrapWidth, colors: colors)
            }
            let line = LineText.layOut(text.string, font: metrics.font, tabInterval: metrics.tabInterval,
                                       colors: colors)
            let width = CGFloat(CTLineGetTypographicBounds(line, nil, nil, nil))
            return [LineText.Fragment(line: line, range: 0..<text.string.utf16.count, width: width)]
        }
        let width = fragments.map(\.width).max() ?? 0
        let laidOut = LaidOutLine(text: text, fragments: fragments, width: width, top: top,
                                  isColored: !colors.isEmpty, wraps: wraps)
        lines[key] = laidOut
        return laidOut
    }

    func prune(keeping range: ClosedRange<CGFloat>) {
        lines = lines.filter { range.contains($0.value.top) }
    }

    func removeLines(inFile file: Int) {
        lines = lines.filter { $0.key.row.file != file }
    }

    func removeAll() {
        lines.removeAll()
    }
}
