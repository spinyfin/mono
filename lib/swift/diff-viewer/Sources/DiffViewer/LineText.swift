import AppKit
import DiffModel

/// A line as drawn: cut at `maximumLength` UTF-16 units, with the model's UTF-8
/// offsets mapped to what CoreText counts.
package struct LineText {
    package static let maximumLength = 4_096
    package static let tabColumns = 4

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
        return CTLineCreateWithAttributedString(text)
    }
}

struct LaidOutLine {
    let text: LineText
    let line: CTLine
    let width: CGFloat
    /// The row's offset in the document, used to drop lines that scrolled away.
    let top: CGFloat
    /// Whether any run carries a syntax colour.
    let isColored: Bool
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
              bytes: () -> ArraySlice<UInt8>, spans: () -> [SyntaxSpan]) -> LaidOutLine {
        let key = Key(row: position, side: side)
        if let cached = lines[key] { return cached }
        misses += 1
        let text = LineText(bytes())
        let colors = SyntaxProfile.measure("attributes.ranges") { text.colored(spans()) }
        let line = SyntaxProfile.measure("attributes.layout") {
            LineText.layOut(text.string, font: metrics.font, tabInterval: metrics.tabInterval, colors: colors)
        }
        let width = CGFloat(CTLineGetTypographicBounds(line, nil, nil, nil))
        let laidOut = LaidOutLine(text: text, line: line, width: width, top: top, isColored: !colors.isEmpty)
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
