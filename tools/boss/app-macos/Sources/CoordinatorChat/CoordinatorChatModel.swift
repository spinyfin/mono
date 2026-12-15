import AppKit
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
struct CoordinatorChatFetchOutcome: Equatable, Sendable {
    let generation: String
    let items: [CoordinatorChatItem]
    let lastSeq: UInt64
    let state: CoordinatorChatConnectionState
    let inProgress: CoordinatorChatInProgressMessage?
}

/// Outcome of `FrontendRequest::CoordinatorChat`.
enum CoordinatorChatOutcome: Equatable, Sendable {
    case backendNotRunning(reason: String)
    case sent(clientMessageId: String)
    /// No part of the send was queued; indices identify rejected composer chips.
    case attachmentsRejected(clientMessageId: String, rejections: [CoordinatorChatAttachmentRejection])
    case cancelled(returnedToComposer: [CoordinatorChatReturnedDraft])
    case permissionAnswered(requestId: String)
    case fetch(CoordinatorChatFetchOutcome)
}

/// Body of a `TopicEventPayload::CoordinatorChat` push.
enum CoordinatorChatTopicUpdate: Equatable, Sendable {
    case item(CoordinatorChatItem)
    case delta(CoordinatorChatMessageDelta)
    case state(CoordinatorChatConnectionState)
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

// MARK: - Streaming Block Splitting

/// One completed top-level markdown block split out of an in-progress reply
/// so SwiftUI does not re-parse earlier blocks as new deltas arrive.
struct CoordinatorChatStreamingBlock: Identifiable, Equatable, Sendable {
    let index: Int
    let markdown: String

    var id: Int { index }
}

/// Snapshot of the in-progress streaming reply rendered by the UI.
struct CoordinatorChatStreamingDisplay: Equatable, Sendable {
    let itemId: String
    let role: CoordinatorChatMessageRole
    let settledBlocks: [CoordinatorChatStreamingBlock]
    let activeTail: String
    let updatedSeq: UInt64
}

/// Splits a streaming markdown buffer into completed top-level blocks and a
/// trailing incomplete block, keeping fenced code blocks intact across blank
/// lines.
enum CoordinatorChatMarkdownSplitter {
    static func split(_ text: String) -> (settledBlocks: [CoordinatorChatStreamingBlock], activeTail: String) {
        guard !text.isEmpty else { return ([], "") }

        var blocks: [CoordinatorChatStreamingBlock] = []
        var currentLines: [Substring] = []
        var openFenceChar: Character?
        var openFenceLength = 0

        let lines = text.split(separator: "\n", omittingEmptySubsequences: false)
        for (lineIdx, rawLine) in lines.enumerated() {
            let line = rawLine.hasSuffix("\r") ? rawLine.dropLast() : rawLine
            let isLastSegment = lineIdx == lines.count - 1

            if let fenceChar = openFenceChar {
                currentLines.append(line)
                if CoordinatorChatMarkdownFence.isClosing(
                    line, char: fenceChar, minLength: openFenceLength
                ) {
                    openFenceChar = nil
                    openFenceLength = 0
                }
                continue
            }

            if let fence = CoordinatorChatMarkdownFence.opening(line) {
                currentLines.append(line)
                openFenceChar = fence.char
                openFenceLength = fence.length
                continue
            }

            let isBlank = line.allSatisfy { $0 == " " || $0 == "\t" }
            if isBlank {
                // Only settle on a blank line when the blank line itself is
                // complete (a trailing newline after it, or a non-last segment),
                // and there is accumulated content before it.
                if !currentLines.isEmpty, !isLastSegment {
                    let markdown = currentLines.joined(separator: "\n")
                    blocks.append(CoordinatorChatStreamingBlock(index: blocks.count, markdown: markdown))
                    currentLines.removeAll(keepingCapacity: true)
                }
                continue
            }

            currentLines.append(line)
        }

        let tail = currentLines.joined(separator: "\n")
        return (blocks, tail)
    }
}

// MARK: - Model

/// Owns the read-side conversation projection for the native SwiftUI
/// coordinator chat panel: subscribes to `coordinator.chat`, fetches the
/// backlog, applies streaming deltas by UTF-8 byte offset, re-fetches on
/// gaps or `resync_required`, and bounds streaming tail reparses to a
/// 125 ms publish cadence (see `defaultPublishInterval`).
///
/// Bound to `ChatViewModel` via closures (the same pattern as
/// `RemotePaneViewerModel`) so `ChatViewModel` does not absorb chat state.
@MainActor
final class CoordinatorChatModel: ObservableObject {
    static let topic = "coordinator.chat"
    /// Default engine answer when no chat service and no recorded startup error
    /// exist (`NOT_RUNNING` in `engine/app/src/app/coordinator_chat.rs`).
    static let defaultNotRunningReason = "the chat backend is not running"
    /// Publish cadence for the streaming tail: slow enough that markdown
    /// re-rendering stays cheap, fast enough that streaming still feels live.
    static let defaultPublishInterval: Duration = .milliseconds(125)

    @Published private(set) var generation: String? {
        didSet {
            if generation != oldValue {
                loggedUnrecognizedSourceIds.removeAll()
                checkedExternalBoundaryVersions.removeAll()
            }
        }
    }
    @Published private(set) var items: [CoordinatorChatItem] = [] {
        didSet {
            if items.isEmpty {
                loggedUnrecognizedSourceIds.removeAll()
                checkedExternalBoundaryVersions.removeAll()
            }
            cachedTranscriptItems = nil
            cachedKnownAgentsByIdentity = nil
            if hasUncheckedResolvedExternalBoundary() {
                logUnrecognizedSources(in: transcriptItems)
            }
        }
    }
    private var cachedTranscriptItems: [CoordinatorChatItem]?
    private var cachedKnownAgentsByIdentity: [String: CoordinatorChatAgentItem]?
    private var loggedUnrecognizedSourceIds: Set<String> = []
    private var checkedExternalBoundaryVersions: [String: UInt64] = [:]
    private(set) var transcriptBuildCount = 0

    /// Injectable sink for unrecognized inbound source diagnostics (defaults to OSLog).
    var onUnrecognizedSource: (CoordinatorChatTurnBoundaryItem) -> Void = CoordinatorChatTurnSource.logUnrecognized

    /// Items rendered in the transcript list. Context-usage updates are
    /// internal telemetry (surfaced in the status footer via `state.usage`)
    /// and must not appear as transcript rows.
    var transcriptItems: [CoordinatorChatItem] {
        if let cachedTranscriptItems { return cachedTranscriptItems }
        let transcript = buildTranscriptItems()
        cachedTranscriptItems = transcript
        return transcript
    }

    /// Resolves the known background agent for a standalone `.peer` message so
    /// it uses the same "Report from background agent:" wording as a merged turn.
    func peerAgent(for item: CoordinatorChatItem) -> CoordinatorChatAgentItem? {
        guard case let .message(message) = item.kind,
              message.role == .peer,
              let sender = message.sender?.trimmingCharacters(in: .whitespacesAndNewlines),
              !sender.isEmpty
        else { return nil }
        return knownAgentsByIdentity()[sender]
    }

    private func knownAgentsByIdentity() -> [String: CoordinatorChatAgentItem] {
        if let cachedKnownAgentsByIdentity { return cachedKnownAgentsByIdentity }
        var map: [String: CoordinatorChatAgentItem] = [:]
        for agent in items.compactMap(\.agent) {
            map[agent.sessionId] = agent
            if map[agent.name] == nil {
                map[agent.name] = agent
            }
        }
        cachedKnownAgentsByIdentity = map
        return map
    }

    private func buildTranscriptItems() -> [CoordinatorChatItem] {
        transcriptBuildCount += 1
        let agents = items.compactMap(\.agent)
        let agentIds = Set(agents.map(\.sessionId))
        let visible = items.filter { Self.isTranscriptRoot($0, agentIds: agentIds) }
        return CoordinatorChatTurnSource.transcript(visible, agents: agents)
    }

