import Foundation

/// How many extra unchanged lines to reveal at a time.
package let diffContextExpandStep = 20

/// Unchanged lines the patch omitted, between two hunks or at a file edge.
package struct DiffContextGap: Sendable, Equatable {
    /// 0 is the gap before the first hunk; `hunks.count` is the gap after the last.
    package let index: Int
    /// First hidden old line, 1-based.
    package let oldStart: Int
    /// First hidden new line, 1-based.
    package let newStart: Int
    package let count: Int

    package func remaining(fromAbove: Int, fromBelow: Int) -> Int {
        max(0, count - fromAbove - fromBelow)
    }
}

/// How far one gap has been opened.
package struct DiffGapReveal: Sendable, Equatable {
    package var fromAbove: Int
    package var fromBelow: Int

    package static let closed = DiffGapReveal(fromAbove: 0, fromBelow: 0)

    package init(fromAbove: Int = 0, fromBelow: Int = 0) {
        self.fromAbove = fromAbove
        self.fromBelow = fromBelow
    }

    package func remaining(in gap: DiffContextGap) -> Int {
        gap.remaining(fromAbove: fromAbove, fromBelow: fromBelow)
    }

    package var isOpen: Bool { fromAbove > 0 || fromBelow > 0 }
}

/// Verified old and new sides, split into lines, for revealing hidden context.
package struct DiffContextContents: Sendable {
    package static let maximumBytes = 2 * 1024 * 1024

    package let oldBytes: [UInt8]
    package let newBytes: [UInt8]
    let oldLines: [FileLine]
    let newLines: [FileLine]
    package let gaps: [DiffContextGap]
    package var oldLineCount: Int { oldLines.count }
    package var newLineCount: Int { newLines.count }

    /// Too large or not UTF-8 is not a patch mismatch: the diff may still be valid.
    package enum Parse: Sendable {
        case ready(DiffContextContents)
        case unusable
        case mismatch
    }

    /// Classifies the sides so a too-large file is not reported as a mismatch.
    package static func parse(old: Data, new: Data, file: DiffFile) -> Parse {
        guard old.count <= maximumBytes, new.count <= maximumBytes else { return .unusable }
        let oldBytes = Array(old)
        let newBytes = Array(new)
        guard isUTF8Text(oldBytes), isUTF8Text(newBytes) else { return .unusable }
        let oldLines = splitFileLines(oldBytes, in: 0..<oldBytes.count)
        let newLines = splitFileLines(newBytes, in: 0..<newBytes.count)
        guard let gaps = DiffContextGaps.gaps(
            in: file, oldLineCount: oldLines.count, newLineCount: newLines.count)
        else { return .mismatch }
        for gap in gaps where gap.count > 0 {
            for offset in 0..<gap.count {
                let oldLine = oldLines[gap.oldStart + offset - 1]
                let newLine = newLines[gap.newStart + offset - 1]
                guard content(oldBytes, oldLine).elementsEqual(content(newBytes, newLine)),
                      oldLine.hasNoFinalNewline == newLine.hasNoFinalNewline else {
                    return .mismatch
                }
            }
        }
        return .ready(DiffContextContents(oldBytes: oldBytes, newBytes: newBytes,
                                          oldLines: oldLines, newLines: newLines, gaps: gaps))
    }

    /// Nil when the sides are unusable or the hidden lines do not match.
    package static func make(old: Data, new: Data, file: DiffFile) -> DiffContextContents? {
        if case let .ready(contents) = parse(old: old, new: new, file: file) { return contents }
        return nil
    }

    package func line(in gap: DiffContextGap, offset: Int) -> DiffLine {
        let oldLine = oldLines[gap.oldStart + offset - 1]
        return DiffLine(kind: .context, byteRange: oldLine.contentRange,
                        oldLineNumber: gap.oldStart + offset,
                        newLineNumber: gap.newStart + offset,
                        hasNoFinalNewline: oldLine.hasNoFinalNewline)
    }

    package func bytes(in gap: DiffContextGap, offset: Int) -> ArraySlice<UInt8> {
        oldBytes[oldLines[gap.oldStart + offset - 1].contentRange]
    }

    private static func content(_ bytes: [UInt8], _ line: FileLine) -> ArraySlice<UInt8> {
        var range = line.contentRange
        if !line.hasNoFinalNewline, range.upperBound > range.lowerBound, bytes[range.upperBound - 1] == 13 {
            range = range.lowerBound..<(range.upperBound - 1)
        }
        return bytes[range]
    }
}

