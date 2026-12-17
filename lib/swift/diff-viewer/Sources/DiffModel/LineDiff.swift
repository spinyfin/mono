import Foundation

struct FileLine {
    /// Range in the byte buffer including trailing LF when present.
    let fullRange: Range<Int>
    /// Range in the byte buffer excluding trailing LF when present.
    let contentRange: Range<Int>
    /// True only on the last line of a non-empty file that does not end with LF.
    let hasNoFinalNewline: Bool
}

/// Returns true when `bytes` is valid UTF-8 and contains no NUL bytes.
func isUTF8Text(_ bytes: [UInt8]) -> Bool {
    if bytes.contains(0) { return false }
    return String(bytes: bytes, encoding: .utf8) != nil
}

/// Splits UTF-8 file bytes on LF (0x0A), keeping CR as part of line content so
/// CRLF and LF lines compare distinctly and round-trip byte-for-byte.
func splitFileLines(_ bytes: [UInt8], in range: Range<Int>) -> [FileLine] {
    guard !range.isEmpty else { return [] }
    var result: [FileLine] = []
    var start = range.lowerBound
    for index in range where bytes[index] == 10 {
        result.append(FileLine(fullRange: start..<(index + 1), contentRange: start..<index, hasNoFinalNewline: false))
        start = index + 1
    }
    if start < range.upperBound {
        result.append(FileLine(fullRange: start..<range.upperBound, contentRange: start..<range.upperBound, hasNoFinalNewline: true))
    }
    return result
}

enum LineDiff {
    static let contextLines = 3
    /// Combined old + new line count above which a gap without unique anchors is
    /// emitted as a full replacement rather than running Myers `difference(from:)`.
    static let gapLimit = 4_000
    private static let maxSplitDepth = 8

    enum Edit: Equatable {
        case equal(Int, Int)
        case delete(Int)
        case insert(Int)
    }

    static func buildFile(input: DiffFileInput, old: Data?, new: Data?, bytes: inout [UInt8]) -> DiffFile {
        let id = DiffFileID(oldPath: input.oldPath, newPath: input.newPath)
        let rawRange = bytes.count..<bytes.count
        guard input.oldPath != nil || input.newPath != nil else {
            return DiffFile(id: id, status: input.status, oldMode: nil, newMode: nil, isBinary: false,
                            isComputed: false, rawByteRange: rawRange, hunks: [], error: "Missing file paths",
                            unavailable: nil, baseRejection: nil, oldContentBacking: .none,
                            newContentBacking: .none, hasCompleteContents: false)
        }
        let oldBytes = old.map(Array.init)
        let newBytes = new.map(Array.init)
        if let oldBytes, !isUTF8Text(oldBytes) {
            return nonTextFile(id: id, status: input.status, rawRange: rawRange)
        }
        if let newBytes, !isUTF8Text(newBytes) {
            return nonTextFile(id: id, status: input.status, rawRange: rawRange)
        }

        let oldRange: Range<Int>?
        let newRange: Range<Int>?
        if let oldBytes, let newBytes, oldBytes == newBytes {
            let start = bytes.count
            bytes.append(contentsOf: oldBytes)
            let range = start..<bytes.count
            return DiffFile(id: id, status: input.status, oldMode: nil, newMode: nil, isBinary: false,
                            isComputed: true, rawByteRange: rawRange, hunks: [], error: nil, unavailable: nil,
                            baseRejection: nil, oldContentBacking: .byteRange(range),
                            newContentBacking: .byteRange(range), hasCompleteContents: true)
        }
        if let oldBytes {
            let start = bytes.count
            bytes.append(contentsOf: oldBytes)
            oldRange = start..<bytes.count
        } else {
            oldRange = nil
        }
        if let newBytes {
            let start = bytes.count
            bytes.append(contentsOf: newBytes)
            newRange = start..<bytes.count
        } else {
            newRange = nil
        }

        let oldLines = oldRange.map { splitFileLines(bytes, in: $0) } ?? []
        let newLines = newRange.map { splitFileLines(bytes, in: $0) } ?? []
        let (oldIDs, newIDs) = internLines(bytes: bytes, oldLines: oldLines, newLines: newLines)
        let edits = computeEdits(oldIDs: oldIDs, newIDs: newIDs)
        let hunks = buildHunks(file: id, oldLines: oldLines, newLines: newLines, edits: edits, bytes: &bytes)

        return DiffFile(id: id, status: input.status, oldMode: nil, newMode: nil, isBinary: false,
                        isComputed: true, rawByteRange: rawRange, hunks: hunks, error: nil, unavailable: nil,
                        baseRejection: nil, oldContentBacking: oldRange.map(FullContentBacking.byteRange) ?? .none,
                        newContentBacking: newRange.map(FullContentBacking.byteRange) ?? .none,
                        hasCompleteContents: true)
    }