    /// Compare tail identity without eagerly building the rendered transcript
    /// on every live event. Source grouping remains lazy and cached.
    private var transcriptTailID: String? {
        let agentIds = Set(items.compactMap { $0.agent?.sessionId })
        return items.last { Self.isTranscriptRoot($0, agentIds: agentIds) }?.id
    }

    private static func isTranscriptRoot(_ item: CoordinatorChatItem, agentIds: Set<String>) -> Bool {
        if case .usage = item.kind { return false }
        // Engine control messages are plumbing, not visible transcript rows.
        if case let .message(message) = item.kind, message.hiddenFromChat { return false }
        if let owner = item.owningAgentId, agentIds.contains(owner) { return false }
        return true
    }

    private func hasUncheckedResolvedExternalBoundary() -> Bool {
        items.contains { item in
            guard case let .turnBoundary(boundary) = item.kind,
                  CoordinatorChatTurnSource.isExternal(boundary),
                  !CoordinatorChatTurnSource.isPendingOrigin(boundary)
            else { return false }
            return checkedExternalBoundaryVersions[item.id] != item.updatedSeq
        }
    }

    private func logUnrecognizedSources(in transcript: [CoordinatorChatItem]) {
        for item in transcript {
            guard case let .turnBoundary(boundary) = item.kind,
                  CoordinatorChatTurnSource.isExternal(boundary),
                  !CoordinatorChatTurnSource.isPendingOrigin(boundary)
            else { continue }
            checkedExternalBoundaryVersions[item.id] = item.updatedSeq
            let source = CoordinatorChatTurnSource(boundary: boundary)
            if !source.isRecognized, loggedUnrecognizedSourceIds.insert(item.id).inserted {
                onUnrecognizedSource(boundary)
            }
        }
    }
    @Published private(set) var connectionState: CoordinatorChatConnectionState = .initial
    @Published private(set) var streamingDisplay: CoordinatorChatStreamingDisplay?
    @Published private(set) var failureReason: String?
    @Published private(set) var isBackendActive = false
    @Published private(set) var isSwitchingToTerminal = false
    @Published var isCodexTarget = false
    @Published private(set) var isRecoveringDriverFailure = false
    @Published private(set) var isConnected = true
    @Published private(set) var isLoadingBacklog = false
    @Published private(set) var lastSeq: UInt64 = 0
    @Published private(set) var revealErrorMessage: String?
    /// Product + title actions when a short id still matches more than one row.
    @Published private(set) var revealChoices: [WorkItemRevealChoice] = []

    /// Draft changes notify only the composer, never transcript observers.
    let composerDraft = CoordinatorChatDraft()
    var draft: String {
        get { composerDraft.text }
        set {
            composerDraft.text = newValue
            reportDraftStateIfChanged()
        }
    }
    /// Images staged in the composer (paste, drop, or a Stop/Edit restore).
    var draftAttachments: [CoordinatorChatDraftAttachment] {
        get { composerDraft.attachments }
        set {
            composerDraft.attachments = newValue
            reportDraftStateIfChanged()
        }
    }
    /// Messages sent from this app that the conversation has not yet echoed:
    /// pending, queued, or failed. Delivered messages leave this list and
    /// appear as ordinary operator items.
    @Published private(set) var outgoing: [CoordinatorChatOutgoingMessage] = []
    /// Answers to permission requests that have been sent from this app and
    /// whose resolution has not yet arrived as an item update, keyed by the
    /// permission request id. Absent means the card is unanswered.
    @Published private(set) var permissionAnswers: [String: CoordinatorChatPermissionAnswerState] = [:]
    /// Set while a Stop is on its way to the engine.
    @Published private(set) var isStopPending = false
    /// The last Stop that could not be sent or was refused.
    @Published private(set) var stopErrorMessage: String?

    /// New transcript rows and streaming text request tail-follow. In-place
    /// status updates and replays do not move a resting viewport.
    @Published private(set) var scrollVersion: UInt64 = 0

    /// New outgoing messages request following only while already pinned.
    /// Echoes, reconnect retries and ordinary content updates must not do so.
    @Published private(set) var sendScrollVersion: UInt64 = 0

    /// Wired to `EngineClient` / `ChatViewModel`.
    var subscribe: ([String]) -> Void = { _ in }
    var unsubscribe: ([String]) -> Void = { _ in }
    var fetch: (UInt64) -> String? = { _ in nil }
    var revealWorkItem: (String) -> String? = { _ in nil }
    /// Returns the request id of the feature-flag change that starts the
    /// switch (when one was sent) so its error can be routed back here.
    var switchToTerminalCoordinator: () -> String? = { nil }
    /// Retries a failed coordinator driver startup without losing retained context.
    var retryCoordinatorStart: () -> Void = {}
    /// Switches the interactive coordinator driver back to Claude from a Codex failure.
    var returnToClaudeCoordinator: () -> Void = {}
    /// Sends `(text, clientMessageId, attachments)` to the coordinator;
    /// returns the request id, or nil when the request could not be written.
    var sendMessage: (String, String, [CoordinatorChatSendAttachment]) -> String? = { _, _, _ in nil }
    /// Asks the engine to cancel the in-flight turn; returns the request id.
    var cancelTurn: () -> String? = { nil }
    /// Sends `(permissionRequestId, optionId)` to the coordinator; returns the
    /// request id, or nil when the request could not be written.
    var answerPermissionRequest: (String, String) -> String? = { _, _ in nil }
    /// Produces the idempotency key for a send.
    var makeClientMessageId: () -> String = { UUID().uuidString }
    /// Reports composer draft presence to the engine for idle auto-upgrade gating.
    var reportDraftState: (Bool) -> Void = { _ in }

    /// True when the composer currently holds non-blank text or staged
    /// attachments. Reported to the engine so automatic idle upgrades never
    /// interrupt an unsent message.
    var hasUnsentDraft: Bool {
        !Self.isBlank(draft) || !draftAttachments.isEmpty
    }

    /// True when `workBossPanel` should mount `CoordinatorChatPanel` instead of
    /// the terminal pane — either because the chat backend is live or because
    /// it failed to start and needs to present the reason and fallback action.
    var shouldShowInWorkPanel: Bool {
        isBackendActive || failureReason != nil
    }

    private let clock: RefetchClock
    private let publishInterval: Duration
    private var isAppRegistered = false
    private var isSubscribed = false
    private var lastReportedDraftState: Bool?

    /// Authoritative, gap-free watermark from the latest completed `Fetch`
    /// snapshot for the current generation. Resync and gap recovery always
    /// fetch after this watermark (or `0` before the first fetch completes) so
    /// a `State` push or skipped item can never advance past unfetched history.
    private var lastFetchedSeq: UInt64 = 0
    private var hasCompletedInitialFetch = false

    /// Queued messages that were awaiting a Stop response when the socket
    /// dropped, so a post-reconnect fetch can return withdrawn messages to the
    /// composer once without resending Cancel against a later turn.
    private struct PendingStopRecovery {
        let generation: String?
        let requestedAtSeq: UInt64
        let queuedClientMessageIds: [String]
    }

    private var pendingFetchRequestId: String?
    private var pendingFetchAfterSeq: UInt64 = 0
    private var needsFollowUpFetch = false
    private var supersededFetchRequestIds: Set<String> = []
    private var pendingRevealRequestIds: Set<String> = []
    private var latestRevealRequestId: String?
    private var pendingSwitchRequestId: String?
    private var pendingCancelRequestId: String?
    private var pendingStopRequestedAtSeq: UInt64?
    /// Engine request id of each in-flight answer, mapped to the permission
    /// request it answers.
    private var pendingPermissionAnswerRequests: [String: String] = [:]
    /// Permission request ids whose answers the engine has already accepted.
    /// Kept across a disconnect so `.sending` is not rolled back while the
    /// resolved item is still in flight.
    private var acknowledgedPermissionAnswers: Set<String> = []
    private var pendingStopRecovery: PendingStopRecovery?
    private var awaitingPostReconnectFetch = false
    private var sendLedger = CoordinatorChatSendLedger()
    /// Backend of the latest `AttachCoordinatorPane`, if any.
    private var attachedBackend: CoordinatorBackend?
    /// True while a user-confirmed reset or driver switch is in flight so
    /// queued-but-unsent messages return cleanly to the composer when the new
    /// generation arrives, while unplanned restarts continue failing them.
    private var confirmedReplacementInFlight = false
    /// Set when a state push is applied while a fetch is in flight, so the
    /// older fetch snapshot does not overwrite the newer pushed state.
    private var statePushedSinceFetchRequest = false

