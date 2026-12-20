import Foundation

/// One contiguous run of deleted lines that reappear as added lines.
public struct DiffMoveBlock: Sendable, Hashable {
    public let originFile: DiffFileID
    public let destinationFile: DiffFileID
    public let originStart: Int
    public let destinationStart: Int
    /// Matched lines in the block, excluding edited lines inside it.
    public let movedLineCount: Int
    public let reindented: Bool

    public var originStartAddress: DiffLineAddress {
        DiffLineAddress(file: originFile, side: .old, lineNumber: originStart)
    }

    public var destinationStartAddress: DiffLineAddress {
        DiffLineAddress(file: destinationFile, side: .new, lineNumber: destinationStart)
    }

    /// Last path component of the file on `side`.
    public func fileName(on side: DiffSide) -> String {
        (side == .old ? originFile : destinationFile).displayName(on: side)
    }

    /// Label drawn on the first moved line of this side of the block.
    public func label(from side: DiffSide) -> String {
        let name = fileName(on: side == .old ? .new : .old)
        let line = side == .old ? destinationStart : originStart
        let direction = side == .old ? "Moved to" : "Moved from"
        var text = "\(direction) \(name):\(line)"
        if reindented { text += ", re-indented" }
        return text
    }
}

/// One origin file that contributed moved additions to a destination file.
public struct DiffMoveOrigin: Sendable, Hashable {
    public let file: DiffFileID
    public let movedLineCount: Int
}

/// Where an added file's additions came from, when any of them moved.
public struct DiffMoveFileSummary: Sendable, Hashable {
    public let file: DiffFileID
    /// Origins ordered by moved line count, then by name.
    public let origins: [DiffMoveOrigin]
    public let movedAdditions: Int
    public let additionCount: Int

    /// At least half of the destination's added lines reappeared from elsewhere.
    public var isMostlyMoved: Bool {
        additionCount > 0 && movedAdditions * 2 >= additionCount
    }

    /// `Mostly moved from cost.rs`, or `cost.rs and history.rs` when several.
    public var label: String? {
        guard isMostlyMoved, !origins.isEmpty else { return nil }
        let names = origins.map { $0.file.displayName(on: .old) }
        switch names.count {
        case 1:
            return "Mostly moved from \(names[0])"
        case 2:
            return "Mostly moved from \(names[0]) and \(names[1])"
        default:
            let head = names.dropLast().joined(separator: ", ")
            return "Mostly moved from \(head) and \(names[names.count - 1])"
        }
    }

    public var primaryOrigin: DiffFileID? { origins.first?.file }
}

/// Overlay of moved lines on a parsed diff. Empty when none were found or
/// detection ran out of budget.
public struct DiffMoves: Sendable, Equatable {
    public static let empty = DiffMoves(
        partners: [:], reindented: [], blocks: [],
        movedLineCounts: [:], blocksByStart: [:], fileSummaries: [:])

    /// Each moved line's partner on the other side. Keys and values are 1:1.
    public let partners: [DiffLineAddress: DiffLineAddress]
    public let reindented: Set<DiffLineAddress>
    public let blocks: [DiffMoveBlock]
    /// Moved additions plus moved deletions in each file, computed off the main thread.
    public let movedLineCounts: [DiffFileID: Int]
    /// First line of each side of a block, for painting labels.
    public let blocksByStart: [DiffLineAddress: DiffMoveBlock]
    /// Per-destination origin contributions, for "Mostly moved from" labels.
    public let fileSummaries: [DiffFileID: DiffMoveFileSummary]

    public var isEmpty: Bool { partners.isEmpty }

    public func partner(of address: DiffLineAddress) -> DiffLineAddress? { partners[address] }

    public func isMoved(_ address: DiffLineAddress) -> Bool { partners[address] != nil }

    public func blockStarting(at address: DiffLineAddress) -> DiffMoveBlock? {
        blocksByStart[address]
    }

    /// Moved additions plus moved deletions in `file`.
    public func movedLineCount(in file: DiffFileID) -> Int {
        movedLineCounts[file] ?? 0
    }

    public func fileSummary(for file: DiffFileID) -> DiffMoveFileSummary? {
        fileSummaries[file]
    }
}

