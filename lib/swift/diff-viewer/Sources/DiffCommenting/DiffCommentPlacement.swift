import DiffModel
import Foundation

/// What a diff knows about one line of a place.
public enum DiffCommentLine: Hashable, Sendable {
    /// The line is in the diff with this text.
    case text(String)
    /// The line is known not to be in the diff.
    case absent
    /// The diff cannot tell yet, for example while a file's contents load.
    case unknown
}

/// Whether a place can still be shown on its lines. There is no nearest match:
/// a place whose lines moved or changed is missing until the host supplies a
/// new one.
public enum DiffCommentPlacement: Hashable, Sendable {
    /// Every line is present with the text the place was made against.
    case placed
    /// No line contradicts the place, but at least one cannot be read yet.
    case unknown
    /// A line is gone, or holds different text.
    case missing

    public static func resolve(_ place: DiffCommentPlace,
                               line: (DiffLineAddress) -> DiffCommentLine) -> DiffCommentPlacement {
        let range = place.range
        let expected = place.lines
        guard expected.count == range.lastLine - range.firstLine + 1 else { return .missing }
        var unknown = false
        for (offset, text) in expected.enumerated() {
            let address = DiffLineAddress(file: range.file, side: range.side,
                                          lineNumber: range.firstLine + offset)
            switch line(address) {
            case let .text(found): if found != text { return .missing }
            case .absent: return .missing
            case .unknown: unknown = true
            }
        }
        return unknown ? .unknown : .placed
    }
}