    /// Authoritative unthrottled streaming buffer used for exact UTF-8 byte
    /// offset checks even while `streamingDisplay` waits for the next publish tick.
    private var rawStreaming: CoordinatorChatInProgressMessage?
    private var lastStreamingPublishAt: ContinuousClock.Instant?
    private var streamingFlushTask: Task<Void, Never>?

    /// Exposed for deterministic `RefetchClock` tests.
    var hasPendingStreamingFlushForTesting: Bool {
        streamingFlushTask != nil
    }

    init(
        clock: RefetchClock = .continuous,
        publishInterval: Duration = CoordinatorChatModel.defaultPublishInterval
    ) {
        self.clock = clock
        self.publishInterval = publishInterval
    }

    deinit {
        streamingFlushTask?.cancel()
    }

    // MARK: - Lifecycle

    /// Called once `app_session_registered` completes. The engine restricts
    /// `coordinator.chat` subscription and RPCs to the registered app session,
    /// so subscribing and probing happen here rather than on raw socket connect.
    func appSessionRegistered() {
        isConnected = true
        isAppRegistered = true
        reportDraftStateIfChanged(force: true)
        ensureSubscribed()
        // Fetch once after registration so a startup failure recorded before
        // Subscribe arrived (or an already-running chat generation) is observed
        // immediately without waiting for the next push. Automatic resend of
        // pending messages waits for this fetch to settle the active generation.
        requestFetch(afterSeq: hasCompletedInitialFetch ? lastFetchedSeq : 0)
    }

    /// Called when the engine sends `AttachCoordinatorPane`.
    func coordinatorAttached(backend: CoordinatorBackend) {
        isSwitchingToTerminal = false
        isRecoveringDriverFailure = false
        pendingSwitchRequestId = nil
        attachedBackend = backend
        switch backend {
        case .chat:
            let wasActive = isBackendActive
            isBackendActive = true
            failureReason = nil
            reportDraftStateIfChanged(force: true)
            ensureSubscribed()
            if !wasActive || !hasCompletedInitialFetch || generation == nil || items.isEmpty {
                requestFetch(afterSeq: 0)
            } else {
                requestFetch(afterSeq: lastFetchedSeq)
            }
        case .terminal:
            isBackendActive = false
            failureReason = nil
            revealErrorMessage = nil
            revealChoices = []
            awaitingPostReconnectFetch = false
            failUndeliveredSends(reason: "The coordinator is using the terminal backend, so this message was not sent.")
            permissionAnswers = [:]
            pendingPermissionAnswerRequests = [:]
            acknowledgedPermissionAnswers = []
            clearStopState()
            pendingStopRecovery = nil
            isLoadingBacklog = false
            hasCompletedInitialFetch = false
            lastFetchedSeq = 0
            supersedePendingFetch()
            needsFollowUpFetch = false
            clearStreaming()
        }
    }

    /// Called when the socket drops. Keeps rendered conversation items visible
    /// across transient reconnects.
    func connectionLost() {
        isConnected = false
        isAppRegistered = false
        isSubscribed = false
        lastReportedDraftState = nil
        isSwitchingToTerminal = false
        isRecoveringDriverFailure = false
        pendingSwitchRequestId = nil
        attachedBackend = nil
        isLoadingBacklog = false
        awaitingPostReconnectFetch = true
        supersedePendingFetch()
        needsFollowUpFetch = false
        pendingRevealRequestIds.removeAll()
        latestRevealRequestId = nil
        // Answers to requests on the dropped connection can no longer arrive.
        // Messages still waiting for an answer are reconciled against the fresh
        // post-reconnect fetch before resending in the matching generation.
        sendLedger.forgetRequests()
        forgetInFlightPermissionAnswers()
        if isStopPending {
            let queuedIds = sendLedger.queuedMessages.map(\.clientMessageId)
            if !queuedIds.isEmpty {
                pendingStopRecovery = PendingStopRecovery(
                    generation: generation,
                    requestedAtSeq: pendingStopRequestedAtSeq ?? lastSeq,
                    queuedClientMessageIds: queuedIds
                )
            }
        }
        clearStopState()
        streamingFlushTask?.cancel()
        streamingFlushTask = nil
    }

    /// Called when the engine reports outbound-queue eviction (`resync_required`).
    func handleResyncRequired() {
        guard isAppRegistered, isBackendActive || failureReason != nil else { return }
        ensureSubscribed()
        requestFetch(afterSeq: hasCompletedInitialFetch ? lastFetchedSeq : 0)
    }

    // MARK: - Actions

    /// Triggered by the failure state's "Switch to terminal coordinator" button.
    func requestSwitchToTerminalCoordinator() {
        guard !isSwitchingToTerminal else { return }
        isSwitchingToTerminal = true
        pendingSwitchRequestId = switchToTerminalCoordinator()
    }

    /// Triggered by a Codex failure card's "Retry" button.
    func requestRetryCoordinatorStart() {
        guard !isRecoveringDriverFailure else { return }
        isRecoveringDriverFailure = true
        retryCoordinatorStart()
    }

    /// Triggered by a Codex failure card's "Return to Claude" button.
    func requestReturnToClaudeCoordinator() {
        guard !isRecoveringDriverFailure else { return }
        isRecoveringDriverFailure = true
        returnToClaudeCoordinator()
    }

    /// Mark that an owner-confirmed coordinator reset or driver switch has
    /// started so queued unsent prompts return to the composer instead of
    /// failing when the replacement generation attaches.
    func beginConfirmedReplacement() {
        confirmedReplacementInFlight = true
    }

    /// Clear confirmed-replacement tracking if the reset is cancelled or fails
    /// before reaching a new generation.
    func cancelConfirmedReplacement() {
        confirmedReplacementInFlight = false
        isRecoveringDriverFailure = false
    }

    /// Clears the in-flight switch spinner if the engine rejects the fallback
    /// recreation so the user can retry.
    func noteSwitchToTerminalFailed(_ message: String) {
        isSwitchingToTerminal = false
        pendingSwitchRequestId = nil
        if !message.isEmpty {
            failureReason = message
        }
    }

    /// Triggered when clicking a work-item link (`T<n>` / `P<n>`) in completed
    /// coordinator text.
    func requestRevealWorkItem(_ id: String) {
        revealErrorMessage = nil
        revealChoices = []
        latestRevealRequestId = nil
        if let reqId = revealWorkItem(id) {
            pendingRevealRequestIds.insert(reqId)
            latestRevealRequestId = reqId
        }
    }

    func dismissRevealError() {
        latestRevealRequestId = nil
        revealErrorMessage = nil
        revealChoices = []
    }

    // MARK: - Sending

    /// Why a message cannot be sent right now, or nil when it can.
    var sendUnavailableReason: String? {
        if !isConnected { return "Disconnected from the engine." }
        if !isAppRegistered { return "Connecting to the engine…" }
        if !isBackendActive || failureReason != nil { return "The coordinator chat is not running." }
        return nil
    }

    /// True when a send would reach the live chat backend.
    var canSend: Bool { sendUnavailableReason == nil }

