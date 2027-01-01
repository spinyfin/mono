import Dispatch

// Row types are `package`: they are shared by the library's modules, and no
// public API exposes a row index.

public enum DiffMode: Sendable, Hashable { case unified, sideBySide }

package enum DiffLineExistence: Sendable, Equatable {
    case present
    case absent
    case unknown
}

package struct DiffLineCounts: Sendable, Equatable {
    package let old: Int?
    package let new: Int?

    package init(old: Int?, new: Int?) {
        self.old = old
        self.new = new
    }

    package func count(for side: DiffSide) -> Int? {
        side == .old ? old : new
    }
}

/// Host content shown below the line it is addressed to. In side-by-side the
/// row knows both sides, so each item can sit under its own column.
package struct DiffInlineRow: Sendable, Equatable {
    /// In the host's order, including items addressed to either side of a
    /// context line.
    package let items: [DiffInlineItem]

    package init(items: [DiffInlineItem]) {
        self.items = items
    }
}

package enum DiffRow: Sendable, Equatable {
    case fileHeader
    /// Stands in for hunks on a file that has none: an error, unavailable or
    /// binary file, or a change to metadata only. `DiffFile` says which.
    case notice
    case hunkHeader(hunk: Int)
    /// Indices into the hunk's lines. A context row names the same line on both
    /// sides. A unified change row names one side; a side-by-side row may name
    /// both, and a missing side is filler.
    case lines(hunk: Int, old: Int?, new: Int?)
    /// Unchanged lines the patch omitted. `gap` is an index into the file's
    /// expansion gaps (0 before the first hunk).
    case contextGap(gap: Int)
    /// A revealed unchanged line from `gap`, at `offset` from the start of that
    /// gap's hidden range.
    case expandedContext(gap: Int, offset: Int)
    /// Host content inserted directly below a line row.
    case inlineContent(DiffInlineRow)
}

package struct DiffRowPosition: Sendable, Hashable, Comparable {
    package let file: Int
    package let row: Int

    package init(file: Int, row: Int) {
        self.file = file
        self.row = row
    }

    /// Document order.
    package static func < (left: Self, right: Self) -> Bool {
        (left.file, left.row) < (right.file, right.row)
    }
}

