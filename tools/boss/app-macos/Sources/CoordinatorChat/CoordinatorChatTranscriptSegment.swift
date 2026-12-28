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

    /// Messages longer than this many UTF-8 bytes, newline breaks, or wrapped
    /// visual lines stay mounted so multi-screen markdown replies (including
    /// 3–4 KB prose with few raw newlines) do not skew `LazyVStack` height
    /// estimates across short tool-call and turn-boundary rows.
    static let mountedMessageBytes = 4 * 1024
    static let mountedMessageLines = 40
    static let mountedVisualLines = 48
    private static let assumedBytesPerVisualLine = 60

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

    static func segments(
        of entries: [CoordinatorChatTimelineEntry],
        classify: (CoordinatorChatTimelineItem, CoordinatorChatMessageItem) -> Bool = { _, message in
            isOversizedMessage(message)
        }
    ) -> [Self] {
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
                   classify(timelineItem, message)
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

    static func isOversizedMessage(_ message: CoordinatorChatMessageItem, expanded: Bool = false) -> Bool {
        if !expanded, CoordinatorChatLargeMessagePresentation.isAutomaticRole(message.role),
           CoordinatorChatLargeMessagePresentation(text: message.text, role: message.role).isCompactAutomatic {
            return false
        }
        if message.text.utf8.count > mountedMessageBytes {
            return true
        }
        var newlines = 0
        var visualLines = 0
        var currentLineBytes = 0
        for byte in message.text.utf8 {
            if byte == UInt8(ascii: "\n") {
                newlines += 1
                if newlines > mountedMessageLines {
                    return true
                }
                visualLines += max(1, (currentLineBytes + assumedBytesPerVisualLine - 1) / assumedBytesPerVisualLine)
                if visualLines > mountedVisualLines {
                    return true
                }
                currentLineBytes = 0
            } else if byte != UInt8(ascii: "\r") {
                currentLineBytes += 1
            }
        }
        if currentLineBytes > 0 {
            visualLines += max(1, (currentLineBytes + assumedBytesPerVisualLine - 1) / assumedBytesPerVisualLine)
            if visualLines > mountedVisualLines {
                return true
            }
        }
        return false
    }
}

/// Retains only messages in the current timeline. Session-qualified entry IDs
/// isolate history/live generations; text equality also handles same-seq replays.
final class CoordinatorChatMessageSizeCache {
    private struct Classification {
        let updatedSeq: UInt64
        let text: String
        let role: CoordinatorChatMessageRole
        let expanded: Bool
        let oversized: Bool
    }

    private var classifications: [String: Classification] = [:]

    func segments(
        of entries: [CoordinatorChatTimelineEntry],
        expansionOverrides: [String: Bool] = [:]
    ) -> [CoordinatorChatTimelineSegment] {
        var retained: [String: Classification] = [:]
        let result = CoordinatorChatTimelineSegment.segments(of: entries) { entry, message in
            let expanded = expansionOverrides[entry.id] == true
            let classification: Classification
            if let cached = self.classifications[entry.id],
               cached.updatedSeq == entry.item.updatedSeq,
               cached.text == message.text,
               cached.role == message.role,
               cached.expanded == expanded
            {
                classification = cached
            } else {
                classification = Classification(
                    updatedSeq: entry.item.updatedSeq,
                    text: message.text,
                    role: message.role,
                    expanded: expanded,
                    oversized: CoordinatorChatTimelineSegment.isOversizedMessage(message, expanded: expanded)
                )
            }
            retained[entry.id] = classification
            return classification.oversized
        }
        classifications = retained
        return result
    }
}