    var canSubmitDraft: Bool {
        canSend && draftAttachmentLimitMessage == nil
            && !draftAttachments.contains { $0.rejection == .conversionFailed }
            && (!Self.isBlank(draft) || !draftAttachments.isEmpty)
    }

    var draftAttachmentLimitMessage: String? {
        guard draftAttachments.count > CoordinatorChatImagePaths.maxAttachments else { return nil }
        return "Too many images (max \(CoordinatorChatImagePaths.maxAttachments)). Remove images before sending."
    }

    var statusSummary: CoordinatorChatStatusSummary {
        CoordinatorChatStatusSummary(
            connectionState: connectionState,
            isConnected: isConnected,
            queuedCount: sendLedger.queuedCount,
            isStopPending: isStopPending,
            unknownRunningAgentCount: unknownRunningAgentCount,
            backgroundAgentCount: backgroundAgentCount,
            isWaitingOnAgent: !waitingAgents.isEmpty
        )
    }

    /// Sends the composer's draft and clears it. Preserves the draft when
    /// sending cannot start.
    @discardableResult
    func submitDraft() -> Bool {
        guard send(text: draft, attachments: draftAttachments) else { return false }
        draft = ""
        draftAttachments = []
        return true
    }

    /// Adds pasted or dropped images to the composer, up to the engine's
    /// per-message attachment cap.
    func addDraftAttachments(from pasteboard: NSPasteboard) {
        let remaining = CoordinatorChatImagePaths.maxAttachments - draftAttachments.count
        let added = CoordinatorChatImageStaging.ingest(from: pasteboard, remaining: remaining)
        guard !added.isEmpty else { return }
        draftAttachments.append(contentsOf: added)
    }

    func addDraftAttachments(_ attachments: [CoordinatorChatDraftAttachment]) {
        let remaining = CoordinatorChatImagePaths.maxAttachments - draftAttachments.count
        guard remaining > 0 else { return }
        draftAttachments.append(contentsOf: attachments.prefix(remaining))
    }

    func removeDraftAttachment(id: String) {
        guard let index = draftAttachments.firstIndex(where: { $0.id == id }) else { return }
        let removed = draftAttachments.remove(at: index)
        CoordinatorChatImageStaging.removeIfStaged([removed])
    }

    /// The one send operation, shared by the composer and Ideas "Send to
    /// Coordinator". `text` goes to the coordinator exactly as given, so a
    /// message beginning with a slash is a slash command's text, unchanged.
    /// The message shows at once as pending. Returns false, leaving no trace,
    /// when the chat backend is not live or the request could not be written.
    @discardableResult
    func send(text: String, attachments: [CoordinatorChatDraftAttachment] = []) -> Bool {
        guard canSend, !attachments.contains(where: { $0.rejection == .conversionFailed }),
              attachments.count <= CoordinatorChatImagePaths.maxAttachments,
              !Self.isBlank(text) || !attachments.isEmpty else { return false }
        let clientMessageId = makeClientMessageId()
        let sendGeneration = awaitingPostReconnectFetch ? nil : generation
        sendLedger.beginSend(
            clientMessageId: clientMessageId,
            text: text,
            attachments: attachments,
            generation: sendGeneration
        )
        let payload = attachments.map(\.sendAttachment)
        guard let requestId = sendMessage(text, clientMessageId, payload) else {
            sendLedger.remove(clientMessageId: clientMessageId)
            return false
        }
        sendLedger.bind(requestId: requestId, to: clientMessageId)
        sendScrollVersion &+= 1
        publishOutgoing()
        return true
    }

    /// Sends a failed message again under the same client message id.
    func retrySend(clientMessageId: String) {
        guard let message = sendLedger.message(clientMessageId: clientMessageId), message.status.isFailed else {
            return
        }
        guard canSend else {
            sendLedger.markFailed(
                clientMessageId: clientMessageId,
                reason: sendUnavailableReason ?? "The coordinator chat is not running."
            )
            publishOutgoing()
            return
        }
        sendScrollVersion &+= 1
        transmit(message)
    }

    /// Moves a failed message back into the composer so it can be edited.
    func editFailedSend(clientMessageId: String) {
        guard let message = sendLedger.message(clientMessageId: clientMessageId), message.status.isFailed else {
            return
        }
        sendLedger.remove(clientMessageId: clientMessageId)
        draft = Self.prependingToDraft(message.text, to: draft)
        restoreDraftAttachments(message.attachments, clearingRejections: true)
        publishOutgoing()
    }

    func dismissFailedSend(clientMessageId: String) {
        guard let message = sendLedger.message(clientMessageId: clientMessageId), message.status.isFailed else {
            return
        }
        sendLedger.remove(clientMessageId: clientMessageId)
        CoordinatorChatImageStaging.removeIfStaged(message.attachments)
        publishOutgoing()
    }

    /// Stops the turn in flight. Messages still queued behind it come back into
    /// the composer when the engine answers. Returns whether a stop was sent;
    /// false means nothing was running (Escape then keeps its usual meaning).
    @discardableResult
    func requestStop() -> Bool {
        guard isConnected, !isStopPending, statusSummary.canStop else { return false }
        stopErrorMessage = nil
        if let requestId = cancelTurn() {
            pendingCancelRequestId = requestId
            pendingStopRequestedAtSeq = lastSeq
            isStopPending = true
        } else {
            stopErrorMessage = "Couldn't send Stop: not connected to the engine."
        }
        return true
    }

    // MARK: - Permission Answers

    /// True when an answer would reach the live chat backend after reconnect
    /// has reconciled the current generation. Stays false while a post-reconnect
    /// fetch is outstanding so a stale card cannot approve a different request.
    var canAnswerPermission: Bool { canSend && !awaitingPostReconnectFetch }

    /// Answers a pending permission request with one of the agent's options.
    /// The card shows the answer as sending until the resolution arrives as an
    /// item update. A failed answer leaves the request pending so it can be
    /// retried. Returns false when nothing was sent.
    @discardableResult
    func answerPermission(requestId: String, optionId: String) -> Bool {
        guard canAnswerPermission, isPermissionAnswerable(requestId: requestId, optionId: optionId) else {
            return false
        }
        if case .sending = permissionAnswers[requestId] { return false }
        guard let engineRequestId = answerPermissionRequest(requestId, optionId) else {
            permissionAnswers[requestId] = .failed(
                optionId: optionId,
                reason: "Couldn't reach the engine. Try again."
            )
            return false
        }
        pendingPermissionAnswerRequests[engineRequestId] = requestId
        permissionAnswers[requestId] = .sending(optionId: optionId)
        return true
    }

    private func isPermissionAnswerable(requestId: String, optionId: String) -> Bool {
        for item in items {
            guard case let .permissionRequest(request) = item.kind, request.requestId == requestId else {
                continue
            }
            return request.resolution == .pending && request.options.contains { $0.optionId == optionId }
        }
        return false
    }

    /// Settles an answer the engine accepted. The resolved card arrives as an
    /// item update, so the sending state is kept until then.
    private func notePermissionAnswerAccepted(engineRequestId: String?) {
        guard let engineRequestId else { return }
        if let permissionId = pendingPermissionAnswerRequests.removeValue(forKey: engineRequestId) {
            acknowledgedPermissionAnswers.insert(permissionId)
        }
    }

    private func failPermissionAnswer(engineRequestId: String, reason: String) -> Bool {
        guard let permissionId = pendingPermissionAnswerRequests.removeValue(forKey: engineRequestId) else {
            return false
        }
        let optionId: String
        if case let .sending(sent) = permissionAnswers[permissionId] {
            optionId = sent
        } else {
            optionId = ""
        }
        permissionAnswers[permissionId] = .failed(optionId: optionId, reason: Self.cleanSendError(reason))
        return true
    }

    private func forgetInFlightPermissionAnswers() {
        pendingPermissionAnswerRequests = [:]
        for (requestId, state) in permissionAnswers {
            if case .sending = state, !acknowledgedPermissionAnswers.contains(requestId) {
                permissionAnswers[requestId] = nil
            }
        }
    }