    private static func nonTextFile(id: DiffFileID, status: DiffFileStatus, rawRange: Range<Int>) -> DiffFile {
        DiffFile(id: id, status: status, oldMode: nil, newMode: nil, isBinary: true, isComputed: false,
                 rawByteRange: rawRange, hunks: [], error: nil,
                 unavailable: DiffUnavailable(message: "Binary or non-UTF-8 file cannot be diffed", canCompute: false),
                 baseRejection: nil, oldContentBacking: .none, newContentBacking: .none, hasCompleteContents: false)
    }

    private struct ByteKey: Hashable {
        let base: UnsafePointer<UInt8>
        let start: Int
        let count: Int

        static func == (lhs: ByteKey, rhs: ByteKey) -> Bool {
            lhs.count == rhs.count && (lhs.count == 0 || memcmp(lhs.base + lhs.start, rhs.base + rhs.start, lhs.count) == 0)
        }

        func hash(into hasher: inout Hasher) {
            hasher.combine(bytes: UnsafeRawBufferPointer(start: base + start, count: count))
        }
    }

    static func internLines(bytes: [UInt8], oldLines: [FileLine], newLines: [FileLine]) -> ([Int], [Int]) {
        guard !oldLines.isEmpty || !newLines.isEmpty else { return ([], []) }
        return bytes.withUnsafeBufferPointer { buffer in
            guard let base = buffer.baseAddress else { return ([], []) }
            var idsByLine: [ByteKey: Int] = [:]
            idsByLine.reserveCapacity(max(oldLines.count, newLines.count))
            var nextID = 0

            func intern(_ line: FileLine) -> Int {
                let key = ByteKey(base: base, start: line.fullRange.lowerBound, count: line.fullRange.count)
                if let existing = idsByLine[key] { return existing }
                let id = nextID
                idsByLine[key] = id
                nextID += 1
                return id
            }

            let oldIDs = oldLines.map(intern)
            let newIDs = newLines.map(intern)
            return (oldIDs, newIDs)
        }
    }

    private enum WorkItem {
        case gap(Range<Int>, Range<Int>, depth: Int)
        case equal(Range<Int>, Range<Int>)
    }

    static func computeEdits(oldIDs: [Int], newIDs: [Int], gapLimit: Int = LineDiff.gapLimit) -> [Edit] {
        var edits: [Edit] = []
        edits.reserveCapacity(max(oldIDs.count, newIDs.count))
        var stack: [WorkItem] = [.gap(0..<oldIDs.count, 0..<newIDs.count, depth: 0)]

        while let item = stack.popLast() {
            switch item {
            case let .equal(oldRange, newRange):
                for offset in 0..<oldRange.count {
                    edits.append(.equal(oldRange.lowerBound + offset, newRange.lowerBound + offset))
                }
            case let .gap(oldRange, newRange, depth):
                var oldStart = oldRange.lowerBound
                var oldEnd = oldRange.upperBound
                var newStart = newRange.lowerBound
                var newEnd = newRange.upperBound

                while oldStart < oldEnd, newStart < newEnd, oldIDs[oldStart] == newIDs[newStart] {
                    edits.append(.equal(oldStart, newStart))
                    oldStart += 1
                    newStart += 1
                }
                let suffixOldEnd = oldEnd
                let suffixNewEnd = newEnd
                while oldStart < oldEnd, newStart < newEnd, oldIDs[oldEnd - 1] == newIDs[newEnd - 1] {
                    oldEnd -= 1
                    newEnd -= 1
                }
                if oldEnd < suffixOldEnd {
                    stack.append(.equal(oldEnd..<suffixOldEnd, newEnd..<suffixNewEnd))
                }

                let midOld = oldStart..<oldEnd
                let midNew = newStart..<newEnd
                if midOld.isEmpty {
                    for index in midNew { edits.append(.insert(index)) }
                    continue
                }
                if midNew.isEmpty {
                    for index in midOld { edits.append(.delete(index)) }
                    continue
                }

                if depth < maxSplitDepth {
                    let anchors = uniqueAnchors(oldIDs: oldIDs, oldRange: midOld, newIDs: newIDs, newRange: midNew)
                    if !anchors.isEmpty {
                        let last = anchors[anchors.count - 1]
                        let tailOld = (last.old + 1)..<midOld.upperBound
                        let tailNew = (last.new + 1)..<midNew.upperBound
                        if !tailOld.isEmpty || !tailNew.isEmpty {
                            stack.append(.gap(tailOld, tailNew, depth: depth + 1))
                        }
                        for index in stride(from: anchors.count - 1, through: 0, by: -1) {
                            let anchor = anchors[index]
                            stack.append(.equal(anchor.old..<(anchor.old + 1), anchor.new..<(anchor.new + 1)))
                            let prevOld = index > 0 ? anchors[index - 1].old + 1 : midOld.lowerBound
                            let prevNew = index > 0 ? anchors[index - 1].new + 1 : midNew.lowerBound
                            if prevOld < anchor.old || prevNew < anchor.new {
                                stack.append(.gap(prevOld..<anchor.old, prevNew..<anchor.new, depth: depth + 1))
                            }
                        }
                        continue
                    }
                }

                if midOld.count + midNew.count > gapLimit {
                    for index in midOld { edits.append(.delete(index)) }
                    for index in midNew { edits.append(.insert(index)) }
                } else {
                    appendMyersDiff(oldIDs: oldIDs, oldRange: midOld, newIDs: newIDs, newRange: midNew, to: &edits)
                }
            }
        }
        return edits
    }

