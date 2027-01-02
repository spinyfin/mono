import DiffModel
import Foundation

/// A row named so that it can be found again in the other mode, where the same
/// file has different rows.
package enum DiffRowAnchor: Equatable {
    case line(file: Int, side: DiffSide, number: Int)
    case hunkHeader(file: Int, hunk: Int)
    /// `fromAbove` is how many lines of the gap were already shown above the
    /// control, so a fully opened gap can land on the line that took its place.
    case contextGap(file: Int, oldStart: Int, fromAbove: Int)
    /// A file header or notice, which sits at the same row in both modes.
    case fixed(DiffRowPosition)
    /// Host content, with the line to use if its own row is gone. The content
    /// itself is never moved to that fallback line.
    case inlineContent(file: Int, id: String, side: DiffSide, number: Int)
}

extension DiffLayout {
    /// Of a side-by-side row's two lines, the old one names it, since unified
    /// lists that one first.
    package func anchor(of position: DiffRowPosition) -> DiffRowAnchor {
        switch self[position] {
        case let .lines(hunk, old, new):
            let lines = diffFile(at: position.file).hunks[hunk].lines
            if let old, let number = lines[old].oldLineNumber {
                return .line(file: position.file, side: .old, number: number)
            }
            if let new, let number = lines[new].newLineNumber {
                return .line(file: position.file, side: .new, number: number)
            }
            return .fixed(position)
        case let .expandedContext(gap, offset):
            if let gapInfo = contextGap(gap, inFile: position.file) {
                return .line(file: position.file, side: .old, number: gapInfo.oldStart + offset)
            }
            return .fixed(position)
        case let .hunkHeader(hunk):
            return .hunkHeader(file: position.file, hunk: hunk)
        case let .contextGap(gap):
            let fromAbove = expansion(ofFile: position.file)?.revealed[gap].fromAbove ?? 0
            return .contextGap(file: position.file, oldStart: contextGap(gap, inFile: position.file)?.oldStart ?? 1,
                               fromAbove: fromAbove)
        case let .inlineContent(row):
            guard let first = row.items.first else { return .fixed(position) }
            return .inlineContent(
                file: position.file, id: first.id,
                side: first.address.side, number: first.address.lineNumber)
        case .fileHeader, .notice:
            return .fixed(position)
        }
    }

    /// Nil when the file is gone. A row that is no longer shown maps to the
    /// nearest surviving line or the gap that now covers it.
    package func position(of anchor: DiffRowAnchor) -> DiffRowPosition? {
        switch anchor {
        case let .line(file, side, number):
            guard file < fileCount else { return nil }
            if let row = row(side: side, lineNumber: number, inFile: file) {
                return DiffRowPosition(file: file, row: row)
            }
            return coveringGapRow(file: file, side: side, lineNumber: number)
                ?? nearestShownLine(file: file, side: side, number: number)
        case let .hunkHeader(file, hunk):
            guard file < fileCount else { return nil }
            if let found = (0..<rowCount(inFile: file)).lazy.map({ DiffRowPosition(file: file, row: $0) })
                .first(where: { self[$0] == .hunkHeader(hunk: hunk) }) {
                return found
            }
            return firstLine(ofHunk: hunk, inFile: file)
        case let .contextGap(file, oldStart, fromAbove):
            guard file < fileCount else { return nil }
            if let expansion = expansion(ofFile: file),
               let gap = expansion.gaps.firstIndex(where: { $0.oldStart == oldStart }) {
                for index in 0..<rowCount(inFile: file) {
                    let position = DiffRowPosition(file: file, row: index)
                    if self[position] == .contextGap(gap: gap) { return position }
                }
            }
            let number = oldStart + fromAbove
            if let row = row(side: .old, lineNumber: number, inFile: file) {
                return DiffRowPosition(file: file, row: row)
            }
            return coveringGapRow(file: file, side: .old, lineNumber: number)
                ?? nearestShownLine(file: file, side: .old, number: number)
        case let .fixed(position):
            guard position.file < fileCount else { return nil }
            return position.row < rowCount(inFile: position.file) ? position : nil
        case let .inlineContent(file, id, side, number):
            guard file < fileCount else { return nil }
            if let position = inlinePosition(of: id) { return position }
            return position(of: .line(file: file, side: side, number: number))
        }
    }

    func firstLine(ofHunk hunk: Int, inFile file: Int) -> DiffRowPosition? {
        guard file < fileCount else { return nil }
        return (0..<rowCount(inFile: file)).lazy.map { DiffRowPosition(file: file, row: $0) }
            .first {
                if case .lines(hunk, _, _) = self[$0] { return true }
                return false
            }
    }

    func coveringGapRow(file: Int, side: DiffSide, lineNumber: Int) -> DiffRowPosition? {
        guard let expansion = expansion(ofFile: file) else { return nil }
        for (index, gap) in expansion.gaps.enumerated() {
            let start = side == .old ? gap.oldStart : gap.newStart
            guard lineNumber >= start, lineNumber < start + gap.count else { continue }
            return (0..<rowCount(inFile: file)).lazy.map { DiffRowPosition(file: file, row: $0) }
                .first { self[$0] == .contextGap(gap: index) }
        }
        return nil
    }

    func nearestShownLine(file: Int, side: DiffSide, number: Int) -> DiffRowPosition? {
        guard file < fileCount else { return nil }
        var best: (row: DiffRowPosition, distance: Int)?
        for index in 0..<rowCount(inFile: file) {
            let position = DiffRowPosition(file: file, row: index)
            guard let line = line(at: position, side: side) else { continue }
            let shown = (side == .old ? line.oldLineNumber : line.newLineNumber) ?? 0
            let distance = abs(shown - number)
            if best.map({ distance < $0.distance }) ?? true {
                best = (position, distance)
            }
        }
        return best?.row
    }
}
