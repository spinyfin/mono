import Foundation

public struct DiffFileID: Hashable, Sendable {
    public let oldPath: String?
    public let newPath: String?

    public init(oldPath: String?, newPath: String?) {
        self.oldPath = oldPath
        self.newPath = newPath
    }

    /// Last path component of the side's path, for labels and VoiceOver.
    public func displayName(on side: DiffSide) -> String {
        let path = (side == .old ? oldPath : newPath) ?? newPath ?? oldPath ?? "file"
        guard let slash = path.lastIndex(of: "/") else { return path }
        return String(path[path.index(after: slash)...])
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

/// Outcome of verifying a base file against a parsed file's hunks and deriving the new file.
public enum DiffBaseApplicationResult: Sendable, Equatable {
    /// Every context and deleted line matched the base. `newContent` is nil for a deleted file
    /// with no new path, and the full derived UTF-8 bytes otherwise.
    case applied(newContent: Data?)
    /// The base did not match the patch (or was not valid UTF-8 text).
    case rejected(reason: String)
}

enum FullContentBacking: Sendable {
    case none
    case byteRange(Range<Int>)
    case patchLines
}

public struct DiffFile: Sendable {
    public let id: DiffFileID
    public let status: DiffFileStatus
    public let oldMode: String?
    public let newMode: String?
    public let isBinary: Bool
    /// True when the diff was computed from file contents rather than parsed from a patch.
    public let isComputed: Bool
    /// Includes all raw patch input for this file, even when parsing fails.
    public let rawByteRange: Range<Int>
    public let hunks: [DiffHunk]
    /// An error replaces all hunks for this file; subsequent files still parse.
    public let error: String?
    /// Set when no patch was supplied or file contents were non-text. This is not a parse failure.
    public let unavailable: DiffUnavailable?
    /// Set when a supplied base file failed verification against the patch; hunks stay intact.
    public let baseRejection: String?

    let oldContentBacking: FullContentBacking
    let newContentBacking: FullContentBacking
    /// True when all sides that exist for this file have complete, verified UTF-8 content.
    public let hasCompleteContents: Bool
    /// Selected lines from a verified diff. Omitted regions may contain changes,
    /// so they cannot be expanded as unchanged context.
    public internal(set) var isExcerpt = false

    public func hasFullContent(for side: DiffSide) -> Bool {
        switch side {
        case .old:
            if case .none = oldContentBacking { return false }
            return true
        case .new:
            if case .none = newContentBacking { return false }
            return true
        }
    }
}

public enum DiffFileSource: Sendable {
    case patch(String)
    case patchWithBase(String, base: Data)
    case contents(old: Data?, new: Data?)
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
