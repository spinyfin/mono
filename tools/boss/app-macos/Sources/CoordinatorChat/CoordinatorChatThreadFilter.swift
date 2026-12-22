import Foundation

/// How the transcript should land after a thread-filter change.
enum CoordinatorChatScrollJump: Equatable, Sendable {
    case pinToBottom
    case entry(id: String)
}

/// Unfiltered follow intent captured when a thread filter is applied.
struct CoordinatorChatUnfilteredScrollSnapshot: Equatable, Sendable {
    var wasFollowing: Bool
    var anchorEntryID: String?
}

/// Thread-filter projection over perpetual history and the live generation.
///
/// Unfiltered `historyItems` stay loaded while a filter is active so clearing
/// the filter restores the full timeline without another round trip. Filtered
/// pages come from `FetchHistory { thread_id }` into a second store. Live
/// items are matched through `item_threads` (and a short optimistic overlay
/// for the in-flight send) using `gen:<generation>:<item.id>`.
extension CoordinatorChatModel {
    /// Thread id sent on `FetchHistory` while a filter is active.
    var historyFetchThreadId: String? { activeFilterThreadID }

    /// Thread currently driving the timeline filter, when the cache still has it.
    var activeThreadFilter: CoordinatorThreadSummary? {
        guard let id = activeFilterThreadID else { return nil }
        return threads.thread(id: id)
    }

    /// History rows the timeline should render for the current filter.
    var displayedHistoryItems: [CoordinatorChatHistoricalItem] {
        activeFilterThreadID == nil ? historyItems : filteredHistoryItems
    }

    /// Pagination cursor for the timeline currently on screen.
    var displayedHistoryNextCursor: String? {
        activeFilterThreadID == nil ? historyNextCursor : filteredHistoryNextCursor
    }

    /// Durable identity of a live-generation item (`gen:<generation>:<id>`).
    func liveItemUid(forItemId itemId: String) -> String {
        if let generation, !generation.isEmpty {
            return "gen:\(generation):\(itemId)"
        }
        return itemId
    }

    /// Pills for one durable item. Unknown ids are omitted until a summary arrives.
    func threadBadges(forItemUid itemUid: String) -> [CoordinatorChatThreadBadge] {
        guard threads.threadsEnabled else { return [] }
        return threads.threadIds(forItemUid: itemUid).compactMap { id in
            guard let thread = threads.thread(id: id) else { return nil }
            return CoordinatorChatThreadBadge(
                id: thread.id,
                title: thread.title,
                isSelected: thread.id == activeFilterThreadID,
                isArchived: thread.status.isArchived
            )
        }
    }

    /// Whether `itemUid` belongs to the active filter (or there is no filter).
    func itemPassesFilter(_ itemUid: String) -> Bool {
        guard let filter = activeFilterThreadID else { return true }
        if threads.threadIds(forItemUid: itemUid).contains(filter) { return true }
        if optimisticFilterItemUids.contains(itemUid) { return true }
        return false
    }

    /// Live streaming row hidden when it is not tagged to the active filter.
    var visibleStreamingDisplay: CoordinatorChatStreamingDisplay? {
        guard let streamingDisplay else { return nil }
        guard activeFilterThreadID != nil else { return streamingDisplay }
        let uid = liveItemUid(forItemId: streamingDisplay.itemId)
        if itemPassesFilter(uid) || hasInFlightFilteredSend { return streamingDisplay }
        return nil
    }

    /// Outgoing rows stay visible when they were sent under the active filter.
    var visibleOutgoing: [CoordinatorChatOutgoingMessage] {
        guard let filter = activeFilterThreadID else { return outgoing }
        return outgoing.filter { $0.threadId == filter }
    }

    /// Timeline id of a pending permission card outside the active filter.
    var offFilterPendingPermissionEntryID: String? {
        guard activeFilterThreadID != nil else { return nil }
        let liveSessionId = generation.flatMap { $0.isEmpty ? nil : "gen:\($0)" } ?? ""
        for item in items {
            guard case let .permissionRequest(request) = item.kind,
                  request.resolution == .pending
            else { continue }
            let uid = liveSessionId.isEmpty ? item.id : "\(liveSessionId):\(item.id)"
            if !itemPassesFilter(uid) { return uid }
        }
        return nil
    }