/// Finds deleted lines that reappear as added lines, within a file and across
/// the whole patch. Matching ignores leading spaces and tabs, and compares the
/// remaining UTF-8 bytes so canonically equivalent spellings stay distinct.
public enum DiffMoveDetection {
    public static let minimumLines = 3
    public static let minimumAlphanumerics = 20
    /// Wall-clock budget used by the viewer. Exceeding it yields no overlay.
    public static let defaultTimeBudget: Duration = .milliseconds(200)
    public static let defaultComparisonBudget = 5_000_000
    /// A line that appears more often than this on either side is not a move.
    public static let maxOccurrencesPerLine = 32
    /// More candidate runs than this yields no overlay.
    public static let maxCandidates = 10_000

    public static func detect(
        in document: DiffDocument,
        minimumLines: Int = minimumLines,
        minimumAlphanumerics: Int = minimumAlphanumerics,
        deadline: ContinuousClock.Instant? = nil,
        comparisonBudget: Int = defaultComparisonBudget
    ) -> DiffMoves {
        detect(sources: document.files.map { ($0, document.bytes) },
               minimumLines: minimumLines, minimumAlphanumerics: minimumAlphanumerics,
               deadline: deadline, comparisonBudget: comparisonBudget)
    }

    /// `bytes` is the buffer `file`'s line ranges refer to.
    public static func detect(
        sources: [(file: DiffFile, bytes: [UInt8])],
        minimumLines: Int = minimumLines,
        minimumAlphanumerics: Int = minimumAlphanumerics,
        deadline: ContinuousClock.Instant? = nil,
        comparisonBudget: Int = defaultComparisonBudget
    ) -> DiffMoves {
        if Task.isCancelled { return .empty }
        var budget = Budget(deadline: deadline, limit: comparisonBudget)
        let tokens = collectTokens(sources, budget: &budget)
        guard !budget.exceeded, !tokens.dels.isEmpty, !tokens.adds.isEmpty else { return .empty }
        return match(tokens, minimumLines: minimumLines, minimumAlphanumerics: minimumAlphanumerics,
                     budget: &budget)
    }

    // MARK: Tokens

    fileprivate struct Token {
        let file: Int
        let id: DiffFileID
        let lineNumber: Int
        /// Line text after leading spaces and tabs, as UTF-8 bytes.
        let normalized: [UInt8]
        let indent: [UInt8]
        let alphanumerics: Int
        let isAnchor: Bool
    }

    fileprivate struct Tokens {
        let dels: [Token]
        let adds: [Token]
        let addIndex: [[UInt8]: [Int]]
    }

    private static func collectTokens(_ sources: [(file: DiffFile, bytes: [UInt8])],
                                      budget: inout Budget) -> Tokens {
        var dels: [Token] = []
        var adds: [Token] = []
        for (index, source) in sources.enumerated() {
            appendTokens(from: source.file, bytes: source.bytes, file: index, kind: .deletion, into: &dels,
                         budget: &budget)
            if budget.exceeded { return Tokens(dels: [], adds: [], addIndex: [:]) }
        }
        guard !dels.isEmpty else { return Tokens(dels: [], adds: [], addIndex: [:]) }
        for (index, source) in sources.enumerated() {
            appendTokens(from: source.file, bytes: source.bytes, file: index, kind: .addition, into: &adds,
                         budget: &budget)
            if budget.exceeded { return Tokens(dels: [], adds: [], addIndex: [:]) }
        }
        guard !adds.isEmpty else { return Tokens(dels: [], adds: [], addIndex: [:]) }
        var addIndex: [[UInt8]: [Int]] = [:]
        addIndex.reserveCapacity(adds.count)
        for (index, token) in adds.enumerated() {
            addIndex[token.normalized, default: []].append(index)
        }
        return Tokens(dels: dels, adds: adds, addIndex: addIndex)
    }