    private static func uniqueAnchors(
        oldIDs: [Int], oldRange: Range<Int>,
        newIDs: [Int], newRange: Range<Int>
    ) -> [(old: Int, new: Int)] {
        var oldPosition: [Int: Int] = [:]
        oldPosition.reserveCapacity(oldRange.count)
        for index in oldRange {
            let id = oldIDs[index]
            oldPosition[id] = oldPosition[id] == nil ? index : -1
        }
        var newPosition: [Int: Int] = [:]
        newPosition.reserveCapacity(newRange.count)
        for index in newRange {
            let id = newIDs[index]
            newPosition[id] = newPosition[id] == nil ? index : -1
        }

        var pairs: [(old: Int, new: Int)] = []
        for index in oldRange {
            let id = oldIDs[index]
            if oldPosition[id] == index, let matchedNew = newPosition[id], matchedNew >= 0 {
                pairs.append((old: index, new: matchedNew))
            }
        }
        guard !pairs.isEmpty else { return [] }

        // Longest increasing subsequence on `new` indices preserves order on both sides.
        var tails: [Int] = []
        var predecessors = [Int](repeating: -1, count: pairs.count)
        for pairIndex in pairs.indices {
            let target = pairs[pairIndex].new
            var low = 0
            var high = tails.count
            while low < high {
                let mid = (low + high) / 2
                if pairs[tails[mid]].new < target {
                    low = mid + 1
                } else {
                    high = mid
                }
            }
            if low > 0 { predecessors[pairIndex] = tails[low - 1] }
            if low == tails.count {
                tails.append(pairIndex)
            } else {
                tails[low] = pairIndex
            }
        }

        var result: [(old: Int, new: Int)] = []
        result.reserveCapacity(tails.count)
        var cursor = tails[tails.count - 1]
        while cursor >= 0 {
            result.append(pairs[cursor])
            cursor = predecessors[cursor]
        }
        result.reverse()
        return result
    }

    private static func appendMyersDiff(
        oldIDs: [Int], oldRange: Range<Int>,
        newIDs: [Int], newRange: Range<Int>,
        to edits: inout [Edit]
    ) {
        let oldCount = oldRange.count
        let newCount = newRange.count
        let diff = newIDs[newRange].difference(from: oldIDs[oldRange])
        var removed = [Bool](repeating: false, count: oldCount)
        var inserted = [Bool](repeating: false, count: newCount)
        for change in diff {
            switch change {
            case let .remove(offset, _, _): removed[offset] = true
            case let .insert(offset, _, _): inserted[offset] = true
            }
        }
        var oldOffset = 0
        var newOffset = 0
        while oldOffset < oldCount || newOffset < newCount {
            while oldOffset < oldCount, removed[oldOffset] {
                edits.append(.delete(oldRange.lowerBound + oldOffset))
                oldOffset += 1
            }
            while newOffset < newCount, inserted[newOffset] {
                edits.append(.insert(newRange.lowerBound + newOffset))
                newOffset += 1
            }
            if oldOffset < oldCount, newOffset < newCount {
                edits.append(.equal(oldRange.lowerBound + oldOffset, newRange.lowerBound + newOffset))
                oldOffset += 1
                newOffset += 1
            }
        }
    }