/// The rows of one file, rebuilt alone when that file changes.
package struct DiffFileRows: Sendable {
    package let id: DiffFileID
    package let rows: [DiffRow]
    /// Addresses in this file, including a collapsed one, that can hold
    /// content. Used to tell a missing line from content merely hidden.
    package let validInlineIDs: Set<String>
    package let unknownInlineIDs: Set<String>
    /// Row of each placed content item, after insertion.
    package let inlineRows: [String: Int]
    private let hunks: [HunkRows]
    /// Revealed context lines, sorted by line number, for address lookup.
    private let extraOld: [(line: Int, row: Int)]
    private let extraNew: [(line: Int, row: Int)]

    /// The row of each line in a hunk, by offset from the hunk's start line.
    private struct HunkRows: Sendable {
        let id: DiffHunkID
        var old: [Int]
        var new: [Int]
    }

    package init(file: DiffFile, mode: DiffMode, isCollapsed: Bool = false,
                 expansion: DiffFileExpansion? = nil,
                 lineCounts: DiffLineCounts? = nil,
                 inlineItems: [DiffInlineItem] = []) {
        id = file.id
        var rows: [DiffRow] = [.fileHeader]
        var hunks: [HunkRows] = []
        var extraOld: [(line: Int, row: Int)] = []
        var extraNew: [(line: Int, row: Int)] = []
        // Content in a collapsed file still has to be checked against its
        // lines, so those rows are built and then replaced by the header.
        if !isCollapsed || !inlineItems.isEmpty {
            if file.hunks.isEmpty {
                if !isCollapsed { rows.append(.notice) }
            } else {
                let boundaryPieces = expansion.map { value in
                    Dictionary(grouping: value.gaps.indices) { value.gaps[$0].index }
                } ?? [:]
                func skipHunkHeader(_ hunkIndex: Int) -> Bool {
                    guard hunkIndex > 0, let expansion else { return false }
                    let indices = boundaryPieces[hunkIndex] ?? []
                    return indices.contains { expansion.gaps[$0].count > 0 }
                        && indices.allSatisfy { expansion.revealed[$0].remaining(in: expansion.gaps[$0]) == 0 }
                }
                func appendGapPiece(_ gapIndex: Int, expansion: DiffFileExpansion) {
                    let gap = expansion.gaps[gapIndex]
                    guard gap.count > 0 else { return }
                    let reveal = expansion.revealed[gapIndex]
                    let remaining = reveal.remaining(in: gap)
                    func appendExpanded(_ offset: Int) {
                        extraOld.append((gap.oldStart + offset, rows.count))
                        extraNew.append((gap.newStart + offset, rows.count))
                        rows.append(.expandedContext(gap: gapIndex, offset: offset))
                    }
                    for offset in 0..<reveal.fromAbove { appendExpanded(offset) }
                    if remaining > 0 {
                        rows.append(.contextGap(gap: gapIndex))
                    }
                    let belowStart = reveal.fromAbove + remaining
                    for offset in belowStart..<gap.count { appendExpanded(offset) }
                }
                func appendGap(_ boundary: Int) {
                    guard let expansion else { return }
                    for index in boundaryPieces[boundary] ?? [] {
                        appendGapPiece(index, expansion: expansion)
                    }
                }
                for hunkIndex in file.hunks.indices {
                    appendGap(hunkIndex)
                    if !skipHunkHeader(hunkIndex) {
                        rows.append(.hunkHeader(hunk: hunkIndex))
                    }
                    let hunk = file.hunks[hunkIndex]
                    var numbers = HunkRows(id: hunk.id,
                                           old: Array(repeating: 0, count: max(0, hunk.id.oldCount)),
                                           new: Array(repeating: 0, count: max(0, hunk.id.newCount)))
                    func append(old: Int?, new: Int?) {
                        if let old, let number = hunk.lines[old].oldLineNumber, hunk.id.oldCount > 0,
                           number >= hunk.id.oldStart, number < hunk.id.oldStart + hunk.id.oldCount {
                            numbers.old[number - hunk.id.oldStart] = rows.count
                        }
                        if let new, let number = hunk.lines[new].newLineNumber, hunk.id.newCount > 0,
                           number >= hunk.id.newStart, number < hunk.id.newStart + hunk.id.newCount {
                            numbers.new[number - hunk.id.newStart] = rows.count
                        }
                        rows.append(.lines(hunk: hunkIndex, old: old, new: new))
                    }
                    for segment in hunk.segments {
                        switch segment {
                        case let .context(line):
                            append(old: line, new: line)
                        case let .change(deletions, additions):
                            switch mode {
                            case .unified:
                                for line in deletions { append(old: line, new: nil) }
                                for line in additions { append(old: nil, new: line) }
                            case .sideBySide:
                                for pair in 0..<max(deletions.count, additions.count) {
                                    append(old: pair < deletions.count ? deletions[pair] : nil,
                                           new: pair < additions.count ? additions[pair] : nil)
                                }
                            }
                        }
                    }
                    hunks.append(numbers)
                }
                appendGap(file.hunks.count)
            }
        }

        var validInlineIDs: Set<String> = []
        var unknownInlineIDs: Set<String> = []
        var byRow: [Int: [DiffInlineItem]] = [:]
        if !inlineItems.isEmpty {
            for item in inlineItems {
                if let row = Self.row(side: item.address.side, lineNumber: item.address.lineNumber,
                                      hunks: hunks, extraOld: extraOld, extraNew: extraNew) {
                    validInlineIDs.insert(item.id)
                    byRow[row, default: []].append(item)
                } else {
                    switch Self.lineExistence(item.address, in: expansion, file: file,
                                              lineCounts: lineCounts) {
                    case .present:
                        validInlineIDs.insert(item.id)
                    case .absent:
                        break
                    case .unknown:
                        unknownInlineIDs.insert(item.id)
                    }
                }
            }
        }

        var inlineRows: [String: Int] = [:]
        if isCollapsed {
            rows = [.fileHeader]
        } else if !byRow.isEmpty {
            var inserted: [DiffRow] = []
            inserted.reserveCapacity(rows.count + byRow.count)
            for (index, row) in rows.enumerated() {
                inserted.append(row)
                if let items = byRow[index] {
                    for item in items { inlineRows[item.id] = inserted.count }
                    inserted.append(.inlineContent(DiffInlineRow(items: items)))
                }
            }
            rows = inserted
            let rebuilt = Self.lookups(rows: rows, file: file, expansion: expansion)
            hunks = rebuilt.hunks
            extraOld = rebuilt.old
            extraNew = rebuilt.new
        }
        self.rows = rows
        self.validInlineIDs = validInlineIDs
        self.unknownInlineIDs = unknownInlineIDs
        self.inlineRows = inlineRows
        self.hunks = isCollapsed ? [] : hunks
        self.extraOld = isCollapsed ? [] : extraOld
        self.extraNew = isCollapsed ? [] : extraNew
    }

    private static func lineExistence(_ address: DiffLineAddress,
                                      in expansion: DiffFileExpansion?,
                                      file: DiffFile,
                                      lineCounts: DiffLineCounts?) -> DiffLineExistence {
        if let contents = expansion?.contents {
            guard address.lineNumber > 0 else { return .absent }
            let count = address.side == .old ? contents.oldLineCount : contents.newLineCount
            return address.lineNumber <= count ? .present : .absent
        }
        if let count = lineCounts?.count(for: address.side) {
            guard address.lineNumber > 0 else { return .absent }
            return address.lineNumber <= count ? .present : .absent
        }
        return file.canRevealHiddenContext ? .unknown : .absent
    }

    /// Nil when no visible row shows that line.
    package func row(side: DiffSide, lineNumber: Int) -> Int? {
        Self.row(side: side, lineNumber: lineNumber, hunks: hunks, extraOld: extraOld, extraNew: extraNew)
    }

    private static func row(side: DiffSide, lineNumber: Int, hunks: [HunkRows],
                            extraOld: [(line: Int, row: Int)],
                            extraNew: [(line: Int, row: Int)]) -> Int? {
        func start(_ id: DiffHunkID) -> Int { side == .old ? id.oldStart : id.newStart }
        func count(_ id: DiffHunkID) -> Int { side == .old ? id.oldCount : id.newCount }
        // Hunks are ordered and do not overlap, so their end lines never decrease.
        let index = hunks.partitioningPoint { start($0.id) + count($0.id) > lineNumber }
        if index < hunks.count, lineNumber >= start(hunks[index].id), count(hunks[index].id) > 0 {
            let rows = side == .old ? hunks[index].old : hunks[index].new
            let offset = lineNumber - start(hunks[index].id)
            if offset >= 0, offset < rows.count { return rows[offset] }
        }
        let extra = side == .old ? extraOld : extraNew
        let found = extra.partitioningPoint { $0.line > lineNumber }
        let i = found - 1
        if i >= 0, extra[i].line == lineNumber { return extra[i].row }
        return nil
    }

    private static func lookups(rows: [DiffRow], file: DiffFile, expansion: DiffFileExpansion?)
        -> (hunks: [HunkRows], old: [(line: Int, row: Int)], new: [(line: Int, row: Int)]) {
        var hunks = file.hunks.map { hunk in
            HunkRows(id: hunk.id,
                     old: Array(repeating: 0, count: max(0, hunk.id.oldCount)),
                     new: Array(repeating: 0, count: max(0, hunk.id.newCount)))
        }
        var old: [(line: Int, row: Int)] = []
        var new: [(line: Int, row: Int)] = []
        for (rowIndex, row) in rows.enumerated() {
            switch row {
            case let .lines(hunk, oldIndex, newIndex):
                guard file.hunks.indices.contains(hunk) else { continue }
                let lines = file.hunks[hunk].lines
                let id = file.hunks[hunk].id
                if let oldIndex, lines.indices.contains(oldIndex),
                   let number = lines[oldIndex].oldLineNumber, id.oldCount > 0,
                   number >= id.oldStart, number < id.oldStart + id.oldCount {
                    hunks[hunk].old[number - id.oldStart] = rowIndex
                }
                if let newIndex, lines.indices.contains(newIndex),
                   let number = lines[newIndex].newLineNumber, id.newCount > 0,
                   number >= id.newStart, number < id.newStart + id.newCount {
                    hunks[hunk].new[number - id.newStart] = rowIndex
                }
            case let .expandedContext(gap, offset):
                guard let expansion, expansion.gaps.indices.contains(gap) else { continue }
                old.append((expansion.gaps[gap].oldStart + offset, rowIndex))
                new.append((expansion.gaps[gap].newStart + offset, rowIndex))
            default:
                break
            }
        }
        return (hunks, old, new)
    }
}

