import BossClientKit
import BossClientProtocol
import Foundation

/// One row of the chat timeline.
struct ChatRow: Identifiable, Equatable {
    enum Content: Equatable {
        case message(ChatMessageRow)
        case tool(ChatToolRow)
        /// A subagent or unloaded agent-work group.
        case agent(ChatAgentRow)
        case notice(Boss_Client_V1_ChatActivity)
        case permission(Boss_Client_V1_PermissionRequest)
        case turnEnded(Boss_Client_V1_TurnBoundary)
        /// Heads the rows of one earlier session.
        case sessionStarted
        /// Something a newer engine sends that this app cannot draw.
        case unsupported
    }

    let id: String
    let timestampMs: UInt64
    /// The generation that owns this row's images and permission request.
    let generationID: String
    /// `false` for rows read back from history, which cannot be acted on.
    let isLive: Bool
    let content: Content
}

struct ChatMessageRow: Equatable {
    let role: Boss_Client_V1_MessageRole
    let text: String
    var sender = ""
    var images: [Boss_Client_V1_ChatImage] = []
    var isStreaming = false
    let largeMessage: ChatLargeMessage?

    init(
        role: Boss_Client_V1_MessageRole, text: String, sender: String = "",
        images: [Boss_Client_V1_ChatImage] = [], isStreaming: Bool = false
    ) {
        self.role = role
        self.text = text
        self.sender = sender
        self.images = images
        self.isStreaming = isStreaming
        self.largeMessage = ChatLargeMessage(role: role, text: text)
    }

    var author: String {
        switch role {
        case .user: "You"
        case .coordinator: "Coordinator"
        case .engine: "Engine"
        case .peer: sender.isEmpty ? "Another agent" : sender
        case .unspecified, .UNRECOGNIZED: "Unknown sender"
        }
    }
}

struct ChatToolRow: Identifiable, Equatable {
    let id: String
    let activity: Boss_Client_V1_ChatActivity
    var updatedSeq: UInt64 = 0
    /// Calls made on behalf of this one, such as a subagent's own tools.
    var children: [ChatToolRow] = []

    var descendantCount: Int {
        children.reduce(0) { $0 + 1 + $1.descendantCount }
    }
}

enum ChatAgentLaunchMode: Equatable, Sendable {
    case foreground, background, unknown, unspecified

    init(_ activity: Boss_Client_V1_ChatActivity) {
        guard activity.hasLaunchMode else {
            self = .unspecified
            return
        }
        switch activity.launchMode {
        case .foreground: self = .foreground
        case .background: self = .background
        case .unknown: self = .unknown
        case .unspecified, .UNRECOGNIZED: self = .unspecified
        }
    }
}

struct ChatAgentRow: Identifiable, Equatable {
    enum Child: Identifiable, Equatable {
        case tool(ChatToolRow)
        case agent(ChatAgentRow)

        var id: String {
            switch self {
            case .tool(let tool): "tool/\(tool.id)"
            case .agent(let agent): "agent/\(agent.id)"
            }
        }
    }

    let id: String
    let activity: Boss_Client_V1_ChatActivity
    let sessionID: String?
    let status: ChatActivityStatus
    let launchMode: ChatAgentLaunchMode
    let startedTsMs: UInt64
    let endedTsMs: UInt64?
    let durationMs: UInt64?
    /// True when this row groups tool calls whose agent item is not loaded.
    var isUnloadedPlaceholder = false
    var children: [Child] = []

    var displayName: String {
        if isUnloadedPlaceholder { return "Agent work" }
        return activity.title.isEmpty ? "Subagent" : activity.title
    }

    /// Mirrors Mac's `CoordinatorChatAgentItem.modeLabel`.
    var modeLabel: String? {
        if isUnloadedPlaceholder { return nil }
        return switch launchMode {
        case .foreground: "Foreground agent"
        case .background: status == .running ? "Running in the background" : "Background agent"
        case .unknown, .unspecified: nil
        }
    }

