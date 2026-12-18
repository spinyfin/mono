import DiffModel
import SwiftTreeSitter

/// Capture names belong to a query, not to each of its thousands of matches.
/// Resolve semantic colours once and avoid joining/splitting names and asking
/// tree-sitter for a node type for every token.
struct CapturePalette {
    private let colors: [SyntaxColor?]
    private let numericLiterals: Set<Int>

    init(_ query: Query) {
        let names = (0..<query.captureCount).map { query.captureName(for: $0) ?? "" }
        colors = names.map { SyntaxColor.capture($0, nodeType: nil) }
        numericLiterals = Set(names.indices.filter { names[$0] == "constant.builtin" })
    }

    func color(for capture: QueryCapture) -> SyntaxColor? {
        if numericLiterals.contains(capture.index),
           let type = capture.node.nodeType, type == "integer_literal" || type == "float_literal" {
            return .number
        }
        return colors[capture.index]
    }
}
