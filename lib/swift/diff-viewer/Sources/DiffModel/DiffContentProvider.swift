import Foundation

/// Which sides of a file a viewer asks its host for.
public enum DiffSides: Sendable, Hashable {
    /// The base of a patch; the new side is derived from it.
    case old
    /// Both sides of a file whose diff has to be computed.
    case both
}

/// Complete UTF-8 contents of a file. A side that is missing, or that was not
/// asked for, is nil.
public struct DiffFileContents: Sendable, Equatable {
    public let old: Data?
    public let new: Data?

    public init(old: Data? = nil, new: Data? = nil) {
        self.old = old
        self.new = new
    }
}

/// Supplies file contents the host has and the document lacks. A viewer asks
/// once per document, and only for files near the viewport.
public protocol DiffContentProvider: Sendable {
    /// Asked for the old side of a file with a patch, and for both sides when
    /// the diff must be computed. Throw when the contents cannot be had; limit
    /// concurrent work and retry here, and honour cancellation.
    func contents(for file: DiffFileID, needing sides: DiffSides) async throws -> DiffFileContents

    /// The files currently near the viewport, nearest first. Hosts use this to
    /// rank and drop work that has scrolled away.
    func prefer(_ files: [DiffFileID])

    /// The view that asked for contents is gone. Hosts cancel in-flight work
    /// for this surface.
    func cancel()
}

extension DiffContentProvider {
    public func prefer(_ files: [DiffFileID]) { _ = files }
    public func cancel() {}
}
