import Foundation

/// One durable coordinator chat item projected from perpetual `WorkDb` history.
///
/// Keyed by stable cross-session `itemUid` (`<session_id>:<item_id>`) so
/// scrolling back across restarts, resets, rotations, and driver switches
/// preserves identity independently of `GenerationStore` pruning.
struct CoordinatorChatHistoricalItem: Identifiable, Equatable, Sendable {
    let itemUid: String
    let sessionId: String
    let turnUid: String
    var compactionBefore: Bool = false
    let createdAtMs: UInt64
    let item: CoordinatorChatItem
    let itemSeq: UInt64
    var productIds: [String] = []
    var primaryProductId: String? = nil

    var id: String { itemUid }
}

/// Session-boundary metadata for one session appearing in a history page.
struct CoordinatorChatSessionDivider: Identifiable, Equatable, Sendable {
    let sessionId: String
    let driver: String
    let sourceKind: String
    let startedAtMs: UInt64
    var endedAtMs: UInt64? = nil
    var generationId: String? = nil
    var handoffWriteId: String? = nil
    var spawnToken: String? = nil
    var startReason: String? = nil

    var id: String { sessionId }

    /// Human-readable coordinator driver name, or nil when unknown.
    var driverDisplayLabel: String? {
        let trimmed = driver.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }
        switch trimmed.lowercased() {
        case "claude": return "Claude"
        case "codex": return "Codex"
        case "unknown": return nil
        default: return trimmed.prefix(1).uppercased() + trimmed.dropFirst()
        }
    }

    /// Concise human label for `CoordinatorStartReason` slugs or imported transcripts.
    var startReasonDisplayLabel: String? {
        if let raw = startReason?.trimmingCharacters(in: .whitespacesAndNewlines), !raw.isEmpty {
            switch raw {
            case "first_creation": return "initial session"
            case "session_missing": return "session recovered"
            case "pane_dead": return "restarted after exit"
            case "recreate_operator_reset", "operator_reset", "recreate_operator_reset_without_handoff":
                return "manual reset"
            case "recreate_context_size_rotation", "context_size_rotation",
                 "recreate_context_size_rotation_without_handoff":
                return "context rotation"
            case "recreate_model_mismatch", "model_mismatch", "recreate_model_mismatch_without_handoff":
                return "model switch"
            case "recreate_auto_upgrade", "auto_upgrade", "recreate_auto_upgrade_without_handoff":
                return "auto-upgrade"
            default:
                return raw.replacingOccurrences(of: "_", with: " ")
            }
        }
        switch sourceKind {
        case "claude_transcript", "codex_transcript":
            return "imported transcript"
        default:
            return nil
        }
    }

    /// Concise handoff status phrase, or nil when not recorded.
    var handoffStatusLabel: String? {
        if let raw = startReason, raw.hasSuffix("_without_handoff") {
            return "no handoff"
        }
        if let writeId = handoffWriteId?.trimmingCharacters(in: .whitespacesAndNewlines), !writeId.isEmpty {
            return "handoff saved"
        }
        return nil
    }

    /// Compact one-line divider label, e.g.
    /// `"New coordinator session · Claude · context rotation · handoff saved"`.
    var displayLabel: String {
        var parts = ["New coordinator session"]
        if let driver = driverDisplayLabel { parts.append(driver) }
        if let reason = startReasonDisplayLabel { parts.append(reason) }
        if let handoff = handoffStatusLabel { parts.append(handoff) }
        return parts.joined(separator: " · ")
    }

    /// Extended provenance text for hover tooltips.
    var tooltipDetail: String {
        var lines = [displayLabel]
        if startedAtMs > 0 {
            let date = Date(timeIntervalSince1970: Double(startedAtMs) / 1_000)
            lines.append("Started: \(FriendlyDate.absolute(date))")
        }
        if let writeId = handoffWriteId, !writeId.isEmpty {
            lines.append("Handoff: \(writeId)")
        }
        return lines.joined(separator: "\n")
    }
}

/// One page of durable cross-session conversation history returned by
/// `CoordinatorChatOperation::FetchHistory`.
struct CoordinatorChatHistoryPage: Equatable, Sendable {
    let items: [CoordinatorChatHistoricalItem]
    let sessionDividers: [CoordinatorChatSessionDivider]
    let nextCursor: String?
    /// Thread tags for the items in this page.
    var itemThreads: [CoordinatorChatItemThreadTags] = []

    static let empty = CoordinatorChatHistoryPage(items: [], sessionDividers: [], nextCursor: nil)
}

