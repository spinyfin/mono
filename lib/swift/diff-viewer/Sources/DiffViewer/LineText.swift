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

    /// Font sizes already warmed up in this process.
    @MainActor
    package private(set) static var warmedFontSizes: Set<CGFloat> = []

    /// Internal observation seam for verifying completed drawing and actor isolation.
    @MainActor
    package static var onWarmUpCompleted: (@MainActor (CGFloat) -> Void)?

    /// Lays out and draws every printable ASCII character once per font size,
    /// then discards the result so later rows avoid first-draw font setup.
    /// Runs on the main actor because `DiffMetrics` uses AppKit string drawing
    /// (`NSString.size(withAttributes:)`), which can throw inside CoreText's
    /// `TAttributes::ApplyFont` when invoked off the main thread concurrently
    /// with main-thread layout.
    @MainActor
    package static func warmUp(fontSize: CGFloat, surface: ObjectIdentifier? = nil) {
        func record(_ phase: String) { FontWarmUpTrace.observer?(surface, fontSize, phase) }
        record("warm-up.enter")
        guard warmedFontSizes.insert(fontSize).inserted else {
            record("warm-up.cached")
            return
        }
        record("context.begin")
        guard let space = CGColorSpace(name: CGColorSpace.sRGB),
              let context = CGContext(data: nil, width: 1600, height: 80, bitsPerComponent: 8, bytesPerRow: 0,
                                      space: space, bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)
        else {
            record("context.unavailable")
            return
        }
        context.scaleBy(x: 2, y: 2)
        record("metrics.begin")
        let metrics = DiffMetrics(fontSize: fontSize)
        record("metrics.end")
        let printable = String(decoding: UInt8(32)...126, as: UTF8.self)
        for (row, font) in [metrics.font, metrics.boldFont].enumerated() {
            context.textPosition = CGPoint(x: 0, y: 10 + CGFloat(row) * 20)
            record(row == 0 ? "regular.layout.begin" : "bold.layout.begin")
            let line = layOut(printable, font: font, tabInterval: metrics.tabInterval)
            record(row == 0 ? "regular.draw.begin" : "bold.draw.begin")
            CTLineDraw(line, context)
            record(row == 0 ? "regular.draw.end" : "bold.draw.end")
        }
        onWarmUpCompleted?(fontSize)
        record("warm-up.completed")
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

    /// Measures the visual indent width (in points) for continuation lines
    /// aligned to `utf8Offset` inside `string`. Returns `0` when the offset is
    /// empty/invalid or leaves fewer than 12 character cells to wrap into.
    package static func continuationIndent(for string: String, utf8Offset: Int,
                                           metrics: DiffMetrics, availableWidth: CGFloat) -> CGFloat {
        guard utf8Offset > 0, availableWidth.isFinite, availableWidth > 0 else { return 0 }
        let utf8 = string.utf8
        guard utf8Offset < utf8.count else { return 0 }
        let end = utf8.index(utf8.startIndex, offsetBy: utf8Offset)
        let prefix = string[..<end]
        let indent: CGFloat
        if prefix.utf8.allSatisfy({ $0 >= 0x20 && $0 <= 0x7E }) {
            indent = CGFloat(utf8Offset) * metrics.advance
        } else {
            let line = layOut(String(prefix), font: metrics.font, tabInterval: metrics.tabInterval)
            indent = CGFloat(CTLineGetTypographicBounds(line, nil, nil, nil))
        }
        guard indent > 0, availableWidth - indent >= 12 * metrics.advance else { return 0 }
        return indent
    }

    /// Soft-wraps `string` into visual lines that fit `width`. Continuation
    /// lines are measured against `width - continuationIndent` so they align
    /// after leading indentation and any comment marker. A word that does not
    /// fit is broken at a grapheme cluster so the line stays in column.
    package static func wrap(_ string: String, font: NSFont, tabInterval: CGFloat, width: CGFloat,
                     colors: [(range: Range<Int>, color: SyntaxColor)] = [],
                     continuationIndent: CGFloat = 0) -> [Fragment] {
        let attributed = attributed(string, font: font, tabInterval: tabInterval, colors: colors)
        let length = attributed.length
        guard length > 0, width.isFinite, width > 0 else {
            let line = CTLineCreateWithAttributedString(attributed)
            return [Fragment(line: line, range: 0..<length,
                             width: CGFloat(CTLineGetTypographicBounds(line, nil, nil, nil)))]
        }
        let typesetter = CTTypesetterCreateWithAttributedString(attributed)
        return breakRanges(typesetter, length: length, width: width,
                           continuationIndent: continuationIndent).map { range in
            let line = CTTypesetterCreateLine(typesetter, CFRange(location: range.lowerBound, length: range.count))
            return Fragment(line: line, range: range,
                            width: CGFloat(CTLineGetTypographicBounds(line, nil, nil, nil)))
        }
    }

    /// The one line-break loop behind both `wrap` and `wrapCount`, so the height
    /// of a row always matches what is drawn. A word that does not fit is broken
    /// at a grapheme cluster.
    private static func breakRanges(_ typesetter: CTTypesetter, length: Int, width: CGFloat,
                                    continuationIndent: CGFloat = 0) -> [Range<Int>] {
        var start = 0
        var ranges: [Range<Int>] = []
        ranges.reserveCapacity(8)
        let contWidth = max(1, width - max(0, continuationIndent))
        while start < length {
            let lineMaxWidth = start == 0 ? width : contWidth
            var count = CTTypesetterSuggestLineBreak(typesetter, start, Double(lineMaxWidth))
            if count <= 0 { count = 1 }
            if count > 1 {
                let cluster = max(1, CTTypesetterSuggestClusterBreak(typesetter, start, Double(lineMaxWidth)))
                if cluster < count {
                    let line = CTTypesetterCreateLine(typesetter, CFRange(location: start, length: count))
                    let lineWidth = CGFloat(CTLineGetTypographicBounds(line, nil, nil, nil))
                    if lineWidth - CGFloat(CTLineGetTrailingWhitespaceWidth(line)) > lineMaxWidth + 0.5 {
                        count = cluster
                    }
                }
            }
            ranges.append(start..<(start + count))
            start += count
        }
        return ranges
    }

    package static func wrapCount(_ string: String, font: NSFont, tabInterval: CGFloat, width: CGFloat,
                                  continuationIndent: CGFloat = 0) -> Int {
        guard !string.isEmpty, width.isFinite, width > 0 else { return 1 }
        let attributed = attributed(string, font: font, tabInterval: tabInterval)
        let length = attributed.length
        guard length > 0 else { return 1 }
        let typesetter = CTTypesetterCreateWithAttributedString(attributed)
        return max(1, breakRanges(typesetter, length: length, width: width,
                                  continuationIndent: continuationIndent).count)
    }

    static func badgeWidth(_ text: String, font: NSFont) -> CGFloat {
        CGFloat(CTLineGetTypographicBounds(layOut(text, font: font), nil, nil, nil)) + 8
    }

    /// Where each end-of-line badge goes: `line` counts visual lines after the
    /// last fragment (0 is beside it) and `x` is its offset from the code edge.
    /// Painting and row heights both use this.
    static func badgePlacements(lastFragmentWidth: CGFloat, badgeWidths: [CGFloat], advance: CGFloat,
                                availableWidth: CGFloat?) -> [(line: Int, x: CGFloat)] {
        var line = 0
        var cursor = lastFragmentWidth
        var placements: [(line: Int, x: CGFloat)] = []
        for badgeWidth in badgeWidths {
            if let availableWidth, availableWidth.isFinite, availableWidth > 0 {
                if cursor > 0, cursor + advance + badgeWidth > availableWidth + 0.5 {
                    line += 1
                    cursor = 0
                } else if cursor > 0 {
                    cursor += advance
                }
            } else {
                cursor += advance
            }
            placements.append((line, cursor))
            cursor += badgeWidth
        }
        return placements
    }

    /// Extra visual lines needed after the last wrapped fragment for end-of-line
    /// badges that do not fit beside it.
    static func extraBadgeLines(lastFragmentWidth: CGFloat, badgeWidths: [CGFloat],
                                advance: CGFloat, availableWidth: CGFloat) -> Int {
        guard !badgeWidths.isEmpty, availableWidth.isFinite, availableWidth > 0 else { return 0 }
        return badgePlacements(lastFragmentWidth: lastFragmentWidth, badgeWidths: badgeWidths, advance: advance,
                               availableWidth: availableWidth).last?.line ?? 0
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

    /// True for Markdown files and source files whose extension is parsed for
    /// prose wrapping in comments and multi-line strings.
    package static func supportsWrapping(path: String?) -> Bool {
        guard let path else { return false }
        if wrapsMarkdown(path: path) { return true }
        let name = path.split(separator: "/").last.map(String.init) ?? path
        if name == "BUILD" || name == "WORKSPACE" { return true }
        guard let dot = name.lastIndex(of: ".") else { return false }
        let ext = name[name.index(after: dot)...].lowercased()
        return proseWrappingExtensions.contains(ext)
    }

    private static let proseWrappingExtensions: Set<String> = [
        "rs", "swift", "ts", "mts", "cts", "tsx", "js", "mjs", "cjs", "jsx",
        "py", "pyi", "yaml", "yml", "bzl", "star", "bazel", "proto",
    ]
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
    /// Visual x-indent applied to continuation fragments (index >= 1).
    let continuationIndent: CGFloat

    func fragmentX(_ index: Int, codeX: CGFloat) -> CGFloat {
        index == 0 ? codeX : codeX + continuationIndent
    }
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
              wrapWidth: CGFloat?, wrapOffset: Int? = nil,
              bytes: () -> ArraySlice<UInt8>, spans: () -> [SyntaxSpan]) -> LaidOutLine {
        let key = Key(row: position, side: side)
        if let cached = lines[key] { return cached }
        misses += 1
        let text = LineText(bytes())
        let colors = SyntaxProfile.measure("attributes.ranges") { text.colored(spans()) }
        let wraps = wrapWidth != nil
        let continuationIndent: CGFloat
        if let wrapWidth, let wrapOffset, wrapOffset > 0 {
            continuationIndent = LineText.continuationIndent(for: text.string, utf8Offset: wrapOffset,
                                                             metrics: metrics, availableWidth: wrapWidth)
        } else {
            continuationIndent = 0
        }
        let fragments = SyntaxProfile.measure("attributes.layout") {
            if let wrapWidth {
                return LineText.wrap(text.string, font: metrics.font, tabInterval: metrics.tabInterval,
                                     width: wrapWidth, colors: colors, continuationIndent: continuationIndent)
            }
            let line = LineText.layOut(text.string, font: metrics.font, tabInterval: metrics.tabInterval,
                                       colors: colors)
            let width = CGFloat(CTLineGetTypographicBounds(line, nil, nil, nil))
            return [LineText.Fragment(line: line, range: 0..<text.string.utf16.count, width: width)]
        }
        let width = fragments.enumerated().map { index, fragment in
            (index == 0 ? 0 : continuationIndent) + fragment.width
        }.max() ?? 0
        let laidOut = LaidOutLine(text: text, fragments: fragments, width: width, top: top,
                                  isColored: !colors.isEmpty, wraps: wraps,
                                  continuationIndent: continuationIndent)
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

/// Opt-in test diagnostics. Nil in normal use; no logging, locks or actor hops.
/// Emit before synchronous framework calls so a killed test retains its last phase.
@MainActor
enum FontWarmUpTrace {
    static var observer: ((_ surface: ObjectIdentifier?, _ fontSize: CGFloat, _ phase: String) -> Void)?
}
