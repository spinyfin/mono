import Foundation

/// How the transcript should land after a thread-filter change.
enum CoordinatorChatScrollJump: Equatable, Sendable {
    case pinToBottom
    /// Lands on a row: centred for a navigation jump, or at the top of the
    /// viewport when restoring the reader's place.
    case entry(id: String, alignTop: Bool = false)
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
enum CoordinatorChatFilteredHistoryPlaceholder: Equatable {
    case loading
    case empty
}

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
        return threads.summaries(forItemUid: itemUid).map { thread in
            CoordinatorChatThreadBadge(
                id: thread.id,
                title: thread.title,
                isSelected: thread.id == activeFilterThreadID,
                isArchived: thread.status.isArchived
            )
        }
    }

    /// Whether `itemUid` belongs to the active filter (or there is no filter).
    /// Permission requests are never matched optimistically so an off-filter
    /// approval prompt cannot hide the safety banner.
    func itemPassesFilter(_ itemUid: String, isPermissionRequest: Bool = false) -> Bool {
        guard let filter = activeFilterThreadID else { return true }
        if threads.threadIds(forItemUid: itemUid).contains(filter) { return true }
        if isPermissionRequest { return false }
        if optimisticFilterItemUidsByThread[filter]?.contains(itemUid) == true { return true }
        return false
    }

    /// Live streaming row hidden when it is not tagged to the active filter.
    var visibleStreamingDisplay: CoordinatorChatStreamingDisplay? {
        guard let streamingDisplay else { return nil }
        guard let filter = activeFilterThreadID else { return streamingDisplay }
        let uid = liveItemUid(forItemId: streamingDisplay.itemId)
        let authoritativeTags = threads.threadIds(forItemUid: uid)
        if !authoritativeTags.isEmpty {
            return authoritativeTags.contains(filter) ? streamingDisplay : nil
        }
        if itemPassesFilter(uid) { return streamingDisplay }
        if let turn = optimisticStreamingTurn,
           turn.threadId == filter,
           streamingDisplay.updatedSeq >= turn.afterSeq
        {
            return streamingDisplay
        }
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
        for item in items {
            guard case let .permissionRequest(request) = item.kind,
                  request.resolution == .pending
            else { continue }
            let uid = liveItemUid(forItemId: item.id)
            if !itemPassesFilter(uid, isPermissionRequest: true) { return uid }
        }
        return nil
    }

    /// Click a pane row or message pill. The same thread a second time clears
    /// the filter. Off-product switches are handled in `setSelectedProduct`.
    func selectThreadFilter(
        _ threadId: String,
        unfilteredFollowing: Bool = true,
        unfilteredAnchorEntryID: String? = nil,
        unfilteredSnapshot: CoordinatorChatUnfilteredScrollSnapshot? = nil
    ) {
        guard threads.threadsEnabled else { return }
        let trimmed = threadId.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        if activeFilterThreadID == trimmed {
            clearThreadFilter()
            return
        }
        if activeFilterThreadID == nil {
            self.unfilteredScrollSnapshot = unfilteredSnapshot ?? CoordinatorChatUnfilteredScrollSnapshot(
                wasFollowing: unfilteredFollowing,
                anchorEntryID: unfilteredAnchorEntryID
            )
        }
        seekingFullChatEntryID = nil
        fullChatSeekPagesRemaining = 0
        activeFilterThreadID = trimmed
        resetFilteredHistoryStore()
        supersedePendingHistoryFetch()
        resetHistoryFetchUiState()
        invalidateThreadFilterCaches()
        pendingScrollJump = .pinToBottom
        bumpScrollVersion()
        _ = requestInitialHistoryIfNeeded(force: true)
    }

    /// Carries everything keyed by a merged-away thread over to its survivor,
    /// including the active filter.
    func followMergedThreads(_ mergedIds: [String: String]) {
        guard !mergedIds.isEmpty else { return }
        for (retired, survivor) in mergedIds {
            if let uids = optimisticFilterItemUidsByThread.removeValue(forKey: retired) {
                optimisticFilterItemUidsByThread[survivor, default: []].formUnion(uids)
            }
        }
        if let turn = optimisticStreamingTurn, let survivor = mergedIds[turn.threadId] {
            optimisticStreamingTurn = (threadId: survivor, afterSeq: turn.afterSeq)
        }
        retargetOutgoing(mergedIds)
        guard let survivor = activeFilterThreadID.flatMap({ mergedIds[$0] }) else { return }
        // Not `selectThreadFilter`: the saved unfiltered position stays.
        activeFilterThreadID = survivor
        resetFilteredHistoryStore()
        supersedePendingHistoryFetch()
        resetHistoryFetchUiState()
        invalidateThreadFilterCaches()
        pendingScrollJump = .pinToBottom
        bumpScrollVersion()
        _ = requestInitialHistoryIfNeeded(force: true)
    }

    /// Drops a filter whose thread just left the cache: without a summary there
    /// is no banner to clear it with. `previous` is the filtered thread's id
    /// from before the change, when the cache held it.
    func clearThreadFilterIfRemoved(_ previous: String?) {
        if let previous, previous == activeFilterThreadID, threads.thread(id: previous) == nil {
            clearThreadFilter()
        }
    }

    /// Restore the unfiltered timeline. `jumpToEntryID` wins over the saved
    /// unfiltered anchor ("Show in full chat", off-filter permission).
    func clearThreadFilter(jumpToEntryID: String? = nil) {
        guard activeFilterThreadID != nil else {
            if let jumpToEntryID {
                pendingScrollJump = .entry(id: jumpToEntryID)
                seekFullChatEntry(jumpToEntryID)
            }
            return
        }
        activeFilterThreadID = nil
        optimisticStreamingTurn = nil
        supersedePendingHistoryFetch()
        resetHistoryFetchUiState(resetEmptyHops: true)
        invalidateThreadFilterCaches()
        if let jumpToEntryID {
            pendingScrollJump = .entry(id: jumpToEntryID)
        } else if let snapshot = unfilteredScrollSnapshot {
            pendingScrollJump = snapshot.wasFollowing
                ? .pinToBottom
                : snapshot.anchorEntryID.map { .entry(id: $0, alignTop: true) }
        }
        unfilteredScrollSnapshot = nil
        bumpScrollVersion()
        if !hasCompletedInitialHistoryFetch {
            _ = requestInitialHistoryIfNeeded()
        } else {
            refreshStaleUnfilteredHistory()
        }
        if case let .entry(id, _) = pendingScrollJump {
            seekFullChatEntry(id)
        }
    }

    /// Clear the filter and land on `itemUid` in the full timeline. If the
    /// target exists only in filtered history, keep paging unfiltered history
    /// until the target and its surrounding context are present.
    func showInFullChat(itemUid: String) {
        clearThreadFilter(jumpToEntryID: itemUid)
    }

    /// Open the coordinator conversation at the point a provenance link
    /// records. The link carries JSON with the session, generation, message
    /// and request time; when only the generation is known, land on that
    /// session's divider. With no usable point, show the latest conversation.
    func revealConversation(target: String) {
        guard let data = target.data(using: .utf8),
              let payload = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        else {
            pendingScrollJump = .pinToBottom
            bumpScrollVersion()
            return
        }
        func value(_ key: String) -> String? {
            guard let raw = payload[key] as? String else { return nil }
            let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
            return trimmed.isEmpty ? nil : trimmed
        }
        if let threadId = value("thread_id"), threads.thread(id: threadId) != nil {
            if activeFilterThreadID != threadId {
                selectThreadFilter(threadId, unfilteredSnapshot: followState.captureScrollSnapshot())
            }
            return
        }
        let sessionId = value("session_id")
        let generationId = value("generation_id")
        let messageId = value("message_id")
        if let messageId {
            if let entry = timelineEntries.first(where: { entry in
                guard case let .item(item) = entry, item.item.id == messageId else { return false }
                guard let generationId else { return true }
                return item.generationId == generationId
                    || entry.sessionId == "gen:\(generationId)"
                    || sessionDividersById[entry.sessionId]?.generationId == generationId
            }) {
                showInFullChat(itemUid: entry.id)
                return
            }
            var candidates: [String] = []
            if let generationId { candidates.append("gen:\(generationId):\(messageId)") }
            if let sessionId { candidates.append("\(sessionId):\(messageId)") }
            if let entry = candidates.first(where: canJumpToTimelineEntry) {
                showInFullChat(itemUid: entry)
                return
            }
            if let candidate = candidates.first {
                showInFullChat(itemUid: candidate)
                return
            }
        }
        if let generationId {
            let liveDivider = "session-divider:gen:\(generationId)"
            if canJumpToTimelineEntry(liveDivider) {
                showInFullChat(itemUid: liveDivider)
                return
            }
            if let divider = sessionDividersById.values.first(where: { $0.generationId == generationId }) {
                let dividerId = "session-divider:\(divider.sessionId)"
                if canJumpToTimelineEntry(dividerId) {
                    showInFullChat(itemUid: dividerId)
                    return
                }
            }
            showInFullChat(itemUid: liveDivider)
            return
        }
        if let sessionId {
            let dividerId = "session-divider:\(sessionId)"
            showInFullChat(itemUid: dividerId)
            return
        }
        clearThreadFilter()
        pendingScrollJump = .pinToBottom
        bumpScrollVersion()
    }

    private func seekFullChatEntry(_ entryID: String) {
        guard !canJumpToTimelineEntry(entryID) else {
            seekingFullChatEntryID = nil
            fullChatSeekPagesRemaining = 0
            return
        }
        seekingFullChatEntryID = entryID
        fullChatSeekPagesRemaining = Self.maxFullChatSeekPages
        continueSeekingFullChatEntryIfNeeded()
    }

    func continueSeekingFullChatEntryIfNeeded() {
        guard let target = seekingFullChatEntryID else { return }
        if canJumpToTimelineEntry(target) {
            seekingFullChatEntryID = nil
            fullChatSeekPagesRemaining = 0
            bumpScrollVersion()
            return
        }
        // The fetch in flight may carry the target; look again when it lands.
        if pendingHistoryFetch != nil { return }
        if activeFilterThreadID == nil,
           fullChatSeekPagesRemaining > 0,
           let cursor = historyNextCursor,
           sendHistoryFetch(kind: .olderPage, beforeCursor: cursor, limit: historyPageSize)
        {
            fullChatSeekPagesRemaining -= 1
            return
        }
        abandonFullChatSeek()
    }

    /// Give up on a target that cannot be loaded. The jump is consumed too: a
    /// pending jump to a missing row keeps pausing tail-follow on every update.
    func abandonFullChatSeek() {
        guard let target = seekingFullChatEntryID else { return }
        seekingFullChatEntryID = nil
        fullChatSeekPagesRemaining = 0
        followState.cancelExplicitEntryJump?()
        if case let .entry(id, _) = pendingScrollJump, id == target {
            consumeScrollJump()
        }
    }

    func canJumpToTimelineEntry(_ entryID: String) -> Bool {
        timelineEntries.contains { $0.id == entryID }
    }

    func noteViewportFollowing(_ following: Bool) {
        isViewportFollowing = following
        if following {
            markSeenIfViewingFilteredThread()
        }
    }

    /// Resolve the first durable item entry visible in the viewport.
    func firstVisibleDurableEntryID(in visibleIDs: Set<String>) -> String? {
        guard !visibleIDs.isEmpty else { return nil }
        for entry in timelineEntries {
            guard case .item = entry else { continue }
            if visibleIDs.contains(entry.id) { return entry.id }
        }
        return nil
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

    /// Locally tag an echoed operator message under its originating send's
    /// thread, and the live rows of the turn it started, so none of them vanish
    /// from the filter before `item_threads` arrives. Never tags other operator
    /// messages, queued/failed sends, permissions, or already-tagged items.
    func noteOptimisticFilterTag(for item: CoordinatorChatItem) {
        if case .turnBoundary = item.kind,
           let turn = optimisticStreamingTurn,
           item.seq >= turn.afterSeq
        {
            optimisticStreamingTurn = nil
        }
        if case .permissionRequest = item.kind { return }
        if case let .message(message) = item.kind, message.role == .operator {
            guard let clientId = message.clientMessageId,
                  let matched = outgoing.first(where: { $0.clientMessageId == clientId }),
                  let threadId = matched.threadId
            else { return }
            addOptimisticFilterTag(itemId: item.id, threadId: threadId)
            optimisticStreamingTurn = (threadId: threadId, afterSeq: item.seq)
        } else if let turn = optimisticStreamingTurn, item.seq >= turn.afterSeq {
            addOptimisticFilterTag(itemId: item.id, threadId: turn.threadId)
        }
    }

    private func addOptimisticFilterTag(itemId: String, threadId: String) {
        let uid = liveItemUid(forItemId: itemId)
        // Authoritative tags win, including over a later update of the item.
        guard threads.threadIds(forItemUid: uid).isEmpty else { return }
        if optimisticFilterItemUidsByThread[threadId, default: []].insert(uid).inserted {
            invalidateTimelineProjectionCaches()
        }
    }

    /// Remove optimistic tags once authoritative `item_threads` arrive for them.
    func retireOptimisticFilterTags(for tags: [CoordinatorChatItemThreadTags]) {
        guard !tags.isEmpty else { return }
        for tag in tags {
            for threadId in Array(optimisticFilterItemUidsByThread.keys) {
                if optimisticFilterItemUidsByThread[threadId]?.remove(tag.itemUid) != nil,
                   optimisticFilterItemUidsByThread[threadId]?.isEmpty == true
                {
                    optimisticFilterItemUidsByThread.removeValue(forKey: threadId)
                }
            }
        }
    }

    func notePanelMounted(_ mounted: Bool) {
        isPanelMounted = mounted
        if mounted {
            markSeenIfViewingFilteredThread()
        }
    }

    /// A mounted panel can still be hidden, e.g. behind the Agents view.
    func notePanelSurfaceVisible(_ visible: Bool) {
        isPanelSurfaceVisible = visible
        if visible {
            markSeenIfViewingFilteredThread()
        }
    }

    var isFilteredInitialHistoryPending: Bool {
        activeFilterThreadID != nil && pendingHistoryFetch?.kind == .initial
    }

    /// What to say about a filtered transcript whose history is not on screen.
    var filteredHistoryPlaceholder: CoordinatorChatFilteredHistoryPlaceholder? {
        guard activeFilterThreadID != nil else { return nil }
        if isFilteredInitialHistoryPending { return .loading }
        guard filteredHistory.hasCompletedInitialFetch,
              historyLoadError == nil,
              !isLoadingOlderHistory,
              !hasMoreHistory,
              timelineEntries.isEmpty,
              visibleStreamingDisplay == nil,
              visibleOutgoing.isEmpty
        else { return nil }
        return .empty
    }

    /// Mark the filtered thread's latest report seen only when the user is
    /// actually viewing non-empty, settled content at the bottom.
    func markSeenIfViewingFilteredThread() {
        guard let thread = activeThreadFilter, thread.hasUnreadReport else { return }
        guard isPanelMounted, isPanelSurfaceVisible else { return }
        guard filteredHistory.hasCompletedInitialFetch, !isFilteredInitialHistoryPending else { return }
        guard isViewportFollowing,
              !isLoadingOlderHistory,
              historyLoadError == nil,
              !timelineEntries.isEmpty
        else { return }
        threads.markSeen(thread)
    }

    func invalidateThreadFilterCaches() {
        invalidateTimelineProjectionCaches()
        threadTagRevision &+= 1
    }

    /// Off-filter live rows must not move the viewport.
    func shouldBumpScrollVersion(forItemUid itemUid: String, isPermissionRequest: Bool = false) -> Bool {
        itemPassesFilter(itemUid, isPermissionRequest: isPermissionRequest)
    }
}

