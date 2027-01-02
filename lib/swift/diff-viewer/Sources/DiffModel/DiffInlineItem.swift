/// A piece of host content anchored to a line of a diff. The viewer places it
/// below that line; what it shows is up to the host.
public struct DiffInlineItem: Identifiable, Hashable, Sendable {
    /// Stable identity supplied by the host. It survives a new document and a
    /// change of layout mode.
    public let id: String
    /// The line the content follows: `range.last` for a range, otherwise the
    /// single addressed line. Content never moves to a nearby line when this
    /// one is gone.
    public let address: DiffLineAddress
    /// Set when the content belongs to a range. Placement uses `address`, its
    /// last line; the range is kept for the host's own bookkeeping.
    public let range: DiffLineRange?
    /// True when the content follows the file's last drawable row (the notice
    /// when the file has no source lines) instead of a numbered line.
    public let followsFile: Bool

    public init(id: String, address: DiffLineAddress) {
        self.id = id
        self.address = address
        self.range = nil
        self.followsFile = false
    }

    public init(id: String, range: DiffLineRange) {
        self.id = id
        self.address = range.last
        self.range = range
        self.followsFile = false
    }

    /// Content shown below the last drawable row of `file`, or below its
    /// notice when it has no source lines.
    public init(id: String, afterFile file: DiffFileID) {
        self.id = id
        self.address = DiffLineAddress(file: file, side: .new, lineNumber: 0)
        self.range = nil
        self.followsFile = true
    }
}