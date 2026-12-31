/// Additional unchanged lines selected independently on each verified side.
package struct DiffContextWindows: Sendable {
    package let old: [Range<Int>]
    package let new: [Range<Int>]

    package init(old: [Range<Int>], new: [Range<Int>]) {
        self.old = old
        self.new = new
    }

    package static func select(file: DiffFile, highlights: DiffSyntaxHighlights,
                               policy: DiffContextPolicy) -> Self? {
        guard case let .syntax(budget) = policy,
              highlights.oldStatus == .highlighted, highlights.newStatus == .highlighted,
              let old = highlights.oldFile?.context, let new = highlights.newFile?.context else { return nil }
        let lines = file.hunks.flatMap(\.lines)
        let deletions = lines.filter { $0.kind == .deletion }.compactMap(\.oldLineNumber)
        let additions = lines.filter { $0.kind == .addition }.compactMap(\.newLineNumber)
        guard !deletions.contains(where: { line in old.errors.contains { $0.contains(line) } }),
              !additions.contains(where: { line in new.errors.contains { $0.contains(line) } }) else { return nil }
        return Self(old: old.ranges(changed: deletions.map { $0..<($0 + 1) }, lineBudget: budget),
                    new: new.ranges(changed: additions.map { $0..<($0 + 1) }, lineBudget: budget))
    }
}

extension DiffFileExpansion {
    /// Split omitted regions at the selected window boundaries. Each resulting
    /// gap still uses the existing expansion/copy/line-number machinery; its
    /// `index` identifies the original hunk boundary, not its storage position.
    package mutating func open(_ windows: DiffContextWindows) {
        guard let contents, !isExpanded else { return }
        var pieces: [DiffContextGap] = []
        var visibility: [DiffGapReveal] = []
        for gap in contents.gaps {
            let ranges = windows.old.map { ($0.lowerBound - gap.oldStart)..<($0.upperBound - gap.oldStart) }
                + windows.new.map { ($0.lowerBound - gap.newStart)..<($0.upperBound - gap.newStart) }
            let selected = SyntaxContext.merge(ranges.compactMap {
                let lower = max(0, $0.lowerBound)
                let upper = min(gap.count, $0.upperBound)
                return lower < upper ? lower..<upper : nil
            })
            func append(_ range: Range<Int>, visible: Bool) {
                pieces.append(DiffContextGap(index: gap.index, oldStart: gap.oldStart + range.lowerBound,
                                             newStart: gap.newStart + range.lowerBound, count: range.count))
                visibility.append(DiffGapReveal(fromAbove: visible ? range.count : 0))
            }
            var cursor = 0
            for range in selected {
                if cursor < range.lowerBound { append(cursor..<range.lowerBound, visible: false) }
                append(range, visible: true)
                cursor = range.upperBound
            }
            if cursor < gap.count || gap.count == 0 { append(cursor..<gap.count, visible: false) }
        }
        gaps = pieces
        revealed = visibility
    }
}
