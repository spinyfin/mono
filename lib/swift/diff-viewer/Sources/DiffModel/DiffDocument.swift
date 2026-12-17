import Foundation

/// Immutable snapshot. Construct off the main thread for large patches.
public struct DiffDocument: Sendable {
    public let bytes: [UInt8]
    public let files: [DiffFile]

    public init(patch: Data) {
        let bytes = Array(patch)
        self.bytes = bytes
        let lines = PatchLines(bytes: bytes, range: 0..<bytes.count)
        let starts = patchSectionStarts(lines)
        self.files = starts.enumerated().map { offset, start in
            let end = offset + 1 < starts.count ? lines.ranges[starts[offset + 1]].lowerBound : bytes.count
            let range = lines.ranges[start].lowerBound..<end
            return PatchParser(bytes: bytes, range: range).parse()
        }
    }

    public init(files inputs: [DiffFileInput]) {
        var bytes: [UInt8] = []
        var ranges: [Range<Int>] = []
        for input in inputs {
            let start = bytes.count
            if case let .patch(text) = input.source { bytes.append(contentsOf: text.utf8) }
            ranges.append(start..<bytes.count)
        }
        self.bytes = bytes
        self.files = zip(inputs, ranges).map { input, range in
            PatchParser(bytes: bytes, range: range).parse(input: input)
        }
    }

    /// Returns nil for ranges outside this document.
    public func text(in range: Range<Int>) -> String? {
        guard range.lowerBound >= 0, range.upperBound <= bytes.count else { return nil }
        return String(bytes: bytes[range], encoding: .utf8)
    }
}

struct PatchLines {
    let bytes: [UInt8]
    let ranges: [Range<Int>]
    /// Judged from the first line, which is always a file or hunk header. A CR in
    /// an LF-transport patch belongs to the source line and is kept as content.
    private let crlfTransport: Bool

    init(bytes: [UInt8], range: Range<Int>) {
        self.bytes = bytes
        var ranges: [Range<Int>] = []
        var start = range.lowerBound
        for index in range where bytes[index] == 10 {
            ranges.append(start..<(index + 1))
            start = index + 1
        }
        if start < range.upperBound { ranges.append(start..<range.upperBound) }
        self.ranges = ranges
        self.crlfTransport = ranges.first.map { bytes[$0].suffix(2).elementsEqual([13, 10]) } ?? false
    }

    func content(_ index: Int) -> Range<Int> {
        let range = ranges[index]
        var end = range.upperBound
        if end > range.lowerBound, bytes[end - 1] == 10 {
            end -= 1
            if crlfTransport, end > range.lowerBound, bytes[end - 1] == 13 { end -= 1 }
        }
        return range.lowerBound..<end
    }

    /// The line for syntax matching, never including its terminator.
    func text(_ index: Int) -> String {
        var line = bytes[content(index)]
        if ranges[index].last == 10, line.last == 13 { line = line.dropLast() }
        return String(decoding: line, as: UTF8.self)
    }
}