    static func buildHunks(
        file: DiffFileID,
        oldLines: [FileLine],
        newLines: [FileLine],
        edits: [Edit],
        bytes: inout [UInt8],
        contextLines: Int = LineDiff.contextLines
    ) -> [DiffHunk] {
        // Locate maximal runs of non-equal edits.
        var blocks: [(start: Int, end: Int)] = []
        var index = 0
        while index < edits.count {
            if case .equal = edits[index] {
                index += 1
                continue
            }
            let start = index
            while index < edits.count {
                if case .equal = edits[index] { break }
                index += 1
            }
            blocks.append((start: start, end: index - 1))
        }
        guard !blocks.isEmpty else { return [] }

        // Merge change blocks whose separating context meets or overlaps.
        var hunkEditRanges: [ClosedRange<Int>] = []
        var groupStart = max(0, blocks[0].start - contextLines)
        var groupEnd = min(edits.count - 1, blocks[0].end + contextLines)
        for block in blocks.dropFirst() {
            let nextStart = max(0, block.start - contextLines)
            let nextEnd = min(edits.count - 1, block.end + contextLines)
            if nextStart <= groupEnd + 1 {
                groupEnd = nextEnd
            } else {
                hunkEditRanges.append(groupStart...groupEnd)
                groupStart = nextStart
                groupEnd = nextEnd
            }
        }
        hunkEditRanges.append(groupStart...groupEnd)

        // Track cumulative line counts so pure-insert / pure-delete hunks get exact starts.
        var hunks: [DiffHunk] = []
        hunks.reserveCapacity(hunkEditRanges.count)
        var editCursor = 0
        var oldBefore = 0
        var newBefore = 0

        for range in hunkEditRanges {
            while editCursor < range.lowerBound {
                switch edits[editCursor] {
                case .equal: oldBefore += 1; newBefore += 1
                case .delete: oldBefore += 1
                case .insert: newBefore += 1
                }
                editCursor += 1
            }

            var diffLines: [DiffLine] = []
            diffLines.reserveCapacity(range.count)
            var oldCount = 0
            var newCount = 0
            var firstOld: Int?
            var firstNew: Int?

            for editIndex in range {
                switch edits[editIndex] {
                case let .equal(oldIdx, newIdx):
                    if firstOld == nil { firstOld = oldIdx }
                    if firstNew == nil { firstNew = newIdx }
                    let line = newLines[newIdx]
                    diffLines.append(DiffLine(kind: .context, byteRange: line.contentRange,
                                              oldLineNumber: oldIdx + 1, newLineNumber: newIdx + 1,
                                              hasNoFinalNewline: line.hasNoFinalNewline))
                    oldCount += 1
                    newCount += 1
                case let .delete(oldIdx):
                    if firstOld == nil { firstOld = oldIdx }
                    let line = oldLines[oldIdx]
                    diffLines.append(DiffLine(kind: .deletion, byteRange: line.contentRange,
                                              oldLineNumber: oldIdx + 1, newLineNumber: nil,
                                              hasNoFinalNewline: line.hasNoFinalNewline))
                    oldCount += 1
                case let .insert(newIdx):
                    if firstNew == nil { firstNew = newIdx }
                    let line = newLines[newIdx]
                    diffLines.append(DiffLine(kind: .addition, byteRange: line.contentRange,
                                              oldLineNumber: nil, newLineNumber: newIdx + 1,
                                              hasNoFinalNewline: line.hasNoFinalNewline))
                    newCount += 1
                }
            }

            let oldStart = oldCount > 0 ? firstOld! + 1 : oldBefore
            let newStart = newCount > 0 ? firstNew! + 1 : newBefore
            let header = "@@ -\(formatRange(start: oldStart, count: oldCount)) +\(formatRange(start: newStart, count: newCount)) @@"
            let headerStart = bytes.count
            bytes.append(contentsOf: header.utf8)
            let headerRange = headerStart..<bytes.count

            let hunkID = DiffHunkID(file: file, oldStart: oldStart, oldCount: oldCount,
                                    newStart: newStart, newCount: newCount)
            hunks.append(DiffHunk(id: hunkID, headerByteRange: headerRange, lines: diffLines))

            oldBefore += oldCount
            newBefore += newCount
            editCursor = range.upperBound + 1
        }
        return hunks
    }

    private static func formatRange(start: Int, count: Int) -> String {
        count == 1 ? "\(start)" : "\(start),\(count)"
    }
}
