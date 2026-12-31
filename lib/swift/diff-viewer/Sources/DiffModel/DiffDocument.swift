import Foundation

/// Immutable snapshot. Construct off the main thread for large patches.
public struct DiffDocument: Sendable {
    /// Tells one snapshot from another; copies of a snapshot share it.
    package let snapshotID = UUID()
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
        var files: [DiffFile] = []
        files.reserveCapacity(inputs.count)
        for input in inputs {
            switch input.source {
            case let .patch(text):
                let start = bytes.count
                bytes.append(contentsOf: text.utf8)
                let range = start..<bytes.count
                files.append(PatchParser(bytes: bytes, range: range).parse(input: input))
            case let .patchWithBase(text, base):
                let start = bytes.count
                bytes.append(contentsOf: text.utf8)
                let range = start..<bytes.count
                let parsed = PatchParser(bytes: bytes, range: range).parse(input: input)
                files.append(Self.attachBase(base, to: parsed, bytes: &bytes))
            case let .contents(old, new):
                files.append(LineDiff.buildFile(input: input, old: old, new: new, bytes: &bytes))
            case .unavailable:
                let range = bytes.count..<bytes.count
                files.append(PatchParser(bytes: bytes, range: range).parse(input: input))
            }
        }
        self.bytes = bytes
        self.files = files
    }

    private init(bytes: [UInt8], files: [DiffFile]) {
        self.bytes = bytes
        self.files = files
    }

    /// A new snapshot of one file, sharing these bytes. Looking a file up by ID
    /// in it cannot find another file of the same name.
    package func isolating(file index: Int) -> DiffDocument {
        DiffDocument(bytes: bytes, files: [files[index]])
    }

    /// Returns nil for ranges outside this document.
    public func text(in range: Range<Int>) -> String? {
        guard range.lowerBound >= 0, range.upperBound <= bytes.count else { return nil }
        return String(bytes: bytes[range], encoding: .utf8)
    }

    /// Complete UTF-8 bytes for one side of a file, when available and verified.
    public func fullContent(for file: DiffFile, side: DiffSide) -> Data? {
        let backing = side == .old ? file.oldContentBacking : file.newContentBacking
        switch backing {
        case .none:
            return nil
        case let .byteRange(range):
            guard range.lowerBound >= 0, range.upperBound <= bytes.count else { return nil }
            return Data(bytes[range])
        case .patchLines:
            return PatchApplier.assembleFromPatchLines(file: file, documentBytes: bytes)
        }
    }

    /// Complete UTF-8 text for one side of a file, when available and verified.
    public func fullText(for file: DiffFile, side: DiffSide) -> String? {
        fullContent(for: file, side: side).flatMap { String(data: $0, encoding: .utf8) }
    }

    /// Verifies `base` against every context and deleted line of `file` and derives
    /// the full new side when all lines match.
    public func applyPatch(of file: DiffFile, toBase base: Data) -> DiffBaseApplicationResult {
        PatchApplier.apply(file: file, documentBytes: bytes, base: base)
    }

    /// Projects selected lines without applying a partial patch. Earlier omitted
    /// edits can change line numbers, so applying an excerpt to the original is
    /// not generally possible. Every displayed side is instead checked against
    /// this snapshot's verified complete contents, which the excerpt retains.
    /// Omitted regions are not expandable: they may contain other changes.
    /// Returns nil for missing files, incomplete backing, or changed source text.
    public func excerpt(patch: Data) -> DiffDocument? {
        let selection = DiffDocument(patch: patch)
        guard !selection.files.isEmpty else { return nil }
        var bytes = selection.bytes
        var selected: [DiffFile] = []
        for file in selection.files {
            guard file.error == nil, !file.isBinary,
                  let source = files.first(where: { $0.id == file.id }), source.hasCompleteContents else { return nil }
            let originalLines = source.hunks.flatMap(\.lines)
            for line in file.hunks.flatMap(\.lines) where line.kind != .context {
                guard originalLines.contains(where: {
                    $0.kind == line.kind && $0.oldLineNumber == line.oldLineNumber && $0.newLineNumber == line.newLineNumber
                }) else { return nil }
            }
            var backing: [DiffSide: FullContentBacking] = [:]
            for side in [DiffSide.old, .new] {
                let content = fullContent(for: source, side: side)
                let sourceBytes = Array(content ?? Data())
                let lines = splitFileLines(sourceBytes, in: 0..<sourceBytes.count)
                for line in file.hunks.flatMap(\.lines) {
                    guard let number = side == .old ? line.oldLineNumber : line.newLineNumber else { continue }
                    guard number > 0, number <= lines.count else { return nil }
                    let expected = lines[number - 1]
                    guard line.hasNoFinalNewline == expected.hasNoFinalNewline,
                          sourceBytes[expected.contentRange].elementsEqual(selection.bytes[line.byteRange]) else { return nil }
                }
                if let content {
                    let start = bytes.count
                    bytes.append(contentsOf: content)
                    backing[side] = .byteRange(start..<bytes.count)
                }
            }
            selected.append(DiffFile(id: file.id, status: source.status, oldMode: source.oldMode,
                newMode: source.newMode, isBinary: false, isComputed: source.isComputed, rawByteRange: file.rawByteRange,
                hunks: file.hunks, error: nil, unavailable: nil, baseRejection: nil,
                oldContentBacking: backing[.old] ?? .none, newContentBacking: backing[.new] ?? .none,
                hasCompleteContents: true, isExcerpt: true))
        }
        return DiffDocument(bytes: bytes, files: selected)
    }

    private static func attachBase(_ base: Data, to parsed: DiffFile, bytes: inout [UInt8]) -> DiffFile {
        guard parsed.error == nil, !parsed.isBinary, parsed.unavailable == nil else {
            return parsed
        }
        switch PatchApplier.apply(file: parsed, documentBytes: bytes, base: base) {
        case let .applied(newContent):
            let oldBacking: FullContentBacking
            let newBacking: FullContentBacking
            if parsed.status == .added, parsed.id.oldPath == nil {
                oldBacking = .none
                if let newContent {
                    let start = bytes.count
                    bytes.append(contentsOf: newContent)
                    newBacking = .byteRange(start..<bytes.count)
                } else {
                    newBacking = .none
                }
            } else if let newContent, newContent == base {
                let start = bytes.count
                bytes.append(contentsOf: base)
                let range = start..<bytes.count
                oldBacking = .byteRange(range)
                newBacking = .byteRange(range)
            } else {
                let oldStart = bytes.count
                bytes.append(contentsOf: base)
                oldBacking = .byteRange(oldStart..<bytes.count)
                if let newContent {
                    let newStart = bytes.count
                    bytes.append(contentsOf: newContent)
                    newBacking = .byteRange(newStart..<bytes.count)
                } else {
                    newBacking = .none
                }
            }
            return DiffFile(id: parsed.id, status: parsed.status, oldMode: parsed.oldMode, newMode: parsed.newMode,
                            isBinary: false, isComputed: false, rawByteRange: parsed.rawByteRange, hunks: parsed.hunks,
                            error: nil, unavailable: nil, baseRejection: nil, oldContentBacking: oldBacking,
                            newContentBacking: newBacking, hasCompleteContents: true)
        case let .rejected(reason):
            return DiffFile(id: parsed.id, status: parsed.status, oldMode: parsed.oldMode, newMode: parsed.newMode,
                            isBinary: false, isComputed: false, rawByteRange: parsed.rawByteRange, hunks: parsed.hunks,
                            error: nil, unavailable: nil, baseRejection: reason, oldContentBacking: .none,
                            newContentBacking: .none, hasCompleteContents: false)
        }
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