    var toolCallCount: Int {
        children.reduce(0) { count, child in
            switch child {
            case .tool(let tool): count + 1 + tool.descendantCount
            case .agent(let nested): count + nested.toolCallCount
            }
        }
    }

    /// "<title> · <status>" for the most recently updated tool call in this
    /// agent's descendants, mirroring Mac's `latestToolTitle`.
    var latestToolActivity: String? {
        var latest: (seq: UInt64, title: String, status: String)?
        func walk(_ child: Child) {
            switch child {
            case .tool(let tool):
                let name = tool.activity.title.isEmpty ? "Tool call" : tool.activity.title
                let status = ChatActivityStatus(tool.activity.status).label
                if latest == nil || tool.updatedSeq >= latest!.seq {
                    latest = (tool.updatedSeq, name, status)
                }
                for grand in tool.children { walk(.tool(grand)) }
            case .agent(let nested):
                for grand in nested.children { walk(grand) }
            }
        }
        for child in children { walk(child) }
        guard let latest else { return nil }
        return "\(latest.title) · \(latest.status)"
    }

    var latestActivity: String? {
        if !activity.text.isEmpty { return activity.text }
        return latestToolActivity
    }

    func elapsedSeconds(now: Date) -> UInt64? {
        if let durationMs { return durationMs / 1_000 }
        if let endedTsMs, startedTsMs > 0 {
            return UInt64(max(0, Double(endedTsMs) / 1_000 - Double(startedTsMs) / 1_000))
        }
        if status == .running, startedTsMs > 0 {
            return UInt64(max(0, now.timeIntervalSince1970 - Double(startedTsMs) / 1_000))
        }
        return nil
    }

    /// "running · 8m 4s · 3 tool calls" (Mac rule: omit count when zero).
    func statusText(now: Date) -> String {
        var parts: [String] = []
        if !isUnloadedPlaceholder {
            parts.append(status.rawLabel)
            if let seconds = elapsedSeconds(now: now) {
                parts.append(ChatBackgroundAgentEntry.formatDuration(seconds: seconds))
            }
        }
        let count = toolCallCount
        if count > 0 {
            parts.append("\(count) tool call\(count == 1 ? "" : "s")")
        }
        return parts.joined(separator: " · ")
    }
}

enum ChatActivityStatus: Equatable {
    case pending, running, completed, failed, stopped, unknown

    /// Reads the tool and subagent status names the engine sends.
    init(_ raw: String) {
        switch raw {
        case "pending": self = .pending
        case "in_progress", "running": self = .running
        case "completed": self = .completed
        case "failed": self = .failed
        case "stopped": self = .stopped
        default: self = .unknown
        }
    }

    var label: String {
        switch self {
        case .pending: "Pending"
        case .running: "Running"
        case .completed: "Done"
        case .failed: "Failed"
        case .stopped: "Stopped"
        case .unknown: "Unknown"
        }
    }

    var rawLabel: String {
        switch self {
        case .pending: "pending"
        case .running: "running"
        case .completed: "completed"
        case .failed: "failed"
        case .stopped: "stopped"
        case .unknown: "unknown"
        }
    }
}

/// What a notice row is about, carried in the activity's `title`.
enum ChatNoticeKind: Equatable {
    case sessionStarted, compaction, error, loginRequired, other

    /// Reads the notice kind names the engine sends.
    init(_ raw: String) {
        switch raw {
        case "session_started": self = .sessionStarted
        case "compaction": self = .compaction
        case "error": self = .error
        case "login_required": self = .loginRequired
        default: self = .other
        }
    }

    var heading: String {
        switch self {
        case .sessionStarted: "Session started"
        case .compaction: "Context compacted"
        case .error: "Error"
        case .loginRequired: "Sign-in needed on the Mac"
        case .other: "Notice"
        }
    }

    var isProblem: Bool {
        self == .error || self == .loginRequired
    }
}

