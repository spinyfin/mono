import Foundation

// MARK: - Wire Vocabulary (mirrors `tools/boss/protocol/src/types/coordinator_chat.rs`)

/// Authentication state reported by the coordinator's agent backend.
enum CoordinatorChatAuthState: Equatable, Sendable {
    case unknown
    case authenticated
    case authenticating
    case unauthenticated
    case other

    init(wire: String?) {
        switch wire {
        case "unknown", nil: self = .unknown
        case "authenticated": self = .authenticated
        case "authenticating": self = .authenticating
        case "unauthenticated": self = .unauthenticated
        default: self = .other
        }
    }
}

/// High-level activity phase of the coordinator chat session.
enum CoordinatorChatConnectionPhase: Equatable, Sendable {
    case starting
    case initializing
    case idle
    case working
    case waitingForPermission
    case failed(reason: String)
    case unknown

    var failedReason: String? {
        if case let .failed(reason) = self { return reason }
        return nil
    }
}

/// Provenance of `CoordinatorChatUsage.size` when reported by the backend.
enum CoordinatorChatContextLimitKind: Equatable, Sendable {
    case autoCompact
    case contextWindow
    case unknown

    init(wire: String) {
        switch wire {
        case "auto_compact": self = .autoCompact
        case "context_window": self = .contextWindow
        default: self = .unknown
        }
    }
}

/// Context window and cost snapshot reported by the agent.
struct CoordinatorChatUsage: Equatable, Sendable {
    let size: UInt64
    let used: UInt64
    let limitKind: CoordinatorChatContextLimitKind?
    let costAmount: Double?
    let costCurrency: String?
    let model: String?

    init(
        size: UInt64,
        used: UInt64,
        limitKind: CoordinatorChatContextLimitKind? = nil,
        costAmount: Double? = nil,
        costCurrency: String? = nil,
        model: String? = nil
    ) {
        self.size = size
        self.used = used
        self.limitKind = limitKind
        self.costAmount = costAmount
        self.costCurrency = costCurrency
        self.model = model
    }
}

/// Connection and session state reduced from the coordinator's wire journal.
struct CoordinatorChatConnectionState: Equatable, Sendable {
    let authState: CoordinatorChatAuthState
    let cancelRequested: Bool
    let lastSeq: UInt64
    let phase: CoordinatorChatConnectionPhase
    let supportsAsyncTasks: Bool
    let supportsBackgroundSubagents: Bool
    let agentName: String?
    let agentVersion: String?
    let mode: String?
    let model: String?
    let sessionId: String?
    let usage: CoordinatorChatUsage?
    var apiRetry: CoordinatorChatApiRetry? = nil

    static let initial = CoordinatorChatConnectionState(
        authState: .unknown,
        cancelRequested: false,
        lastSeq: 0,
        phase: .starting,
        supportsAsyncTasks: false,
        supportsBackgroundSubagents: false,
        agentName: nil,
        agentVersion: nil,
        mode: nil,
        model: nil,
        sessionId: nil,
        usage: nil
    )
}

/// Who produced a conversational message item.
enum CoordinatorChatMessageRole: Equatable, Sendable {
    case `operator`
    case coordinator
    case engine
    case peer
    case unknown

    init(wire: String?) {
        switch wire {
        case "operator": self = .operator
        case "coordinator": self = .coordinator
        case "engine": self = .engine
        case "peer": self = .peer
        default: self = .unknown
        }
    }
}

/// A completed conversational message block.
struct CoordinatorChatMessageItem: Equatable, Sendable {
    let role: CoordinatorChatMessageRole
    let text: String
    let clientMessageId: String?
    let messageId: String?
    let sender: String?
    var images: [CoordinatorChatMessageImage] = []
    /// Engine control message (reset request, handoff authorization) that is
    /// delivered to the coordinator but not shown in the chat.
    var hiddenFromChat: Bool = false
}

/// A collapsed reasoning / thought block produced by the agent.
struct CoordinatorChatThoughtItem: Equatable, Sendable {
    let text: String
}

/// Broad category of a tool invocation.
enum CoordinatorChatToolKind: Equatable, Sendable {
    case read
    case edit
    case delete
    case move
    case search
    case execute
    case think
    case fetch
    case switchMode
    case other

    init(wire: String?) {
        switch wire {
        case "read": self = .read
        case "edit": self = .edit
        case "delete": self = .delete
        case "move": self = .move
        case "search": self = .search
        case "execute": self = .execute
        case "think": self = .think
        case "fetch": self = .fetch
        case "switch_mode": self = .switchMode
        default: self = .other
        }
    }