extension CoordinatorChatModel {
    static let maxFullChatSeekPages = 20

    func resetFilteredHistoryStore() {
        filteredHistory = CoordinatorChatHistoryStore()
        emptyHistoryPageHops = 0
    }

    func compareSessions(
        _ lhs: String,
        _ rhs: String,
        groupedHistory: [String: [CoordinatorChatHistoricalItem]]
    ) -> Bool {
        let lhsStart = sessionSortTimestamp(lhs, items: groupedHistory[lhs] ?? [])
        let rhsStart = sessionSortTimestamp(rhs, items: groupedHistory[rhs] ?? [])
        if lhsStart != rhsStart, lhsStart > 0, rhsStart > 0 {
            return lhsStart < rhsStart
        }
        let lhsOrder = sessionOrderById[lhs] ?? 0
        let rhsOrder = sessionOrderById[rhs] ?? 0
        if lhsOrder != rhsOrder {
            return lhsOrder < rhsOrder
        }
        if lhsStart != rhsStart {
            return lhsStart < rhsStart
        }
        return lhs < rhs
    }

    func sessionSortTimestamp(_ sessionId: String, items: [CoordinatorChatHistoricalItem]) -> UInt64 {
        let dividerStart = sessionDividersById[sessionId]?.startedAtMs ?? 0
        if dividerStart > 0 { return dividerStart }
        return items.map(\.createdAtMs).filter { $0 > 0 }.min() ?? 0
    }