    /// Drops answer state for requests whose resolution the conversation now
    /// shows (or that vanished with a new generation).
    private func reconcilePermissionAnswers() {
        guard !permissionAnswers.isEmpty || !acknowledgedPermissionAnswers.isEmpty else { return }
        var pending = Set<String>()
        for item in items {
            if case let .permissionRequest(request) = item.kind, request.resolution == .pending {
                pending.insert(request.requestId)
            }
        }
        for requestId in permissionAnswers.keys where !pending.contains(requestId) {
            permissionAnswers[requestId] = nil
        }
        acknowledgedPermissionAnswers = acknowledgedPermissionAnswers.intersection(pending)
    }

    private func transmit(_ message: CoordinatorChatOutgoingMessage) {
        let sendGeneration = awaitingPostReconnectFetch ? nil : generation
        sendLedger.beginSend(
            clientMessageId: message.clientMessageId,
            text: message.text,
            attachments: message.attachments,
            generation: sendGeneration
        )
        let payload = message.attachments.map(\.sendAttachment)
        if let requestId = sendMessage(message.text, message.clientMessageId, payload) {
            sendLedger.bind(requestId: requestId, to: message.clientMessageId)
        } else {
            sendLedger.markFailed(
                clientMessageId: message.clientMessageId,
                reason: "Couldn't reach the engine. Try again."
            )
        }
        publishOutgoing()
    }

    private func resendPendingMessages(forGeneration currentGeneration: String) {
        let candidates = sendLedger.untransmittedPendingMessages.filter {
            $0.generation == nil || $0.generation == currentGeneration
        }
        guard !candidates.isEmpty else { return }
        if canSend {
            for message in candidates {
                transmit(message)
            }
        } else if let reason = failureReason {
            let cleaned = Self.cleanSendError(reason)
            for message in candidates {
                sendLedger.markFailed(clientMessageId: message.clientMessageId, reason: cleaned)
            }
            publishOutgoing()
        }
    }

    private func failUndeliveredSends(reason: String, exceptGeneration: String? = nil) {
        guard !sendLedger.isEmpty else { return }
        sendLedger.failUndelivered(reason: reason, exceptGeneration: exceptGeneration)
        publishOutgoing()
    }

    private func clearStopState() {
        isStopPending = false
        pendingCancelRequestId = nil
        pendingStopRequestedAtSeq = nil
    }

    private func publishOutgoing() {
        outgoing = sendLedger.messages
        bumpScrollVersion()
    }

    /// Drops ledger entries the conversation now shows as operator messages.
    private func reconcileDeliveredSends() {
        guard !sendLedger.isEmpty else { return }
        var delivered = Set<String>()
        for item in items {
            if case let .message(message) = item.kind, message.role == .operator, let id = message.clientMessageId {
                delivered.insert(id)
            }
        }
        let deliveredMessages = sendLedger.messages.filter { delivered.contains($0.clientMessageId) }
        if sendLedger.removeDelivered(clientMessageIds: delivered) {
            CoordinatorChatImageStaging.removeIfStaged(deliveredMessages.flatMap(\.attachments))
            publishOutgoing()
        }
    }

    /// A Stop answered: prepends returned messages to the current draft.
    private func applyCancelled(returned drafts: [CoordinatorChatReturnedDraft]) {
        clearStopState()
        pendingStopRecovery = nil
        stopErrorMessage = nil
        guard !drafts.isEmpty else { return }
        var restoredAttachments: [CoordinatorChatDraftAttachment] = []
        for returnedDraft in drafts {
            let outgoing = sendLedger.removeReturned(returnedDraft)
            var restored: [CoordinatorChatDraftAttachment] = []
            for (index, image) in returnedDraft.images.enumerated() {
                if var attachment = CoordinatorChatImagePaths.draftAttachment(
                    from: image,
                    generation: generation
                ) {
                    if let outgoing, outgoing.attachments.indices.contains(index) {
                        attachment = CoordinatorChatDraftAttachment(
                            id: attachment.id,
                            fileURL: attachment.fileURL,
                            filename: outgoing.attachments[index].filename,
                            isStaged: false
                        )
                    }
                    restored.append(attachment)
                }
            }
            if restored.isEmpty, let outgoing {
                restored = outgoing.attachments
            } else if let outgoing {
                CoordinatorChatImageStaging.removeIfStaged(outgoing.attachments)
            }
            restoredAttachments.append(contentsOf: restored)
        }
        let returned = drafts.map(\.text).joined(separator: "\n\n")
        draft = Self.prependingToDraft(returned, to: draft)
        restoreDraftAttachments(restoredAttachments, clearingRejections: true)
        publishOutgoing()
    }

    /// Engine refused the whole send; put the chips back with inline reasons.
    private func applyAttachmentsRejected(
        clientMessageId: String,
        rejections: [CoordinatorChatAttachmentRejection]
    ) {
        guard let message = sendLedger.remove(clientMessageId: clientMessageId) else { return }
        draft = Self.prependingToDraft(message.text, to: draft)
        var restored = message.attachments
        var placedRejection = false
        for rejection in rejections where restored.indices.contains(rejection.attachmentIndex) {
            restored[rejection.attachmentIndex].rejection = rejection.reason
            placedRejection = true
        }
        if !placedRejection {
            for index in restored.indices {
                restored[index].rejection = .unknown
            }
        }
        restoreDraftAttachments(restored, clearingRejections: false)
        publishOutgoing()
    }

    private func restoreDraftAttachments(
        _ attachments: [CoordinatorChatDraftAttachment],
        clearingRejections: Bool
    ) {
        guard !attachments.isEmpty else { return }
        let restored = clearingRejections
            ? attachments.map { attachment in
                var copy = attachment
                copy.rejection = nil
                return copy
            }
            : attachments
        draftAttachments = restored + draftAttachments
    }

    /// If the socket dropped after Stop was sent and before its response
    /// arrived, restores any still-queued messages that the engine withdrew
    /// once the post-reconnect fetch confirms cancellation or turn completion.
    private func reconcilePendingStopRecovery(for snapshot: CoordinatorChatFetchOutcome) {
        guard let recovery = pendingStopRecovery else { return }
        pendingStopRecovery = nil
        if let recoveryGeneration = recovery.generation, recoveryGeneration != snapshot.generation {
            return
        }
        let sawTurnBoundaryAfterStop = items.contains { item in
            if case .turnBoundary = item.kind {
                return item.seq > recovery.requestedAtSeq
            }
            return false
        }
        let stopConfirmed = connectionState.cancelRequested
            || connectionState.phase == .idle
            || sawTurnBoundaryAfterStop
        guard stopConfirmed else { return }

        var returnedTexts: [String] = []
        var restoredAttachments: [CoordinatorChatDraftAttachment] = []
        for id in recovery.queuedClientMessageIds {
            if let message = sendLedger.message(clientMessageId: id), message.status == .queued {
                sendLedger.remove(clientMessageId: id)
                returnedTexts.append(message.text)
                restoredAttachments.append(contentsOf: message.attachments)
            }
        }
        guard !returnedTexts.isEmpty else { return }
        let returned = returnedTexts.joined(separator: "\n\n")
        draft = Self.prependingToDraft(returned, to: draft)
        restoreDraftAttachments(restoredAttachments, clearingRejections: true)
        publishOutgoing()
    }

    private static func prependingToDraft(_ text: String, to existing: String) -> String {
        isBlank(existing) ? text : text + "\n\n" + existing
    }