enum ChatTimeline {
    /// The live conversation, including the reply that is still streaming.
    static func liveRows(_ projection: ConversationProjection, historyItems: [Boss_Client_V1_ChatItem] = []) -> [ChatRow] {
        let generationID = projection.epochID ?? ""
        var merged = Dictionary(historyItems.map { ($0.id, $0) }, uniquingKeysWith: { _, newer in newer })
        for item in projection.items { merged[item.id] = item }
        let items = merged.values.sorted { ($0.seq, $0.timestampMs, $0.id) < ($1.seq, $1.timestampMs, $1.id) }
        var rows = rows(items: items, generationID: generationID, isLive: true,
                        liveItemIDs: Set(projection.items.map(\.id)))
        if let streaming = projection.inProgress,
            !projection.items.contains(where: { $0.id == streaming.itemID })
        {
            rows.append(
                ChatRow(
                    id: streaming.itemID,
                    timestampMs: 0,
                    generationID: generationID,
                    isLive: true,
                    content: .message(
                        ChatMessageRow(role: streaming.role, text: streaming.text, isStreaming: true))))
        }
        return rows
    }

    /// Rows for one generation's items, which must be in `seq` order.
    ///
    /// Ownership mirrors the Mac: a tool call belongs to `agentSessionID`,
    /// falling back to `parentItemID` when it matches a loaded agent's
    /// `sessionID`; an agent belongs to `parentSessionID`. Calls that arrive
    /// before their agent row still nest under it, and calls whose agent row
    /// is outside the loaded window group under one "Agent work" row.
    /// Permission requests always stay in the main timeline.
    static func rows(
        items: [Boss_Client_V1_ChatItem],
        generationID: String,
        isLive: Bool,
        idPrefix: String = "",
        liveItemIDs: Set<String>? = nil
    ) -> [ChatRow] {
        // Pass 1: collect all loaded agents and tool calls by id so calls
        // arriving before their agent row still nest cleanly.
        var agentBySession: [String: Boss_Client_V1_ChatItem] = [:]
        var toolByCallID: [String: Boss_Client_V1_ChatItem] = [:]
        for item in items {
            guard case .activity(let activity) = item.body else { continue }
            switch activity.kind {
            case .agent:
                if activity.hasSessionID, !activity.sessionID.isEmpty {
                    agentBySession[activity.sessionID] = item
                }
            case .toolCall:
                if activity.hasToolCallID, !activity.toolCallID.isEmpty {
                    toolByCallID[activity.toolCallID] = item
                }
            default:
                break
            }
        }

        // Helper: resolve owning agent session id for any item.
        func explicitAgentSession(of activity: Boss_Client_V1_ChatActivity) -> String? {
            if activity.hasAgentSessionID, !activity.agentSessionID.isEmpty {
                return activity.agentSessionID
            }
            return nil
        }

        func parentToolCall(of activity: Boss_Client_V1_ChatActivity) -> String? {
            if activity.hasParentItemID, !activity.parentItemID.isEmpty {
                return activity.parentItemID
            }
            return nil
        }

        // Guard against cycles in parent_session_id so nothing vanishes.
        func agentParentSession(of item: Boss_Client_V1_ChatItem, activity: Boss_Client_V1_ChatActivity) -> String? {
            guard activity.hasParentSessionID, !activity.parentSessionID.isEmpty else { return nil }
            let target = activity.parentSessionID
            guard agentBySession[target] != nil else { return nil }
            let selfSession = activity.hasSessionID && !activity.sessionID.isEmpty ? activity.sessionID : nil
            if target == selfSession { return nil }
            var current: String? = target
            var visited: Set<String> = selfSession.map { [$0] } ?? []
            while let session = current {
                if !visited.insert(session).inserted { return nil }
                guard let parentItem = agentBySession[session],
                    case .activity(let parentActivity) = parentItem.body,
                    parentActivity.hasParentSessionID, !parentActivity.parentSessionID.isEmpty
                else { break }
                current = parentActivity.parentSessionID
            }
            return target
        }

        // Pass 2: assign children to parent tool calls, loaded agents, or
        // unloaded-agent placeholder groups.
        var toolChildrenByParent: [String: [Boss_Client_V1_ChatItem]] = [:]
        var agentChildrenBySession: [String: [Boss_Client_V1_ChatItem]] = [:]
        var unloadedCallsBySession: [String: [Boss_Client_V1_ChatItem]] = [:]
        var placeholderAnchorByItemID: [String: String] = [:]
        var nested: Set<String> = []

        func hasToolCycle(childCallID: String?, parentCallID: String) -> Bool {
            guard let childCallID else { return false }
            var current: String? = parentCallID
            var visited: Set<String> = [childCallID]
            while let callID = current {
                if !visited.insert(callID).inserted { return true }
                guard let parent = toolByCallID[callID],
                    case .activity(let parentActivity) = parent.body
                else { break }
                current = parentToolCall(of: parentActivity)
            }
            return false
        }

        // Resolve the effective owning agent of a tool call (walking parent
        // tool calls when `agent_session_id` is absent).
        func effectiveToolAgent(for callItem: Boss_Client_V1_ChatItem) -> String? {
            var current: Boss_Client_V1_ChatItem? = callItem
            var visited: Set<String> = []
            while let item = current, visited.insert(item.id).inserted {
                guard case .activity(let activity) = item.body else { break }
                if let explicit = explicitAgentSession(of: activity) { return explicit }
                if let parent = parentToolCall(of: activity) {
                    if agentBySession[parent] != nil { return parent }
                    current = toolByCallID[parent]
                    continue
                }
                break
            }
            return nil
        }

        for item in items {
            guard case .activity(let activity) = item.body else { continue }
            switch activity.kind {
            case .agent:
                if let parentSession = agentParentSession(of: item, activity: activity) {
                    agentChildrenBySession[parentSession, default: []].append(item)
                    nested.insert(item.id)
                }
            case .toolCall:
                let explicitAgent = explicitAgentSession(of: activity)
                let parentCall = parentToolCall(of: activity)
                let childCallID = activity.hasToolCallID && !activity.toolCallID.isEmpty ? activity.toolCallID : nil

                // Nest under a loaded parent tool call when it belongs to the
                // same agent (or both are main-timeline calls).
                if let parentCall,
                    let parentItem = toolByCallID[parentCall],
                    parentItem.id != item.id,
                    !hasToolCycle(childCallID: childCallID, parentCallID: parentCall),
                    (explicitAgent == nil || effectiveToolAgent(for: parentItem) == explicitAgent)
                {
                    toolChildrenByParent[parentCall, default: []].append(item)
                    nested.insert(item.id)
                    continue
                }

                // Otherwise assign to explicit agent session, or legacy
                // parent_item_id fallback when it matches a loaded agent.
                let ownerAgent: String? = if let explicitAgent {
                    explicitAgent
                } else if let parentCall, agentBySession[parentCall] != nil {
                    parentCall
                } else {
                    nil
                }

                guard let ownerAgent else { continue }
                if agentBySession[ownerAgent] != nil {
                    agentChildrenBySession[ownerAgent, default: []].append(item)
                    nested.insert(item.id)
                } else {
                    if unloadedCallsBySession[ownerAgent] == nil {
                        placeholderAnchorByItemID[item.id] = ownerAgent
                    }
                    unloadedCallsBySession[ownerAgent, default: []].append(item)
                    nested.insert(item.id)
                }
            default:
                break
            }
        }

        func buildTool(
            _ item: Boss_Client_V1_ChatItem, _ activity: Boss_Client_V1_ChatActivity, ancestors: Set<String>
        ) -> ChatToolRow {
            var row = ChatToolRow(
                id: idPrefix + item.id,
                activity: activity,
                updatedSeq: item.updatedSeq)
            guard activity.hasToolCallID, !ancestors.contains(activity.toolCallID) else { return row }
            let path = ancestors.union([activity.toolCallID])
            row.children = (toolChildrenByParent[activity.toolCallID] ?? []).compactMap { child in
                guard case .activity(let childActivity) = child.body else { return nil }
                return buildTool(child, childActivity, ancestors: path)
            }
            return row
        }

        func buildAgent(
            _ item: Boss_Client_V1_ChatItem, _ activity: Boss_Client_V1_ChatActivity, ancestors: Set<String>
        ) -> ChatAgentRow {
            let sessionID = activity.hasSessionID && !activity.sessionID.isEmpty ? activity.sessionID : nil
            var row = ChatAgentRow(
                id: idPrefix + item.id,
                activity: activity,
                sessionID: sessionID,
                status: ChatActivityStatus(activity.status),
                launchMode: ChatAgentLaunchMode(activity),
                startedTsMs: item.timestampMs,
                endedTsMs: activity.hasEndedTsMs ? activity.endedTsMs : nil,
                durationMs: activity.hasDurationMs ? activity.durationMs : nil
            )
            guard let sessionID, !ancestors.contains(sessionID) else { return row }
            let path = ancestors.union([sessionID])
            row.children = (agentChildrenBySession[sessionID] ?? []).compactMap { child in
                guard case .activity(let childActivity) = child.body else { return nil }
                switch childActivity.kind {
                case .toolCall:
                    return .tool(buildTool(child, childActivity, ancestors: []))
                case .agent:
                    return .agent(buildAgent(child, childActivity, ancestors: path))
                default:
                    return nil
                }
            }
            return row
        }

        return items.compactMap { item in
            if let unloadedSession = placeholderAnchorByItemID[item.id] {
                let calls = unloadedCallsBySession[unloadedSession] ?? []
                let children: [ChatAgentRow.Child] = calls.compactMap { child in
                    guard case .activity(let childActivity) = child.body else { return nil }
                    return .tool(buildTool(child, childActivity, ancestors: []))
                }
                let placeholder = ChatAgentRow(
                    id: idPrefix + "unloaded-agent/\(unloadedSession)",
                    activity: Boss_Client_V1_ChatActivity(),
                    sessionID: unloadedSession,
                    status: .unknown,
                    launchMode: .unspecified,
                    startedTsMs: item.timestampMs,
                    endedTsMs: nil,
                    durationMs: nil,
                    isUnloadedPlaceholder: true,
                    children: children
                )
                return ChatRow(
                    id: placeholder.id,
                    timestampMs: item.timestampMs,
                    generationID: generationID,
                    isLive: isLive,
                    content: .agent(placeholder))
            }
            guard !nested.contains(item.id) else { return nil }
            let content: ChatRow.Content
            switch item.body {
            case .message(let message):
                content = .message(
                    ChatMessageRow(
                        role: message.role,
                        text: message.text,
                        sender: message.sender,
                        images: message.images))
            case .activity(let activity):
                switch activity.kind {
                case .toolCall: content = .tool(buildTool(item, activity, ancestors: []))
                case .agent: content = .agent(buildAgent(item, activity, ancestors: []))
                case .notice: content = .notice(activity)
                // Not shown on the phone.
                case .thought, .usage: return nil
                case .unspecified, .UNRECOGNIZED: content = .unsupported
                }
            case .permission(let request):
                content = .permission(request)
            case .turnBoundary(let boundary):
                guard turnNote(boundary) != nil else { return nil }
                content = .turnEnded(boundary)
            case nil:
                content = .unsupported
            }
            return ChatRow(
                id: idPrefix + item.id,
                timestampMs: item.timestampMs,
                generationID: generationID,
                isLive: isLive && (liveItemIDs?.contains(item.id) ?? true),
                content: content)
        }
    }