/// One rendered item in the cross-session coordinator chat timeline.
struct CoordinatorChatTimelineItem: Identifiable, Equatable, Sendable {
    let id: String
    let sessionId: String
    let generationId: String?
    let item: CoordinatorChatItem
    let isLive: Bool
    /// Set in the display timeline when this entry stands for a folded run of
    /// calls; `item` is then the member whose id the run took.
    var toolRun: CoordinatorChatToolRun? = nil
}

/// One row in the cross-session coordinator chat timeline: a session-boundary
/// divider, a synthetic compaction divider (for turns with `compaction_before`
/// and no adjacent compaction notice), or a chat item.
enum CoordinatorChatTimelineEntry: Identifiable, Equatable, Sendable {
    case sessionDivider(CoordinatorChatSessionDivider)
    case compactionDivider(id: String, sessionId: String)
    case item(CoordinatorChatTimelineItem)

    var id: String {
        switch self {
        case let .sessionDivider(divider): "session-divider:\(divider.sessionId)"
        case let .compactionDivider(id, _): "compaction-divider:\(id)"
        case let .item(entry): entry.id
        }
    }

    var isLive: Bool {
        switch self {
        case let .item(entry): entry.isLive
        case .sessionDivider, .compactionDivider: false
        }
    }

    var item: CoordinatorChatItem? {
        if case let .item(entry) = self { return entry.item }
        return nil
    }
}

/// One paginated `FetchHistory` timeline. The unfiltered timeline and the
/// active thread filter each own an instance, so they page identically.
@MainActor
struct CoordinatorChatHistoryStore {
    static let maxRefreshGapHops = 10

    var items: [CoordinatorChatHistoricalItem] = []
    /// Opaque keyset pagination cursor for fetching the next older page.
    var nextCursor: String?
    var hasCompletedInitialFetch = false
    /// Pages fetched while closing a gap left by missed generations.
    private(set) var refreshGapHops = 0
    /// Non-nil while newer rows may be missing from this store. Holds the rows
    /// loaded when it went stale: a refresh has to page back to one of them,
    /// because rows added since can sit on the far side of the gap.
    private(set) var staleOverlapKeys: Set<String>?

    var isStale: Bool { staleOverlapKeys != nil }

    mutating func markStale() {
        // An incomplete initial fetch still loads the newest page itself.
        guard hasCompletedInitialFetch, staleOverlapKeys == nil else { return }
        staleOverlapKeys = Set(items.map(Self.key))
    }

    /// Merges a page. Returns the cursor to continue a latest-page refresh
    /// from, when the page has not yet met loaded history.
    mutating func apply(
        _ page: CoordinatorChatHistoryPage,
        kind: CoordinatorChatModel.HistoryFetchKind?,
        beforeCursor: String?
    ) -> String? {
        let knownKeys = staleOverlapKeys ?? Set(items.map(Self.key))
        let overlapsKnownHistory = page.items.contains { knownKeys.contains(Self.key($0)) }
        let hadCompletedInitialFetch = hasCompletedInitialFetch
        if !page.items.isEmpty {
            items = CoordinatorChatModel.mergeHistoricalItems(existing: items, incoming: page.items)
        }
        hasCompletedInitialFetch = true

        switch kind {
        case .initial, nil:
            nextCursor = page.nextCursor
            staleOverlapKeys = nil
        case .olderPage:
            nextCursor = page.nextCursor == beforeCursor ? nil : page.nextCursor
        case .refreshLatest:
            if !hadCompletedInitialFetch {
                nextCursor = page.nextCursor
            } else if !overlapsKnownHistory, !page.items.isEmpty, let cursor = page.nextCursor {
                // Nothing here is known yet, so generations may have rotated
                // while disconnected: keep paging back until the refresh meets
                // loaded history. If the hop budget runs out, hand the gap
                // cursor to scroll-back so the gap stays reachable.
                if refreshGapHops < Self.maxRefreshGapHops {
                    refreshGapHops += 1
                    return cursor
                }
                handOffRefreshGap(cursor)
                return nil
            }
            refreshGapHops = 0
            staleOverlapKeys = nil
        }
        return nil
    }

    /// Stops chaining a refresh and leaves the rest of the gap to scroll-back.
    mutating func handOffRefreshGap(_ cursor: String) {
        nextCursor = cursor
        refreshGapHops = 0
        staleOverlapKeys = nil
    }

    /// Keeps the missing middle reachable through scroll-back when a chained
    /// refresh is interrupted. A stale store stays stale.
    mutating func preserveInterruptedRefreshGap(_ cursor: String) {
        nextCursor = cursor
        refreshGapHops = 0
    }

    private static func key(_ entry: CoordinatorChatHistoricalItem) -> String {
        "\(entry.sessionId)|\(entry.item.id)"
    }
}
