import Foundation

/// The timeline as drawn: `timelineEntries` with each run of calls folded
/// into one entry.
struct CoordinatorChatDisplayTimeline: Equatable {
    let entries: [CoordinatorChatTimelineEntry]
    /// Row id of every folded member.
    let runIDs: [String: String]
    /// Whether a streaming reply or unsent message followed these entries.
    let tailCovered: Bool

    static func folding(
        _ entries: [CoordinatorChatTimelineEntry],
        tailCovered: Bool,
        previousRunIDs: [String: String]
    ) -> Self {
        let elements = entries.map { entry -> CoordinatorChatToolRunGrouping.Element in
            if case let .item(item) = entry {
                return .init(id: item.id, item: item.item, isLive: item.isLive)
            }
            return .init(id: entry.id, item: nil, isLive: entry.isLive)
        }
        let grouped = CoordinatorChatToolRunGrouping.group(
            elements, tailCovered: tailCovered, previousRunIDs: previousRunIDs
        )
        let folded = grouped.rows.map { row -> CoordinatorChatTimelineEntry in
            switch row {
            case let .source(index):
                return entries[index]
            case let .run(run, representative):
                guard case let .item(source) = entries[representative] else { return entries[representative] }
                return .item(CoordinatorChatTimelineItem(
                    id: run.id,
                    sessionId: source.sessionId,
                    generationId: source.generationId,
                    item: source.item,
                    isLive: source.isLive,
                    toolRun: run
                ))
            }
        }
        return Self(entries: folded, runIDs: grouped.runIDs, tailCovered: tailCovered)
    }
}

extension CoordinatorChatModel {
    var displayTimeline: CoordinatorChatDisplayTimeline {
        let tailCovered = visibleStreamingDisplay != nil || !visibleOutgoing.isEmpty
        if let cachedDisplayTimeline, cachedDisplayTimeline.tailCovered == tailCovered {
            return cachedDisplayTimeline
        }
        let timeline = CoordinatorChatDisplayTimeline.folding(
            timelineEntries, tailCovered: tailCovered, previousRunIDs: toolRunIDs
        )
        toolRunExpansion.revealFoldedOpenMembers(in: timeline.runIDs, previousRunIDs: toolRunIDs)
        // Merged, not replaced: a thread filter shows only some of the calls.
        toolRunIDs.merge(timeline.runIDs) { _, new in new }
        cachedDisplayTimeline = timeline
        return timeline
    }

    /// The row that shows `entryID`: its run's, when the call is folded.
    func displayEntryID(for entryID: String) -> String {
        displayTimeline.runIDs[entryID] ?? entryID
    }

    /// `pendingScrollJump` aimed at a row that exists.
    var displayedScrollJump: CoordinatorChatScrollJump? {
        guard case let .entry(id, alignTop) = pendingScrollJump else { return pendingScrollJump }
        return .entry(id: displayEntryID(for: id), alignTop: alignTop)
    }

    /// A run carries the threads of every call in it.
    func threadBadges(for entry: CoordinatorChatTimelineItem) -> [CoordinatorChatThreadBadge] {
        guard let run = entry.toolRun else { return threadBadges(forItemUid: entry.id) }
        var seen = Set<String>()
        return run.members.flatMap { threadBadges(forItemUid: $0.id) }.filter { seen.insert($0.id).inserted }
    }
}
