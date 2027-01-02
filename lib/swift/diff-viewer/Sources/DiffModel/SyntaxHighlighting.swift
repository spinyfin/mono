import Foundation

/// Semantic colours resolved by the host's theme, independent of appearance.
public enum SyntaxColor: UInt8, Sendable {
    case plain, comment, keyword, string, number, type, function, variable
    case constant, property, punctuation, operatorSymbol, tag, heading, emphasis, strong, link
}

/// A nonempty, line-relative UTF-8 range. Like `DiffLine.byteRange`, offsets
/// exclude the patch prefix and line terminator. Spans never overlap.
public struct SyntaxSpan: Sendable, Equatable {
    public let start: UInt32
    public let length: UInt32
    public let color: SyntaxColor

    public init(start: UInt32, length: UInt32, color: SyntaxColor) {
        self.start = start
        self.length = length
        self.color = color
    }
}

/// Flat storage avoids an allocation per source line. Plain text has no spans.
public struct FileSyntaxHighlights: Sendable, Equatable {
    public let spans: [SyntaxSpan]
    /// One start per line, followed by an end sentinel.
    public let lineOffsets: [Int]
    /// Per-line UTF-8 byte offset where wrapped continuation lines align, or
    /// `-1` when the line must stay on one visual line. Empty when prose wrap
    /// analysis was not performed (for example hunk-only highlights or Markdown
    /// files, which wrap whole lines by extension).
    public let wrapOffsets: [Int32]
    public var context: SyntaxContext?

    public init(spans: [SyntaxSpan], lineOffsets: [Int], wrapOffsets: [Int32] = []) {
        precondition(lineOffsets.first == 0 && lineOffsets.last == spans.count)
        precondition(zip(lineOffsets, lineOffsets.dropFirst()).allSatisfy { $0 <= $1 })
        precondition(wrapOffsets.isEmpty || wrapOffsets.count == lineOffsets.count - 1)
        self.spans = spans
        self.lineOffsets = lineOffsets
        self.wrapOffsets = wrapOffsets
    }

    public var lineCount: Int { lineOffsets.count - 1 }

    public subscript(lineNumber: Int) -> ArraySlice<SyntaxSpan> {
        guard lineNumber > 0, lineNumber <= lineCount else { return [] }
        return spans[lineOffsets[lineNumber - 1]..<lineOffsets[lineNumber]]
    }

    /// UTF-8 byte offset on `lineNumber` (1-based) where wrapped continuation
    /// lines align, or nil when the line must stay on one visual line.
    public func wrapOffset(at lineNumber: Int) -> Int? {
        guard !wrapOffsets.isEmpty, lineNumber > 0, lineNumber <= wrapOffsets.count else { return nil }
        let value = wrapOffsets[lineNumber - 1]
        return value >= 0 ? Int(value) : nil
    }

    /// True when at least one line in the file is eligible for prose wrapping.
    public var hasWrappableLine: Bool {
        wrapOffsets.contains { $0 >= 0 }
    }

    /// Allocated array storage plus a conservative allowance for an entry's
    /// key, dictionary/LRU bookkeeping and allocation headers.
    public var cacheByteCost: Int {
        spans.capacity * MemoryLayout<SyntaxSpan>.stride
            + lineOffsets.capacity * MemoryLayout<Int>.stride
            + wrapOffsets.capacity * MemoryLayout<Int32>.stride + (context?.cacheByteCost ?? 0) + 256
    }
}

public enum SyntaxSideStatus: Sendable, Equatable {
    case highlighted, missing, tooLarge, invalidUTF8, unsupportedLanguage, unavailable
    case mismatch(lineNumber: Int)
}

public struct DiffSyntaxHighlights: Sendable {
    /// Deleted lines use old addresses; added and context lines use new ones.
    public let lines: [DiffLineAddress: [SyntaxSpan]]
    public let oldStatus: SyntaxSideStatus
    public let newStatus: SyntaxSideStatus
    /// Whole-file colour, used for unchanged lines revealed outside the hunks.
    public let oldFile: FileSyntaxHighlights?
    public let newFile: FileSyntaxHighlights?

    public init(lines: [DiffLineAddress: [SyntaxSpan]], oldStatus: SyntaxSideStatus, newStatus: SyntaxSideStatus,
                oldFile: FileSyntaxHighlights? = nil, newFile: FileSyntaxHighlights? = nil) {
        self.lines = lines
        self.oldStatus = oldStatus
        self.newStatus = newStatus
        self.oldFile = oldFile
        self.newFile = newFile
    }
}

/// Full contents are optional on each side. A rejected side produces no colour;
/// callers can use its status to report rejection or choose a fallback.
public protocol SyntaxHighlighting: Sendable {
    func highlights(document: DiffDocument, file: DiffFileID, oldContents: Data?,
                    newContents: Data?, language: String) async throws -> DiffSyntaxHighlights

    /// As above, but a caller that will not choose context from syntax passes
    /// `includingContext: false` so the highlighter can skip collecting it.
    func highlights(document: DiffDocument, file: DiffFileID, oldContents: Data?, newContents: Data?,
                    language: String, includingContext: Bool) async throws -> DiffSyntaxHighlights
}

extension SyntaxHighlighting {
    public func highlights(document: DiffDocument, file: DiffFileID, oldContents: Data?, newContents: Data?,
                           language: String, includingContext: Bool) async throws -> DiffSyntaxHighlights {
        try await highlights(document: document, file: file, oldContents: oldContents,
                             newContents: newContents, language: language)
    }
}
