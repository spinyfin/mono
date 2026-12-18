import DiffModel
import Foundation
import SwiftTreeSitter

/// Resolve tree-sitter node ranges once, rather than on every sort comparison.
/// Keep QueryCapture's ordering, including captures with no semantic colour.
struct PaintCapture {
    let range: NSRange
    let color: SyntaxColor?
    private let depth: Int
    private let components: Int
    private let pattern: Int

    init(_ capture: QueryCapture, palette: CapturePalette) {
        range = capture.range
        color = palette.color(for: capture)
        depth = capture.depth
        components = capture.nameComponents.count
        pattern = capture.patternIndex
    }

    static func precedes(_ lhs: Self, _ rhs: Self) -> Bool {
        if lhs.depth != rhs.depth { return lhs.depth < rhs.depth }
        if lhs.range.location != rhs.range.location { return lhs.range.location < rhs.range.location }
        if lhs.components != rhs.components { return lhs.components < rhs.components }
        return lhs.pattern < rhs.pattern
    }
}