    static func historicalItemOrder(
        _ lhs: CoordinatorChatHistoricalItem,
        _ rhs: CoordinatorChatHistoricalItem
    ) -> Bool {
        if lhs.itemSeq != rhs.itemSeq { return lhs.itemSeq < rhs.itemSeq }
        if lhs.createdAtMs != rhs.createdAtMs { return lhs.createdAtMs < rhs.createdAtMs }
        return lhs.itemUid < rhs.itemUid
    }

    static func mergeHistoricalItems(
        existing: [CoordinatorChatHistoricalItem],
        incoming: [CoordinatorChatHistoricalItem]
    ) -> [CoordinatorChatHistoricalItem] {
        var byUid: [String: CoordinatorChatHistoricalItem] = Dictionary(
            uniqueKeysWithValues: existing.map { ($0.itemUid, $0) }
        )
        for item in incoming {
            if let old = byUid[item.itemUid] {
                // Prefer the richer/newer payload while preserving compaction flags.
                let merged: CoordinatorChatHistoricalItem
                // Attribution metadata is never lost to a payload that lacks
                // it (for example a client-synthesized rollover archive row),
                // whichever payload wins on `updatedSeq`.
                let compactionBefore = old.compactionBefore || item.compactionBefore
                let turnUid = item.turnUid.isEmpty ? old.turnUid : item.turnUid
                let productIds = item.productIds.isEmpty ? old.productIds : item.productIds
                let primaryProductId = item.primaryProductId ?? old.primaryProductId
                if (item.turnUid.isEmpty && !old.turnUid.isEmpty) || item.item.updatedSeq < old.item.updatedSeq {
                    merged = CoordinatorChatHistoricalItem(
                        itemUid: old.itemUid,
                        sessionId: old.sessionId,
                        turnUid: turnUid,
                        compactionBefore: compactionBefore,
                        createdAtMs: old.createdAtMs > 0 ? old.createdAtMs : item.createdAtMs,
                        item: old.item,
                        itemSeq: old.itemSeq,
                        productIds: productIds,
                        primaryProductId: primaryProductId
                    )
                } else {
                    merged = CoordinatorChatHistoricalItem(
                        itemUid: item.itemUid,
                        sessionId: item.sessionId,
                        turnUid: turnUid,
                        compactionBefore: compactionBefore,
                        createdAtMs: item.createdAtMs,
                        item: item.item,
                        itemSeq: item.itemSeq,
                        productIds: productIds,
                        primaryProductId: primaryProductId
                    )
                }
                byUid[item.itemUid] = merged
            } else {
                byUid[item.itemUid] = item
            }
        }
        return deduplicatedHistorical(Array(byUid.values))
    }

    static func deduplicatedHistorical(
        _ items: [CoordinatorChatHistoricalItem]
    ) -> [CoordinatorChatHistoricalItem] {
        var byUid: [String: CoordinatorChatHistoricalItem] = [:]
        for item in items {
            byUid[item.itemUid] = item
        }
        return byUid.values.sorted { lhs, rhs in
            if lhs.createdAtMs != rhs.createdAtMs { return lhs.createdAtMs < rhs.createdAtMs }
            if lhs.sessionId != rhs.sessionId { return lhs.sessionId < rhs.sessionId }
            if lhs.itemSeq != rhs.itemSeq { return lhs.itemSeq < rhs.itemSeq }
            return lhs.itemUid < rhs.itemUid
        }
    }
}
