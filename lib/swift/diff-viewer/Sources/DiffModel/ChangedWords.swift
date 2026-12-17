/// The changed parts of a paired deleted and added line, as UTF-8 offsets from
/// the start of each line's content.
package struct DiffWordChanges: Sendable, Equatable {
    package let old: [Range<Int>]
    package let new: [Range<Int>]
}

package enum ChangedWords {
    /// The comparison's cost grows with length times difference.
    package static let maximumLineLength = 1_000
    /// Below this share of matching non-whitespace characters, marking would
    /// cover almost everything and say less than the line background does.
    package static let minimumMatchPercent = 40

    /// Nil when nothing should be marked: a line is too long, the lines are too
    /// different, or they are identical.
    package static func changes(old: String, new: String) -> DiffWordChanges? {
        guard old.count <= maximumLineLength, new.count <= maximumLineLength else { return nil }
        let oldTokens = tokens(old)
        let newTokens = tokens(new)
        // By bytes: canonically equivalent spellings are still a change.
        let difference = newTokens.difference(from: oldTokens) { $0.utf8.elementsEqual($1.utf8) }
        var removed: Set<Int> = []
        var inserted: Set<Int> = []
        for change in difference {
            switch change {
            case let .remove(offset, _, _): removed.insert(offset)
            case let .insert(offset, _, _): inserted.insert(offset)
            }
        }
        guard !removed.isEmpty || !inserted.isEmpty else { return nil }

        func visibleCount(_ token: Substring) -> Int { token.first?.isWhitespace == true ? 0 : token.count }
        let oldVisible = oldTokens.reduce(0) { $0 + visibleCount($1) }
        let newVisible = newTokens.reduce(0) { $0 + visibleCount($1) }
        let matched = oldTokens.indices.reduce(0) { $0 + (removed.contains($1) ? 0 : visibleCount(oldTokens[$1])) }
        // Matched characters appear on both lines, hence twice.
        guard 200 * matched >= minimumMatchPercent * (oldVisible + newVisible) else { return nil }

        return DiffWordChanges(old: ranges(of: removed, in: oldTokens), new: ranges(of: inserted, in: newTokens))
    }

    /// Identifiers and numbers, runs of whitespace, and single other characters.
    private static func tokens(_ line: String) -> [Substring] {
        enum Kind { case word, space, other }
        func kind(_ character: Character) -> Kind {
            if character.isLetter || character.isNumber || character == "_" { return .word }
            return character.isWhitespace ? .space : .other
        }
        var result: [Substring] = []
        var start = line.startIndex
        while start < line.endIndex {
            let first = kind(line[start])
            var end = line.index(after: start)
            while first != .other, end < line.endIndex, kind(line[end]) == first { line.formIndex(after: &end) }
            result.append(line[start..<end])
            start = end
        }
        return result
    }

    private static func ranges(of changed: Set<Int>, in tokens: [Substring]) -> [Range<Int>] {
        var result: [Range<Int>] = []
        var offset = 0
        for (index, token) in tokens.enumerated() {
            let end = offset + token.utf8.count
            if changed.contains(index) {
                if let last = result.last, last.upperBound == offset {
                    result[result.count - 1] = last.lowerBound..<end
                } else {
                    result.append(offset..<end)
                }
            }
            offset = end
        }
        return result
    }
}

extension DiffDocument {
    /// Changed words for one hunk, keyed by index into its lines. Lines with
    /// nothing to mark are absent. Computed on each call.
    package func changedWords(file: Int, hunk: Int) -> [Int: [Range<Int>]] {
        let hunk = files[file].hunks[hunk]
        var result: [Int: [Range<Int>]] = [:]
        for case let .change(deletions, additions) in hunk.segments {
            for (deletion, addition) in zip(deletions, additions) {
                guard let old = text(in: hunk.lines[deletion].byteRange),
                      let new = text(in: hunk.lines[addition].byteRange),
                      let changes = ChangedWords.changes(old: old, new: new) else { continue }
                if !changes.old.isEmpty { result[deletion] = changes.old }
                if !changes.new.isEmpty { result[addition] = changes.new }
            }
        }
        return result
    }
}