    private static func isBlank(_ text: String) -> Bool {
        text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    func noteRevealSucceeded(id _: String, requestId: String?) {
        guard let requestId else { return }
        pendingRevealRequestIds.remove(requestId)
        guard requestId == latestRevealRequestId else { return }
        latestRevealRequestId = nil
        revealErrorMessage = nil
        revealChoices = []
    }

    func noteRevealAmbiguous(message: String, candidates: [WorkItemRevealChoice], requestId: String?) {
        guard let requestId else { return }
        pendingRevealRequestIds.remove(requestId)
        guard requestId == latestRevealRequestId else { return }
        latestRevealRequestId = nil
        revealErrorMessage = message
        revealChoices = candidates
    }

    /// Capture-only fixture injection for the short-id ambiguity picker banner.
    func loadRevealPickerFixture(message: String, candidates: [WorkItemRevealChoice]) {
        latestRevealRequestId = nil
        revealErrorMessage = message
        revealChoices = candidates
    }

    /// Claims errors belonging to this model's own reveal or chat fetch requests.
    @discardableResult
    func handleRequestError(_ message: String, requestId: String?) -> Bool {
        if let requestId, sendLedger.markFailed(requestId: requestId, reason: Self.cleanSendError(message)) {
            publishOutgoing()
            return true
        }
        if let requestId, failPermissionAnswer(engineRequestId: requestId, reason: message) {
            return true
        }
        if let requestId, pendingCancelRequestId == requestId {
            clearStopState()
            stopErrorMessage = Self.cleanSendError(message)
            return true
        }
        if let requestId, pendingSwitchRequestId == requestId {
            noteSwitchToTerminalFailed(message)
            return true
        }
        if let requestId, pendingRevealRequestIds.remove(requestId) != nil {
            if requestId == latestRevealRequestId {
                latestRevealRequestId = nil
                revealErrorMessage = Self.cleanRevealError(message)
                revealChoices = []
            }
            return true
        }
        if let requestId, supersededFetchRequestIds.remove(requestId) != nil {
            return true
        }
        if let requestId, pendingFetchRequestId == requestId {
            pendingFetchRequestId = nil
            needsFollowUpFetch = false
            isLoadingBacklog = false
            awaitingPostReconnectFetch = false
            if isBackendActive {
                failureReason = message
            }
            return true
        }
        return false
    }

    // MARK: - Applying Engine Events

    func apply(_ event: CoordinatorChatTopicEvent) {
        if CoordinatorChatFollowState.traceEnabled {
            switch event.update {
            case let .item(item): print("CHAT_MODEL item id=\(item.id) seq=\(item.updatedSeq) scrollVersion=\(scrollVersion)")
            case let .delta(delta): print("CHAT_MODEL delta id=\(delta.itemId) seq=\(delta.seq) scrollVersion=\(scrollVersion)")
            case .state: print("CHAT_MODEL state scrollVersion=\(scrollVersion)")
            }
        }
        if !event.generation.isEmpty,
           let currentGeneration = generation,
           event.generation != currentGeneration {
            resetForNewGeneration(event.generation)
            if case let .state(state) = event.update {
                applyState(state, generation: event.generation)
                if state.phase.failedReason == nil {
                    requestFetch(afterSeq: 0)
                }
                return
            }
            requestFetch(afterSeq: 0)
        }

        switch event.update {
        case let .item(item):
            if generation == nil, !event.generation.isEmpty {
                generation = event.generation
            }
            // Unlike a delta (only ever sent by a live chat backend), an item can
            // be replayed without a generation, so it only proves the chat
            // backend is live when it carries one.
            if !event.generation.isEmpty {
                isBackendActive = true
            }
            applyItem(item)
        case let .delta(delta):
            if generation == nil, !event.generation.isEmpty {
                generation = event.generation
            }
            isBackendActive = true
            applyDelta(delta)
        case let .state(state):
            applyState(state, generation: event.generation)
        }
    }

    func apply(_ outcome: CoordinatorChatOutcome, requestId: String?) {
        // Send and Stop answers are never fetch answers; settle them before the
        // fetch bookkeeping below can mistake them for a superseded fetch.
        switch outcome {
        case let .sent(clientMessageId):
            sendLedger.markAccepted(clientMessageId: clientMessageId)
            publishOutgoing()
            return
        case let .attachmentsRejected(clientMessageId, rejections):
            applyAttachmentsRejected(clientMessageId: clientMessageId, rejections: rejections)
            return
        case let .cancelled(returnedToComposer):
            applyCancelled(returned: returnedToComposer)
            return
        case .permissionAnswered:
            notePermissionAnswerAccepted(engineRequestId: requestId)
            return
        case let .backendNotRunning(reason):
            if let requestId, failPermissionAnswer(engineRequestId: requestId, reason: reason) {
                noteBackendNotRunning(reason: reason)
                return
            }
            if let requestId, sendLedger.markFailed(requestId: requestId, reason: Self.cleanSendError(reason)) {
                publishOutgoing()
                noteBackendNotRunning(reason: reason)
                return
            }
            if let requestId, pendingCancelRequestId == requestId {
                clearStopState()
                stopErrorMessage = Self.cleanSendError(reason)
                noteBackendNotRunning(reason: reason)
                return
            }
        case .fetch:
            break
        }

        if let requestId, supersededFetchRequestIds.remove(requestId) != nil {
            return
        }
        if let requestId,
           let pendingId = pendingFetchRequestId,
           requestId != pendingId {
            // A newer fetch superseded this response.
            return
        }
        let requestedAfterSeq = pendingFetchAfterSeq
        if requestId == nil || requestId == pendingFetchRequestId {
            pendingFetchRequestId = nil
        }

        switch outcome {
        case let .fetch(snapshot):
            isLoadingBacklog = false
            applyFetchSnapshot(snapshot, requestedAfterSeq: requestedAfterSeq)
        case let .backendNotRunning(reason):
            isLoadingBacklog = false
            needsFollowUpFetch = false
            awaitingPostReconnectFetch = false
            noteBackendNotRunning(reason: reason)
        case .sent, .attachmentsRejected, .cancelled, .permissionAnswered:
            break
        }
    }

    /// A plain default "not running" reply when on the terminal backend
    /// is expected; surface a failure only when the chat backend is active
    /// or the engine recorded a specific startup/runtime error reason.
    /// The terminal backend being attached means chat is not intended, so a
    /// stale reason must not replace the terminal coordinator.
    private func noteBackendNotRunning(reason: String) {
        isRecoveringDriverFailure = false
        if attachedBackend != .terminal, isBackendActive || reason != Self.defaultNotRunningReason {
            failureReason = reason
        }
    }

    // MARK: - Fixture Support

    /// Populates the model directly from fixture state for quiet screenshot
    /// captures and unit tests without requiring a live engine connection.
    func loadFixture(
        generation: String = "fixture-gen-1",
        items: [CoordinatorChatItem],
        state: CoordinatorChatConnectionState = CoordinatorChatConnectionState(
            authState: .authenticated,
            cancelRequested: false,
            lastSeq: 100,
            phase: .idle,
            supportsAsyncTasks: true,
            supportsBackgroundSubagents: true,
            agentName: "claude-agent-acp",
            agentVersion: "0.110.0",
            mode: "auto",
            model: "claude-opus-4-6",
            sessionId: "fixture-session",
            usage: nil
        ),
        inProgress: CoordinatorChatInProgressMessage? = nil,
        failureReason: String? = nil
    ) {
        self.generation = generation
        self.items = Self.sortedDeduplicated(items)
        self.permissionAnswers = [:]
        self.acknowledgedPermissionAnswers = []
        self.connectionState = state
        self.lastSeq = max(state.lastSeq, items.map(\.updatedSeq).max() ?? 0)
        self.lastFetchedSeq = self.lastSeq
        self.hasCompletedInitialFetch = true
        self.isBackendActive = true
        self.failureReason = failureReason ?? state.phase.failedReason
        self.isLoadingBacklog = false
        self.awaitingPostReconnectFetch = false
        self.pendingStopRecovery = nil
        self.rawStreaming = inProgress
        flushStreamingDisplayNow()
        bumpScrollVersion()
    }

    /// Populates the composer draft and the in-flight messages for quiet
    /// screenshot captures and unit tests.
    func loadSendFixture(
        draft: String,
        draftAttachments: [CoordinatorChatDraftAttachment] = [],
        outgoing messages: [CoordinatorChatOutgoingMessage]
    ) {
        self.draft = draft
        self.draftAttachments = draftAttachments
        sendLedger = CoordinatorChatSendLedger()
        for message in messages {
            sendLedger.beginSend(
                clientMessageId: message.clientMessageId,
                text: message.text,
                attachments: message.attachments
            )
            switch message.status {
            case .pending:
                break
            case .queued:
                sendLedger.markAccepted(clientMessageId: message.clientMessageId)
            case let .failed(reason):
                sendLedger.markFailed(clientMessageId: message.clientMessageId, reason: reason)
            }
        }
        isAppRegistered = true
        awaitingPostReconnectFetch = false
        pendingStopRecovery = nil
        publishOutgoing()
    }

    /// Shows answers in flight or failed on pending permission cards, for quiet
    /// screenshot captures and unit tests. Call after `loadFixture`.
    func loadPermissionAnswerFixture(_ answers: [String: CoordinatorChatPermissionAnswerState]) {
        permissionAnswers = answers
        acknowledgedPermissionAnswers = []
        isAppRegistered = true
    }

    // MARK: - Internal Helpers

    private func reportDraftStateIfChanged(force: Bool = false) {
        guard isAppRegistered else { return }
        let current = hasUnsentDraft
        if !force, lastReportedDraftState == current {
            return
        }
        lastReportedDraftState = current
        reportDraftState(current)
    }

    private func supersedePendingFetch() {
        if let pending = pendingFetchRequestId {
            supersededFetchRequestIds.insert(pending)
            pendingFetchRequestId = nil
        }
    }

    private func ensureSubscribed() {
        guard isConnected, isAppRegistered, !isSubscribed else { return }
        isSubscribed = true
        subscribe([Self.topic])
    }

    private func requestFetch(afterSeq: UInt64) {
        guard isConnected, isAppRegistered else { return }
        if pendingFetchRequestId != nil {
            needsFollowUpFetch = true
            return
        }
        pendingFetchAfterSeq = afterSeq
        statePushedSinceFetchRequest = false
        if afterSeq == 0 && items.isEmpty {
            isLoadingBacklog = true
        }
        if let reqId = fetch(afterSeq) {
            pendingFetchRequestId = reqId
        }
    }

    private func resetForNewGeneration(_ newGeneration: String) {
        generation = newGeneration
        connectionState.apiRetry = nil
        items = []
        permissionAnswers = [:]
        pendingPermissionAnswerRequests = [:]
        acknowledgedPermissionAnswers = []
        lastSeq = 0
        lastFetchedSeq = 0
        hasCompletedInitialFetch = false
        supersedePendingFetch()
        needsFollowUpFetch = false
        failureReason = nil
        isRecoveringDriverFailure = false
        clearStreaming()
        pendingStopRecovery = nil
        reconcileOutgoingAcrossGenerationChange(newGeneration: newGeneration)
        bumpScrollVersion()
    }

    private func reconcileOutgoingAcrossGenerationChange(newGeneration: String) {
        if confirmedReplacementInFlight {
            confirmedReplacementInFlight = false
            returnQueuedSendsToComposer(exceptGeneration: newGeneration)
            // Ambiguous `.pending` sends are never auto-resent into the new generation.
            failUndeliveredSends(
                reason: "The coordinator was replaced before delivery could be confirmed.",
                exceptGeneration: newGeneration
            )
        } else {
            // A message not echoed by the old generation was never sent to the new one.
            failUndeliveredSends(
                reason: "The coordinator restarted before this message was delivered.",
                exceptGeneration: newGeneration
            )
        }
    }

    private func returnQueuedSendsToComposer(exceptGeneration newGeneration: String) {
        let queued = sendLedger.queuedMessages.filter { $0.generation != newGeneration }
        guard !queued.isEmpty else { return }
        var restoredTexts: [String] = []
        var restoredAttachments: [CoordinatorChatDraftAttachment] = []
        for message in queued {
            sendLedger.remove(clientMessageId: message.clientMessageId)
            if !Self.isBlank(message.text) {
                restoredTexts.append(message.text)
            }
            restoredAttachments.append(contentsOf: message.attachments)
        }
        if !restoredTexts.isEmpty {
            let combined = restoredTexts.joined(separator: "\n\n")
            draft = Self.prependingToDraft(combined, to: draft)
        }
        restoreDraftAttachments(restoredAttachments, clearingRejections: true)
        publishOutgoing()
    }

    private func applyState(_ state: CoordinatorChatConnectionState, generation eventGeneration: String) {
        if generation == nil, !eventGeneration.isEmpty {
            generation = eventGeneration
        }
        connectionState = state
        if pendingFetchRequestId != nil { statePushedSinceFetchRequest = true }
        if let reason = state.phase.failedReason {
            failureReason = reason
            isSwitchingToTerminal = false
            isRecoveringDriverFailure = false
            pendingSwitchRequestId = nil
            clearStreaming()
        } else {
            failureReason = nil
            isRecoveringDriverFailure = false
            if !eventGeneration.isEmpty, !isBackendActive {
                isBackendActive = true
                requestFetch(afterSeq: 0)
            }
        }
    }

    private func applyItem(_ item: CoordinatorChatItem) {
        let previousTailID = transcriptTailID
        var updated = items
        if let existingIndex = updated.firstIndex(where: { $0.id == item.id }) {
            let existing = updated[existingIndex]
            guard item.updatedSeq >= existing.updatedSeq else { return }
            updated[existingIndex] = item
        } else {
            let appendsInOrder = updated.last.map { Self.itemOrder($0, item) } ?? true
            updated.append(item)
            if !appendsInOrder {
                updated.sort(by: Self.itemOrder)
            }
        }
        items = updated
        lastSeq = max(lastSeq, item.updatedSeq)
        reconcileDeliveredSends()
        reconcilePermissionAnswers()

        if let raw = rawStreaming {
            if raw.itemId == item.id {
                clearStreaming()
            } else if case .turnBoundary = item.kind, item.seq >= raw.startedSeq {
                clearStreaming()
            }
        }
        // Agent progress, nested tools, and replayed items update existing
        // rows. Only a new visible tail requests a transcript scroll.
        if transcriptTailID != previousTailID { bumpScrollVersion() }
    }

    private func applyDelta(_ delta: CoordinatorChatMessageDelta) {
        guard delta.offset >= 0 else {
            triggerGapResync()
            return
        }
        // Ignore late or reordered deltas for a message that has already been
        // finalized in `items` (for example after a Fetch caught up).
        if items.contains(where: { $0.id == delta.itemId }) {
            lastSeq = max(lastSeq, delta.seq)
            return
        }
        if let current = rawStreaming {
            guard delta.itemId == current.itemId else {
                // Switching streaming item without seeing the finalizing Item
                // means we missed a push; re-fetch to recover the completed block.
                triggerGapResync()
                return
            }
            let currentByteCount = current.text.utf8.count
            if delta.offset == currentByteCount {
                lastSeq = max(lastSeq, delta.seq)
                guard !delta.text.isEmpty else { return }
                rawStreaming = CoordinatorChatInProgressMessage(
                    itemId: current.itemId,
                    startedSeq: current.startedSeq,
                    updatedSeq: max(current.updatedSeq, delta.seq),
                    role: current.role,
                    text: current.text + delta.text
                )
                scheduleStreamingDisplayPublish()
            } else if delta.offset + delta.text.utf8.count <= currentByteCount {
                // Duplicate or already-fetched prefix; ignore idempotently.
                lastSeq = max(lastSeq, delta.seq)
            } else if delta.offset < currentByteCount {
                // Partial overlap: append the strictly newer UTF-8 suffix if
                // it aligns on a UTF-8 scalar boundary, otherwise resync.
                let overlapBytes = currentByteCount - delta.offset
                let utf8 = delta.text.utf8
                guard let splitIndex = utf8.index(utf8.startIndex, offsetBy: overlapBytes, limitedBy: utf8.endIndex),
                      let scalarIndex = splitIndex.samePosition(in: delta.text.unicodeScalars)
                else {
                    triggerGapResync()
                    return
                }
                let suffix = String(delta.text.unicodeScalars[scalarIndex...])
                rawStreaming = CoordinatorChatInProgressMessage(
                    itemId: current.itemId,
                    startedSeq: current.startedSeq,
                    updatedSeq: max(current.updatedSeq, delta.seq),
                    role: current.role,
                    text: current.text + suffix
                )
                lastSeq = max(lastSeq, delta.seq)
                scheduleStreamingDisplayPublish()
            } else {
                // delta.offset > currentByteCount: missing bytes!
                triggerGapResync()
            }
        } else {
            guard delta.offset == 0 else {
                // Missed the beginning of this streaming message.
                triggerGapResync()
                return
            }
            rawStreaming = CoordinatorChatInProgressMessage(
                itemId: delta.itemId,
                startedSeq: delta.seq,
                updatedSeq: delta.seq,
                role: .coordinator,
                text: delta.text
            )
            lastSeq = max(lastSeq, delta.seq)
            scheduleStreamingDisplayPublish()
        }
    }

    private func applyFetchSnapshot(_ snapshot: CoordinatorChatFetchOutcome, requestedAfterSeq: UInt64) {
        let previousTailID = transcriptTailID
        let generationChanged = generation != nil && generation != snapshot.generation
        if generationChanged && requestedAfterSeq > 0 {
            // We requested an incremental fetch against an old generation; reset
            // and fetch the full backlog for the new generation. Leave
            // `awaitingPostReconnectFetch` set until that full fetch lands so a
            // stale permission card cannot be answered in the gap.
            resetForNewGeneration(snapshot.generation)
            requestFetch(afterSeq: 0)
            return
        }

        generation = snapshot.generation
        isBackendActive = true
        // A state pushed while this fetch was in flight is newer than the
        // snapshot's; keep it.
        let keepPushedState = statePushedSinceFetchRequest && !generationChanged
        statePushedSinceFetchRequest = false
        if !keepPushedState {
            connectionState = snapshot.state
            failureReason = snapshot.state.phase.failedReason
        }

        var snapshotWatermark = snapshot.lastSeq
        for item in snapshot.items {
            snapshotWatermark = max(snapshotWatermark, item.updatedSeq)
        }

        if requestedAfterSeq == 0 || generationChanged {
            // Keep items pushed after the snapshot was taken; everything the
            // snapshot covers is replaced by it.
            let pushedLater = generationChanged ? [] : items.filter { $0.updatedSeq > snapshotWatermark }
            items = Self.sortedDeduplicated(snapshot.items + pushedLater)
        } else if !snapshot.items.isEmpty {
            var byId: [String: CoordinatorChatItem] = Dictionary(uniqueKeysWithValues: items.map { ($0.id, $0) })
            for incoming in snapshot.items {
                if let existing = byId[incoming.id], existing.updatedSeq > incoming.updatedSeq {
                    continue
                }
                byId[incoming.id] = incoming
            }
            items = byId.values.sorted(by: Self.itemOrder)
        }
        reconcileDeliveredSends()
        reconcilePermissionAnswers()
        awaitingPostReconnectFetch = false
        if generationChanged {
            pendingStopRecovery = nil
            reconcileOutgoingAcrossGenerationChange(newGeneration: snapshot.generation)
        } else {
            reconcilePendingStopRecovery(for: snapshot)
            resendPendingMessages(forGeneration: snapshot.generation)
        }

        lastFetchedSeq = generationChanged ? snapshotWatermark : max(lastFetchedSeq, snapshotWatermark)
        lastSeq = max(generationChanged ? 0 : lastSeq, lastFetchedSeq)
        hasCompletedInitialFetch = true

        // A failed connection has no live stream. Do not restore a snapshot's
        // in-progress tail next to the failure card — the snapshot can lag a
        // failed state that already cleared streaming.
        if connectionState.phase.failedReason != nil {
            clearStreaming()
        } else {
            let pushedStreamingIsNewer = !generationChanged && (rawStreaming.map { raw in
                guard let inProgress = snapshot.inProgress else { return raw.updatedSeq > snapshotWatermark }
                return raw.itemId == inProgress.itemId
                    ? raw.updatedSeq >= inProgress.updatedSeq
                    : raw.updatedSeq > inProgress.updatedSeq
            } ?? false)
            if pushedStreamingIsNewer {
                // The pushed deltas already cover the snapshot's in-progress text.
            } else if let inProgress = snapshot.inProgress, !items.contains(where: { $0.id == inProgress.itemId }) {
                rawStreaming = inProgress
                streamingFlushTask?.cancel()
                streamingFlushTask = nil
                flushStreamingDisplayNow()
            } else {
                // No in-progress message, or it was already finalized by a push.
                clearStreaming()
            }
        }
        if transcriptTailID != previousTailID { bumpScrollVersion() }

        if needsFollowUpFetch {
            needsFollowUpFetch = false
            requestFetch(afterSeq: lastFetchedSeq)
        }
    }

    private func triggerGapResync() {
        requestFetch(afterSeq: hasCompletedInitialFetch ? lastFetchedSeq : 0)
    }

    private func scheduleStreamingDisplayPublish() {
        let now = clock.now()
        if let last = lastStreamingPublishAt {
            let elapsed = last.duration(to: now)
            if elapsed < publishInterval {
                guard streamingFlushTask == nil else { return }
                let delay = publishInterval - elapsed
                let clock = self.clock
                streamingFlushTask = Task { [weak self] in
                    try? await clock.sleep(delay)
                    guard !Task.isCancelled else { return }
                    self?.streamingFlushTask = nil
                    self?.flushStreamingDisplayNow()
                }
                return
            }
        }
        flushStreamingDisplayNow()
    }

    private func flushStreamingDisplayNow() {
        guard let raw = rawStreaming else {
            if streamingDisplay != nil {
                streamingDisplay = nil
                bumpScrollVersion()
            }
            return
        }
        let split = CoordinatorChatMarkdownSplitter.split(raw.text)
        let next = CoordinatorChatStreamingDisplay(
            itemId: raw.itemId,
            role: raw.role,
            settledBlocks: split.settledBlocks,
            activeTail: split.activeTail,
            updatedSeq: raw.updatedSeq
        )
        lastStreamingPublishAt = clock.now()
        if streamingDisplay != next {
            streamingDisplay = next
            bumpScrollVersion()
        }
    }

    private func clearStreaming() {
        streamingFlushTask?.cancel()
        streamingFlushTask = nil
        rawStreaming = nil
        lastStreamingPublishAt = nil
        if streamingDisplay != nil {
            streamingDisplay = nil
        }
    }

    private func bumpScrollVersion() {
        scrollVersion &+= 1
    }

    private static func itemOrder(_ lhs: CoordinatorChatItem, _ rhs: CoordinatorChatItem) -> Bool {
        if lhs.seq != rhs.seq { return lhs.seq < rhs.seq }
        return lhs.id < rhs.id
    }

    private static func sortedDeduplicated(_ items: [CoordinatorChatItem]) -> [CoordinatorChatItem] {
        var byId: [String: CoordinatorChatItem] = [:]
        for item in items {
            if let existing = byId[item.id], existing.updatedSeq > item.updatedSeq {
                continue
            }
            byId[item.id] = item
        }
        return byId.values.sorted(by: itemOrder)
    }

    private static func cleanSendError(_ message: String) -> String {
        let trimmed = message.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? "The engine could not accept this message." : trimmed
    }

    private static func cleanRevealError(_ message: String) -> String {
        let prefix = "reveal_work_item:"
        if message.hasPrefix(prefix) {
            return String(message.dropFirst(prefix.count)).trimmingCharacters(in: .whitespaces)
        }
        return message
    }
}
