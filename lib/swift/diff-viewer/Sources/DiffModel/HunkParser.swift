extension PatchParser {
    func parseHunk(_ source: PatchLines, index: inout Int, id: DiffHunkID) throws -> [DiffLine] {
        var result: [DiffLine] = []
        var old = 0
        var new = 0
        var oldEnded = false
        var newEnded = false
        while index < source.ranges.count, !source.text(index).hasPrefix("@@") {
            let range = source.content(index)
            if source.text(index) == "\\ No newline at end of file" {
                guard let last = result.last, !last.hasNoFinalNewline else {
                    throw PatchFailure("Misplaced missing-newline marker")
                }
                if last.kind != .addition { oldEnded = true }
                if last.kind != .deletion { newEnded = true }
                result[result.count - 1] = DiffLine(kind: last.kind, byteRange: last.byteRange,
                    oldLineNumber: last.oldLineNumber, newLineNumber: last.newLineNumber, hasNoFinalNewline: true)
                index += 1
                continue
            }
            guard let prefix = source.bytes[range].first else { throw PatchFailure("Missing hunk line prefix") }
            let kind: DiffLineKind
            switch prefix {
            case 32: kind = .context
            case 43: kind = .addition
            case 45: kind = .deletion
            default: throw PatchFailure("Invalid hunk line prefix")
            }
            let usesOld = kind != .addition
            let usesNew = kind != .deletion
            guard (!usesOld || !oldEnded), (!usesNew || !newEnded) else {
                throw PatchFailure("Content follows a missing-newline marker on the same side")
            }
            guard (!usesOld || old < id.oldCount), (!usesNew || new < id.newCount) else {
                throw PatchFailure("Hunk contains more lines than its header declares")
            }
            result.append(DiffLine(kind: kind, byteRange: (range.lowerBound + 1)..<range.upperBound,
                oldLineNumber: usesOld ? id.oldStart + old : nil,
                newLineNumber: usesNew ? id.newStart + new : nil, hasNoFinalNewline: false))
            if usesOld { old += 1 }
            if usesNew { new += 1 }
            index += 1
        }
        guard old == id.oldCount, new == id.newCount else {
            throw PatchFailure("Hunk contains fewer lines than its header declares")
        }
        return result
    }
}