    private static func appendTokens(from file: DiffFile, bytes: [UInt8], file index: Int, kind: DiffLineKind,
                                     into tokens: inout [Token], budget: inout Budget) {
        for hunk in file.hunks {
            for line in hunk.lines where line.kind == kind {
                let parsed = parse(bytes[line.byteRange])
                let number = (kind == .deletion ? line.oldLineNumber : line.newLineNumber) ?? 0
                tokens.append(Token(file: index, id: file.id, lineNumber: number, normalized: parsed.body,
                                    indent: parsed.indent, alphanumerics: parsed.alphanumerics,
                                    isAnchor: parsed.isAnchor))
                if !budget.add() { return }
            }
        }
    }

    private static func parse(_ line: ArraySlice<UInt8>) -> (indent: [UInt8], body: [UInt8], alphanumerics: Int,
                                                            isAnchor: Bool) {
        var index = line.startIndex
        while index < line.endIndex {
            let byte = line[index]
            if byte != 0x20 && byte != 0x09 { break }
            index += 1
        }
        let indent = Array(line[..<index])
        let body = Array(line[index...])
        var trimEnd = body.endIndex
        while trimEnd > body.startIndex {
            let byte = body[trimEnd - 1]
            if byte != 0x20 && byte != 0x09 { break }
            trimEnd -= 1
        }
        let trimmed = body[..<trimEnd]
        var alphanumerics = 0
        for byte in body {
            let isDigit = byte >= 0x30 && byte <= 0x39
            let isUpper = byte >= 0x41 && byte <= 0x5a
            let isLower = byte >= 0x61 && byte <= 0x7a
            if isDigit || isUpper || isLower { alphanumerics += 1 }
        }
        let isBrace: (UInt8) -> Bool = { byte in
            byte == 0x7b || byte == 0x7d || byte == 0x28 || byte == 0x29
                || byte == 0x5b || byte == 0x5d || byte == 0x3b || byte == 0x2c
        }
        let onlyBraces = !trimmed.isEmpty && trimmed.allSatisfy(isBrace)
        let isImport = trimmed.starts(with: "import ".utf8)
            || trimmed.starts(with: "use ".utf8)
            || trimmed.starts(with: "#include".utf8)
            || trimmed.starts(with: "from ".utf8)
            || trimmed.starts(with: "package ".utf8)
            || trimmed.starts(with: "using ".utf8)
        let isAnchor = !trimmed.isEmpty && !onlyBraces && !isImport
        return (indent, body, alphanumerics, isAnchor)
    }

    // MARK: Matching

    private struct Run {
        var delStart: Int
        var addStart: Int
        var length: Int
    }

    private struct RunKey: Hashable {
        let delStart: Int
        let addStart: Int
    }