    var displayLabel: String {
        switch self {
        case .read: "read"
        case .edit: "edit"
        case .delete: "delete"
        case .move: "move"
        case .search: "search"
        case .execute: "execute"
        case .think: "think"
        case .fetch: "fetch"
        case .switchMode: "switch mode"
        case .other: "tool"
        }
    }
}

/// Execution status of a tool call item.
enum CoordinatorChatToolStatus: Equatable, Sendable {
    case pending
    case inProgress
    case completed
    case failed
    case unknown

    init(wire: String?) {
        switch wire {
        case "pending", nil: self = .pending
        case "in_progress": self = .inProgress
        case "completed": self = .completed
        case "failed": self = .failed
        default: self = .unknown
        }
    }

    var displayLabel: String {
        switch self {
        case .pending: "pending"
        case .inProgress: "running"
        case .completed: "completed"
        case .failed: "failed"
        case .unknown: "unknown"
        }
    }
}

/// A generic tool call row with bounded, redacted input and output.
struct CoordinatorChatToolCallItem: Equatable, Sendable {
    let toolCallId: String
    let blockedByAutoMode: Bool
    let status: CoordinatorChatToolStatus
    let title: String
    let toolKind: CoordinatorChatToolKind
    let input: String?
    let nonExecutionKind: String?
    let output: String?
    let parentToolCallId: String?
    let toolName: String?
    var agentSessionId: String? = nil
}

/// Semantic category of a permission option.
enum CoordinatorChatPermissionOptionKind: Equatable, Sendable {
    case allowOnce
    case allowAlways
    case rejectOnce
    case rejectAlways
    case other

    init(wire: String?) {
        switch wire {
        case "allow_once": self = .allowOnce
        case "allow_always": self = .allowAlways
        case "reject_once": self = .rejectOnce
        case "reject_always": self = .rejectAlways
        default: self = .other
        }
    }
}

/// One selectable option presented on a permission request card.
struct CoordinatorChatPermissionOption: Identifiable, Equatable, Sendable {
    let optionId: String
    let optionKind: CoordinatorChatPermissionOptionKind
    let name: String

    var id: String { optionId }
}

/// Lifecycle state of a permission request item.
enum CoordinatorChatPermissionResolution: Equatable, Sendable {
    case pending
    case selected(optionId: String, optionName: String?)
    case cancelled(withdrawn: Bool)
    case unknown
}

/// A permission request issued by the agent, together with its resolution.
struct CoordinatorChatPermissionRequestItem: Equatable, Sendable {
    let requestId: String
    let options: [CoordinatorChatPermissionOption]
    let resolution: CoordinatorChatPermissionResolution
    let title: String
    let toolKind: CoordinatorChatToolKind
    let input: String?
    let toolCallId: String?
}

/// What triggered a coordinator turn.
enum CoordinatorChatTurnOrigin: Equatable, Sendable {
    case human
    case engine
    case peer
    case taskNotification
    case unknown

    init(wire: String?) {
        switch wire {
        case "human": self = .human
        case "engine": self = .engine
        case "peer": self = .peer
        case "task_notification": self = .taskNotification
        default: self = .unknown
        }
    }
}

/// Marks the completion of a prompt turn or an agent-started autonomous turn.
struct CoordinatorChatTurnBoundaryItem: Equatable, Sendable {
    let agentInitiated: Bool
    let error: String?
    let origin: CoordinatorChatTurnOrigin?
    let stopReason: String?
    var originDetail: String? = nil
    var sourceHasResponse = false
}

/// Category of a notice item in the conversation timeline.
enum CoordinatorChatNoticeKind: Equatable, Sendable {
    case sessionStarted
    case compaction
    case error
    case loginRequired
    case info
    case unknown

    init(wire: String?) {
        switch wire {
        case "session_started": self = .sessionStarted
        case "compaction": self = .compaction
        case "error": self = .error
        case "login_required": self = .loginRequired
        case "info": self = .info
        default: self = .unknown
        }
    }
}

/// One-line or divider notice in the conversation timeline.
struct CoordinatorChatNoticeItem: Equatable, Sendable {
    let noticeKind: CoordinatorChatNoticeKind
    let text: String
    let postTokens: UInt64?
    let preTokens: UInt64?
    let trigger: String?
}

/// Discriminated payload for a `CoordinatorChatItem`.
/// Unrecognized types decode to `.unknown(rawType:)` so newer item kinds
/// render as a generic collapsed row without failing decode.
enum CoordinatorChatItemKind: Equatable, Sendable {
    case message(CoordinatorChatMessageItem)
    case thought(CoordinatorChatThoughtItem)
    case toolCall(CoordinatorChatToolCallItem)
    case agent(CoordinatorChatAgentItem)
    case permissionRequest(CoordinatorChatPermissionRequestItem)
    case turnBoundary(CoordinatorChatTurnBoundaryItem)
    case notice(CoordinatorChatNoticeItem)
    case usage(CoordinatorChatUsage)
    case unknown(rawType: String)
}