/// One document laid out as rows. Rows refer to the document's line records
/// by index, so neither mode copies text.
package struct DiffRowProjection: Sendable {
    package let mode: DiffMode
    package private(set) var files: [DiffFileRows]
    /// More than one entry when the input repeats a path pair.
    private let fileIndices: [DiffFileID: [Int]]
    /// Items whose addressed line exists, even in a collapsed file.
    package private(set) var validInlineIDs: Set<String>
    package private(set) var unknownInlineIDs: Set<String>
    /// Where each placed item's row is, after insertion.
    private var inlinePositions: [String: DiffRowPosition]
    private var lineCounts: [Int: DiffLineCounts]

    package init(document: DiffDocument, mode: DiffMode, collapsedFiles: Set<Int> = [],
                 expansions: [Int: DiffFileExpansion] = [:],
                 inlineItems: [DiffInlineItem] = []) {
        self.mode = mode
        let fileIndices = Dictionary(grouping: document.files.indices) { document.files[$0].id }
        var itemsByFile: [Int: [DiffInlineItem]] = [:]
        for item in inlineItems {
            if let file = fileIndices[item.address.file]?.first {
                itemsByFile[file, default: []].append(item)
            }
        }
        var knownCounts: [Int: DiffLineCounts] = [:]
        for file in itemsByFile.keys {
            let candidate = document.files[file]
            let counts = DiffLineCounts(
                old: candidate.completeLineCount(for: .old, in: document),
                new: candidate.completeLineCount(for: .new, in: document))
            if counts.old != nil || counts.new != nil { knownCounts[file] = counts }
        }
        lineCounts = knownCounts
        files = Self.rows(of: document.files, mode: mode, collapsedFiles: collapsedFiles,
                          expansions: expansions, inlineItems: itemsByFile, lineCounts: knownCounts)
        self.fileIndices = fileIndices
        validInlineIDs = Set(files.flatMap(\.validInlineIDs))
        unknownInlineIDs = Set(files.flatMap(\.unknownInlineIDs))
        inlinePositions = Self.inlinePositions(files)
    }

    /// Files are independent, so their rows are built on every core: the
    /// caller is usually the main thread, waiting to draw the first frame.
    private static func rows(of files: [DiffFile], mode: DiffMode, collapsedFiles: Set<Int>,
                             expansions: [Int: DiffFileExpansion],
                             inlineItems: [Int: [DiffInlineItem]],
                             lineCounts: [Int: DiffLineCounts]) -> [DiffFileRows] {
        [DiffFileRows](unsafeUninitializedCapacity: files.count) { buffer, count in
            // Each iteration initialises its own element.
            nonisolated(unsafe) let elements = buffer
            DispatchQueue.concurrentPerform(iterations: files.count) { index in
                elements.initializeElement(at: index, to: DiffFileRows(
                    file: files[index], mode: mode, isCollapsed: collapsedFiles.contains(index),
                    expansion: expansions[index], lineCounts: lineCounts[index],
                    inlineItems: inlineItems[index] ?? []))
            }
            count = files.count
        }
    }

    private static func inlinePositions(_ files: [DiffFileRows]) -> [String: DiffRowPosition] {
        var positions: [String: DiffRowPosition] = [:]
        for (file, rows) in files.enumerated() {
            for (id, row) in rows.inlineRows { positions[id] = DiffRowPosition(file: file, row: row) }
        }
        return positions
    }

    /// Rebuilds one file's rows, to collapse or expand it or to show a new diff
    /// for the same paths.
    package mutating func replaceFile(at index: Int, with file: DiffFile, isCollapsed: Bool = false,
                                      expansion: DiffFileExpansion? = nil,
                                      lineCounts: DiffLineCounts? = nil,
                                      inlineItems: [DiffInlineItem] = []) {
        precondition(file.id == files[index].id, "A replacement must keep the file's identity")
        self.lineCounts[index] = lineCounts
        files[index] = DiffFileRows(file: file, mode: mode, isCollapsed: isCollapsed,
                                    expansion: expansion, lineCounts: lineCounts,
                                    inlineItems: inlineItems)
        validInlineIDs = Set(files.flatMap(\.validInlineIDs))
        unknownInlineIDs = Set(files.flatMap(\.unknownInlineIDs))
        inlinePositions = Self.inlinePositions(files)
    }

    package subscript(position: DiffRowPosition) -> DiffRow {
        files[position.file].rows[position.row]
    }

    /// Nil for a line the diff does not show, including one in a collapsed file.
    package func position(of address: DiffLineAddress) -> DiffRowPosition? {
        for file in fileIndices[address.file] ?? [] {
            if let row = files[file].row(side: address.side, lineNumber: address.lineNumber) {
                return DiffRowPosition(file: file, row: row)
            }
        }
        return nil
    }

    /// Items whose rows exist. A collapsed or missing file has none.
    package var placedInlineIDs: Set<String> { Set(inlinePositions.keys) }

    /// Nil when the item's line is gone or its file is collapsed.
    package func inlinePosition(of id: String) -> DiffRowPosition? {
        inlinePositions[id]
    }

    /// Whether any item's line exists in this file, including while collapsed.
    package func hasValidInlineContent(file index: Int) -> Bool {
        files.indices.contains(index) && !files[index].validInlineIDs.isEmpty
    }
}
