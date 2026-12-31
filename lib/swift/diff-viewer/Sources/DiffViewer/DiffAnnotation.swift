import DiffModel
import Foundation

/// A name in the source text that a host wants marked. The viewer draws the
/// mark and reports what the user does with it; what it means is the host's.
public struct DiffAnnotation: Hashable, Sendable {
    /// Returned in every event about this mark. The viewer never reads it, and
    /// it need not be unique.
    public let id: String
    /// The line, on one side of one file. A context line has an address on each
    /// side: side by side, the mark appears only in that side's column.
    public let address: DiffLineAddress
    /// UTF-16 code units from the start of the line's text, decoded from UTF-8
    /// and without its `+`, `-` or space prefix or line terminator. The same
    /// units as `String.utf16` and `NSString`.
    ///
    /// The viewer widens a range that splits a character (a surrogate pair, a
    /// combining sequence or a joined emoji) to whole characters, and clips it
    /// to the part of the line that is drawn. A range left empty marks nothing.
    public let range: Range<Int>

    public init(id: String, address: DiffLineAddress, range: Range<Int>) {
        self.id = id
        self.address = address
        self.range = range
    }
}

/// A mark the user is acting on, and where it is.
public struct DiffAnnotationTarget: Equatable, Sendable {
    public let id: String
    public let address: DiffLineAddress
    /// The visible part of the name, in the coordinates of the `DiffNSView` (or
    /// `DiffView`): points from its top left, y growing downwards. A name that
    /// wraps has one rectangle per visual line; this is the one under the
    /// pointer, or else the first one in view.
    public let rect: CGRect

    public init(id: String, address: DiffLineAddress, rect: CGRect) {
        self.id = id
        self.address = address
        self.rect = rect
    }
}

public enum DiffAnnotationTrigger: Equatable, Sendable {
    case pointer, keyboard, accessibility
}

/// Why rectangles reported earlier must no longer be used.
public enum DiffAnnotationDismissal: Equatable, Sendable {
    case scrolled
    case documentChanged
    case modeChanged
    /// Resizing, collapsing, wrapping, type size or anything else that moves rows.
    case geometryChanged
    case annotationsChanged
    /// The user pressed Escape.
    case cancelled
}

public enum DiffAnnotationEvent: Equatable, Sendable {
    case hoverEntered(DiffAnnotationTarget)
    /// The same target as the `hoverEntered` it ends.
    case hoverExited(DiffAnnotationTarget)
    case activated(DiffAnnotationTarget, DiffAnnotationTrigger)
    /// Close anything opened for an earlier event. Sent once after one or more
    /// targets were reported; a hover in progress ends without `hoverExited`.
    case dismissed(DiffAnnotationDismissal)
}