/// One ordered item in the coordinator conversation projection.
struct CoordinatorChatItem: Identifiable, Equatable, Sendable {
    let id: String
    let seq: UInt64
    let updatedSeq: UInt64
    let tsMs: UInt64
    let kind: CoordinatorChatItemKind
}

/// Snapshot of a message currently being streamed by the coordinator.
struct CoordinatorChatInProgressMessage: Equatable, Sendable {
    let itemId: String
    let startedSeq: UInt64
    let updatedSeq: UInt64
    let role: CoordinatorChatMessageRole
    let text: String
}

/// Incremental redacted text delta for an in-progress streamed message.
/// `offset` is a UTF-8 byte offset within the accumulated safe text.
struct CoordinatorChatMessageDelta: Equatable, Sendable {
    let itemId: String
    let seq: UInt64
    let offset: Int
    let text: String
}

/// An operator message Stop returned from the queue to the composer.
struct CoordinatorChatReturnedDraft: Equatable, Sendable {
    let clientMessageId: String?
    let text: String
    var images: [CoordinatorChatMessageImage] = []
}

/// Snapshot returned by `CoordinatorChatOperation::Fetch`.
struct CoordinatorChatMessageQueue: Equatable, Sendable {
    let withdrawalEnabled: Bool
    let queuedClientMessageIds: [String]
    let withdrawnClientMessageIds: [String]
}

struct CoordinatorChatFetchOutcome: Equatable, Sendable {
    let generation: String
    let items: [CoordinatorChatItem]
    let lastSeq: UInt64
    let state: CoordinatorChatConnectionState
    let inProgress: CoordinatorChatInProgressMessage?
    var messageQueue: CoordinatorChatMessageQueue? = nil
    /// Threads for the product the engine had selected, open and closed.
    var threads: [CoordinatorThreadSummary] = []
    var itemThreads: [CoordinatorChatItemThreadTags] = []
    /// Absent when the engine cannot clear the chat.
    var clear: CoordinatorChatClearState? = nil
}

/// Whether the engine is hiding older messages. `revision` moves on every clear
/// and restore, so anything loaded under another one is out of date.
struct CoordinatorChatClearState: Equatable, Sendable {
    let cleared: Bool
    let revision: UInt64
}

/// Outcome of `FrontendRequest::CoordinatorChat`.
enum CoordinatorChatOutcome: Equatable, Sendable {
    case backendNotRunning(reason: String)
    case sent(clientMessageId: String)
    case messageWithdrawal(generation: String, clientMessageId: String, status: CoordinatorChatWithdrawalStatus)
    /// No part of the send was queued; indices identify rejected composer chips.
    case attachmentsRejected(clientMessageId: String, rejections: [CoordinatorChatAttachmentRejection])
    case cancelled(returnedToComposer: [CoordinatorChatReturnedDraft])
    case permissionAnswered(requestId: String)
    case fetch(CoordinatorChatFetchOutcome)
    case history(CoordinatorChatHistoryPage)
    case clearState(CoordinatorChatClearState)
    /// Thread list, or the snapshots changed by a close, reopen, or seen mark.
    case threads(threads: [CoordinatorThreadSummary], threadsEnabled: Bool)
}

/// Body of a `TopicEventPayload::CoordinatorChat` push.
enum CoordinatorChatTopicUpdate: Equatable, Sendable {
    case item(CoordinatorChatItem)
    case delta(CoordinatorChatMessageDelta)
    case state(CoordinatorChatConnectionState)
    /// The chat was cleared or restored, possibly on another device.
    case clearState(CoordinatorChatClearState)
    case threads(
        upserted: [CoordinatorThreadSummary],
        removedIds: [String],
        /// Removed ids that were merged away, mapped to the surviving thread.
        mergedIds: [String: String] = [:],
        itemThreads: [CoordinatorChatItemThreadTags],
        threadsEnabled: Bool
    )
}

/// Full `TopicEventPayload::CoordinatorChat` event envelope.
struct CoordinatorChatTopicEvent: Equatable, Sendable {
    let generation: String
    let update: CoordinatorChatTopicUpdate
}

/// What this app has done about a pending permission request.
enum CoordinatorChatPermissionAnswerState: Equatable, Sendable {
    /// The chosen option is on its way to the engine.
    case sending(optionId: String)
    /// The engine did not accept the answer; the request is still pending.
    case failed(optionId: String, reason: String)
}
