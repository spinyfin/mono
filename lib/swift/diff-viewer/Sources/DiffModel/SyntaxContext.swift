/// Host policy for the initial unchanged lines. Original patch lines are always
/// retained. A view does not change a file's rows once it has drawn the file
/// unless the reader asks it to.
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
    /// The line on which the node itself starts. Lines of `lines` above it are
    /// the comments and attributes attached to it.
    public let codeStart: Int

    public init(lines: Range<Int>, opening: Range<Int>, declaration: Bool, codeStart: Int? = nil) {
        self.lines = lines
        self.opening = opening
        self.declaration = declaration
        self.codeStart = codeStart ?? lines.lowerBound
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

    /// The smallest node that contains a run of changed lines and also has code
    /// on a line outside it. A node confined to the changed lines, such as a
    /// call on one of them, says nothing about what surrounds the change.
    public func piece(containing change: Range<Int>) -> SyntaxContextNode? {
        enclosing(change).first { $0.codeStart < change.lowerBound || $0.lines.upperBound > change.upperBound }
    }

    /// Select the smallest complete piece containing each run of changed lines.
    /// Long pieces contribute their opening instead, with at most `lineBudget`
    /// of the attached lines above it. The closest declaration contributes its
    /// opening too, or its entirety when short enough.
    public func ranges(changed: [Range<Int>], lineBudget: Int) -> [Range<Int>] {
        let budget = max(1, lineBudget)
        func excerpt(_ node: SyntaxContextNode) -> Range<Int> {
            if node.lines.count <= budget { return node.lines }
            return max(node.opening.lowerBound, node.codeStart - budget)..<node.opening.upperBound
        }
        var result: [Range<Int>] = []
        for change in Self.merge(changed) {
            guard !errors.contains(where: { $0.overlaps(change) }) else { continue }
            if let piece = piece(containing: change) { result.append(excerpt(piece)) }
            let declaration = enclosing(change).first {
                $0.declaration && ($0.lines.lowerBound < change.lowerBound || $0.lines.upperBound > change.upperBound)
            }
            if let declaration { result.append(excerpt(declaration)) }
        }
        return Self.merge(result)
    }

    private func enclosing(_ change: Range<Int>) -> [SyntaxContextNode] {
        nodes.filter { $0.lines.lowerBound <= change.lowerBound && $0.lines.upperBound >= change.upperBound }
            .sorted { $0.lines.count < $1.lines.count }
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
