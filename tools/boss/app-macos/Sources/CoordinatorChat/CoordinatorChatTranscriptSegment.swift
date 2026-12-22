import Foundation

/// Lays out the cross-session transcript, keeping oversized messages mounted.
///
/// Splits at oversized messages and session dividers, naming historical lazy
/// runs by their last entry (`anchorAtEnd = true`) so prepending older history
/// pages preserves `LazyVStack` identity, and naming live trailing runs by
/// their first entry (`anchorAtEnd = false`) so appending new live messages
/// preserves `LazyVStack` identity.
enum CoordinatorChatTimelineSegment: Identifiable {
    case mounted(CoordinatorChatTimelineEntry)
    case lazy([CoordinatorChatTimelineEntry], anchorAtEnd: Bool)

    /// Messages longer than this many UTF-8 bytes or newline breaks stay
    /// mounted so multi-screen markdown replies do not skew `LazyVStack`
    /// height estimates across short tool-call and turn-boundary rows.
    static let mountedMessageBytes = 4 * 1024
    static let mountedMessageLines = 40

    /// A run this short that ends at an oversized message is mounted too:
    /// virtualizing it saves little, and an estimated height above the message
    /// moves the message as the reader scrolls. The run at the tail is always
    /// lazy, so rows do not change containers as it grows.
    static let mountedRunLimit = 16

    var id: String {
        switch self {
        case let .mounted(entry):
            return "mounted-\(entry.id)"
        case let .lazy(entries, anchorAtEnd):
            let anchor = anchorAtEnd ? entries.last?.id : entries.first?.id
            let prefix = anchorAtEnd ? "lazy-end" : "lazy-start"
            return "\(prefix)-\(anchor ?? "")"
        }
    }

    static func segments(of entries: [CoordinatorChatTimelineEntry]) -> [Self] {
        var segments: [Self] = []
        var run: [CoordinatorChatTimelineEntry] = []

        func flushRun(beforeOversizedMessage: Bool) {
            guard !run.isEmpty else { return }
            let isHistoricalRun = !(run.last?.isLive ?? false)
            if beforeOversizedMessage && run.count <= mountedRunLimit {
                segments += run.map(Self.mounted)
            } else {
                segments.append(.lazy(run, anchorAtEnd: isHistoricalRun))
            }
            run = []
        }

        for entry in entries {
            switch entry {
            case .sessionDivider:
                flushRun(beforeOversizedMessage: false)
                segments.append(.mounted(entry))
            case let .item(timelineItem):
                if case let .message(message) = timelineItem.item.kind,
                   isOversizedMessage(message)
                {
                    flushRun(beforeOversizedMessage: true)
                    segments.append(.mounted(entry))
                } else {
                    run.append(entry)
                }
            case .compactionDivider:
                run.append(entry)
            }
        }
        flushRun(beforeOversizedMessage: false)
        return segments
    }

    static func isOversizedMessage(_ message: CoordinatorChatMessageItem) -> Bool {
        if message.text.utf8.count > mountedMessageBytes {
            return true
        }
        var newlines = 0
        for byte in message.text.utf8 where byte == UInt8(ascii: "\n") {
            newlines += 1
            if newlines > mountedMessageLines {
                return true
            }
        }
        return false
    }
}
