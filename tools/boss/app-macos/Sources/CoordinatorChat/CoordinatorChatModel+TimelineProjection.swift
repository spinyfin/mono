import Foundation

extension CoordinatorChatModel {
    // MARK: - Session Rollover & Cross-Session Timeline Projection

    func archiveCurrentLiveGenerationBeforeRollover(into newGeneration: String) {
        guard let oldGeneration = generation, !oldGeneration.isEmpty, oldGeneration != newGeneration else {
            return
        }
        // Item seqs restart with the generation; a turn cannot span one.
        optimisticStreamingTurn = nil
        let oldSessionId = "gen:\(oldGeneration)"
        let liveToArchive = items.filter { item in
            if case .usage = item.kind { return false }
            if case let .message(message) = item.kind, message.hiddenFromChat { return false }
            return true
        }
        if !liveToArchive.isEmpty {
            if sessionOrderById[oldSessionId] == nil {
                sessionOrderById[oldSessionId] = nextForwardSessionOrder
                nextForwardSessionOrder += 1
            }
            if sessionDividersById[oldSessionId] == nil {
                let earliestTs = liveToArchive.map(\.tsMs).min() ?? 0
                sessionDividersById[oldSessionId] = CoordinatorChatSessionDivider(
                    sessionId: oldSessionId,
                    driver: Self.inferredDriver(from: connectionState),
                    sourceKind: "chat_generation",
                    startedAtMs: earliestTs,
                    generationId: oldGeneration
                )
                syntheticSessionDividerIds.insert(oldSessionId)
            }
            let archived = liveToArchive.map { item in
                CoordinatorChatHistoricalItem(
                    itemUid: "\(oldSessionId):\(item.id)",
                    sessionId: oldSessionId,
                    // Synthetic rows carry no turn identity; the authoritative
                    // value arrives from WorkDb and must not be clobbered.
                    turnUid: "",
                    compactionBefore: false,
                    createdAtMs: item.tsMs,
                    item: item,
                    itemSeq: item.seq
                )
            }
            // Mark before merging, so the rows archived here do not count as
            // proof that a later refresh has closed the gap.
            if activeFilterThreadID != nil {
                unfilteredHistory.markStale()
            }
            unfilteredHistory.items = Self.mergeHistoricalItems(existing: historyItems, incoming: archived)
            if activeFilterThreadID != nil {
                let matchingArchived = archived.filter { entry in
                    let isPermission: Bool
                    if case .permissionRequest = entry.item.kind {
                        isPermission = true
                    } else {
                        isPermission = false
                    }
                    return itemPassesFilter(entry.itemUid, isPermissionRequest: isPermission)
                }
                if !matchingArchived.isEmpty {
                    filteredHistory.items = Self.mergeHistoricalItems(
                        existing: filteredHistoryItems, incoming: matchingArchived
                    )
                }
            }
        }

        let newSessionId = "gen:\(newGeneration)"
        if sessionOrderById[newSessionId] == nil {
            sessionOrderById[newSessionId] = nextForwardSessionOrder
            nextForwardSessionOrder += 1
        }
        if sessionDividersById[newSessionId] == nil {
            sessionDividersById[newSessionId] = CoordinatorChatSessionDivider(
                sessionId: newSessionId,
                driver: "unknown",
                sourceKind: "chat_generation",
                startedAtMs: UInt64(max(0, Date().timeIntervalSince1970 * 1_000)),
                generationId: newGeneration
            )
            syntheticSessionDividerIds.insert(newSessionId)
        }
    }

    func updateSyntheticLiveDividerDriverIfNeeded(forGeneration gen: String, state: CoordinatorChatConnectionState) {
        guard !gen.isEmpty else { return }
        let sessionId = "gen:\(gen)"
        guard syntheticSessionDividerIds.contains(sessionId),
              var existing = sessionDividersById[sessionId]
        else { return }
        let driver = Self.inferredDriver(from: state)
        if driver != "unknown", existing.driver != driver {
            existing = CoordinatorChatSessionDivider(
                sessionId: existing.sessionId,
                driver: driver,
                sourceKind: existing.sourceKind,
                startedAtMs: existing.startedAtMs,
                endedAtMs: existing.endedAtMs,
                generationId: existing.generationId,
                handoffWriteId: existing.handoffWriteId,
                spawnToken: existing.spawnToken,
                startReason: existing.startReason
            )
            sessionDividersById[sessionId] = existing
        }
    }

