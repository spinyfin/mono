/// One context line, or a maximal run of changed lines, as indices into `DiffHunk.lines`.
enum DiffSegment: Equatable {
    case context(Int)
    /// The nth deletion pairs with the nth addition; the longer side's rest is unpaired.
    case change(deletions: [Int], additions: [Int])
}

extension DiffHunk {
    /// The single definition of line pairing, shared by the projections and changed words.
    var segments: [DiffSegment] {
        var result: [DiffSegment] = []
        var deletions: [Int] = []
        var additions: [Int] = []
        func endChange() {
            guard !deletions.isEmpty || !additions.isEmpty else { return }
            result.append(.change(deletions: deletions, additions: additions))
            deletions = []
            additions = []
        }
        for (index, line) in lines.enumerated() {
            switch line.kind {
            case .deletion: deletions.append(index)
            case .addition: additions.append(index)
            case .context:
                endChange()
                result.append(.context(index))
            }
        }
        endChange()
        return result
    }
}
