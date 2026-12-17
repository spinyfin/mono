import DiffModel
import Foundation

/// A row named so that it can be found again in the other mode, where the same
/// file has different rows.
package enum DiffRowAnchor: Equatable {
    case line(file: Int, side: DiffSide, number: Int)
    case hunkHeader(file: Int, hunk: Int)
    /// A file header or notice, which sits at the same row in both modes.
    case fixed(DiffRowPosition)
}

extension DiffLayout {
    /// Of a side-by-side row's two lines, the old one names it, since unified
    /// lists that one first.
    package func anchor(of position: DiffRowPosition) -> DiffRowAnchor {
        switch self[position] {
        case let .lines(hunk, old, new):
            let lines = document.files[position.file].hunks[hunk].lines
            if let old, let number = lines[old].oldLineNumber {
                return .line(file: position.file, side: .old, number: number)
            }
            if let new, let number = lines[new].newLineNumber {
                return .line(file: position.file, side: .new, number: number)
            }
            return .fixed(position)
        case let .hunkHeader(hunk):
            return .hunkHeader(file: position.file, hunk: hunk)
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
        case let .fixed(position):
            return position.row < rowCount(inFile: position.file) ? position : nil
        }
    }
}
