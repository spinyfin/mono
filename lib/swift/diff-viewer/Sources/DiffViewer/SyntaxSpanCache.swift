import DiffModel

/// Keeps recent files, plus the current viewport and its prefetch neighbours.
/// Active files are pinned so an oversized file can still be coloured. Once
/// they leave the working set, both the byte and file limits apply again.
@MainActor
final class SyntaxSpanCache {
    private struct Entry {
        let lines: [DiffLineAddress: [SyntaxSpan]]
        let oldFile: FileSyntaxHighlights?
        let newFile: FileSyntaxHighlights?
        let spanBytes: Int
        let cost: Int
        var used: UInt64
    }

    private let fileLimit: Int
    private let byteLimit: Int
    private var entries: [Int: Entry] = [:]
    private var wanted: Set<Int> = []
    private var clock: UInt64 = 0
    private(set) var byteCount = 0
    private(set) var spanBytes = 0

    init(fileLimit: Int = 8, byteLimit: Int = 4 * 1024 * 1024) {
        precondition(fileLimit >= 0 && byteLimit >= 0)
        self.fileLimit = fileLimit
        self.byteLimit = byteLimit
    }

    subscript(file: Int) -> [DiffLineAddress: [SyntaxSpan]]? { entries[file]?.lines }

    func fileHighlights(of file: Int) -> (old: FileSyntaxHighlights?, new: FileSyntaxHighlights?) {
        guard let entry = entries[file] else { return (nil, nil) }
        return (entry.oldFile, entry.newFile)
    }

    func need(_ files: [Int]) {
        wanted = Set(files)
        for file in files.reversed() {
            clock &+= 1
            entries[file]?.used = clock
        }
        trim()
    }

    func insert(_ lines: [DiffLineAddress: [SyntaxSpan]],
                oldFile: FileSyntaxHighlights? = nil,
                newFile: FileSyntaxHighlights? = nil,
                for file: Int) {
        remove(file)
        let linePayload = lines.values.reduce(0) { $0 + $1.capacity * MemoryLayout<SyntaxSpan>.stride }
        let filePayload = (oldFile?.cacheByteCost ?? 0) + (newFile?.cacheByteCost ?? 0)
        let payload = linePayload + filePayload
        // Array allocation headers, dictionary buckets, and entry bookkeeping.
        let cost = payload + lines.count * 32 + lines.capacity *
            (MemoryLayout<DiffLineAddress>.stride + MemoryLayout<[SyntaxSpan]>.stride + 16) + 256
        clock &+= 1
        entries[file] = Entry(lines: lines, oldFile: oldFile, newFile: newFile,
                              spanBytes: payload, cost: cost, used: clock)
        byteCount += cost
        spanBytes += payload
        trim()
    }

    func removeAll() {
        entries = [:]
        wanted = []
        byteCount = 0
        spanBytes = 0
    }

    private func remove(_ file: Int) {
        guard let entry = entries.removeValue(forKey: file) else { return }
        byteCount -= entry.cost
        spanBytes -= entry.spanBytes
    }

    private func trim() {
        while entries.count > fileLimit || byteCount > byteLimit {
            guard let oldest = entries.filter({ !wanted.contains($0.key) })
                .min(by: { $0.value.used < $1.value.used })?.key else { return }
            remove(oldest)
        }
    }
}
