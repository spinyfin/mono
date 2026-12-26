import BossClientKit
import BossClientProtocol

/// One row of the chat timeline.
struct ChatRow: Identifiable, Equatable {
    enum Content: Equatable {
        case message(ChatMessageRow)
        case tool(ChatToolRow)
        /// A background subagent.
        case agent(Boss_Client_V1_ChatActivity)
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
    /// Calls made on behalf of this one, such as a subagent's own tools.
    var children: [ChatToolRow] = []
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
    static func liveRows(_ projection: ConversationProjection) -> [ChatRow] {
        let generationID = projection.epochID ?? ""
        var rows = rows(items: projection.items, generationID: generationID, isLive: true)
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

    /// Rows for one generation's items, which must be in `seq` order. A tool
    /// call nests under the earlier call it names as its parent.
    static func rows(
        items: [Boss_Client_V1_ChatItem],
        generationID: String,
        isLive: Bool,
        idPrefix: String = ""
    ) -> [ChatRow] {
        var childrenByParent: [String: [Boss_Client_V1_ChatItem]] = [:]
        var seenCalls: Set<String> = []
        var nested: Set<String> = []
        for item in items {
            guard case .activity(let activity) = item.body, activity.kind == .toolCall else { continue }
            if activity.hasParentItemID, seenCalls.contains(activity.parentItemID) {
                childrenByParent[activity.parentItemID, default: []].append(item)
                nested.insert(item.id)
            }
            if activity.hasToolCallID { seenCalls.insert(activity.toolCallID) }
        }

        func tool(
            _ item: Boss_Client_V1_ChatItem, _ activity: Boss_Client_V1_ChatActivity, ancestors: Set<String>
        ) -> ChatToolRow {
            var row = ChatToolRow(id: idPrefix + item.id, activity: activity)
            guard activity.hasToolCallID, !ancestors.contains(activity.toolCallID) else { return row }
            let path = ancestors.union([activity.toolCallID])
            row.children = (childrenByParent[activity.toolCallID] ?? []).compactMap { child in
                guard case .activity(let activity) = child.body else { return nil }
                return tool(child, activity, ancestors: path)
            }
            return row
        }

        return items.compactMap { item in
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
                case .toolCall: content = .tool(tool(item, activity, ancestors: []))
                case .agent: content = .agent(activity)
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
                isLive: isLive,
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
