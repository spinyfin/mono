import DiffModel
import Foundation

/// A row named so that it can be found again in the other mode, where the same
/// file has different rows.
package enum DiffRowAnchor: Equatable {
    case line(file: Int, side: DiffSide, number: Int)
    case hunkHeader(file: Int, hunk: Int)
    case contextGap(file: Int, gap: Int)
    /// A file header or notice, which sits at the same row in both modes.
    case fixed(DiffRowPosition)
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
            return .contextGap(file: position.file, gap: gap)
        case .fileHeader, .notice:
            return .fixed(position)
        }
    }

    /// Nil when the row is not shown, as in a collapsed file.
    package func position(of anchor: DiffRowAnchor) -> DiffRowPosition? {
        switch anchor {
        case let .line(file, side, number):
            return row(side: side, lineNumber: number, inFile: file).map { DiffRowPosition(file: file, row: $0) }
        case let .hunkHeader(file, hunk):
            return (0..<rowCount(inFile: file)).lazy.map { DiffRowPosition(file: file, row: $0) }
                .first { self[$0] == .hunkHeader(hunk: hunk) }
        case let .contextGap(file, gap):
            for index in 0..<rowCount(inFile: file) {
                let position = DiffRowPosition(file: file, row: index)
                if self[position] == .contextGap(gap: gap) { return position }
            }
            // Fully open: the control row is gone, so keep the first revealed line.
            guard let start = contextGap(gap, inFile: file) else { return nil }
            return row(side: .old, lineNumber: start.oldStart, inFile: file)
                .map { DiffRowPosition(file: file, row: $0) }
        case let .fixed(position):
            return position.row < rowCount(inFile: position.file) ? position : nil
        }
    }
}