    /// What to say about a finished turn; `nil` when it ended normally.
    static func turnNote(_ boundary: Boss_Client_V1_TurnBoundary) -> (text: String, isError: Bool)? {
        if boundary.hasError, !boundary.error.isEmpty { return (boundary.error, true) }
        let reason = boundary.stopReason
        if ["", "end_turn", "completed"].contains(reason) { return nil }
        return ("Turn ended: \(reason.replacingOccurrences(of: "_", with: " "))", false)
    }
}

/// Earlier sessions, merged from `ListHistory` pages.
struct ChatHistory {
    private struct Session {
        let generationID: String
        var startedAtMs: UInt64
        var items: [String: Boss_Client_V1_ChatItem] = [:]
    }

    private struct ItemKey: Hashable {
        let id: String
        let timestampMs: UInt64
    }

    private var sessions: [String: Session] = [:]
    private(set) var nextPageToken = ""
    private(set) var isExhausted = false

    /// A page holds part of one or more sessions, so items merge by session.
    mutating func merge(_ response: Boss_Client_V1_ListHistoryResponse) {
        for entry in response.entries {
            var session =
                sessions[entry.sessionID]
                ?? Session(generationID: entry.generationID, startedAtMs: entry.startedAtMs)
            for item in entry.items { session.items[item.id] = item }
            sessions[entry.sessionID] = session
        }
        nextPageToken = response.nextPageToken
        isExhausted = response.nextPageToken.isEmpty
    }