    private static func match(_ tokens: Tokens, minimumLines: Int, minimumAlphanumerics: Int,
                              budget: inout Budget) -> DiffMoves {
        let dels = tokens.dels
        let adds = tokens.adds
        var usedDel = [Bool](repeating: false, count: dels.count)
        var usedAdd = [Bool](repeating: false, count: adds.count)

        var delFrequency: [[UInt8]: Int] = [:]
        delFrequency.reserveCapacity(dels.count)
        for token in dels {
            delFrequency[token.normalized, default: 0] += 1
        }

        func extendForward(del i: Int, add j: Int) -> Int {
            var length = 0
            while i + length < dels.count, j + length < adds.count,
                  !usedDel[i + length], !usedAdd[j + length],
                  dels[i + length].normalized == adds[j + length].normalized,
                  dels[i + length].file == dels[i].file, adds[j + length].file == adds[j].file,
                  dels[i + length].lineNumber == dels[i].lineNumber + length,
                  adds[j + length].lineNumber == adds[j].lineNumber + length {
                length += 1
                if !budget.add() { return 0 }
            }
            return length
        }

        func extendBack(del i: Int, add j: Int) -> Int {
            var length = 0
            while i - 1 - length >= 0, j - 1 - length >= 0,
                  !usedDel[i - 1 - length], !usedAdd[j - 1 - length],
                  dels[i - 1 - length].normalized == adds[j - 1 - length].normalized,
                  dels[i - 1 - length].file == dels[i].file, adds[j - 1 - length].file == adds[j].file,
                  dels[i].lineNumber == dels[i - 1 - length].lineNumber + 1 + length,
                  adds[j].lineNumber == adds[j - 1 - length].lineNumber + 1 + length {
                length += 1
                if !budget.add() { return 0 }
            }
            return length
        }

        var candidates: [Run] = []
        var seen: Set<RunKey> = []
        for (i, token) in dels.enumerated() {
            if !budget.tick() { return .empty }
            guard token.isAnchor, !usedDel[i] else { continue }
            let js = tokens.addIndex[token.normalized] ?? []
            if js.count > maxOccurrencesPerLine { continue }
            if delFrequency[token.normalized, default: 0] > maxOccurrencesPerLine { continue }
            for j in js {
                if !budget.tick() { return .empty }
                guard !usedAdd[j] else { continue }
                if i > 0, j > 0, dels[i - 1].isAnchor, !usedDel[i - 1], !usedAdd[j - 1],
                   dels[i - 1].normalized == adds[j - 1].normalized,
                   dels[i - 1].file == dels[i].file, adds[j - 1].file == adds[j].file,
                   dels[i].lineNumber == dels[i - 1].lineNumber + 1,
                   adds[j].lineNumber == adds[j - 1].lineNumber + 1 {
                    continue
                }
                let back = extendBack(del: i, add: j)
                if budget.exceeded { return .empty }
                let forward = extendForward(del: i, add: j)
                if budget.exceeded { return .empty }
                let length = back + forward
                guard length > 0 else { continue }
                let startDel = i - back
                let startAdd = j - back
                if seen.insert(RunKey(delStart: startDel, addStart: startAdd)).inserted {
                    candidates.append(Run(delStart: startDel, addStart: startAdd, length: length))
                    if candidates.count > maxCandidates { return .empty }
                }
            }
        }

        candidates.sort(by: shouldAcceptBefore)
        var pending = Pending(candidates)

        func unusedStretches(_ run: Run) -> [Run] {
            var stretches: [Run] = []
            var offset = 0
            while offset < run.length {
                while offset < run.length && (usedDel[run.delStart + offset] || usedAdd[run.addStart + offset]) {
                    offset += 1
                }
                guard offset < run.length else { break }
                let start = offset
                while offset < run.length && !usedDel[run.delStart + offset] && !usedAdd[run.addStart + offset] {
                    offset += 1
                }
                let length = offset - start
                if length > 0 {
                    stretches.append(Run(delStart: run.delStart + start, addStart: run.addStart + start,
                                         length: length))
                }
            }
            return stretches
        }

        func continues(_ later: Run, after earlier: Run) -> Bool {
            let lastDel = dels[earlier.delStart]
            let nextDel = dels[later.delStart]
            let lastAdd = adds[earlier.addStart]
            let nextAdd = adds[later.addStart]
            guard lastDel.file == nextDel.file, lastAdd.file == nextAdd.file else { return false }
            let delEnd = dels[earlier.delStart + earlier.length - 1].lineNumber
            let addEnd = adds[earlier.addStart + earlier.length - 1].lineNumber
            let delGap = nextDel.lineNumber - delEnd - 1
            let addGap = nextAdd.lineNumber - addEnd - 1
            let slack = max(4, min(earlier.length, later.length))
            return delGap >= 0 && addGap >= 0 && delGap <= 8 && addGap <= 8 && delGap + addGap <= slack
        }

        func neighbors(_ left: Run, _ right: Run) -> Bool {
            continues(left, after: right) || continues(right, after: left)
        }

        var accepted: [Run] = []
        func hasNeighbour(_ run: Run) -> Bool? {
            for existing in accepted {
                if !budget.tick() { return nil }
                if neighbors(run, existing) { return true }
            }
            return false
        }

        while let candidate = pending.pop() {
            if !budget.tick() { return .empty }
            let stretches = unusedStretches(candidate)
            if stretches.isEmpty { continue }
            if stretches.count != 1 || stretches[0].length != candidate.length {
                for stretch in stretches { pending.push(stretch) }
                continue
            }

            var destTies = [candidate]
            while let next = pending.peek(), next.length == candidate.length, next.delStart == candidate.delStart {
                guard let popped = pending.pop() else { break }
                if !budget.tick() { return .empty }
                let other = unusedStretches(popped)
                if other.count == 1, other[0].length == popped.length {
                    destTies.append(popped)
                } else {
                    for stretch in other { pending.push(stretch) }
                }
            }
            guard let originOthers = pending.takeOriginTies(of: candidate, budget: &budget) else {
                return .empty
            }

            var destNeighbouring: [Run] = []
            for run in destTies {
                guard let nearby = hasNeighbour(run) else { return .empty }
                if nearby { destNeighbouring.append(run) }
            }
            let originGroup = [candidate] + originOthers
            var originNeighbouring: [Run] = []
            for run in originGroup {
                guard let nearby = hasNeighbour(run) else { return .empty }
                if nearby { originNeighbouring.append(run) }
            }

            let destFiles = Set(destTies.map { adds[$0.addStart].file })
            let originFiles = Set(originGroup.map { dels[$0.delStart].file })
            let chosen: Run?
            if destNeighbouring.isEmpty && destFiles.count > 1 {
                // Several destinations in different files and no neighbour to
                // prefer: a wrong pairing is worse than none.
                chosen = nil
            } else if originNeighbouring.isEmpty && originFiles.count > 1 {
                // The same block deleted from several files and added once:
                // pairing the first origin would be arbitrary.
                chosen = nil
            } else if !originNeighbouring.isEmpty {
                chosen = originNeighbouring.min {
                    $0.delStart != $1.delStart ? $0.delStart < $1.delStart : $0.addStart < $1.addStart
                }
            } else if !destNeighbouring.isEmpty {
                chosen = destNeighbouring.min { $0.addStart < $1.addStart }
            } else {
                chosen = destTies.min { $0.addStart < $1.addStart }
            }
            guard let chosen else { continue }

            let length = extendForward(del: chosen.delStart, add: chosen.addStart)
            if budget.exceeded { return .empty }
            guard length == chosen.length else { continue }
            for offset in 0..<length {
                usedDel[chosen.delStart + offset] = true
                usedAdd[chosen.addStart + offset] = true
            }
            accepted.append(chosen)
        }
        if budget.exceeded { return .empty }

        return assemble(accepted, dels: dels, adds: adds, minimumLines: minimumLines,
                        minimumAlphanumerics: minimumAlphanumerics, budget: &budget)
    }

