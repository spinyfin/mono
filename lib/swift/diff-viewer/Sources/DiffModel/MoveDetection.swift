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
/// the whole patch. Matching ignores leading spaces and tabs.
public enum DiffMoveDetection {
    public static let minimumLines = 3
    public static let minimumAlphanumerics = 20
    /// Wall-clock budget used by the viewer. Exceeding it yields no overlay.
    public static let defaultTimeBudget: Duration = .milliseconds(200)
    public static let defaultComparisonBudget = 5_000_000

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
        let normalized: String
        let indent: String
        let alphanumerics: Int
        let isAnchor: Bool
    }

    fileprivate struct Tokens {
        let dels: [Token]
        let adds: [Token]
        let addIndex: [String: [Int]]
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
        var addIndex: [String: [Int]] = [:]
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
                let raw = String(decoding: bytes[line.byteRange], as: UTF8.self)
                let parsed = parse(raw)
                let number = (kind == .deletion ? line.oldLineNumber : line.newLineNumber) ?? 0
                tokens.append(Token(file: index, id: file.id, lineNumber: number, normalized: parsed.body,
                                    indent: parsed.indent, alphanumerics: parsed.alphanumerics,
                                    isAnchor: parsed.isAnchor))
                if !budget.add() { return }
            }
        }
    }

    private static func parse(_ line: String) -> (indent: String, body: String, alphanumerics: Int, isAnchor: Bool) {
        var index = line.startIndex
        while index < line.endIndex, line[index] == " " || line[index] == "\t" {
            index = line.index(after: index)
        }
        let indent = String(line[..<index])
        let body = String(line[index...])
        let trimmed = body.trimmingCharacters(in: .whitespaces)
        var alphanumerics = 0
        for character in body where character.isLetter || character.isNumber { alphanumerics += 1 }
        let braces = CharacterSet(charactersIn: "{}()[];,")
        let onlyBraces = trimmed.unicodeScalars.allSatisfy { braces.contains($0) }
        let isImport = trimmed.hasPrefix("import ") || trimmed.hasPrefix("use ") || trimmed.hasPrefix("#include")
            || trimmed.hasPrefix("from ") || trimmed.hasPrefix("package ") || trimmed.hasPrefix("using ")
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
            guard token.isAnchor, !usedDel[i] else { continue }
            for j in tokens.addIndex[token.normalized] ?? [] {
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
                }
            }
        }

        candidates.sort(by: shouldAcceptBefore)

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
        var queue = candidates
        while !queue.isEmpty {
            if budget.exceeded { return .empty }
            let candidate = queue.removeFirst()
            let stretches = unusedStretches(candidate)
            if stretches.isEmpty { continue }
            if stretches.count != 1 || stretches[0].length != candidate.length {
                for stretch in stretches { enqueue(stretch, into: &queue) }
                continue
            }

            var ties = [candidate]
            while let next = queue.first, next.length == candidate.length, next.delStart == candidate.delStart {
                queue.removeFirst()
                let other = unusedStretches(next)
                if other.count == 1, other[0].length == next.length {
                    ties.append(next)
                } else {
                    for stretch in other { enqueue(stretch, into: &queue) }
                }
            }

            func hasNeighbour(_ run: Run) -> Bool {
                accepted.contains { neighbors(run, $0) }
            }
            let neighbouring = ties.filter(hasNeighbour)
            let chosen: Run?
            if !neighbouring.isEmpty {
                chosen = neighbouring.min { $0.addStart < $1.addStart }
            } else if Set(ties.map { adds[$0.addStart].file }).count == 1 {
                chosen = ties.min { $0.addStart < $1.addStart }
            } else if ties.count == 1 {
                chosen = ties[0]
            } else {
                // Several destinations in different files and no neighbour to
                // prefer: a wrong pairing is worse than none.
                chosen = nil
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
                        minimumAlphanumerics: minimumAlphanumerics)
    }

    private static func shouldAcceptBefore(_ left: Run, _ right: Run) -> Bool {
        if left.length != right.length { return left.length > right.length }
        if left.delStart != right.delStart { return left.delStart < right.delStart }
        return left.addStart < right.addStart
    }

    private static func enqueue(_ run: Run, into queue: inout [Run]) {
        var low = 0
        var high = queue.count
        while low < high {
            let mid = (low + high) / 2
            if shouldAcceptBefore(run, queue[mid]) {
                high = mid
            } else {
                low = mid + 1
            }
        }
        queue.insert(run, at: low)
    }

    /// Groups neighbouring exact runs in the same file pair so a block moved
    /// with small edits inside stays one move. Only the matched lines are
    /// partners; gap lines stay ordinary changes.
    private static func assemble(_ runs: [Run], dels: [Token], adds: [Token],
                                 minimumLines: Int, minimumAlphanumerics: Int) -> DiffMoves {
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
}