    /// Resolve ownership once across both windows of the active generation.
    func rows(including projection: ConversationProjection) -> [ChatRow] {
        let liveRows = ChatTimeline.liveRows(projection)
        guard let generationID = projection.epochID, !generationID.isEmpty,
            let currentID = currentSessionID(for: generationID, liveItems: projection.items),
            let current = sessions[currentID]
        else {
            return rows(excluding: projection.items) + liveRows
        }
        // Merge only the one session that owns the live generation. Items from
        // every other session stay in their own id namespace, so generation-less
        // imported transcripts with reused item ids cannot collide here.
        var earlier = self
        earlier.sessions = sessions.filter { $0.key != currentID }
        let shown = Set(projection.items.map { ItemKey(id: $0.id, timestampMs: $0.timestampMs) })
        let hasHistory = current.items.values.contains {
            !shown.contains(ItemKey(id: $0.id, timestampMs: $0.timestampMs))
        }
        var rows = earlier.rows(excluding: projection.items)
        if hasHistory {
            rows.append(
                ChatRow(
                    id: "session/\(currentID)",
                    timestampMs: current.startedAtMs,
                    generationID: current.generationID,
                    isLive: false,
                    content: .sessionStarted))
        }
        return rows + ChatTimeline.liveRows(projection, historyItems: Array(current.items.values))
    }