    private static func shouldAcceptBefore(_ left: Run, _ right: Run) -> Bool {
        if left.length != right.length { return left.length > right.length }
        if left.delStart != right.delStart { return left.delStart < right.delStart }
        return left.addStart < right.addStart
    }

    /// Sorted candidates walked with a cursor, plus a heap of remainder stretches.
    private struct Pending {
        let sorted: [Run]
        var taken: [Bool]
        var index = 0
        var extra = RunHeap()

        init(_ sorted: [Run]) {
            self.sorted = sorted
            self.taken = [Bool](repeating: false, count: sorted.count)
        }

        mutating func skipTaken() {
            while index < sorted.count, taken[index] { index += 1 }
        }

        mutating func peek() -> Run? {
            skipTaken()
            let head = index < sorted.count ? sorted[index] : nil
            let extraHead = extra.peek()
            switch (head, extraHead) {
            case (nil, nil): return nil
            case (let run?, nil): return run
            case (nil, let run?): return run
            case (let left?, let right?):
                return shouldAcceptBefore(left, right) ? left : right
            }
        }

        mutating func pop() -> Run? {
            skipTaken()
            let head = index < sorted.count ? sorted[index] : nil
            let extraHead = extra.peek()
            switch (head, extraHead) {
            case (nil, nil): return nil
            case (_?, nil):
                taken[index] = true
                let run = sorted[index]
                index += 1
                return run
            case (nil, _):
                return extra.pop()
            case (let left?, let right?):
                if shouldAcceptBefore(left, right) {
                    taken[index] = true
                    index += 1
                    return left
                }
                return extra.pop()
            }
        }

        mutating func push(_ run: Run) {
            extra.push(run)
        }

        /// Remaining same-length runs that share `run.addStart` and a different origin.
        mutating func takeOriginTies(of run: Run, budget: inout Budget) -> [Run]? {
            var ties: [Run] = []
            skipTaken()
            var cursor = index
            while cursor < sorted.count, sorted[cursor].length == run.length {
                if !budget.tick() { return nil }
                if !taken[cursor], sorted[cursor].addStart == run.addStart,
                   sorted[cursor].delStart != run.delStart {
                    taken[cursor] = true
                    ties.append(sorted[cursor])
                }
                cursor += 1
            }
            ties.append(contentsOf: extra.removeAll {
                $0.length == run.length && $0.addStart == run.addStart && $0.delStart != run.delStart
            })
            return ties
        }
    }

