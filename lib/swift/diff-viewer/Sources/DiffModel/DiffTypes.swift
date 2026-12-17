import Foundation

public struct DiffFileID: Hashable, Sendable {
    public let oldPath: String?
    public let newPath: String?

    public init(oldPath: String?, newPath: String?) {
        self.oldPath = oldPath
        self.newPath = newPath
    }
}

public enum DiffSide: Sendable, Hashable { case old, new }

public struct DiffLineAddress: Hashable, Sendable {
    public let file: DiffFileID
    public let side: DiffSide
    public let lineNumber: Int

    public init(file: DiffFileID, side: DiffSide, lineNumber: Int) {
        self.file = file
        self.side = side
        self.lineNumber = lineNumber
    }
}

public struct DiffHunkID: Hashable, Sendable {
    public let file: DiffFileID
    public let oldStart: Int
    public let oldCount: Int
    public let newStart: Int
    public let newCount: Int
}

public enum DiffFileStatus: Sendable { case modified, added, deleted, renamed, copied }
public enum DiffLineKind: Sendable { case context, addition, deletion }

public struct DiffLine: Sendable {
    public let kind: DiffLineKind
    /// Content only: excludes the diff prefix and CRLF/LF terminator.
    public let byteRange: Range<Int>
    public let oldLineNumber: Int?
    public let newLineNumber: Int?
    public let hasNoFinalNewline: Bool

    public func address(in file: DiffFileID, side: DiffSide) -> DiffLineAddress? {
        let number = side == .old ? oldLineNumber : newLineNumber
        return number.map { DiffLineAddress(file: file, side: side, lineNumber: $0) }
    }
}

public struct DiffHunk: Sendable {
    public let id: DiffHunkID
    public let headerByteRange: Range<Int>
    public let lines: [DiffLine]
}

/// Why a per-file input carried no patch.
public struct DiffUnavailable: Sendable, Equatable {
    public let message: String
    /// Whether the diff can be computed from both sides of the file instead.
    public let canCompute: Bool
}

public struct DiffFile: Sendable {
    public let id: DiffFileID
    public let status: DiffFileStatus
    public let oldMode: String?
    public let newMode: String?
    public let isBinary: Bool
    /// Includes all input for this file, even when parsing fails.
    public let rawByteRange: Range<Int>
    public let hunks: [DiffHunk]
    /// An error replaces all hunks for this file; subsequent files still parse.
    public let error: String?
    /// Set when no patch was supplied. This is not a parse failure.
    public let unavailable: DiffUnavailable?
}

public enum DiffFileSource: Sendable {
    case patch(String)
    case unavailable(message: String, canCompute: Bool)
}

public struct DiffFileInput: Sendable {
    public let oldPath: String?
    public let newPath: String?
    public let status: DiffFileStatus
    public let source: DiffFileSource

    public init(oldPath: String?, newPath: String?, status: DiffFileStatus, source: DiffFileSource) {
        self.oldPath = oldPath
        self.newPath = newPath
        self.status = status
        self.source = source
    }
}
