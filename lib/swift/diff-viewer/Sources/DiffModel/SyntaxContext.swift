/// Host policy for the initial unchanged lines. Original patch lines are always
/// retained. A view freezes this choice for each file when it first draws it.
public enum DiffContextPolicy: Sendable, Equatable {
    case patch
    case syntax(lineBudget: Int = 12)
}

/// A compact, parser-independent description of a meaningful syntax node.
/// All ranges are half-open, one-based source line ranges.
public struct SyntaxContextNode: Sendable, Equatable {
    public let lines: Range<Int>
    public let opening: Range<Int>
    public let declaration: Bool

    public init(lines: Range<Int>, opening: Range<Int>, declaration: Bool) {
        self.lines = lines
        self.opening = opening
        self.declaration = declaration
    }
}

/// Reusable excerpt selection, with no dependency on a diff or drawing APIs.
public struct SyntaxContext: Sendable, Equatable {
    public let nodes: [SyntaxContextNode]
    public let errors: [Range<Int>]

    public init(nodes: [SyntaxContextNode], errors: [Range<Int>] = []) {
        self.nodes = nodes
        self.errors = errors
    }

    public var cacheByteCost: Int {
        nodes.capacity * MemoryLayout<SyntaxContextNode>.stride
            + errors.capacity * MemoryLayout<Range<Int>>.stride
    }

    /// Select the smallest complete piece containing each run of changed lines.
    /// Long pieces contribute their opening instead. The closest declaration
    /// contributes its opening too, or its entirety when short enough.
    public func ranges(changed: [Range<Int>], lineBudget: Int) -> [Range<Int>] {
        let budget = max(1, lineBudget)
        var result: [Range<Int>] = []
        for change in Self.merge(changed) {
            guard !errors.contains(where: { $0.overlaps(change) }) else { continue }
            let enclosing = nodes.filter {
                $0.lines.lowerBound <= change.lowerBound && $0.lines.upperBound >= change.upperBound
            }.sorted { $0.lines.count < $1.lines.count }
            guard let piece = enclosing.first else { continue }
            result.append(piece.lines.count <= budget ? piece.lines : piece.opening)
            if let declaration = enclosing.first(where: \.declaration) {
                result.append(declaration.lines.count <= budget ? declaration.lines : declaration.opening)
            }
        }
        return Self.merge(result)
    }

    public static func merge(_ ranges: [Range<Int>]) -> [Range<Int>] {
        var result: [Range<Int>] = []
        for range in ranges.filter({ !$0.isEmpty }).sorted(by: { $0.lowerBound < $1.lowerBound }) {
            if let last = result.last, last.upperBound >= range.lowerBound {
                result[result.count - 1] = last.lowerBound..<max(last.upperBound, range.upperBound)
            } else {
                result.append(range)
            }
        }
        return result
    }
}
