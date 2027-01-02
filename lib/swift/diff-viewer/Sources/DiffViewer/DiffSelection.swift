import DiffModel
import Foundation

/// Which visual line a caret on a wrap boundary belongs to.
package enum DiffCaretAffinity: Hashable {
    /// The later fragment: the start of the next visual line.
    case downstream
    /// The earlier fragment: the end of the previous visual line.
    case upstream
}

/// A caret between two characters of a row. `offset` counts UTF-16 units of the
/// whole line, including any part too long to be drawn; rows without source text
/// only use 0. A position stays valid while its file is collapsed.
///
/// At a wrap boundary, `offset` is shared by two fragments; `affinity` says
/// which visual line the caret is on.
package struct DiffTextPosition: Hashable, Comparable {
    package var row: DiffRowPosition
    package var offset: Int
    package var affinity: DiffCaretAffinity

    package init(row: DiffRowPosition, offset: Int, affinity: DiffCaretAffinity = .downstream) {
        self.row = row
        self.offset = offset
        self.affinity = affinity
    }

    package init(file: Int, row: Int, offset: Int = 0, affinity: DiffCaretAffinity = .downstream) {
        self.init(row: DiffRowPosition(file: file, row: row), offset: offset, affinity: affinity)
    }

    package static func < (left: Self, right: Self) -> Bool {
        (left.row.file, left.row.row, left.offset) < (right.row.file, right.row.row, right.offset)
    }
}

/// `anchor` is where the selection began and `head` is the end that moves. Side
/// by side, it stays in the column where it began.
package struct DiffSelection: Equatable {
    package var anchor: DiffTextPosition
    package var head: DiffTextPosition
    /// The column selected from. Nil in a unified diff, which has one.
    package var side: DiffSide?

    package init(anchor: DiffTextPosition, head: DiffTextPosition, side: DiffSide? = nil) {
        self.anchor = anchor
        self.head = head
        self.side = side
    }

    package init(caret: DiffTextPosition, side: DiffSide? = nil) {
        self.init(anchor: caret, head: caret, side: side)
    }

    package var start: DiffTextPosition { min(anchor, head) }
    package var end: DiffTextPosition { max(anchor, head) }
    package var isEmpty: Bool { anchor.row == head.row && anchor.offset == head.offset }

    /// The selected part of a line of `length` units at `row`, and whether the
    /// selection carries on past the end of it. Nil when the row is outside.
    package func span(at row: DiffRowPosition, length: Int) -> (range: Range<Int>, continues: Bool)? {
        let rowStart = DiffTextPosition(row: row, offset: 0)
        guard !isEmpty, rowStart <= end, DiffTextPosition(row: row, offset: length) >= start else { return nil }
        let lower = start.row == row ? min(start.offset, length) : 0
        let upper = end.row == row ? min(end.offset, length) : length
        let continues = DiffTextPosition(file: end.row.file, row: end.row.row) > rowStart
        return (lower..<max(lower, upper), continues)
    }
}

extension DiffLayout {
    /// The line a column shows at `row`. Nil for a row without source text,
    /// including filler and one hidden by collapsing.
    func line(at row: DiffRowPosition, side: DiffSide?) -> DiffLine? {
        guard row.file < fileCount, row.row < rowCount(inFile: row.file) else { return nil }
        switch self[row] {
        case let .lines(hunk, old, new):
            guard let index = Self.lineIndex(on: side, old: old, new: new) else { return nil }
            return diffFile(at: row.file).hunks[hunk].lines[index]
        case let .expandedContext(gap, offset):
            guard let expansion = expansion(ofFile: row.file),
                  expansion.gaps.indices.contains(gap),
                  let contents = expansion.contents else { return nil }
            return contents.line(in: expansion.gaps[gap], offset: offset)
        default:
            return nil
        }
    }

    func string(of line: DiffLine, inFile file: Int, at row: DiffRowPosition) -> String {
        if case let .expandedContext(gap, offset) = self[row],
           let expansion = expansion(ofFile: file),
           expansion.gaps.indices.contains(gap),
           let contents = expansion.contents {
            return String(decoding: contents.bytes(in: expansion.gaps[gap], offset: offset), as: UTF8.self)
        }
        return string(of: line, inFile: file)
    }

    /// The whole patch line. Revealed context must go through the row-aware
    /// overload so the range is taken from the file contents, not the patch.
    private func string(of line: DiffLine, inFile file: Int) -> String {
        String(decoding: bytes(of: line, inFile: file), as: UTF8.self)
    }

    /// The nearest row with source text in a column after `row`, or before it.
    func lineRow(from row: DiffRowPosition, forward: Bool, side: DiffSide?) -> DiffRowPosition? {
        self.row(from: row, forward: forward) { line(at: $0, side: side) != nil }
    }

    /// Walks displayed rows across file boundaries until one matches.
    func row(from row: DiffRowPosition, forward: Bool,
             matching predicate: (DiffRowPosition) -> Bool) -> DiffRowPosition? {
        var file = row.file
        var index = row.row
        while file >= 0, file < fileCount {
            index += forward ? 1 : -1
            if forward ? index >= rowCount(inFile: file) : index < 0 {
                file += forward ? 1 : -1
                if file >= 0, file < fileCount { index = forward ? -1 : rowCount(inFile: file) }
                continue
            }
            index = min(index, rowCount(inFile: file) - 1)
            let candidate = DiffRowPosition(file: file, row: index)
            if predicate(candidate) { return candidate }
        }
        return nil
    }

    package var documentStart: DiffTextPosition { DiffTextPosition(file: 0, row: 0) }

    /// After the last character of a column's last row.
    package func documentEnd(side: DiffSide? = nil) -> DiffTextPosition {
        guard fileCount > 0 else { return documentStart }
        let row = DiffRowPosition(file: fileCount - 1, row: rowCount(inFile: fileCount - 1) - 1)
        return DiffTextPosition(row: row, offset: line(at: row, side: side).map {
            string(of: $0, inFile: row.file, at: row).utf16.count
        } ?? 0)
    }

    /// The selected source text: no line numbers, change markers or headers,
    /// nothing from collapsed files and, side by side, nothing from the other
    /// column.
    package func text(in selection: DiffSelection) -> String {
        guard !selection.isEmpty, fileCount > 0 else { return "" }
        var text = ""
        for file in selection.start.row.file...selection.end.row.file {
            let first = file == selection.start.row.file ? selection.start.row.row : 0
            let last = file == selection.end.row.file ? selection.end.row.row : rowCount(inFile: file) - 1
            for row in stride(from: first, through: min(last, rowCount(inFile: file) - 1), by: 1) {
                let position = DiffRowPosition(file: file, row: row)
                guard let line = line(at: position, side: selection.side) else { continue }
                let string = string(of: line, inFile: file, at: position) as NSString
                guard let span = selection.span(at: position, length: string.length) else { continue }
                text += string.substring(with: NSRange(span.range))
                if span.continues { text += "\n" }
            }
        }
        return text
    }
}