    func resolvedLiveSessionDivider(sessionId: String) -> CoordinatorChatSessionDivider {
        if let existing = sessionDividersById[sessionId] {
            return existing
        }
        return CoordinatorChatSessionDivider(
            sessionId: sessionId,
            driver: Self.inferredDriver(from: connectionState),
            sourceKind: "chat_generation",
            startedAtMs: items.first?.tsMs ?? 0,
            generationId: generation
        )
    }

    static func inferredDriver(from state: CoordinatorChatConnectionState) -> String {
        let candidates = [state.agentName, state.model].compactMap { $0?.lowercased() }
        for candidate in candidates {
            if candidate.contains("codex") || candidate.contains("gpt-") || candidate.contains("o3") || candidate.contains("o4") {
                return "codex"
            }
            if candidate.contains("claude") {
                return "claude"
            }
        }
        return "unknown"
    }

    func historicalItemsBySession() -> [String: [CoordinatorChatItem]] {
        if let cachedHistoricalSessionItems { return cachedHistoricalSessionItems }
        var map: [String: [CoordinatorChatItem]] = [:]
        for entry in displayedHistoryItems {
            map[entry.sessionId, default: []].append(entry.item)
        }
        cachedHistoricalSessionItems = map
        return map
    }

    func historicalKnownAgents(forSession sessionId: String) -> [String: CoordinatorChatAgentItem] {
        if let cached = cachedHistoricalKnownAgentsBySession?[sessionId] {
            return cached
        }
        var map: [String: CoordinatorChatAgentItem] = [:]
        for agent in (historicalItemsBySession()[sessionId] ?? []).compactMap(\.agent) {
            map[agent.sessionId] = agent
            if map[agent.name] == nil {
                map[agent.name] = agent
            }
        }
        if cachedHistoricalKnownAgentsBySession == nil {
            cachedHistoricalKnownAgentsBySession = [:]
        }
        cachedHistoricalKnownAgentsBySession?[sessionId] = map
        return map
    }