    /// The live generation belongs to one session. Imported history has no
    /// generation at all, so it must never be swept into this merge.
    private func currentSessionID(
        for generationID: String, liveItems: [Boss_Client_V1_ChatItem]
    ) -> String? {
        let candidates = sessions.filter { $0.value.generationID == generationID }
        let ordered = candidates.sorted {
            ($0.value.startedAtMs, $0.key) < ($1.value.startedAtMs, $1.key)
        }
        let liveIDs = Set(liveItems.map(\.id))
        return ordered.last { !Set($0.value.items.keys).isDisjoint(with: liveIDs) }?.key
            ?? ordered.last?.key
    }

    /// Oldest session first, without the items `live` already shows.
    func rows(excluding live: [Boss_Client_V1_ChatItem]) -> [ChatRow] {
        let shown = Set(live.map { ItemKey(id: $0.id, timestampMs: $0.timestampMs) })
        let ordered = sessions.sorted {
            ($0.value.startedAtMs, $0.key) < ($1.value.startedAtMs, $1.key)
        }
        return ordered.flatMap { sessionID, session -> [ChatRow] in
            let items = session.items.values
                .filter { !shown.contains(ItemKey(id: $0.id, timestampMs: $0.timestampMs)) }
                .sorted { ($0.seq, $0.timestampMs, $0.id) < ($1.seq, $1.timestampMs, $1.id) }
            let rows = ChatTimeline.rows(
                items: items,
                generationID: session.generationID,
                isLive: false,
                idPrefix: "\(sessionID)/")
            guard !rows.isEmpty else { return [] }
            let divider = ChatRow(
                id: "session/\(sessionID)",
                timestampMs: session.startedAtMs,
                generationID: session.generationID,
                isLive: false,
                content: .sessionStarted)
            return [divider] + rows
        }
    }
}