package enum DiffContextGaps {
    /// Gaps from hunk headers plus, when given, the file lengths. Nil when the
    /// hidden old and new counts disagree, which means the patch cannot support
    /// expansion without guessing.
    package static func gaps(in file: DiffFile, oldLineCount: Int?, newLineCount: Int?) -> [DiffContextGap]? {
        guard !file.hunks.isEmpty, file.error == nil, !file.isBinary, file.unavailable == nil else {
            return []
        }
        if PatchApplier.isCompleteAddedPatch(status: file.status, isBinary: file.isBinary, error: file.error,
                                             unavailable: file.unavailable, hunks: file.hunks)
            || PatchApplier.isCompleteDeletedPatch(status: file.status, isBinary: file.isBinary, error: file.error,
                                                   unavailable: file.unavailable, hunks: file.hunks) {
            return []
        }
        var gaps: [DiffContextGap] = []
        var oldCursor = 1
        var newCursor = 1
        for (index, hunk) in file.hunks.enumerated() {
            let oldEnd = hunk.id.oldCount == 0 ? hunk.id.oldStart : hunk.id.oldStart - 1
            let newEnd = hunk.id.newCount == 0 ? hunk.id.newStart : hunk.id.newStart - 1
            let oldCount = max(0, oldEnd - oldCursor + 1)
            let newCount = max(0, newEnd - newCursor + 1)
            guard oldCount == newCount else { return nil }
            gaps.append(DiffContextGap(index: index, oldStart: oldCursor, newStart: newCursor, count: oldCount))
            if hunk.id.oldCount == 0 {
                oldCursor = hunk.id.oldStart + 1
            } else {
                oldCursor = hunk.id.oldStart + hunk.id.oldCount
            }
            if hunk.id.newCount == 0 {
                newCursor = hunk.id.newStart + 1
            } else {
                newCursor = hunk.id.newStart + hunk.id.newCount
            }
        }
        if let oldLineCount, let newLineCount {
            let oldCount = max(0, oldLineCount - oldCursor + 1)
            let newCount = max(0, newLineCount - newCursor + 1)
            guard oldCount == newCount else { return nil }
            gaps.append(DiffContextGap(index: file.hunks.count, oldStart: oldCursor,
                                       newStart: newCursor, count: oldCount))
        } else {
            gaps.append(DiffContextGap(index: file.hunks.count, oldStart: oldCursor,
                                       newStart: newCursor, count: 0))
        }
        return gaps
    }
}