    /// Longest-first heap of remainder stretches. Original candidates stay in a
    /// sorted array walked with a cursor, so accepting one is not an O(n) memmove.
    private struct RunHeap {
        private var items: [Run] = []

        mutating func push(_ run: Run) {
            items.append(run)
            siftUp(items.count - 1)
        }

        mutating func pop() -> Run? {
            guard !items.isEmpty else { return nil }
            let value = items[0]
            let last = items.removeLast()
            if !items.isEmpty {
                items[0] = last
                siftDown(0)
            }
            return value
        }

        func peek() -> Run? { items.first }

        mutating func removeAll(where matches: (Run) -> Bool) -> [Run] {
            guard !items.isEmpty else { return [] }
            var kept: [Run] = []
            var removed: [Run] = []
            kept.reserveCapacity(items.count)
            for item in items {
                if matches(item) { removed.append(item) } else { kept.append(item) }
            }
            items = kept
            heapify()
            return removed
        }

        private mutating func heapify() {
            guard items.count >= 2 else { return }
            for offset in stride(from: items.count / 2 - 1, through: 0, by: -1) {
                siftDown(offset)
            }
        }

        private mutating func siftUp(_ offset: Int) {
            var child = offset
            while child > 0 {
                let parent = (child - 1) / 2
                if shouldAcceptBefore(items[child], items[parent]) {
                    items.swapAt(child, parent)
                    child = parent
                } else {
                    return
                }
            }
        }

        private mutating func siftDown(_ offset: Int) {
            var parent = offset
            while true {
                let left = parent * 2 + 1
                let right = left + 1
                var best = parent
                if left < items.count, shouldAcceptBefore(items[left], items[best]) {
                    best = left
                }
                if right < items.count, shouldAcceptBefore(items[right], items[best]) {
                    best = right
                }
                guard best != parent else { return }
                items.swapAt(parent, best)
                parent = best
            }
        }
    }

