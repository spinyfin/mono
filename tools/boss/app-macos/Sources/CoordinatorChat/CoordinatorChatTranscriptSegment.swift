import Foundation

/// Lays out the cross-session transcript, keeping oversized messages mounted.
///
/// Splits at oversized messages and session dividers, naming historical lazy
/// runs by their last entry (`anchorAtEnd = true`) so prepending older history
/// pages preserves `LazyVStack` identity. Live runs closed by an oversized reply
/// also anchor at the end, measuring the rows reached on scrollback. Live trailing runs use
/// their first entry (`anchorAtEnd = false`) so appending new live messages
/// preserves `LazyVStack` identity.
///
/// Compact automatic engine/peer reports stay in lazy runs unless they exceed
/// the raw 4 KB / 40-newline mounting thresholds. Ordinary 3–4 KB wrapping
/// reports therefore stay virtualized whether collapsed or opened — the wrapped
/// visual-line heuristic that trips at about 2.9 KB would otherwise mount every
/// compact card. Reports that do exceed those raw thresholds occupy their own
/// always-mounted segment so an opened multi-screen body keeps a measured
/// height. Neighbouring short runs stay lazy: opening or closing the report
/// does not change neighbouring segment ids or containers, and collapsed
/// compact cards do not force-mount neighbours.
enum CoordinatorChatTimelineSegment: Identifiable {
    case mounted(CoordinatorChatTimelineEntry)
    case lazy([CoordinatorChatTimelineEntry], anchorAtEnd: Bool)

    /// How an oversized message is split out of the surrounding lazy runs.
    enum OversizedPlacement: Equatable {
        case none
        /// Own mounted segment; a short preceding run is mounted too.
        case withShortNeighbours
        /// Own mounted segment; neighbouring runs stay lazy.
        case isolated
    }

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
    /// moves the message as the reader scrolls. Isolated automatic reports skip
    /// this so collapsed compact cards do not force-mount neighbours. The run
    /// at the tail is always lazy, so rows do not change containers as it grows.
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
        classify: (CoordinatorChatTimelineItem, CoordinatorChatMessageItem) -> OversizedPlacement = { _, message in
            oversizedPlacement(of: message)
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
                // An oversized reply closes a live run just like a historical
                // boundary. Measure its trailing rows so scrolling back from
                // that reply cannot jump over unrealized, estimated slots.
                segments.append(.lazy(run, anchorAtEnd: isHistoricalRun || beforeOversizedMessage))
            }
            run = []
        }

        for entry in entries {
            switch entry {
            case .sessionDivider:
                flushRun(beforeOversizedMessage: false)
                segments.append(.mounted(entry))
            case let .item(timelineItem):
                if case let .message(message) = timelineItem.item.kind {
                    let placement = classify(timelineItem, message)
                    if placement != .none {
                        flushRun(beforeOversizedMessage: placement == .withShortNeighbours)
                        segments.append(.mounted(entry))
                        continue
                    }
                }
                run.append(entry)
            case .compactionDivider:
                run.append(entry)
            }
        }
        flushRun(beforeOversizedMessage: false)
        return segments
    }

    static func isOversizedMessage(_ message: CoordinatorChatMessageItem) -> Bool {
        oversizedPlacement(of: message) != .none
    }

    static func oversizedPlacement(of message: CoordinatorChatMessageItem) -> OversizedPlacement {
        let compactAutomatic = CoordinatorChatLargeMessagePresentation.isAutomaticRole(message.role)
            && CoordinatorChatLargeMessagePresentation(text: message.text, role: message.role).isCompactAutomatic
        if compactAutomatic {
            // Collapsed compact cards are one row, so wrapped visual lines must
            // not isolate ordinary 3–4 KB reports. Isolate only when the raw
            // byte or newline thresholds that mark multi-screen bodies trip;
            // classification is independent of expansion so toggle does not
            // re-segment neighbours.
            guard exceedsRawMountingThresholds(message) else { return .none }
            return .isolated
        }
        guard exceedsMountingThresholds(message) else { return .none }
        return .withShortNeighbours
    }

    private static func exceedsRawMountingThresholds(_ message: CoordinatorChatMessageItem) -> Bool {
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

    private static func exceedsMountingThresholds(_ message: CoordinatorChatMessageItem) -> Bool {
        if exceedsRawMountingThresholds(message) {
            return true
        }
        var visualLines = 0
        var currentLineBytes = 0
        for byte in message.text.utf8 {
            if byte == UInt8(ascii: "\n") {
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
        let placement: CoordinatorChatTimelineSegment.OversizedPlacement
    }

    private var classifications: [String: Classification] = [:]

    func segments(of entries: [CoordinatorChatTimelineEntry]) -> [CoordinatorChatTimelineSegment] {
        var retained: [String: Classification] = [:]
        let result = CoordinatorChatTimelineSegment.segments(of: entries) { entry, message in
            let classification: Classification
            if let cached = self.classifications[entry.id],
               cached.updatedSeq == entry.item.updatedSeq,
               cached.text == message.text,
               cached.role == message.role
            {
                classification = cached
            } else {
                classification = Classification(
                    updatedSeq: entry.item.updatedSeq,
                    text: message.text,
                    role: message.role,
                    placement: CoordinatorChatTimelineSegment.oversizedPlacement(of: message)
                )
            }
            retained[entry.id] = classification
            return classification.placement
        }
        classifications = retained
        return result
    }
}
