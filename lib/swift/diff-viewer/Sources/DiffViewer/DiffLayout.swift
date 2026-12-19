import DiffModel
import Foundation

/// Where every row of one document sits. Collapsing a file rebuilds only that
/// file's rows.
package struct DiffLayout {
    package struct ChangeCounts: Equatable {
        package var additions = 0
        package var deletions = 0
        package var moved = 0
    }

    package let document: DiffDocument
    package let metrics: DiffMetrics
    package private(set) var collapsed: Set<Int>
    package private(set) var counts: [ChangeCounts]
    /// Digits in the largest line number, which sizes the two number columns.
    package private(set) var numberDigits: Int
    /// Diffs computed from provided contents, each standing in for a file that
    /// had only a message. Each document holds that one file.
    private var computed: [Int: DiffDocument] = [:]
    /// Files whose provided contents did not match their patch.
    private var rejected: Set<Int> = []
    private var projection: DiffRowProjection
    private var heights: DiffHeightIndex
    /// Overlay computed off the main thread. Applying it does not change heights.
    package private(set) var moves = DiffMoves.empty

    package init(document: DiffDocument, metrics: DiffMetrics, mode: DiffMode = .unified,
                 collapsed: Set<Int> = []) {
        self.document = document
        self.metrics = metrics
        self.collapsed = collapsed
        let projection = DiffRowProjection(document: document, mode: mode, collapsedFiles: collapsed)
        self.projection = projection
        heights = DiffHeightIndex(files: projection.files.indices.map {
            Self.heights(of: projection.files[$0], at: $0, metrics: metrics)
        })
        counts = document.files.map(Self.counts(of:))
        numberDigits = Self.digits(for: document.files)
    }

    private static func counts(of file: DiffFile) -> ChangeCounts {
        var counts = ChangeCounts()
        for hunk in file.hunks {
            for line in hunk.lines {
                switch line.kind {
                case .addition: counts.additions += 1
                case .deletion: counts.deletions += 1
                case .context: break
                }
            }
        }
        return counts
    }

    private static func digits(for files: [DiffFile]) -> Int {
        let largest = files.lazy.flatMap(\.hunks)
            .map { max($0.id.oldStart + $0.id.oldCount, $0.id.newStart + $0.id.newCount) }
            .max() ?? 0
        return max(3, String(largest).count)
    }

    // MARK: Files

    /// The document holding a file's rows, and the file's index in it.
    package func source(ofFile index: Int) -> (document: DiffDocument, index: Int) {
        computed[index].map { ($0, 0) } ?? (document, index)
    }

    package func diffFile(at index: Int) -> DiffFile {
        let source = source(ofFile: index)
        return source.document.files[source.index]
    }

    package func bytes(of line: DiffLine, inFile index: Int) -> ArraySlice<UInt8> {
        source(ofFile: index).document.bytes[line.byteRange]
    }

    /// The document and every diff computed since.
    package var documents: [DiffDocument] { [document] + computed.values }

    /// Each file as currently shown, with the buffer its line ranges refer to.
    package var moveSources: [(file: DiffFile, bytes: [UInt8])] {
        (0..<fileCount).map { index in
            let source = source(ofFile: index)
            return (source.document.files[source.index], source.document.bytes)
        }
    }

    /// Shows a diff computed from a file's contents in place of its message.
    /// Only that file's rows and offsets are rebuilt.
    package mutating func replaceFile(at index: Int, with computedDocument: DiffDocument) {
        computed[index] = computedDocument
        counts[index] = Self.counts(of: diffFile(at: index))
        numberDigits = max(numberDigits, Self.digits(for: computedDocument.files))
        rebuildRows(ofFile: index)
    }

    package mutating func rejectContents(ofFile index: Int) {
        rejected.insert(index)
    }

    /// What a file's header says about where its colour or its diff came from.
    package func headerNote(ofFile index: Int) -> String? {
        if rejected.contains(index) || document.files[index].baseRejection != nil {
            return "File contents do not match the patch"
        }
        return computed[index]?.files[0].hunks.isEmpty == false ? "Computed from file contents" : nil
    }

    /// The same diff laid out again, keeping what has been learnt about it.
    package func rebuilt(metrics: DiffMetrics, mode: DiffMode) -> DiffLayout {
        var layout = DiffLayout(document: document, metrics: metrics, mode: mode, collapsed: collapsed)
        layout.rejected = rejected
        layout.moves = moves
        for (index, computedDocument) in computed {
            layout.replaceFile(at: index, with: computedDocument)
        }
        layout.applyMovedCounts()
        return layout
    }

    /// Restyles lines without changing row heights or scroll position.
    package mutating func setMoves(_ moves: DiffMoves) {
        self.moves = moves
        applyMovedCounts()
    }

    private mutating func applyMovedCounts() {
        for index in counts.indices {
            counts[index].moved = moves.movedLineCount(in: document.files[index].id)
        }
    }

    /// The row showing `address`, if that line is visible.
    package func position(of address: DiffLineAddress) -> DiffRowPosition? {
        projection.position(of: address)
    }

    /// "Mostly moved from …" for an added file whose additions are at least half moved.
    package func mostlyMoved(ofFile index: Int) -> DiffMoveFileSummary? {
        let file = diffFile(at: index)
        guard file.status == .added, let summary = moves.fileSummary(for: file.id), summary.isMostlyMoved else {
            return nil
        }
        return summary
    }

    package mutating func setCollapsed(_ isCollapsed: Bool, file: Int) {
        guard isCollapsed != collapsed.contains(file) else { return }
        if isCollapsed { collapsed.insert(file) } else { collapsed.remove(file) }
        rebuildRows(ofFile: file)
    }

    private mutating func rebuildRows(ofFile file: Int) {
        projection.replaceFile(at: file, with: diffFile(at: file), isCollapsed: collapsed.contains(file))
        heights.replaceFile(at: file, heights: Self.heights(of: projection.files[file], at: file, metrics: metrics))
    }

    private static func heights(of file: DiffFileRows, at index: Int, metrics: DiffMetrics) -> [Double] {
        file.rows.map { row in
            switch row {
            case .fileHeader: Double(metrics.fileHeaderHeight + (index == 0 ? 0 : metrics.fileSpacing))
            case .hunkHeader: Double(metrics.hunkHeight)
            case .lines: Double(metrics.lineHeight)
            case .notice: Double(metrics.noticeHeight)
            }
        }
    }

    // MARK: Rows

    package var mode: DiffMode { projection.mode }
    package var fileCount: Int { document.files.count }
    /// Rows shown for a file, which is only its header while collapsed.
    package func rowCount(inFile file: Int) -> Int { projection.files[file].rows.count }
    package var totalHeight: CGFloat { heights.totalHeight }

    package subscript(position: DiffRowPosition) -> DiffRow { projection[position] }

    package func offset(of position: DiffRowPosition) -> CGFloat { heights.offset(of: position) }
    package func height(of position: DiffRowPosition) -> CGFloat { heights.height(of: position) }
    package func position(atOffset y: CGFloat) -> DiffRowPosition? { heights.position(atOffset: y) }
    package func position(after position: DiffRowPosition) -> DiffRowPosition? { heights.position(after: position) }

    /// The row of a file showing a line, if any.
    package func row(side: DiffSide, lineNumber: Int, inFile file: Int) -> Int? {
        projection.files[file].row(side: side, lineNumber: lineNumber)
    }

    /// Where a file starts, including the space above its header.
    package func fileTop(_ file: Int) -> CGFloat { heights.offset(ofFile: file) }

    package func headerTop(_ file: Int) -> CGFloat { fileTop(file) + (file == 0 ? 0 : metrics.fileSpacing) }

    /// The file covering `y`, taking the nearest one when `y` is outside the document.
    package func file(atOffset y: CGFloat) -> Int? {
        guard fileCount > 0 else { return nil }
        return position(atOffset: y)?.file ?? (y < 0 ? 0 : fileCount - 1)
    }

    /// The file whose header band (not the space above it) covers `y`.
    package func headerFile(atOffset y: CGFloat) -> Int? {
        guard let position = position(atOffset: y), position.row == 0, y >= headerTop(position.file) else { return nil }
        return position.file
    }

    // MARK: Columns

    private var numberColumnWidth: CGFloat { CGFloat(numberDigits) * metrics.advance + 14 }

    /// The number columns and the change sign of one gutter. A unified gutter
    /// numbers both sides; each side-by-side one numbers its own.
    package var gutterWidth: CGFloat {
        (mode == .unified ? 2 : 1) * numberColumnWidth + 2 * metrics.advance
    }

    package var numberColumn: CGFloat { numberColumnWidth }

    /// The widest line in character cells. An estimate that avoids laying out
    /// every line; a line that turns out wider grows the view when it is drawn.
    package static func widestLine(in document: DiffDocument) -> Int {
        var widest = 0
        for file in document.files {
            for hunk in file.hunks {
                for line in hunk.lines {
                    var columns = 0
                    for byte in document.bytes[line.byteRange] {
                        if byte == UInt8(ascii: "\t") {
                            columns += LineText.tabColumns - columns % LineText.tabColumns
                        } else if byte & 0xC0 != 0x80 {
                            // Lead bytes from here up are mostly East Asian and emoji.
                            columns += byte >= 0xE3 ? 2 : 1
                        }
                        if columns >= LineText.maximumLength { break }
                    }
                    widest = max(widest, columns)
                }
            }
        }
        return widest
    }

    // MARK: Text

    /// What a file without hunks says in their place.
    package static func notice(for file: DiffFile) -> String {
        if let error = file.error { return "Could not read this diff: \(error)" }
        if let unavailable = file.unavailable { return unavailable.message }
        if file.isBinary { return "Binary file not shown" }
        if let old = file.oldMode, let new = file.newMode, old != new { return "Mode changed from \(old) to \(new)" }
        switch file.status {
        case .renamed: return "Renamed, no changes"
        case .copied: return "Copied without changes"
        case .added, .deleted: return "Empty file"
        case .modified: return "No changes to show"
        }
    }

    /// The path, with the old one first for a rename or copy.
    package static func title(for file: DiffFile) -> String {
        switch (file.id.oldPath, file.id.newPath) {
        case let (old?, new?) where old != new: "\(old) → \(new)"
        case let (old, new): new ?? old ?? "Unrecognised input"
        }
    }

    package func hunkTitle(file: Int, hunk: Int) -> String {
        let bytes = source(ofFile: file).document.bytes
        let hunk = diffFile(at: file).hunks[hunk]
        if !hunk.headerByteRange.isEmpty {
            let text = String(decoding: bytes[hunk.headerByteRange], as: UTF8.self)
                .trimmingCharacters(in: .newlines)
            if !text.isEmpty { return text }
        }
        return "@@ -\(hunk.id.oldStart),\(hunk.id.oldCount) +\(hunk.id.newStart),\(hunk.id.newCount) @@"
    }
}