    func buildTimelineEntries() -> [CoordinatorChatTimelineEntry] {
        let liveSessionId = generation.flatMap { $0.isEmpty ? nil : "gen:\($0)" }
        let liveTranscript = transcriptItems
        let liveItemIds = Set(items.map(\.id))

        var groupedHistory: [String: [CoordinatorChatHistoricalItem]] = [:]
        for entry in displayedHistoryItems {
            if let liveSessionId,
               entry.sessionId == liveSessionId
                   || (generation != nil && sessionDividersById[entry.sessionId]?.generationId == generation),
               hasCompletedInitialFetch || liveItemIds.contains(entry.item.id)
            {
                continue
            }
            groupedHistory[entry.sessionId, default: []].append(entry)
        }

        let orderedHistoricalSessionIds = groupedHistory.keys.sorted { lhs, rhs in
            compareSessions(lhs, rhs, groupedHistory: groupedHistory)
        }

        var result: [CoordinatorChatTimelineEntry] = []
        var previousRenderedSessionId: String?

        for sessionId in orderedHistoricalSessionIds {
            let rawEntries = groupedHistory[sessionId] ?? []
            let sortedEntries = rawEntries.sorted(by: Self.historicalItemOrder)
            let rawItems = sortedEntries.map(\.item)
            let agents = rawItems.compactMap(\.agent)
            let agentIds = Set(agents.map(\.sessionId))
            let visibleItems = rawItems.filter { Self.isTranscriptRoot($0, agentIds: agentIds) }
            let projectedItems = CoordinatorChatTurnSource.transcript(visibleItems, agents: agents)
            guard !projectedItems.isEmpty else { continue }

            let divider = sessionDividersById[sessionId] ?? CoordinatorChatSessionDivider(
                sessionId: sessionId,
                driver: "unknown",
                sourceKind: "chat_generation",
                startedAtMs: sortedEntries.first?.createdAtMs ?? 0,
                generationId: sessionId.hasPrefix("gen:") ? String(sessionId.dropFirst(4)) : nil
            )
            let didEmitSessionDivider: Bool
            if previousRenderedSessionId != nil {
                result.append(.sessionDivider(divider))
                didEmitSessionDivider = true
            } else {
                didEmitSessionDivider = false
            }

            var historicalByItemId: [String: CoordinatorChatHistoricalItem] = [:]
            var compactionTurns = Set<String>()
            for hist in sortedEntries {
                historicalByItemId[hist.item.id] = hist
                if hist.compactionBefore, !hist.turnUid.isEmpty {
                    compactionTurns.insert(hist.turnUid)
                }
            }
            var emittedCompactionTurns = Set<String>()
            var isFirstVisibleInSession = true
            var lastWasCompactionNotice = false

            for item in projectedItems {
                if isFirstVisibleInSession,
                   didEmitSessionDivider,
                   case let .notice(notice) = item.kind,
                   notice.noticeKind == .sessionStarted
                {
                    isFirstVisibleInSession = false
                    continue
                }
                isFirstVisibleInSession = false

                let hist = historicalByItemId[item.id]
                let entryId = hist?.itemUid ?? "\(sessionId):\(item.id)"
                let turnUid = hist?.turnUid

                let needsCompactionDivider: Bool
                if let hist, hist.compactionBefore {
                    needsCompactionDivider = !lastWasCompactionNotice
                    emittedCompactionTurns.insert(hist.turnUid)
                } else if let turnUid, !turnUid.isEmpty, compactionTurns.contains(turnUid), !emittedCompactionTurns.contains(turnUid) {
                    needsCompactionDivider = !lastWasCompactionNotice
                    emittedCompactionTurns.insert(turnUid)
                } else {
                    needsCompactionDivider = false
                }

                if needsCompactionDivider {
                    result.append(.compactionDivider(id: entryId, sessionId: sessionId))
                }

                result.append(.item(CoordinatorChatTimelineItem(
                    id: entryId,
                    sessionId: sessionId,
                    generationId: divider.generationId,
                    item: item,
                    isLive: false
                )))

                if case let .notice(notice) = item.kind, notice.noticeKind == .compaction {
                    lastWasCompactionNotice = true
                } else {
                    lastWasCompactionNotice = false
                }
            }
            previousRenderedSessionId = sessionId
        }

        if let liveSessionId {
            let hasLiveContent: Bool
            if activeFilterThreadID != nil {
                hasLiveContent = liveTranscript.contains { item in
                    let isPermission: Bool
                    if case .permissionRequest = item.kind {
                        isPermission = true
                    } else {
                        isPermission = false
                    }
                    return itemPassesFilter("\(liveSessionId):\(item.id)", isPermissionRequest: isPermission)
                } || visibleStreamingDisplay != nil || !visibleOutgoing.isEmpty
            } else {
                hasLiveContent = !liveTranscript.isEmpty || streamingDisplay != nil || !outgoing.isEmpty || isBackendActive
            }
            let shouldShowLiveDivider = previousRenderedSessionId != nil
                && previousRenderedSessionId != liveSessionId
                && hasLiveContent

            var didEmitLiveDivider = false
            if shouldShowLiveDivider {
                result.append(.sessionDivider(resolvedLiveSessionDivider(sessionId: liveSessionId)))
                didEmitLiveDivider = true
            }

            var isFirstLiveItem = true
            for item in liveTranscript {
                let entryId = "\(liveSessionId):\(item.id)"
                if !itemPassesFilter(entryId) { continue }
                if isFirstLiveItem,
                   didEmitLiveDivider,
                   case let .notice(notice) = item.kind,
                   notice.noticeKind == .sessionStarted
                {
                    isFirstLiveItem = false
                    continue
                }
                isFirstLiveItem = false

                result.append(.item(CoordinatorChatTimelineItem(
                    id: entryId,
                    sessionId: liveSessionId,
                    generationId: generation,
                    item: item,
                    isLive: true
                )))
            }
        } else if !liveTranscript.isEmpty {
            for item in liveTranscript {
                if !itemPassesFilter(item.id) { continue }
                result.append(.item(CoordinatorChatTimelineItem(
                    id: item.id,
                    sessionId: "",
                    generationId: nil,
                    item: item,
                    isLive: true
                )))
            }
        }

        return result
    }
}
