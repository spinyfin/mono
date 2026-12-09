import Foundation

/// How the transcript is laid out: oversized messages are children of an eager
/// stack, and the runs of ordinary rows around them are virtualized.
///
/// Textual fills in its text layout after a row first mounts. A `LazyVStack`
/// can evict an oversized row while following that growth, replace its height
/// with an estimate and leave the viewport blank, so those rows stay mounted.
/// Mounting every row instead makes open, streaming and typing latency and
/// memory grow with the length of the history.
enum CoordinatorChatTranscriptSegment: Identifiable {
    case mounted(CoordinatorChatItem)
    case lazy([CoordinatorChatItem])

    /// Messages longer than this many UTF-8 bytes stay mounted. Only message
    /// rows show unbounded text without being expanded by the reader.
    static let mountedMessageBytes = 4 * 1024

    /// A run this short that ends at an oversized message is mounted too:
    /// virtualizing it saves little, and an estimated height above the message
    /// moves the message as the reader scrolls. The run at the tail is always
    /// lazy, so rows do not change containers as it grows.
    static let mountedRunLimit = 16

    /// A run is named for its first item, so appending to it keeps its rows.
    var id: String {
        switch self {
        case let .mounted(item): "mounted-\(item.id)"
        case let .lazy(items): "lazy-\(items.first?.id ?? "")"
        }
    }

    static func segments(of items: [CoordinatorChatItem]) -> [Self] {
        var segments: [Self] = []
        var run: [CoordinatorChatItem] = []
        for item in items {
            if case let .message(message) = item.kind, message.text.utf8.count > mountedMessageBytes {
                if run.count > mountedRunLimit {
                    segments.append(.lazy(run))
                } else {
                    segments += run.map(Self.mounted)
                }
                run = []
                segments.append(.mounted(item))
            } else {
                run.append(item)
            }
        }
        if !run.isEmpty { segments.append(.lazy(run)) }
        return segments
    }
}
