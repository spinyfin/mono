import DiffModel
import Foundation

package struct DiffInlinePlacement: Equatable, Sendable {
    package let id: String
    package let frame: CGRect
}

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
    package let picksLines: Bool
    package let marks: [DiffLineMark]
    private let marksByAddress: [DiffLineAddress: [DiffLineMark]]
    package let addLaneWidth: CGFloat
    package private(set) var markLaneWidth: CGFloat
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
    /// Per-file wrap continuation offsets (in UTF-8 bytes) returned by
    /// whole-file parsing. Empty entries or `-1` values mean "do not wrap".
    package struct FileWrapInfo: Equatable, Sendable {
        package var old: [Int32]
        package var new: [Int32]

        package init(old: [Int32], new: [Int32]) {
            self.old = old
            self.new = new
        }

        package var hasWrappableLine: Bool {
            old.contains { $0 >= 0 } || new.contains { $0 >= 0 }
        }

        package func offset(for line: DiffLine, side: DiffSide?) -> Int? {
            let resolvedSide = side ?? (line.kind == .deletion ? .old : .new)
            let lineNumber = resolvedSide == .old ? line.oldLineNumber : line.newLineNumber
            guard let lineNumber, lineNumber > 0 else { return nil }
            let table = resolvedSide == .old ? old : new
            guard lineNumber <= table.count else { return nil }
            let value = table[lineNumber - 1]
            return value >= 0 ? Int(value) : nil
        }
    }

    private enum WrapCacheKey: Hashable {
        case patch(byteStart: Int, byteEnd: Int, width: CGFloat, wrapOffset: Int)
        // File-buffer line key kept separate from patch byte ranges.
        case expanded(side: DiffSide, lineNumber: Int, width: CGFloat, wrapOffset: Int)
    }

    /// Per-file revealed context. Missing means the file has no expand control.
    private var expansions: [Int: DiffFileExpansion] = [:]
    /// Syntax windows that "Show code context" opens, by file.
    private var offeredContext: [Int: DiffContextWindows] = [:]

    /// Overlay computed off the main thread. Applying it does not change heights
    /// unless a wrapped Markdown move label wraps onto an extra line.
    package private(set) var moves = DiffMoves.empty
    /// Soft-wrap Markdown and prose in comments / multi-line strings by default.
    package private(set) var wrapsLines: Bool
    /// Per-file prose wrap info from whole-file parsing (non-Markdown files only).
    private var fileWrapInfo: [Int: FileWrapInfo] = [:]
    /// Viewport width that sizes wrap columns. Infinite until the view has a size.
    package private(set) var viewportWidth: CGFloat
    /// During live resize, wrapping files keep columns and heights at the applied width.
    package var holdsViewportWidth = false
    /// Cached wrap counts (text lines only) per file, keyed by byte range or
    /// expanded line and wrap width.
    private var wrapCache: [Int: [WrapCacheKey: Int]] = [:]
    /// Number of uncached `LineText.wrapCount` calls performed on this layout.
    package private(set) var wrapMeasurements = 0
    /// Wrapping Markdown files whose heights were deferred during a resize.
    package private(set) var staleWrappingFiles: Set<Int> = []
    /// Host content supplied for this document, in the host's order.
    package private(set) var inlineItems: [DiffInlineItem]
    /// The same items by file index, so one file can be rebuilt alone.
    private var inlineItemsByFile: [Int: [DiffInlineItem]]
    /// Measured height of each item's content, at the current column width.
    package private(set) var inlineHeights: [String: CGFloat]
    /// Width the content measures at the column width, for deciding whether
    /// side-by-side AppKit content needs the row to span both columns.
    package private(set) var inlineNaturalWidths: [String: CGFloat]
    private var contextLineCounts: [Int: DiffLineCounts] = [:]

    package init(document: DiffDocument, metrics: DiffMetrics, mode: DiffMode = .unified,
                 collapsed: Set<Int> = [], wrapsLines: Bool = true,
                 viewportWidth: CGFloat = .greatestFiniteMagnitude,
                 fileWrapInfo: [Int: FileWrapInfo] = [:],
                 picksLines: Bool = false, marks: [DiffLineMark] = [],
                 inlineItems: [DiffInlineItem] = [],
                 inlineHeights: [String: CGFloat] = [:],
                 inlineNaturalWidths: [String: CGFloat] = [:]) {
        self.document = document
        self.metrics = metrics
        self.collapsed = collapsed
        self.wrapsLines = wrapsLines
        self.viewportWidth = viewportWidth
        self.fileWrapInfo = fileWrapInfo
        self.picksLines = picksLines
        self.marks = marks
        self.inlineItems = inlineItems
        self.inlineHeights = inlineHeights
        self.inlineNaturalWidths = inlineNaturalWidths
        var itemsByFile: [Int: [DiffInlineItem]] = [:]
        for item in inlineItems {
            if let file = document.files.indices.first(where: { document.files[$0].id == item.address.file }) {
                itemsByFile[file, default: []].append(item)
            }
        }
        inlineItemsByFile = itemsByFile
        var byAddress: [DiffLineAddress: [DiffLineMark]] = [:]
        for mark in marks { byAddress[mark.address, default: []].append(mark) }
        marksByAddress = byAddress
        addLaneWidth = picksLines ? metrics.lineHeight + 2 : 0
        markLaneWidth = 0
        counts = document.files.map(Self.counts(of:))
        numberDigits = Self.digits(for: document.files)
        projection = DiffRowProjection(document: document, mode: mode, collapsedFiles: collapsed,
                                       expansions: expansions, inlineItems: inlineItems)
        markLaneWidth = Self.markLaneWidth(marks, document: document, computed: computed,
                                           projection: projection, collapsed: collapsed,
                                           expansions: expansions, metrics: metrics)
        heights = DiffHeightIndex(files: [])
        var fileHeights: [[Double]] = []
        fileHeights.reserveCapacity(projection.files.count)
        for index in projection.files.indices {
            fileHeights.append(heights(ofFile: index))
        }
        heights = DiffHeightIndex(files: fileHeights)
    }

    private static func digits(forLineCount count: Int) -> Int {
        max(3, String(max(count, 0)).count)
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

    package func bytes(at row: DiffRowPosition, side: DiffSide?) -> ArraySlice<UInt8>? {
        switch self[row] {
        case let .expandedContext(gap, offset):
            guard let expansion = expansions[row.file], expansion.gaps.indices.contains(gap) else { return nil }
            return expansion.contents?.bytes(in: expansion.gaps[gap], offset: offset)
        default:
            return line(at: row, side: side).map { bytes(of: $0, inFile: row.file) }
        }
    }

    package func expansion(ofFile file: Int) -> DiffFileExpansion? { expansions[file] }

    package func contextGap(_ index: Int, inFile file: Int) -> DiffContextGap? {
        guard let expansion = expansions[file], expansion.gaps.indices.contains(index) else { return nil }
        return expansion.gaps[index]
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
    /// Rebuilds other wrapping files too if the line-number gutter widened.
    package mutating func replaceFile(at index: Int, with computedDocument: DiffDocument) {
        installComputedFile(at: index, with: computedDocument, preservingWrapInfo: false)
    }

    private mutating func installComputedFile(at index: Int, with computedDocument: DiffDocument,
                                              preservingWrapInfo: Bool) {
        computed[index] = computedDocument
        counts[index] = Self.counts(of: diffFile(at: index))
        counts[index].moved = moves.movedLineCount(in: document.files[index].id)
        if !preservingWrapInfo { fileWrapInfo.removeValue(forKey: index) }
        wrapCache.removeValue(forKey: index)
        staleWrappingFiles.remove(index)
        let previousDigits = numberDigits
        numberDigits = max(numberDigits, Self.digits(for: computedDocument.files))
        let previousLaneWidth = markLaneWidth
        rebuildRows(ofFile: index)
        if numberDigits != previousDigits, markLaneWidth == previousLaneWidth, hasWrappingFile {
            staleWrappingFiles.removeAll()
            rebuildWrappingHeights(excluding: index)
        }
    }

    package mutating func rejectContents(ofFile index: Int) {
        rejected.insert(index)
        expansions.removeValue(forKey: index)
        offeredContext.removeValue(forKey: index)
        contextLineCounts.removeValue(forKey: index)
        wrapCache.removeValue(forKey: index)
        rebuildRows(ofFile: index)
    }

    /// What a file's header says about where its colour or its diff came from.
    package enum HeaderNote: Equatable {
        case mismatch
        case hideExtraContext
        case showCodeContext
        case computedFromContents

        /// Drawn as a button rather than as a remark.
        package var isContextToggle: Bool { self == .hideExtraContext || self == .showCodeContext }

        package var text: String {
            switch self {
            case .mismatch: return "File contents do not match the patch"
            case .hideExtraContext: return "Hide extra context"
            case .showCodeContext: return "Show code context"
            case .computedFromContents: return "Computed from file contents"
            }
        }
    }

    package func headerNote(ofFile index: Int) -> HeaderNote? {
        if rejected.contains(index) || document.files[index].baseRejection != nil {
            return .mismatch
        }
        if expansions[index]?.isExpanded == true {
            return .hideExtraContext
        }
        if offeredContext[index] != nil {
            return .showCodeContext
        }
        return computed[index]?.files[0].hunks.isEmpty == false ? .computedFromContents : nil
    }

    /// VoiceOver names for the current expand offers of a gap.
    package func contextGapActions(file: Int, gap: Int) -> [(name: String, amount: DiffContextExpand)] {
        guard let expansion = expansion(ofFile: file) else { return [] }
        let offers = expansion.offers(gap: gap)
        var actions: [(String, DiffContextExpand)] = []
        if offers.fromAbove { actions.append(("20 more below", .fromAbove)) }
        if offers.fromBelow { actions.append(("20 more above", .fromBelow)) }
        if offers.all { actions.append(("show all", .all)) }
        return actions
    }

    package mutating func setContextLoading(file index: Int) {
        guard expansions[index] == nil else { return }
        let expansion = DiffFileExpansion.loading(file: diffFile(at: index))
        guard expansion.gaps.contains(where: { $0.count > 0 }) else { return }
        expansions[index] = expansion
        rebuildRows(ofFile: index)
    }

    /// `opening` is false for a file that has already been drawn: its windows
    /// are kept and offered in the header, so that nothing moves unasked.
    package mutating func setContextContents(_ contents: DiffContextContents, ofFile index: Int,
                                             windows: DiffContextWindows? = nil, opening: Bool = true) {
        contextLineCounts[index] = DiffLineCounts(old: contents.oldLineCount,
                                                  new: contents.newLineCount)
        guard contents.gaps.contains(where: { $0.count > 0 }) else {
            offeredContext.removeValue(forKey: index)
            if expansions.removeValue(forKey: index) != nil {
                wrapCache.removeValue(forKey: index)
            }
            rebuildRows(ofFile: index)
            return
        }
        let previousDigits = numberDigits
        var expansion = expansions[index] ?? DiffFileExpansion(contents: contents)
        expansion.apply(contents)
        if let windows {
            var probe = DiffFileExpansion(contents: contents)
            probe.open(windows)
            offeredContext[index] = probe.isExpanded ? windows : nil
            if opening { expansion.open(windows) }
        }
        expansions[index] = expansion
        wrapCache.removeValue(forKey: index)
        numberDigits = max(numberDigits, Self.digits(forLineCount: max(contents.oldLineCount,
                                                                      contents.newLineCount)))
        rebuildRows(ofFile: index)
        if numberDigits != previousDigits, hasWrappingFile {
            staleWrappingFiles.removeAll()
            rebuildWrappingHeights(excluding: index)
        }
    }

    package mutating func clearContext(ofFile index: Int) {
        offeredContext.removeValue(forKey: index)
        let hadCounts = contextLineCounts.removeValue(forKey: index) != nil
        guard expansions.removeValue(forKey: index) != nil || hadCounts else { return }
        wrapCache.removeValue(forKey: index)
        rebuildRows(ofFile: index)
    }

    @discardableResult
    package mutating func expandContext(_ amount: DiffContextExpand, file: Int, gap: Int) -> Bool {
        guard expansions[file] != nil else { return false }
        expansions[file]?.expand(amount, gap: gap)
        rebuildRows(ofFile: file)
        return true
    }

    @discardableResult
    package mutating func showCodeContext(file: Int) -> Bool {
        guard let windows = offeredContext[file], var expansion = expansions[file], !expansion.isExpanded
        else { return false }
        expansion.open(windows)
        expansions[file] = expansion
        wrapCache.removeValue(forKey: file)
        rebuildRows(ofFile: file)
        return true
    }

    @discardableResult
    package mutating func resetContext(file: Int) -> Bool {
        guard expansions[file]?.isExpanded == true else { return false }
        expansions[file]?.reset()
        rebuildRows(ofFile: file)
        return true
    }

    /// The same diff laid out again, keeping what has been learnt about it.
    package func rebuilt(metrics: DiffMetrics, mode: DiffMode,
                         picksLines: Bool? = nil, marks: [DiffLineMark]? = nil) -> DiffLayout {
        var layout = DiffLayout(document: document, metrics: metrics, mode: mode, collapsed: collapsed,
                                wrapsLines: wrapsLines, viewportWidth: viewportWidth,
                                fileWrapInfo: fileWrapInfo,
                                picksLines: picksLines ?? self.picksLines,
                                marks: marks ?? self.marks,
                                inlineItems: inlineItems,
                                inlineHeights: inlineHeights,
                                inlineNaturalWidths: inlineNaturalWidths)
        layout.holdsViewportWidth = holdsViewportWidth
        layout.rejected = rejected
        layout.offeredContext = offeredContext
        layout.contextLineCounts = contextLineCounts
        // `setMoves` rebuilds wrapping heights so a move label that needs its own
        // visual line is counted. Assigning `moves` would leave those rows short.
        layout.setMoves(moves)
        for (index, computedDocument) in computed {
            layout.installComputedFile(at: index, with: computedDocument, preservingWrapInfo: true)
        }
        let previousDigits = layout.numberDigits
        for (index, expansion) in expansions {
            layout.expansions[index] = expansion
            if let contents = expansion.contents {
                layout.numberDigits = max(layout.numberDigits,
                                          Self.digits(forLineCount: max(contents.oldLineCount,
                                                                        contents.newLineCount)))
            }
        }
        let filesToRebuild = Set(expansions.keys).union(contextLineCounts.keys)
        for index in filesToRebuild.sorted() {
            layout.rebuildRows(ofFile: index)
        }
        if layout.numberDigits != previousDigits, layout.hasWrappingFile {
            layout.staleWrappingFiles.removeAll()
            layout.rebuildWrappingHeights()
        }
        return layout
    }

    /// Updates `viewportWidth` and rebuilds wrapping files when it changes.
    /// When `immediateFiles` is provided, only those wrapping files are rebuilt
    /// now and the rest are recorded in `staleWrappingFiles` for deferred flush.
    /// Returns true if any file's heights were rebuilt.
    @discardableResult
    package mutating func setViewportWidth(_ width: CGFloat, immediateFiles: Set<Int>? = nil) -> Bool {
        let next = width > 1 ? width : .greatestFiniteMagnitude
        guard abs(next - viewportWidth) >= 1 else { return false }
        viewportWidth = next
        guard hasWrappingFile else {
            staleWrappingFiles.removeAll()
            var rebuilt = false
            for file in inlineItemsByFile.keys {
                heights.replaceFile(at: file, heights: heights(ofFile: file))
                rebuilt = true
            }
            return rebuilt
        }
        if let immediateFiles {
            var rebuiltAny = false
            for file in 0..<fileCount where wraps(file) {
                if immediateFiles.contains(file) {
                    staleWrappingFiles.remove(file)
                    heights.replaceFile(at: file, heights: heights(ofFile: file))
                    rebuiltAny = true
                } else {
                    staleWrappingFiles.insert(file)
                }
            }
            // Non-wrapping inline files can change span immediately.
            for file in inlineItemsByFile.keys where !wraps(file) {
                heights.replaceFile(at: file, heights: heights(ofFile: file))
                rebuiltAny = true
            }
            return rebuiltAny
        }
        staleWrappingFiles.removeAll()
        rebuildWrappingHeights()
        for file in inlineItemsByFile.keys where !wraps(file) {
            heights.replaceFile(at: file, heights: heights(ofFile: file))
        }
        return true
    }

    /// Rebuilds wrapping files that were deferred during a resize.
    @discardableResult
    package mutating func flushWrappingFiles(_ files: Set<Int>? = nil) -> Bool {
        guard !staleWrappingFiles.isEmpty else { return false }
        let targets = files.map { staleWrappingFiles.intersection($0) } ?? staleWrappingFiles
        guard !targets.isEmpty else { return false }
        for file in targets.sorted() {
            staleWrappingFiles.remove(file)
            if wraps(file) {
                heights.replaceFile(at: file, heights: heights(ofFile: file))
            }
        }
        return true
    }

    package mutating func setWrapsLines(_ enabled: Bool) {
        guard enabled != wrapsLines else { return }
        wrapsLines = enabled
        staleWrappingFiles.removeAll()
        rebuildWrappingHeights()
    }

    /// Markdown files wrap when wrapping is on; source files wrap when whole-file
    /// parsing found at least one prose comment or multi-line string line.
    package func wraps(_ file: Int) -> Bool {
        wrapsLines && (LineText.wrapsMarkdown(diffFile(at: file)) || fileWrapInfo[file] != nil)
    }

    /// Continuation alignment byte offset for `line` in `file`, or `nil` when
    /// `line` must stay on one visual line. Returns `0` for Markdown files.
    package func wrapOffset(for line: DiffLine, side: DiffSide?, inFile index: Int) -> Int? {
        guard wrapsLines else { return nil }
        if LineText.wrapsMarkdown(diffFile(at: index)) { return 0 }
        return fileWrapInfo[index]?.offset(for: line, side: side)
    }

    package func wrapInfo(ofFile index: Int) -> FileWrapInfo? {
        fileWrapInfo[index]
    }

    package var wrapInfoByFileID: [DiffFileID: FileWrapInfo] {
        var map: [DiffFileID: FileWrapInfo] = [:]
        for (index, info) in fileWrapInfo {
            map[document.files[index].id] = info
        }
        return map
    }

    /// Applies prose wrap info for `index`. Returns true when heights changed.
    @discardableResult
    package mutating func setWrapInfo(_ info: FileWrapInfo?, ofFile index: Int) -> Bool {
        let normalized = info?.hasWrappableLine == true ? info : nil
        guard fileWrapInfo[index] != normalized else { return false }
        fileWrapInfo[index] = normalized
        wrapCache.removeValue(forKey: index)
        staleWrappingFiles.remove(index)
        guard wrapsLines else { return false }
        heights.replaceFile(at: index, heights: heights(ofFile: index))
        return true
    }

    package var hasWrappingFile: Bool {
        (0..<fileCount).contains { wraps($0) }
    }

    private mutating func rebuildWrappingHeights(excluding excluded: Int? = nil) {
        for file in 0..<fileCount where file != excluded
            && (LineText.wrapsMarkdown(diffFile(at: file)) || fileWrapInfo[file] != nil) {
            heights.replaceFile(at: file, heights: heights(ofFile: file))
        }
    }

    /// Restyles lines and updates wrapped Markdown rows whose move labels need
    /// an extra visual line.
    package mutating func setMoves(_ moves: DiffMoves) {
        let changed = self.moves != moves
        self.moves = moves
        applyMovedCounts()
        if changed, hasWrappingFile {
            staleWrappingFiles.removeAll()
            rebuildWrappingHeights()
        }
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
        projection.replaceFile(at: file, with: diffFile(at: file), isCollapsed: collapsed.contains(file),
                               expansion: expansions[file],
                               lineCounts: inlineLineCounts(forFile: file),
                               inlineItems: inlineItemsByFile[file] ?? [])
        let previousLaneWidth = markLaneWidth
        markLaneWidth = Self.markLaneWidth(marks, document: document, computed: computed,
                                           projection: projection, collapsed: collapsed,
                                           expansions: expansions, metrics: metrics)
        heights.replaceFile(at: file, heights: heights(ofFile: file))
        if markLaneWidth != previousLaneWidth, hasWrappingFile {
            staleWrappingFiles.removeAll()
            rebuildWrappingHeights(excluding: file)
        }
    }

    private mutating func heights(ofFile index: Int) -> [Double] {
        let rows = projection.files[index]
        let wrapping = wraps(index)
        let columns = wrapping ? columns(inWidth: viewportWidth) : []
        let file = diffFile(at: index)
        return rows.rows.map { row in
            switch row {
            case .fileHeader:
                return Double(metrics.fileHeaderHeight + (index == 0 ? 0 : metrics.fileSpacing))
            case .hunkHeader, .contextGap:
                return Double(metrics.hunkHeight)
            case .notice:
                return Double(metrics.noticeHeight)
            case let .expandedContext(gap, offset):
                guard wrapping, let expansion = expansions[index],
                      expansion.gaps.indices.contains(gap),
                      let contents = expansion.contents else {
                    return Double(metrics.lineHeight)
                }
                let line = contents.line(in: expansion.gaps[gap], offset: offset)
                var count = 1
                for column in columns {
                    count = max(count, wrappedLineCount(for: line, inFile: index,
                                                        side: column.side, column: column,
                                                        expandedBytes: contents.bytes(in: expansion.gaps[gap],
                                                                                      offset: offset)))
                }
                return Double(metrics.lineHeight) * Double(count)
            case let .lines(hunk, old, new):
                guard wrapping else { return Double(metrics.lineHeight) }
                let lines = file.hunks[hunk].lines
                var count = 1
                for column in columns {
                    guard let lineIndex = Self.lineIndex(on: column.side, old: old, new: new) else { continue }
                    count = max(count, wrappedLineCount(for: lines[lineIndex], inFile: index,
                                                        side: column.side, column: column))
                }
                return Double(metrics.lineHeight) * Double(count)
            case let .inlineContent(row):
                return inlineRowHeight(row, inFile: index)
            }
        }
    }

    package var validInlineIDs: Set<String> { projection.validInlineIDs }
    package var unknownInlineIDs: Set<String> { projection.unknownInlineIDs }
    /// Items whose rows exist. A collapsed or missing file has none.
    package var placedInlineIDs: Set<String> { projection.placedInlineIDs }

    package func inlinePosition(of id: String) -> DiffRowPosition? {
        projection.inlinePosition(of: id)
    }

    package func hasInlineContent(file index: Int) -> Bool {
        projection.hasValidInlineContent(file: index)
    }

    private static func completeLineCounts(of file: DiffFile,
                                           in document: DiffDocument) -> DiffLineCounts? {
        let counts = DiffLineCounts(
            old: file.completeLineCount(for: .old, in: document),
            new: file.completeLineCount(for: .new, in: document))
        return counts.old != nil || counts.new != nil ? counts : nil
    }

    private func inlineLineCounts(forFile index: Int) -> DiffLineCounts? {
        guard let items = inlineItemsByFile[index], !items.isEmpty else { return nil }
        let source = source(ofFile: index)
        if let complete = Self.completeLineCounts(of: source.document.files[source.index],
                                                 in: source.document) {
            return complete
        }
        return contextLineCounts[index]
    }

    /// Replaces the host's items. Heights of items that are still present are
    /// kept, so a content update does not flash or collapse them.
    package mutating func setInlineItems(_ items: [DiffInlineItem]) {
        inlineItems = items
        var byFile: [Int: [DiffInlineItem]] = [:]
        for item in items {
            if let file = document.files.indices.first(where: { document.files[$0].id == item.address.file }) {
                byFile[file, default: []].append(item)
            }
        }
        inlineItemsByFile = byFile
        let ids = Set(items.map(\.id))
        inlineHeights = inlineHeights.filter { ids.contains($0.key) }
        inlineNaturalWidths = inlineNaturalWidths.filter { ids.contains($0.key) }
        var rebuiltProjection = DiffRowProjection(document: document, mode: mode,
                                                  collapsedFiles: collapsed, expansions: expansions,
                                                  inlineItems: items)
        for (index, computedDocument) in computed {
            let items = byFile[index] ?? []
            let lineCounts = items.isEmpty
                ? nil
                : Self.completeLineCounts(of: computedDocument.files[0], in: computedDocument)
                    ?? contextLineCounts[index]
            rebuiltProjection.replaceFile(at: index, with: computedDocument.files[0],
                                          isCollapsed: collapsed.contains(index),
                                          expansion: expansions[index],
                                          lineCounts: lineCounts,
                                          inlineItems: items)
        }
        for index in contextLineCounts.keys
        where computed[index] == nil && byFile[index]?.isEmpty == false {
            let complete = Self.completeLineCounts(of: document.files[index], in: document)
            rebuiltProjection.replaceFile(at: index, with: document.files[index],
                                          isCollapsed: collapsed.contains(index),
                                          expansion: expansions[index],
                                          lineCounts: complete ?? contextLineCounts[index],
                                          inlineItems: byFile[index] ?? [])
        }
        projection = rebuiltProjection
        markLaneWidth = Self.markLaneWidth(marks, document: document, computed: computed,
                                           projection: projection, collapsed: collapsed,
                                           expansions: expansions, metrics: metrics)
        heights = DiffHeightIndex(files: projection.files.indices.map { heights(ofFile: $0) })
    }

    /// Updates a batch of measured sizes and rebuilds each affected file's
    /// heights once.
    @discardableResult
    package mutating func setInlineMetrics(_ measurements: [DiffInlineMeasurement]) -> Bool {
        var changed = false
        var files: Set<Int> = []
        for measurement in measurements {
            let height = max(0, measurement.height)
            let naturalWidth = max(0, measurement.naturalWidth)
            var changedHere = false
            if inlineHeights[measurement.id] != height {
                inlineHeights[measurement.id] = height
                changedHere = true
            }
            if inlineNaturalWidths[measurement.id] != naturalWidth {
                inlineNaturalWidths[measurement.id] = naturalWidth
                changedHere = true
            }
            if changedHere {
                changed = true
                if let file = inlineItemsByFile.first(where: {
                    $0.value.contains { $0.id == measurement.id }
                })?.key {
                    files.insert(file)
                }
            }
        }
        for file in files { heights.replaceFile(at: file, heights: heights(ofFile: file)) }
        return changed
    }

    private var inlineLayoutWidth: CGFloat {
        viewportWidth.isFinite && viewportWidth < .greatestFiniteMagnitude ? viewportWidth : 0
    }

    private func inlineSpansBoth(_ item: DiffInlineItem, inFile file: Int, width: CGFloat) -> Bool {
        guard mode == .sideBySide, let natural = inlineNaturalWidths[item.id], natural > 0 else {
            return false
        }
        let columns = columns(inWidth: width, file: file)
        guard columns.count == 2 else { return false }
        let column = columns.first { $0.side == item.address.side } ?? columns[0]
        let codeWidth = max(0, column.width - column.gutterWidth)
        return natural > codeWidth + 0.5
    }

    private func inlineRowHeight(_ row: DiffInlineRow, inFile file: Int) -> Double {
        func height(_ item: DiffInlineItem) -> CGFloat { inlineHeights[item.id] ?? 0 }
        switch mode {
        case .unified:
            return Double(row.items.reduce(0) { $0 + height($1) })
        case .sideBySide:
            if row.items.contains(where: { inlineSpansBoth($0, inFile: file, width: inlineLayoutWidth) }) {
                // A row that spans both columns stacks every item full width,
                // so no two pieces of content overlap.
                return Double(row.items.reduce(0) { $0 + height($1) })
            }
            var old: CGFloat = 0
            var new: CGFloat = 0
            for item in row.items {
                if item.address.side == .old { old += height(item) } else { new += height(item) }
            }
            return Double(max(old, new))
        }
    }

    /// Where each item of a content row goes. `visible` is the viewport in
    /// canvas coordinates; content is pinned to it like the gutter, and the
    /// side-by-side columns are kept aligned by taking the taller side.
    package func inlinePlacements(at position: DiffRowPosition, visible: CGRect) -> [DiffInlinePlacement] {
        guard case let .inlineContent(row) = self[position] else { return [] }
        let top = offset(of: position)
        let width = inlineLayoutWidth > 0 ? inlineLayoutWidth : visible.width
        let columns = columns(inWidth: width, file: position.file)
        func placement(_ item: DiffInlineItem, x: CGFloat, width: CGFloat, y: CGFloat) -> DiffInlinePlacement {
            DiffInlinePlacement(id: item.id,
                                frame: CGRect(x: x, y: y, width: max(0, width),
                                              height: max(0, inlineHeights[item.id] ?? 0)))
        }
        switch mode {
        case .unified:
            let column = columns[0]
            let x = visible.minX + column.minX + column.gutterWidth
            let contentWidth = column.width - column.gutterWidth
            var y = top
            return row.items.map { item in
                defer { y += inlineHeights[item.id] ?? 0 }
                return placement(item, x: x, width: contentWidth, y: y)
            }
        case .sideBySide:
            if row.items.contains(where: { inlineSpansBoth($0, inFile: position.file, width: width) }) {
                let x = visible.minX + columns[0].gutterWidth
                let contentWidth = width - columns[0].gutterWidth
                var y = top
                return row.items.map { item in
                    defer { y += inlineHeights[item.id] ?? 0 }
                    return placement(item, x: x, width: contentWidth, y: y)
                }
            }
            var oldY = top
            var newY = top
            var placements: [DiffInlinePlacement] = []
            for item in row.items {
                let column = columns.first { $0.side == item.address.side } ?? columns[0]
                let x = visible.minX + column.minX + column.gutterWidth
                let contentWidth = column.width - column.gutterWidth
                if item.address.side == .old {
                    placements.append(placement(item, x: x, width: contentWidth, y: oldY))
                    oldY += inlineHeights[item.id] ?? 0
                } else {
                    placements.append(placement(item, x: x, width: contentWidth, y: newY))
                    newY += inlineHeights[item.id] ?? 0
                }
            }
            return placements
        }
    }

    package func inlinePlacement(for id: String, visible: CGRect) -> DiffInlinePlacement? {
        guard let position = projection.inlinePosition(of: id) else { return nil }
        return inlinePlacements(at: position, visible: visible).first { $0.id == id }
    }

    private mutating func wrappedLineCount(for line: DiffLine, inFile index: Int, side: DiffSide?,
                                           column: DiffColumn,
                                           expandedBytes: ArraySlice<UInt8>? = nil) -> Int {
        guard let lineWrapOffset = wrapOffset(for: line, side: side, inFile: index) else { return 1 }
        let width = wrapWidth(column)
        guard width.isFinite, width > 0 else { return 1 }
        let raw = expandedBytes ?? bytes(of: line, inFile: index)
        let file = diffFile(at: index)
        let moveSide = side ?? (line.kind == .deletion ? .old : .new)
        let moveLabel = line.address(in: file.id, side: moveSide)
            .flatMap { moves.blockStarting(at: $0)?.label(from: moveSide) }
        let mayTruncate = raw.count > LineText.maximumLength
        let hasBadges = mayTruncate || line.hasNoFinalNewline || moveLabel != nil

        if !hasBadges {
            if raw.isEmpty || LineText.fitsSingleLineASCII(raw, advance: metrics.advance, width: width) {
                return 1
            }
            let key: WrapCacheKey
            if expandedBytes != nil {
                let cacheSide: DiffSide = side ?? (line.kind == .deletion ? .old : .new)
                guard let lineNumber = (cacheSide == .old ? line.oldLineNumber : line.newLineNumber)
                    ?? line.oldLineNumber ?? line.newLineNumber else {
                    let text = LineText(raw)
                    let indent = LineText.continuationIndent(for: text.string, utf8Offset: lineWrapOffset,
                                                             metrics: metrics, availableWidth: width)
                    return LineText.wrapCount(text.string, font: metrics.font,
                                              tabInterval: metrics.tabInterval, width: width,
                                              continuationIndent: indent)
                }
                key = .expanded(side: cacheSide, lineNumber: lineNumber, width: width,
                                wrapOffset: lineWrapOffset)
            } else {
                key = .patch(byteStart: line.byteRange.lowerBound, byteEnd: line.byteRange.upperBound,
                             width: width, wrapOffset: lineWrapOffset)
            }
            if let cached = wrapCache[index]?[key] { return cached }
            wrapMeasurements += 1
            let text = LineText(raw)
            let indent = LineText.continuationIndent(for: text.string, utf8Offset: lineWrapOffset,
                                                     metrics: metrics, availableWidth: width)
            let count = LineText.wrapCount(text.string, font: metrics.font,
                                           tabInterval: metrics.tabInterval, width: width,
                                           continuationIndent: indent)
            if (wrapCache[index]?.count ?? 0) > 8_192 { wrapCache[index] = [:] }
            wrapCache[index, default: [:]][key] = count
            return count
        }

        let text = LineText(raw)
        let indent = LineText.continuationIndent(for: text.string, utf8Offset: lineWrapOffset,
                                                 metrics: metrics, availableWidth: width)
        var badgeWidths: [CGFloat] = []
        if text.isTruncated {
            badgeWidths.append(LineText.badgeWidth(LineText.truncatedBadge, font: metrics.font))
        }
        if line.hasNoFinalNewline {
            badgeWidths.append(LineText.badgeWidth(LineText.noFinalNewlineBadge, font: metrics.font))
        }
        if let moveLabel {
            badgeWidths.append(LineText.badgeWidth(moveLabel, font: metrics.font))
        }
        if badgeWidths.isEmpty {
            return LineText.wrapCount(text.string, font: metrics.font, tabInterval: metrics.tabInterval,
                                      width: width, continuationIndent: indent)
        }
        let fragments = LineText.wrap(text.string, font: metrics.font, tabInterval: metrics.tabInterval,
                                      width: width, continuationIndent: indent)
        let lastLine = max(0, fragments.count - 1)
        let lastWidth = fragments.last?.width ?? 0
        let availableForBadge = lastLine == 0 ? width : max(0, width - indent)
        return fragments.count + LineText.extraBadgeLines(
            lastFragmentWidth: lastWidth, badgeWidths: badgeWidths,
            advance: metrics.advance, availableWidth: availableForBadge)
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

    /// Where to scroll to keep `position` `inset` below the top of the view. A
    /// wrapped row can shrink under a view scrolled part-way into it, so the
    /// part scrolled off leaves its last line visible below the sticky header.
    package func offset(of position: DiffRowPosition, keepingInset inset: CGFloat, coveredHeight: CGFloat = 0) -> CGFloat {
        let height = heights.height(of: position)
        guard inset + height <= coveredHeight else { return heights.offset(of: position) - inset }
        let visibleInset = coveredHeight - max(0, height - metrics.lineHeight)
        return heights.offset(of: position) - visibleInset
    }
    package func position(atOffset y: CGFloat) -> DiffRowPosition? { heights.position(atOffset: y) }
    package func position(after position: DiffRowPosition) -> DiffRowPosition? { heights.position(after: position) }

    /// The row of a file showing a line, if any.
    package func row(side: DiffSide, lineNumber: Int, inFile file: Int) -> Int? {
        projection.files[file].row(side: side, lineNumber: lineNumber)
    }

    /// The gap a keyboard command at `row` should open. Prefers the gap the
    /// row sits in, then the one above the current hunk, then the one below.
    package func nearestContextGap(at row: DiffRowPosition) -> (file: Int, gap: Int)? {
        guard row.file < fileCount, row.row < rowCount(inFile: row.file),
              let expansion = expansions[row.file], expansion.contents != nil else { return nil }
        func remaining(_ gap: Int) -> Bool {
            expansion.gaps.indices.contains(gap) && expansion.revealed[gap].remaining(in: expansion.gaps[gap]) > 0
        }
        switch self[row] {
        case let .contextGap(gap):
            return remaining(gap) ? (row.file, gap) : nil
        case let .expandedContext(gap, _):
            if remaining(gap) { return (row.file, gap) }
            if remaining(gap - 1) { return (row.file, gap - 1) }
            if remaining(gap + 1) { return (row.file, gap + 1) }
            return expansion.gaps.indices.filter(remaining)
                .min { abs($0 - gap) < abs($1 - gap) }
                .map { (row.file, $0) }
        case let .hunkHeader(hunk), let .lines(hunk, _, _):
            // A boundary can hold several pieces, ordered top to bottom: the
            // nearest one above the hunk is the last, below it the first.
            let above = expansion.gaps.indices.last { expansion.gaps[$0].index == hunk && remaining($0) }
            let below = expansion.gaps.indices.first { expansion.gaps[$0].index == hunk + 1 && remaining($0) }
            return (above ?? below).map { (row.file, $0) }
        case .fileHeader, .notice:
            return expansion.gaps.indices.first { remaining($0) }.map { (row.file, $0) }
        case let .inlineContent(inline):
            guard let first = inline.items.first else { return nil }
            let line = first.address.lineNumber
            return expansion.gaps.indices.first { gap in
                let range = expansion.gaps[gap]
                let start = first.address.side == .old ? range.oldStart : range.newStart
                return remaining(gap) && line >= start && line < start + range.count
            }.map { (row.file, $0) }
        }
    }

    package func remapped(_ selection: DiffSelection, onto new: DiffLayout) -> DiffSelection? {
        func remap(_ position: DiffTextPosition) -> DiffTextPosition? {
            let file = position.row.file
            guard file < fileCount, file < new.fileCount else { return nil }
            let oldCount = rowCount(inFile: file)
            if oldCount == 0 {
                let newCount = new.rowCount(inFile: file)
                return DiffTextPosition(file: file, row: min(position.row.row, newCount),
                                        offset: position.offset, affinity: position.affinity)
            }
            if position.row.row >= oldCount {
                let last = DiffRowPosition(file: file, row: oldCount - 1)
                if let mappedLast = new.position(of: anchor(of: last))
                    ?? new.nearestSurvivingLine(from: last, in: self) {
                    return DiffTextPosition(file: mappedLast.file, row: mappedLast.row + 1,
                                            offset: 0, affinity: position.affinity)
                }
                return DiffTextPosition(file: file, row: new.rowCount(inFile: file),
                                        offset: 0, affinity: position.affinity)
            }
            if let mapped = new.position(of: anchor(of: position.row)) {
                return DiffTextPosition(row: mapped, offset: position.offset, affinity: position.affinity)
            }
            guard let nearest = new.nearestSurvivingLine(from: position.row, in: self) else { return nil }
            return DiffTextPosition(row: nearest, offset: position.offset, affinity: position.affinity)
        }
        let start = remap(selection.anchor)
        let head = remap(selection.head)
        if let start, let head {
            return DiffSelection(anchor: start, head: head, side: selection.side)
        }
        if let start { return DiffSelection(caret: start, side: selection.side) }
        if let head { return DiffSelection(caret: head, side: selection.side) }
        return nil
    }

    func nearestSurvivingLine(from oldRow: DiffRowPosition, in previous: DiffLayout) -> DiffRowPosition? {
        let file = oldRow.file
        guard file < fileCount, file < previous.fileCount,
              oldRow.row < previous.rowCount(inFile: file) else {
            guard file < fileCount, rowCount(inFile: file) > 0 else { return nil }
            return DiffRowPosition(file: file, row: min(oldRow.row, rowCount(inFile: file) - 1))
        }
        switch previous[oldRow] {
        case let .lines(hunk, _, _):
            return firstLine(ofHunk: hunk, inFile: file)
        case let .expandedContext(gap, offset):
            if let gapInfo = contextGap(gap, inFile: file) {
                let number = gapInfo.oldStart + offset
                if let row = row(side: .old, lineNumber: number, inFile: file) {
                    return DiffRowPosition(file: file, row: row)
                }
                return coveringGapRow(file: file, side: .old, lineNumber: number)
                    ?? nearestShownLine(file: file, side: .old, number: number)
            }
        case let .hunkHeader(hunk):
            return firstLine(ofHunk: hunk, inFile: file)
        case let .contextGap(gap):
            return position(of: previous.anchor(of: oldRow))
                ?? firstLine(ofHunk: gap, inFile: file)
        case let .inlineContent(inline):
            guard let first = inline.items.first else { break }
            let line = first.address
            if let row = row(side: line.side, lineNumber: line.lineNumber, inFile: file) {
                return DiffRowPosition(file: file, row: row)
            }
            break
        default:
            break
        }
        let last = max(0, rowCount(inFile: file) - 1)
        return DiffRowPosition(file: file, row: min(oldRow.row, last))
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
            + addLaneWidth + markLaneWidth
    }

    package func isCodeRow(_ position: DiffRowPosition) -> Bool {
        switch self[position] {
        case .lines, .expandedContext: true
        default: false
        }
    }

    package func marks(at address: DiffLineAddress) -> [DiffLineMark] {
        marksByAddress[address] ?? []
    }

    private static func markLaneWidth(_ marks: [DiffLineMark], document: DiffDocument,
                                      computed: [Int: DiffDocument], projection: DiffRowProjection,
                                      collapsed: Set<Int>, expansions: [Int: DiffFileExpansion],
                                      metrics: DiffMetrics) -> CGFloat {
        guard !marks.isEmpty else { return 0 }
        let mode = projection.mode
        let fileIndices = Dictionary(grouping: document.files.indices) { document.files[$0].id }
        var collapsedRows: [Int: DiffFileRows] = [:]
        struct LaneKey: Hashable {
            let file: Int
            let row: Int
            let side: DiffSide?
        }
        var lanes: [LaneKey: CGFloat] = [:]
        for mark in marks {
            guard let indices = fileIndices[mark.address.file] else { continue }
            let width = GutterMarkStyle.width(of: mark, font: metrics.font)
            for fileIndex in indices {
                let rows: DiffFileRows
                if collapsed.contains(fileIndex) {
                    if let cached = collapsedRows[fileIndex] {
                        rows = cached
                    } else {
                        let file = computed[fileIndex]?.files[0] ?? document.files[fileIndex]
                        let built = DiffFileRows(file: file, mode: mode, expansion: expansions[fileIndex])
                        collapsedRows[fileIndex] = built
                        rows = built
                    }
                } else {
                    rows = projection.files[fileIndex]
                }
                guard let row = rows.row(side: mark.address.side, lineNumber: mark.address.lineNumber) else {
                    continue
                }
                let key = LaneKey(file: fileIndex, row: row,
                                  side: mode == .sideBySide ? mark.address.side : nil)
                lanes[key, default: 0] += width
            }
        }
        return lanes.values.max() ?? 0
    }

    package var numberColumn: CGFloat { numberColumnWidth }

    /// The widest line in character cells. An estimate that avoids laying out
    /// every line; a line that turns out wider grows the view when it is drawn.
    /// Markdown files and prose lines that wrap do not contribute: they stay
    /// inside the column.
    package static func widestLine(in document: DiffDocument, wrappingMarkdown: Bool = true,
                                   wrapInfo: [DiffFileID: FileWrapInfo] = [:]) -> Int {
        var widest = 0
        for file in document.files {
            if wrappingMarkdown, LineText.wrapsMarkdown(file) { continue }
            let fileWrap = wrappingMarkdown ? wrapInfo[file.id] : nil
            for hunk in file.hunks {
                for line in hunk.lines {
                    if let fileWrap, fileWrap.offset(for: line, side: nil) != nil { continue }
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