    /// Click a pane row or message pill. The same thread a second time clears
    /// the filter. Off-product switches are handled in `setSelectedProduct`.
    func selectThreadFilter(
        _ threadId: String,
        unfilteredFollowing: Bool = true,
        unfilteredAnchorEntryID: String? = nil
    ) {
        guard threads.threadsEnabled else { return }
        let trimmed = threadId.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        if activeFilterThreadID == trimmed {
            clearThreadFilter()
            return
        }
        if activeFilterThreadID == nil {
            unfilteredScrollSnapshot = CoordinatorChatUnfilteredScrollSnapshot(
                wasFollowing: unfilteredFollowing,
                anchorEntryID: unfilteredAnchorEntryID ?? lastUnfilteredItemEntryID
            )
        }
        activeFilterThreadID = trimmed
        if let thread = threads.thread(id: trimmed) {
            threads.markSeen(thread)
        }
        resetFilteredHistoryStore()
        supersedePendingHistoryFetch()
        invalidateThreadFilterCaches()
        pendingScrollJump = .pinToBottom
        bumpScrollVersion()
        _ = requestInitialHistoryIfNeeded(force: true)
    }

    /// Restore the unfiltered timeline. `jumpToEntryID` wins over the saved
    /// unfiltered anchor ("Show in full chat", off-filter permission).
    func clearThreadFilter(jumpToEntryID: String? = nil) {
        guard activeFilterThreadID != nil else {
            if let jumpToEntryID {
                pendingScrollJump = .entry(id: jumpToEntryID)
            }
            return
        }
        activeFilterThreadID = nil
        optimisticFilterItemUids.removeAll()
        invalidateThreadFilterCaches()
        if let jumpToEntryID {
            pendingScrollJump = .entry(id: jumpToEntryID)
        } else if let snapshot = unfilteredScrollSnapshot {
            pendingScrollJump = snapshot.wasFollowing
                ? .pinToBottom
                : snapshot.anchorEntryID.map { .entry(id: $0) }
        }
        unfilteredScrollSnapshot = nil
        bumpScrollVersion()
    }

    /// Clear the filter and land on `itemUid` in the full timeline.
    func showInFullChat(itemUid: String) {
        clearThreadFilter(jumpToEntryID: itemUid)
    }

    /// Jump to the pending permission card that the filter is hiding.
    func showOffFilterPermission() {
        guard let id = offFilterPendingPermissionEntryID else { return }
        showInFullChat(itemUid: id)
    }

    func consumeScrollJump() {
        pendingScrollJump = nil
    }

    /// Product chooser: keep the filter only when the thread belongs to the
    /// newly selected product.
    func applyProductSwitchToThreadFilter(productId: String?) {
        guard let filter = activeFilterThreadID else { return }
        if let productId,
           let thread = threads.thread(id: filter),
           thread.belongs(toProduct: productId)
        {
            return
        }
        clearThreadFilter()
    }

    /// Kill switch off drops the filter and hides badges.
    func clearThreadFilterIfDisabled() {
        if !threads.threadsEnabled {
            clearThreadFilter()
        }
    }

    /// Locally tag an echoed operator message so it cannot vanish from the
    /// filter before `item_threads` arrives.
    func noteOptimisticFilterTag(for item: CoordinatorChatItem) {
        guard let filter = activeFilterThreadID else { return }
        let uid = liveItemUid(forItemId: item.id)
        if case let .message(message) = item.kind,
           message.role == .operator,
           let clientId = message.clientMessageId,
           outgoing.contains(where: { $0.clientMessageId == clientId && $0.threadId == filter })
        {
            optimisticFilterItemUids.insert(uid)
        }
        if hasInFlightFilteredSend {
            optimisticFilterItemUids.insert(uid)
        }
    }

    func markSeenIfViewingFilteredThread() {
        guard let thread = activeThreadFilter, thread.hasUnreadReport else { return }
        threads.markSeen(thread)
    }

    func invalidateThreadFilterCaches() {
        invalidateTimelineProjectionCaches()
        threadTagRevision &+= 1
    }

    /// Off-filter live rows must not move the viewport.
    func shouldBumpScrollVersion(forItemUid itemUid: String) -> Bool {
        itemPassesFilter(itemUid)
    }

    var hasInFlightFilteredSend: Bool {
        guard let filter = activeFilterThreadID else { return false }
        return outgoing.contains { $0.threadId == filter }
    }
}

extension CoordinatorChatModel {
    private var lastUnfilteredItemEntryID: String? {
        timelineEntries.last { entry in
            if case .item = entry { return true }
            return false
        }?.id
    }

    func resetFilteredHistoryStore() {
        filteredHistoryItems = []
        filteredHistoryNextCursor = nil
        hasCompletedInitialFilteredHistoryFetch = false
    }
}