/// Per-file expansion, rebuilt with that file's rows.
package struct DiffFileExpansion: Sendable {
    package var contents: DiffContextContents?
    package var loading: Bool
    package var revealed: [DiffGapReveal]
    package var gaps: [DiffContextGap]

    package static func loading(file: DiffFile) -> DiffFileExpansion {
        let gaps = DiffContextGaps.gaps(in: file, oldLineCount: nil, newLineCount: nil) ?? []
        return DiffFileExpansion(contents: nil, loading: true,
                                 revealed: Array(repeating: .closed, count: gaps.count), gaps: gaps)
    }

    package init(contents: DiffContextContents) {
        self.init(contents: contents, loading: false,
                  revealed: Array(repeating: .closed, count: contents.gaps.count), gaps: contents.gaps)
    }

    private init(contents: DiffContextContents?, loading: Bool, revealed: [DiffGapReveal], gaps: [DiffContextGap]) {
        self.contents = contents
        self.loading = loading
        self.revealed = revealed
        self.gaps = gaps
    }

    package var isExpanded: Bool { revealed.contains { $0.isOpen } }

    package mutating func apply(_ contents: DiffContextContents) {
        let wasLoaded = self.contents != nil
        self.contents = contents
        loading = false
        if wasLoaded { return }
        gaps = contents.gaps
        if revealed.count != gaps.count {
            revealed = Array(repeating: .closed, count: gaps.count)
        }
    }

    package mutating func expand(_ amount: DiffContextExpand, gap index: Int) {
        guard gaps.indices.contains(index) else { return }
        let gap = gaps[index]
        guard gap.count > 0 else { return }
        var reveal = revealed[index]
        guard reveal.remaining(in: gap) > 0 else { return }
        let last = gaps.count - 1
        switch amount {
        case .fromAbove:
            if index == 0 {
                reveal.fromBelow = min(gap.count - reveal.fromAbove, reveal.fromBelow + diffContextExpandStep)
            } else {
                reveal.fromAbove = min(gap.count - reveal.fromBelow, reveal.fromAbove + diffContextExpandStep)
            }
        case .fromBelow:
            if index == last {
                reveal.fromAbove = min(gap.count - reveal.fromBelow, reveal.fromAbove + diffContextExpandStep)
            } else {
                reveal.fromBelow = min(gap.count - reveal.fromAbove, reveal.fromBelow + diffContextExpandStep)
            }
        case .all:
            reveal.fromAbove = gap.count
            reveal.fromBelow = 0
        }
        revealed[index] = reveal
    }

    package mutating func reset() {
        if let contents { gaps = contents.gaps }
        revealed = Array(repeating: .closed, count: gaps.count)
    }

    /// Offers a directional step only when more than one step of lines remain
    /// and that side of the gap exists.
    package func offers(gap index: Int) -> (fromAbove: Bool, fromBelow: Bool, all: Bool) {
        guard gaps.indices.contains(index), contents != nil, !loading else {
            return (false, false, false)
        }
        let remaining = revealed[index].remaining(in: gaps[index])
        guard remaining > 0 else { return (false, false, false) }
        if remaining <= diffContextExpandStep {
            return (false, false, true)
        }
        let last = gaps.count - 1
        return (index > 0, index < last, true)
    }
}

/// How far to open a gap.
package enum DiffContextExpand: Sendable {
    /// 20 more lines growing down from the hunk above (or up from the start).
    case fromAbove
    /// 20 more lines growing up from the hunk below (or down from the end).
    case fromBelow
    case all
}

extension DiffFile {
    /// True when hidden unchanged lines can be named from a verified old side.
    /// Complete added and deleted patches already show every line.
    package var canRevealHiddenContext: Bool {
        error == nil && !isBinary && !isExcerpt && unavailable == nil && !hunks.isEmpty
            && id.oldPath != nil && baseRejection == nil
            && !PatchApplier.isCompleteAddedPatch(status: status, isBinary: isBinary, error: error,
                                                  unavailable: unavailable, hunks: hunks)
            && !PatchApplier.isCompleteDeletedPatch(status: status, isBinary: isBinary, error: error,
                                                    unavailable: unavailable, hunks: hunks)
    }
}

extension DiffFile {
    package func completeLineCount(for side: DiffSide, in document: DiffDocument) -> Int? {
        guard hasFullContent(for: side), let data = document.fullContent(for: self, side: side) else {
            return nil
        }
        // Same LF-delimited shape as splitFileLines, without copying the file
        // into an array and allocating every line just to count it.
        guard !data.isEmpty else { return 0 }
        var count = 0
        for byte in data where byte == 10 { count += 1 }
        if data.last != 10 { count += 1 }
        return count
    }
}