    /// Groups neighbouring exact runs in the same file pair so a block moved
    /// with small edits inside stays one move. Only the matched lines are
    /// partners; gap lines stay ordinary changes.
    private static func assemble(_ runs: [Run], dels: [Token], adds: [Token],
                                 minimumLines: Int, minimumAlphanumerics: Int,
                                 budget: inout Budget) -> DiffMoves {
        let ordered = runs.sorted {
            let left = dels[$0.delStart]
            let right = dels[$1.delStart]
            if left.file != right.file { return left.file < right.file }
            if left.lineNumber != right.lineNumber { return left.lineNumber < right.lineNumber }
            let leftAdd = adds[$0.addStart]
            let rightAdd = adds[$1.addStart]
            if leftAdd.file != rightAdd.file { return leftAdd.file < rightAdd.file }
            return leftAdd.lineNumber < rightAdd.lineNumber
        }

        var groups: [[Run]] = []
        for run in ordered {
            var attached = false
            for index in groups.indices.reversed() {
                if !budget.tick() { return .empty }
                guard let last = groups[index].last else { continue }
                let lastDel = dels[last.delStart]
                let nextDel = dels[run.delStart]
                let lastAdd = adds[last.addStart]
                let nextAdd = adds[run.addStart]
                guard lastDel.file == nextDel.file, lastAdd.file == nextAdd.file else { continue }
                let delEnd = dels[last.delStart + last.length - 1].lineNumber
                let addEnd = adds[last.addStart + last.length - 1].lineNumber
                let delGap = nextDel.lineNumber - delEnd - 1
                let addGap = nextAdd.lineNumber - addEnd - 1
                let matched = groups[index].reduce(0) { $0 + $1.length }
                let slack = max(4, min(matched, run.length))
                if delGap >= 0, addGap >= 0, delGap <= 8, addGap <= 8, delGap + addGap <= slack {
                    groups[index].append(run)
                    attached = true
                    break
                }
            }
            if !attached { groups.append([run]) }
        }

        var partners: [DiffLineAddress: DiffLineAddress] = [:]
        var reindented: Set<DiffLineAddress> = []
        var blocks: [DiffMoveBlock] = []
        for group in groups {
            let matched = group.reduce(0) { $0 + $1.length }
            let alphanumerics = group.reduce(0) { total, run in
                total + (0..<run.length).reduce(0) { $0 + dels[run.delStart + $1].alphanumerics }
            }
            guard matched >= minimumLines, alphanumerics >= minimumAlphanumerics else { continue }

            let firstDel = dels[group[0].delStart]
            let firstAdd = adds[group[0].addStart]
            var anyReindent = false
            for run in group {
                for offset in 0..<run.length {
                    let del = dels[run.delStart + offset]
                    let add = adds[run.addStart + offset]
                    let origin = DiffLineAddress(file: del.id, side: .old, lineNumber: del.lineNumber)
                    let destination = DiffLineAddress(file: add.id, side: .new, lineNumber: add.lineNumber)
                    partners[origin] = destination
                    partners[destination] = origin
                    if del.indent != add.indent {
                        anyReindent = true
                        reindented.insert(origin)
                        reindented.insert(destination)
                    }
                }
            }
            blocks.append(DiffMoveBlock(
                originFile: firstDel.id, destinationFile: firstAdd.id,
                originStart: firstDel.lineNumber, destinationStart: firstAdd.lineNumber,
                movedLineCount: matched, reindented: anyReindent))
        }

        var movedLineCounts: [DiffFileID: Int] = [:]
        for address in partners.keys {
            movedLineCounts[address.file, default: 0] += 1
        }
        var blocksByStart: [DiffLineAddress: DiffMoveBlock] = [:]
        blocksByStart.reserveCapacity(blocks.count * 2)
        for block in blocks {
            blocksByStart[block.originStartAddress] = block
            blocksByStart[block.destinationStartAddress] = block
        }
        var additionCount: [DiffFileID: Int] = [:]
        for token in adds {
            additionCount[token.id, default: 0] += 1
        }
        var originCounts: [DiffFileID: [DiffFileID: Int]] = [:]
        for (origin, destination) in partners where origin.side == .old && destination.side == .new {
            originCounts[destination.file, default: [:]][origin.file, default: 0] += 1
        }
        var fileSummaries: [DiffFileID: DiffMoveFileSummary] = [:]
        for (destination, origins) in originCounts {
            let ordered = origins.sorted {
                if $0.value != $1.value { return $0.value > $1.value }
                return $0.key.displayName(on: .old) < $1.key.displayName(on: .old)
            }.map { DiffMoveOrigin(file: $0.key, movedLineCount: $0.value) }
            fileSummaries[destination] = DiffMoveFileSummary(
                file: destination, origins: ordered,
                movedAdditions: origins.values.reduce(0, +),
                additionCount: additionCount[destination] ?? 0)
        }
        return DiffMoves(partners: partners, reindented: reindented, blocks: blocks,
                         movedLineCounts: movedLineCounts, blocksByStart: blocksByStart,
                         fileSummaries: fileSummaries)
    }
}

/// Work limit shared by collection and matching.
private struct Budget {
    let deadline: ContinuousClock.Instant?
    let limit: Int
    var comparisons = 0
    var exceeded = false

    mutating func add(_ count: Int = 1) -> Bool {
        guard !exceeded else { return false }
        if Task.isCancelled {
            exceeded = true
            return false
        }
        comparisons += count
        if comparisons > limit {
            exceeded = true
            return false
        }
        if comparisons.isMultiple(of: 4_096), let deadline, ContinuousClock.now >= deadline {
            exceeded = true
            return false
        }
        return true
    }

    /// Counts one unit of matching-phase work and checks the deadline often.
    mutating func tick() -> Bool {
        guard !exceeded else { return false }
        if Task.isCancelled {
            exceeded = true
            return false
        }
        comparisons += 1
        if comparisons > limit {
            exceeded = true
            return false
        }
        if comparisons.isMultiple(of: 64), let deadline, ContinuousClock.now >= deadline {
            exceeded = true
            return false
        }
        return true
    }
}
