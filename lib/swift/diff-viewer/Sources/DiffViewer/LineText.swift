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

    /// A line that takes its colour from the context, so a cached line survives
    /// an appearance change.
    static func layOut(_ string: String, font: NSFont, tabInterval: CGFloat? = nil) -> CTLine {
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
        return CTLineCreateWithAttributedString(NSAttributedString(string: string, attributes: attributes))
    }
}

struct LaidOutLine {
    let text: LineText
    let line: CTLine
    let width: CGFloat
    /// The row's offset in the document, used to drop lines that scrolled away.
    let top: CGFloat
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

    func line(at position: DiffRowPosition, side: DiffSide?, top: CGFloat, metrics: DiffMetrics,
              bytes: () -> ArraySlice<UInt8>) -> LaidOutLine {
        let key = Key(row: position, side: side)
        if let cached = lines[key] { return cached }
        let text = LineText(bytes())
        let line = LineText.layOut(text.string, font: metrics.font, tabInterval: metrics.tabInterval)
        let width = CGFloat(CTLineGetTypographicBounds(line, nil, nil, nil))
        let laidOut = LaidOutLine(text: text, line: line, width: width, top: top)
        lines[key] = laidOut
        return laidOut
    }

    func prune(keeping range: ClosedRange<CGFloat>) {
        lines = lines.filter { range.contains($0.value.top) }
    }

    func removeAll() {
        lines.removeAll()
    }
}
